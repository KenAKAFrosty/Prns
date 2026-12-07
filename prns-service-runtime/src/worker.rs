//! The storage worker: one thread that runs the identity catalog and the
//! group driver, and owns every identity's database.
//!
//! The worker opens the catalog, attaches the group schema of every identity
//! that lists the group service, and only then reports that it started.
//! Opening does not activate identities.
use crate::groups::network::{AnnouncementHealth, DriverOptions, GroupDriver, ServiceCommand};
use crate::groups::{
    GroupLimits, LocalGroups, LocalGroupsError, Submission, SubmissionState, GROUP_SERVICE,
};
use crate::stores::{StoreOptions, Stores};
use crate::{GroupServiceError, OpenMode, LEASES, MAX_IDENTITIES, OPERATIONS, SERVICES};
use prns_groups as groups;
use prns_identities::{api::IdentityCatalogClient, owned, IdentityStore};
use prns_identities_core::{Catalog, Storage};
use prns_storage::{files, Completion, StartError, Worker};
use std::path::{Path, PathBuf};

const WORKER_NAME: &str = "prns-service-runtime-storage";
const IDENTITIES_DIRECTORY: &str = "identities";
const DOMAINS_DIRECTORY: &str = "domains";

/// Why the storage worker failed, at startup or when it finished.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("the runtime directory is unusable")]
    Directory(#[source] files::Error),
    #[error(transparent)]
    Identity(#[from] owned::Error<GroupServiceError>),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorkerOptions {
    pub identities: owned::Options,
    pub stores: StoreOptions,
    pub groups: GroupLimits,
    pub client: groups::ClientLimits,
    pub driver: DriverOptions,
}

/// What the runtime reads from the worker, also after it has closed.
#[derive(Clone, Default)]
pub(crate) struct Observers {
    pub diagnostics: owned::DiagnosticObserver<GroupServiceError>,
    pub announcements: AnnouncementHealth,
}

pub(crate) enum WorkerStartError {
    Spawn(std::io::Error),
    Catalog(CatalogError),
    Panicked,
}

pub(crate) struct ServiceWorker {
    worker: Worker<owned::OwnerJob<ServiceCommand>, CatalogError>,
    identities: IdentityCatalogClient,
    submission: Submission,
}
impl ServiceWorker {
    /// Blocks until the worker has opened the catalog and every group schema.
    pub(crate) fn open(
        path: PathBuf,
        mode: OpenMode,
        options: WorkerOptions,
        observers: Observers,
    ) -> Result<Self, WorkerStartError> {
        let input = groups::InputBudget::new(options.client).map_err(|error| {
            catalog_driver_error(LocalGroupsError::Schema(crate::groups::SchemaError::Group(
                groups::Error::Api(error),
            )))
        })?;
        let state = SubmissionState::new(input).map_err(catalog_driver_error)?;
        let worker_state = state.clone();
        let Observers {
            diagnostics: worker_diagnostics,
            announcements: worker_announcements,
        } = observers;
        let worker = Worker::start(
            WORKER_NAME,
            options.identities.queue_capacity,
            move |inbox| {
                prepare_directory(&path, mode)?;
                let stores = Stores::open(&path.join(DOMAINS_DIRECTORY), options.stores)
                    .map_err(|error| catalog_driver_error(LocalGroupsError::Store(error)))?;
                let identities = path.join(IDENTITIES_DIRECTORY);
                let mut store = match mode {
                    OpenMode::CreateNew => {
                        IdentityStore::<MAX_IDENTITIES, OPERATIONS, SERVICES>::create_new(
                            identities,
                        )
                    }
                    OpenMode::OpenExisting => {
                        IdentityStore::<MAX_IDENTITIES, OPERATIONS, SERVICES>::open(identities)
                    }
                }
                .map_err(owned::Error::Store)?;
                let mut catalog = Box::new(Catalog::unloaded());
                store.load(&mut catalog).map_err(owned::Error::Store)?;
                let commands = owned::Commands::from_lane(inbox.client());
                owned::run::<
                    MAX_IDENTITIES,
                    OPERATIONS,
                    SERVICES,
                    LEASES,
                    GroupDriver,
                    ServiceCommand,
                >(
                    inbox,
                    &mut store,
                    options.identities,
                    worker_diagnostics,
                    move |wake| {
                        let mut local =
                            LocalGroups::new(stores, options.groups, wake.clone(), worker_state)?;
                        for identity in catalog.identities() {
                            for service in identity.services.iter() {
                                if service != GROUP_SERVICE {
                                    return Err(
                                        LocalGroupsError::UnsupportedService(service).into()
                                    );
                                }
                                local.attach(identity.reference())?;
                            }
                        }
                        Ok(GroupDriver::new(
                            local,
                            commands,
                            options.driver,
                            worker_announcements,
                            wake,
                        )?)
                    },
                )
                .map_err(CatalogError::Identity)
            },
        )
        .map_err(|error| match error {
            StartError::Spawn(error) => WorkerStartError::Spawn(error),
            StartError::Initialization(error) => WorkerStartError::Catalog(error),
            StartError::NotReady | StartError::Panicked => WorkerStartError::Panicked,
        })?;
        let identities = IdentityCatalogClient::from_lane(
            worker.client(),
            worker.control_client(),
            OPERATIONS,
            SERVICES,
        );
        let submission = Submission::new(owned::Commands::from_lane(worker.client()), state);
        Ok(Self {
            worker,
            identities,
            submission,
        })
    }

    pub(crate) fn identities(&self) -> IdentityCatalogClient {
        self.identities.clone()
    }

    pub(crate) fn commands(&self) -> owned::Commands<ServiceCommand> {
        owned::Commands::from_lane(self.worker.client())
    }

    pub(crate) fn runtime_control(&self) -> owned::RuntimeControl<ServiceCommand> {
        owned::RuntimeControl::from_lane(self.worker.control_client())
    }

    pub(crate) fn submission(&self) -> Submission {
        self.submission.clone()
    }

    /// Stop accepting work, without waiting.
    pub(crate) fn request_close(&self) {
        self.worker.request_close();
    }

    /// Stop accepting work. The completion resolves once accepted work,
    /// driver cleanup and key leases have drained.
    pub(crate) fn close(&self) -> Completion<CatalogError> {
        self.worker.request_close();
        self.worker.closed()
    }
}

fn catalog_driver_error(error: LocalGroupsError) -> CatalogError {
    CatalogError::Identity(owned::Error::Driver(error.into()))
}

impl From<CatalogError> for WorkerStartError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

fn prepare_directory(path: &Path, mode: OpenMode) -> Result<(), CatalogError> {
    match mode {
        OpenMode::CreateNew => {
            files::create_private_directory(path).map_err(CatalogError::Directory)?;
            files::create_private_directory(&path.join(DOMAINS_DIRECTORY))
                .map_err(CatalogError::Directory)
        }
        OpenMode::OpenExisting => {
            files::check_private_directory(path).map_err(CatalogError::Directory)
        }
    }
}
