//! The installation PRNS Chat keeps for its process: starting it, the clients
//! the UI borrows, resetting it and importing the phone's identity.
//!
//! Creating and opening are separate requests. Opening never creates or
//! repairs anything, and a failed open never permits a new installation; only
//! a reset removes one. The registry outlives JavaScript reloads and is the
//! one owner of the runtime and the saved connections.
use prns_host_runtime::{connections::ProfileOwner, HostEmbedding};
use prns_service_runtime_uniffi::{
    host::{transport::BindingError, ConnectionProfileClient, RemoteControlOperations},
    ServiceLocalStatus, ServiceNetworkStart, ServiceNetworkStatus, ServiceRuntime,
    ServiceRuntimeClose, ServiceRuntimeNetworkChange,
};
use prns_storage::files;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

mod error;
mod installation;
mod marker;
mod provisioning;
mod reset;
#[cfg(test)]
mod tests;

pub use error::{AppBootstrapError, FileFailure, Result};
pub use installation::InitialProfiles;
pub use provisioning::{
    app_cancel_phone_identity_import, app_pending_phone_identity_import,
    app_prepare_retained_phone_identity_import, app_retain_phone_identity_import,
    app_review_phone_identity_file, app_start_retained_phone_identity_import, PhoneIdentityImport,
    PhoneIdentityImportError, PhoneIdentityImportSelection,
};
use provisioning::{Controller, Provisioning, RetainedImport};
pub use reset::{app_capture_reset_root, app_prepare_reset, app_reset, AppResetReview};

/// A registered runtime and the saved connections bound to it.
struct Installation {
    runtime: Arc<ServiceRuntime>,
    profiles: Arc<ProfileOwner>,
}

/// What the registry holds for the installation.
enum Slot {
    /// Nothing was opened in this process, or a reset removed it.
    Empty,
    /// The last start failed before a runtime was registered. Saved
    /// connections it opened stay here, so that the next start reuses them
    /// and a reset closes them.
    Failed { profiles: Option<Arc<ProfileOwner>> },
    /// The registered runtime. It may since have closed or failed.
    Open(Installation),
}
impl Slot {
    fn runtime(&self) -> Option<&Arc<ServiceRuntime>> {
        match self {
            Self::Open(installation) => Some(&installation.runtime),
            Self::Empty | Self::Failed { .. } => None,
        }
    }

    fn profiles(&self) -> Option<&Arc<ProfileOwner>> {
        match self {
            Self::Open(installation) => Some(&installation.profiles),
            Self::Failed { profiles } => profiles.as_ref(),
            Self::Empty => None,
        }
    }
}

struct State {
    /// The private root the platform named first. Every later start, capture
    /// and reset must name the same directory. JavaScript never names one.
    root: Option<PathBuf>,
    /// Counts the starts that build a runtime. A reset review is bound to it.
    generation: u64,
    slot: Slot,
    /// Whether a start or reset is in progress. Every other start, reset and
    /// client lookup is refused meanwhile.
    claimed: bool,
    pending_import: Option<RetainedImport>,
    /// Remote Control results, kept for the process across JavaScript reloads
    /// and network restarts. A reset discards them.
    remote_operations: Option<Arc<RemoteControlOperations>>,
}

/// The one owner of the installation in this process. The platform uses
/// [`PROCESS`] through the exported functions; tests make their own.
pub struct Registry {
    state: Mutex<State>,
    initial_profiles: InitialProfiles,
}
impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

/// Releases the registry's claim when a start or reset ends, however it ends.
struct Claim<'a> {
    registry: &'a Registry,
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.registry.lock().claimed = false;
    }
}

/// Whether a runtime has let go of the installation's files, so that another
/// runtime may open them or a reset may delete them. A runtime whose local
/// data failed to open holds nothing.
fn releases_files(local: &ServiceLocalStatus) -> bool {
    matches!(
        local,
        ServiceLocalStatus::Closed | ServiceLocalStatus::Failed { .. }
    )
}

fn networking(status: &ServiceNetworkStatus) -> bool {
    matches!(
        status,
        ServiceNetworkStatus::Starting { .. } | ServiceNetworkStatus::Ready { .. }
    )
}

impl Registry {
    pub const fn new() -> Self {
        Self::with_initial_connections(crate::policy::initial_connection_profiles)
    }

    /// A registry whose new installations start with other connection
    /// profiles, for tests that must stay offline. Opening an installation
    /// never uses them.
    pub const fn with_initial_connections(initial_profiles: InitialProfiles) -> Self {
        Self {
            state: Mutex::new(State {
                root: None,
                generation: 0,
                slot: Slot::Empty,
                claimed: false,
                pending_import: None,
                remote_operations: None,
            }),
            initial_profiles,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn remote_control_operations(
        &self,
    ) -> std::result::Result<Arc<RemoteControlOperations>, BindingError> {
        let mut state = self.lock();
        if state.claimed {
            return Err(BindingError::Busy);
        }
        if let Some(operations) = &state.remote_operations {
            return Ok(Arc::clone(operations));
        }
        // This only allocates the bounded result store; it starts nothing.
        let operations = RemoteControlOperations::new(crate::policy::REMOTE_CONTROL_OPERATIONS)?;
        state.remote_operations = Some(Arc::clone(&operations));
        Ok(operations)
    }

    /// The registered runtime. While a start is in progress the earlier
    /// runtime may still be registered; it is not returned, so that a caller
    /// never mistakes its finished close for the new start's.
    pub fn owner(&self) -> Result<Arc<ServiceRuntime>> {
        let state = self.lock();
        if state.claimed {
            return Err(AppBootstrapError::StartInProgress);
        }
        state
            .slot
            .runtime()
            .cloned()
            .ok_or(AppBootstrapError::NotStarted)
    }

    /// A client of the saved connections. They outlive each host; the client
    /// cannot close them or unbind them from the host.
    pub fn connection_profiles(&self) -> Result<Arc<ConnectionProfileClient>> {
        let profiles = {
            let state = self.lock();
            if state.claimed {
                return Err(AppBootstrapError::StartInProgress);
            }
            match &state.slot {
                Slot::Open(installation) => Arc::clone(&installation.profiles),
                Slot::Empty | Slot::Failed { .. } => return Err(AppBootstrapError::NotStarted),
            }
        };
        Ok(ConnectionProfileClient::borrow(profiles.client()))
    }

    /// Create the installation and start it with networking.
    pub fn start_new(
        &self,
        root: impl AsRef<Path>,
        embedding: HostEmbedding,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(
            root.as_ref(),
            Provisioning::Create(Controller::Generate),
            Some(embedding),
        )
    }

    /// Open the existing installation and start networking.
    pub fn open_existing(
        &self,
        root: impl AsRef<Path>,
        embedding: HostEmbedding,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(root.as_ref(), Provisioning::Open, Some(embedding))
    }

    /// Create the installation and open its local data, without networking.
    pub fn prepare_new(&self, root: impl AsRef<Path>) -> Result<Arc<ServiceRuntime>> {
        self.start(
            root.as_ref(),
            Provisioning::Create(Controller::Generate),
            None,
        )
    }

    /// Open the existing installation's local data, without networking.
    pub fn prepare_existing(&self, root: impl AsRef<Path>) -> Result<Arc<ServiceRuntime>> {
        self.start(root.as_ref(), Provisioning::Open, None)
    }

    /// Stop networking. Local data stays open.
    pub fn stop(&self) -> Result<Arc<ServiceRuntimeNetworkChange>> {
        Ok(self.owner()?.stop_networking()?)
    }

    /// Close the runtime: networking and local data.
    pub fn shutdown(&self) -> Result<Arc<ServiceRuntimeClose>> {
        Ok(self.owner()?.shutdown())
    }

    /// Start the installation under `root`, the platform's existing private
    /// directory. A runtime that is opening or ready is reused, and its
    /// networking started if `embedding` is given and it is offline.
    /// Otherwise a new runtime is built once the earlier one has released the
    /// files.
    fn start(
        &self,
        root: &Path,
        provisioning: Provisioning<'_>,
        embedding: Option<HostEmbedding>,
    ) -> Result<Arc<ServiceRuntime>> {
        // A symlinked root is refused; later calls must name this same path.
        files::check_private_directory(root)?;
        let root = std::fs::canonicalize(root)?;
        if root.to_str().is_none() {
            return Err(AppBootstrapError::InvalidPath);
        }
        let (running, profiles) = {
            let mut state = self.lock();
            if state.root.as_ref().is_some_and(|known| known != &root) {
                return Err(AppBootstrapError::DifferentInstallation);
            }
            if state.claimed {
                return Err(AppBootstrapError::StartInProgress);
            }
            provisioning.check_review(&state)?;
            state.root = Some(root.clone());
            if provisioning.imports() && matches!(state.slot, Slot::Open(_)) {
                return Err(AppBootstrapError::ImportRequiresNewInstallation);
            }
            let running = state
                .slot
                .runtime()
                .filter(|runtime| {
                    matches!(
                        runtime.status().local,
                        ServiceLocalStatus::Opening | ServiceLocalStatus::Ready
                    )
                })
                .cloned();
            if running.is_none() {
                if let Some(runtime) = state.slot.runtime() {
                    let local = runtime.status().local;
                    if !releases_files(&local) {
                        return Err(AppBootstrapError::CleanupPending { local });
                    }
                }
                state.generation = state
                    .generation
                    .checked_add(1)
                    .ok_or(AppBootstrapError::StartsExhausted)?;
            }
            // One claim covers the decision above and the work below, so a
            // concurrent offline preparation cannot turn this network start
            // into an offline success.
            state.claimed = true;
            (running, state.slot.profiles().cloned())
        };
        let claim = Claim { registry: self };
        // No registry lock is held during file work, runtime construction or
        // the release of an earlier runtime.
        if let Some(runtime) = running {
            if let Some(embedding) = embedding {
                if !networking(&runtime.status().network) {
                    let start = installation::network_start(&root, embedding)?;
                    runtime.start_networking(Arc::new(ServiceNetworkStart::from_start(start)))?;
                }
            }
            drop(claim);
            return Ok(runtime);
        }
        let mut profiles = profiles;
        let built = build(
            &root,
            &provisioning,
            &mut profiles,
            embedding,
            self.initial_profiles,
        );
        let retired = {
            let mut state = self.lock();
            match &built {
                Ok((runtime, profiles)) => (
                    std::mem::replace(
                        &mut state.slot,
                        Slot::Open(Installation {
                            runtime: Arc::clone(runtime),
                            profiles: Arc::clone(profiles),
                        }),
                    ),
                    provisioning.finish(&mut state, runtime),
                ),
                Err(_) => (
                    std::mem::replace(&mut state.slot, Slot::Failed { profiles }),
                    None,
                ),
            }
        };
        drop(retired);
        drop(claim);
        built.map(|(runtime, _)| runtime)
    }
}

/// Create the installation if asked, check it, open its saved connections
/// unless `profiles` already holds them, and start opening its runtime. On
/// failure `profiles` keeps the saved connections that are open.
fn build(
    root: &Path,
    provisioning: &Provisioning<'_>,
    profiles: &mut Option<Arc<ProfileOwner>>,
    embedding: Option<HostEmbedding>,
    initial_profiles: InitialProfiles,
) -> Result<(Arc<ServiceRuntime>, Arc<ProfileOwner>)> {
    if let Provisioning::Create(controller) = provisioning {
        if controller.imports() && installation::exists(root)? {
            return Err(AppBootstrapError::ImportRequiresNewInstallation);
        }
        // Saved connections can only belong to an installation that existed
        // before; a create refuses that installation anyway.
        if let Some(stale) = profiles.take() {
            installation::block_on(stale.close())?;
        }
        installation::create(root, controller, initial_profiles)?;
    }
    installation::check(root)?;
    let profiles = match profiles {
        Some(profiles) => Arc::clone(profiles),
        None => Arc::clone(profiles.insert(installation::open_profiles(root)?)),
    };
    let start = embedding
        .map(|embedding| installation::network_start(root, embedding))
        .transpose()?;
    let runtime = installation::open_runtime(root, &profiles, start)?;
    Ok((runtime, profiles))
}

/// The registry the exported functions use. It lives as long as the process.
static PROCESS: Registry = Registry::new();

/// The name of the installation directory under the platform's root, for the
/// platform's check whether an installation exists. Opening it validates the
/// rest.
#[uniffi::export]
pub fn app_installation_directory() -> String {
    installation::DIRECTORY.into()
}

/// The process's Remote Control result store. Results survive JavaScript
/// reloads and network restarts, not a process restart or a reset. Each
/// submission still names the host client it goes through.
#[uniffi::export]
pub fn app_remote_control_operations(
) -> std::result::Result<Arc<RemoteControlOperations>, BindingError> {
    PROCESS.remote_control_operations()
}

/// The registered runtime. Releasing it, or reloading JavaScript, neither
/// closes it nor starts another.
#[uniffi::export]
pub fn app_owner() -> Result<Arc<ServiceRuntime>> {
    PROCESS.owner()
}

#[uniffi::export]
pub fn app_connection_profiles() -> Result<Arc<ConnectionProfileClient>> {
    PROCESS.connection_profiles()
}

/// Create the installation under the platform's private root and open its
/// local data. The platform asks for network permission before it starts
/// networking. JavaScript never names a storage path.
#[uniffi::export]
pub fn app_prepare_new(storage_root: String) -> Result<Arc<ServiceRuntime>> {
    PROCESS.prepare_new(storage_root)
}

#[uniffi::export]
pub fn app_prepare_existing(storage_root: String) -> Result<Arc<ServiceRuntime>> {
    PROCESS.prepare_existing(storage_root)
}

/// Create the installation and start networking. Returns once the runtime is
/// registered; `ready()` on the result waits for local data.
#[uniffi::export]
pub fn app_start_new(storage_root: String) -> Result<Arc<ServiceRuntime>> {
    PROCESS.start_new(storage_root, platform_embedding())
}

/// Open the existing installation and start networking. A failure never falls
/// back to creating one or replaces a missing key.
#[uniffi::export]
pub fn app_open_existing(storage_root: String) -> Result<Arc<ServiceRuntime>> {
    PROCESS.open_existing(storage_root, platform_embedding())
}

/// Stop networking. Wait on the result to see the host stop.
#[uniffi::export]
pub fn app_stop() -> Result<Arc<ServiceRuntimeNetworkChange>> {
    PROCESS.stop()
}

/// Close the runtime. Wait on the result to see it release its files.
#[uniffi::export]
pub fn app_shutdown() -> Result<Arc<ServiceRuntimeClose>> {
    PROCESS.shutdown()
}

fn platform_embedding() -> HostEmbedding {
    HostEmbedding {
        auto_lan_factory: prns_host_runtime::platform::mobile_auto_lan_factory(),
        ..HostEmbedding::default()
    }
}
