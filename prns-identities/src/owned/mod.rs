//! A catalog owner: one [`IdentityStore`], one worker thread that runs every
//! catalog command in order, and the service [`Driver`] that activates
//! identities.
//!
//! [`Owner`] opens the store on its worker and serves
//! [`IdentityCatalogClient`] requests. Opening does not activate identities
//! saved as enabled; call `IdentityClient::recover` for each one. When a driver
//! step returns `Progress::Pending`, the driver wakes the waker it was given
//! and the worker runs the step again after checking the catalog once more.
//!
//! Admission is the check that an identity may be used for one kind of work
//! now, for example that it is not retired, or not paused for service work.
//! A [`Permit`] is the proof of a successful admission.

mod admission;
mod client;
mod dispatch;
mod driver;
mod engine;

pub use admission::{Access, Admission, AdmissionError, CommandHandler, Permit, RecoveryAdmission};
pub use client::{Commands, OwnerJob, RuntimeControl};
pub use dispatch::DispatchLease;
pub use driver::{CatalogKeyLease, Driver, IdentityOnly};

use crate::api::IdentityCatalogClient;
use crate::{creation, IdentityStore};
use prns_identities_core as core;
use prns_identities_runtime as runtime;
use prns_storage::{Completion, Inbox, OwnerEvent, OwnerProgress, StartError, Worker};
use std::{
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    task::Waker,
};

/// The largest command queue an owner accepts.
pub const MAX_QUEUE_CAPACITY: usize = 1024;

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityOwnerOptions"))]
pub struct Options {
    /// Commands that can wait in the queue, not counting the one running, at
    /// most [`MAX_QUEUE_CAPACITY`].
    pub queue_capacity: NonZeroUsize,
    /// The service resources that active identities may hold.
    pub budget: runtime::Budget,
}

impl Options {
    /// Check these options and the capacities against the limits that
    /// [`Owner`] and [`run`] enforce, without touching the filesystem.
    pub fn validate<
        const IDENTITIES: usize,
        const OPERATIONS: usize,
        const SERVICES: usize,
        const LEASES: usize,
    >(
        self,
    ) -> Result<(), Error<std::convert::Infallible>> {
        validate::<IDENTITIES, OPERATIONS, SERVICES, LEASES, _>(self)
    }
}

#[derive(Debug)]
pub enum Error<E> {
    /// The options or capacities exceed the owner's limits.
    InvalidOptions,
    Api(core::ApiError),
    Store(crate::Error),
    Creation(creation::CreateError),
    Authority(core::Fault),
    Runtime(runtime::Fault),
    /// The service driver failed.
    Driver(E),
    Closing,
    WorkerStopped,
    /// The worker thread could not be started.
    Spawn(std::io::Error),
}
impl<E> Error<E> {
    /// The [`core::ApiError`] that clients receive for this error. Keep this
    /// error if the details matter. An error does not prove that no effect
    /// happened.
    pub fn api_error(&self, classify: impl FnOnce(&E) -> core::ServiceFailure) -> core::ApiError {
        crate::api::owner_error(self, classify)
    }
}
impl<E: std::fmt::Display> std::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOptions => f.write_str("the identity owner options exceed its limits"),
            Self::Api(error) => write!(f, "the identity request failed: {error}"),
            Self::Store(error) => write!(f, "the identity store failed: {error}"),
            Self::Creation(error) => write!(f, "the identity creation failed: {error}"),
            Self::Authority(fault) => write!(f, "the identity catalog refused the work: {fault}"),
            Self::Runtime(fault) => write!(f, "the identity runtime refused the work: {fault}"),
            Self::Driver(error) => write!(f, "the service driver failed: {error}"),
            Self::Closing => f.write_str("the identity owner is closing"),
            Self::WorkerStopped => f.write_str("the identity owner's worker stopped"),
            Self::Spawn(error) => write!(f, "the identity owner's worker did not start: {error}"),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::Creation(error) => Some(error),
            Self::Authority(fault) => Some(fault),
            Self::Runtime(fault) => Some(fault),
            Self::Driver(error) => Some(error),
            Self::Spawn(error) => Some(error),
            Self::InvalidOptions | Self::Closing | Self::WorkerStopped => None,
        }
    }
}
impl<E> From<core::ApiError> for Error<E> {
    fn from(error: core::ApiError) -> Self {
        Self::Api(error)
    }
}
impl<E> From<crate::Error> for Error<E> {
    fn from(e: crate::Error) -> Self {
        Self::Store(e)
    }
}
impl<E> From<core::Fault> for Error<E> {
    fn from(e: core::Fault) -> Self {
        Self::Authority(e)
    }
}
impl<E> From<runtime::Fault> for Error<E> {
    fn from(e: runtime::Fault) -> Self {
        Self::Runtime(e)
    }
}
impl<E> From<core::Error<crate::Error>> for Error<E> {
    fn from(e: core::Error<crate::Error>) -> Self {
        match e {
            core::Error::Fault(e) => Self::Authority(e),
            core::Error::Storage(e) => Self::Store(e),
        }
    }
}
impl<E> From<runtime::Error<E>> for Error<E> {
    fn from(e: runtime::Error<E>) -> Self {
        match e {
            runtime::Error::Fault(e) => Self::Runtime(e),
            runtime::Error::Driver(e) => Self::Driver(e),
        }
    }
}

/// The most recent failure the worker recorded.
pub struct Diagnostic<E> {
    /// The identity the failure belongs to, or `None` when it is not tied to
    /// one identity.
    pub identity: Option<core::IdentityReference>,
    pub error: Arc<Error<E>>,
}
impl<E> Clone for Diagnostic<E> {
    fn clone(&self) -> Self {
        Self {
            identity: self.identity,
            error: self.error.clone(),
        }
    }
}
type Diagnostics<E> = Arc<Mutex<Option<Diagnostic<E>>>>;

/// Reads the most recent [`Diagnostic`]. It stays usable after the owner is
/// dropped. A recorded failure does not mean that cleanup has finished.
pub struct DiagnosticObserver<E> {
    inner: Diagnostics<E>,
}
impl<E> Clone for DiagnosticObserver<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}
impl<E> Default for DiagnosticObserver<E> {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }
}
impl<E> DiagnosticObserver<E> {
    pub fn latest(&self) -> Option<Diagnostic<E>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Runs one identity catalog on its own worker thread.
///
/// The owner holds the store's directory lock until accepted work, driver
/// cleanup and every [`CatalogKeyLease`] have finished. The constructors block
/// until the worker has opened the store. `close` stops accepting work and
/// returns a future that resolves once the worker has drained. Neither has a
/// timeout: a driver effect that never completes keeps `close` pending.
///
/// The capacities are type parameters so the catalog has a fixed size; the
/// constructors reject capacities whose catalog exceeds
/// [`crate::MAX_CATALOG_MEMORY_BYTES`].
pub struct Owner<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
    const LEASES: usize,
    D: Driver<SERVICES>,
    J = std::convert::Infallible,
> where
    <D as runtime::ScopedDriver<SERVICES>>::Error: Send + Sync + 'static,
{
    worker: Worker<OwnerJob<J>, Error<<D as runtime::ScopedDriver<SERVICES>>::Error>>,
    client: IdentityCatalogClient,
    diagnostics: Diagnostics<<D as runtime::ScopedDriver<SERVICES>>::Error>,
}
impl<
        const IDENTITIES: usize,
        const OPERATIONS: usize,
        const SERVICES: usize,
        const LEASES: usize,
        D,
        J,
    > Owner<IDENTITIES, OPERATIONS, SERVICES, LEASES, D, J>
where
    D: CommandHandler<SERVICES, J> + Send + 'static,
    J: Send + 'static,
    <D as runtime::ScopedDriver<SERVICES>>::Error: Send + Sync + 'static,
{
    /// Create a store in a new directory at `path` and start the owner.
    pub fn create_new(
        path: impl AsRef<Path>,
        options: Options,
        factory: impl FnOnce(Waker) -> Result<D, <D as runtime::ScopedDriver<SERVICES>>::Error>
            + Send
            + 'static,
    ) -> Result<Self, Error<<D as runtime::ScopedDriver<SERVICES>>::Error>> {
        Self::start(path.as_ref(), IdentityStore::create_new, options, factory)
    }
    /// Open the store at `path` and start the owner.
    pub fn open_existing(
        path: impl AsRef<Path>,
        options: Options,
        factory: impl FnOnce(Waker) -> Result<D, <D as runtime::ScopedDriver<SERVICES>>::Error>
            + Send
            + 'static,
    ) -> Result<Self, Error<<D as runtime::ScopedDriver<SERVICES>>::Error>> {
        Self::start(path.as_ref(), IdentityStore::open, options, factory)
    }
    fn start(
        path: &Path,
        open_store: fn(PathBuf) -> crate::Result<IdentityStore<IDENTITIES, OPERATIONS, SERVICES>>,
        options: Options,
        factory: impl FnOnce(Waker) -> Result<D, <D as runtime::ScopedDriver<SERVICES>>::Error>
            + Send
            + 'static,
    ) -> Result<Self, Error<<D as runtime::ScopedDriver<SERVICES>>::Error>> {
        validate::<IDENTITIES, OPERATIONS, SERVICES, LEASES, _>(options)?;
        let path = std::path::absolute(path).map_err(crate::Error::Io)?;
        let diagnostics: Diagnostics<<D as runtime::ScopedDriver<SERVICES>>::Error> =
            Arc::new(Mutex::new(None));
        let worker_diagnostics = diagnostics.clone();
        let worker = Worker::start(
            "prns-identities",
            options.queue_capacity,
            move |inbox: Inbox<OwnerJob<J>>| {
                let mut store = open_store(path)?;
                run::<IDENTITIES, OPERATIONS, SERVICES, LEASES, D, J>(
                    inbox,
                    &mut store,
                    options,
                    DiagnosticObserver {
                        inner: worker_diagnostics,
                    },
                    factory,
                )
            },
        )
        .map_err(|e| match e {
            StartError::Spawn(e) => Error::Spawn(e),
            StartError::Initialization(e) => e,
            StartError::NotReady | StartError::Panicked => Error::WorkerStopped,
        })?;
        let client = IdentityCatalogClient::from_lane(
            worker.client(),
            worker.control_client(),
            OPERATIONS,
            SERVICES,
        );
        Ok(Self {
            worker,
            client,
            diagnostics,
        })
    }
    pub fn client(&self) -> IdentityCatalogClient {
        self.client.clone()
    }
    /// Submits the driver's own command type `J`. Keep this with the code that
    /// built the owner; [`IdentityCatalogClient`] cannot submit these.
    pub fn commands(&self) -> Commands<J> {
        Commands::from_lane(self.worker.client())
    }

    /// Reads the most recent failure, including after `close`.
    pub fn diagnostics(&self) -> DiagnosticObserver<<D as runtime::ScopedDriver<SERVICES>>::Error> {
        DiagnosticObserver {
            inner: self.diagnostics.clone(),
        }
    }
    /// Stop accepting work. The returned future resolves once accepted work,
    /// driver cleanup and key leases have drained; it has no timeout.
    pub fn close(&self) -> Completion<Error<<D as runtime::ScopedDriver<SERVICES>>::Error>> {
        self.worker.request_close();
        self.worker.closed()
    }
}

fn validate<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
    const LEASES: usize,
    E,
>(
    options: Options,
) -> Result<(), Error<E>> {
    crate::body_bound::<IDENTITIES, OPERATIONS, SERVICES>()?;
    if IDENTITIES == 0
        || options.queue_capacity.get() > MAX_QUEUE_CAPACITY
        || std::mem::size_of::<runtime::RuntimeState<IDENTITIES, SERVICES, LEASES>>()
            > crate::MAX_CATALOG_MEMORY_BYTES
    {
        return Err(Error::InvalidOptions);
    }
    options.budget.application_capacity()?;
    Ok(())
}

/// Run the owner on a worker the caller started, for a driver that borrows
/// resources living on that worker's stack, such as an open database.
///
/// Start the worker with `options.queue_capacity`, and once it is ready build
/// the client with `IdentityCatalogClient::from_lane(worker.client(),
/// worker.control_client(), OPERATIONS, SERVICES)`. Keep the store and the
/// borrowed resources alive until this returns, and drop them before the
/// worker's initializer returns. The factory may keep the waker but must not
/// start any effect.
pub fn run<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
    const LEASES: usize,
    D,
    J,
>(
    inbox: Inbox<OwnerJob<J>>,
    store: &mut IdentityStore<IDENTITIES, OPERATIONS, SERVICES>,
    options: Options,
    diagnostics: DiagnosticObserver<<D as runtime::ScopedDriver<SERVICES>>::Error>,
    factory: impl FnOnce(Waker) -> Result<D, <D as runtime::ScopedDriver<SERVICES>>::Error>,
) -> Result<(), Error<<D as runtime::ScopedDriver<SERVICES>>::Error>>
where
    D: CommandHandler<SERVICES, J>,
    J: Send + 'static,
    <D as runtime::ScopedDriver<SERVICES>>::Error: Send + Sync + 'static,
{
    validate::<IDENTITIES, OPERATIONS, SERVICES, LEASES, _>(options)?;
    run_validated::<IDENTITIES, OPERATIONS, SERVICES, LEASES, D, J>(
        inbox,
        store,
        options,
        diagnostics,
        factory,
    )
}

// Not inlined, so the capacity-sized stack frame exists only after `validate`.
#[inline(never)]
fn run_validated<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
    const LEASES: usize,
    D,
    J,
>(
    inbox: Inbox<OwnerJob<J>>,
    store: &mut IdentityStore<IDENTITIES, OPERATIONS, SERVICES>,
    options: Options,
    diagnostics: DiagnosticObserver<<D as runtime::ScopedDriver<SERVICES>>::Error>,
    factory: impl FnOnce(Waker) -> Result<D, <D as runtime::ScopedDriver<SERVICES>>::Error>,
) -> Result<(), Error<<D as runtime::ScopedDriver<SERVICES>>::Error>>
where
    D: CommandHandler<SERVICES, J>,
    J: Send + 'static,
    <D as runtime::ScopedDriver<SERVICES>>::Error: Send + Sync + 'static,
{
    let mut current = Box::new(core::Catalog::unloaded());
    let mut staging = Box::new(core::Catalog::unloaded());
    let mut coordinator = core::Coordinator::open(store, &mut current, &mut staging)?;
    let mut incarnation = [0; 16];
    getrandom::fill(&mut incarnation).map_err(crate::Error::Entropy)?;
    let mut state =
        runtime::RuntimeState::<IDENTITIES, SERVICES, LEASES>::new(incarnation, options.budget)?;
    let wake = inbox.progress_waker();
    let closed = inbox.close_signal();
    let mut driver = factory(wake.clone()).map_err(Error::Driver)?;
    let mut engine = engine::Engine::new(
        store,
        &mut coordinator,
        &mut state,
        &mut driver,
        wake,
        diagnostics.inner,
        closed,
    );
    inbox.run_owned(|event, context| {
        match event {
            OwnerEvent::Closing => engine.terminate(),
            OwnerEvent::Job(job) => engine.handle(job),
            OwnerEvent::Progress => {}
        }
        engine.poll_recovery(context);
        engine.poll_observations(context);
        engine.progress();
        engine.poll_suspension();
        if engine.drained() {
            OwnerProgress::Drained
        } else {
            OwnerProgress::Pending
        }
    });
    drop(engine);
    drop(driver);
    Ok(())
}
