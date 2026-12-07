//! The installation's files: building a new one, checking an existing one and
//! opening its runtime.
//!
//! An installation is the directory [`DIRECTORY`] under the platform's private
//! root. It holds the controller key, the Remote Control target key, the
//! host's directory, the saved connections, the service runtime's data and,
//! written last, the marker.
use super::error::{runtime, AppBootstrapError, Result};
use super::marker::Marker;
use super::provisioning::Controller;
use crate::policy;
use prns_host::{
    HostConfig, HostRole, IdentityConfig, IdentitySecret, PersistenceConfig, PrnsLimits,
};
use prns_host_runtime::{
    connections::{self, ProfileOwner},
    HostEmbedding,
};
use prns_service_runtime_uniffi::{
    identity::keys::KeyOwner,
    runtime::{self as service, NetworkStart, Networking, OpenMode},
    ServiceRuntime,
};
use prns_storage::files;
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    task::{Context, Poll, Wake, Waker},
};

/// The installation's directory under the platform's root. The name stays the
/// same across installation formats so that an older installation is found,
/// reported by its marker version and offered for reset.
pub(crate) const DIRECTORY: &str = "v2";
/// Where a new installation is built before it is moved to [`DIRECTORY`].
const STAGING: &str = "v2.partial";
const CONTROLLER: &str = "controller";
const MANAGEMENT_TARGET: &str = "management-target";
const HOST: &str = "host";
const CONNECTIONS: &str = "connections.redb";
const IDENTITIES: &str = "identities";

/// The connection profiles a new installation starts with.
pub type InitialProfiles =
    fn() -> std::result::Result<Vec<connections::Profile>, connections::Error>;

pub(super) fn directory(root: &Path) -> PathBuf {
    root.join(DIRECTORY)
}

/// Whether anything, even a broken entry, exists at the installation's path.
pub(super) fn exists(root: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(directory(root)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Build a new installation and move it into place.
///
/// Every file is written in a staging directory beside the installation. The
/// staging directory is renamed to [`DIRECTORY`] only after its marker is
/// durable, so an interrupted creation never leaves a partial installation
/// behind; the next creation removes the leftover staging directory.
///
/// This waits on the calling thread while the runtime creates its catalog and
/// closes it again. The platform calls it on its own background queue.
pub(super) fn create(
    root: &Path,
    controller: &Controller<'_>,
    initial_profiles: InitialProfiles,
) -> Result<()> {
    if exists(root)? {
        return Err(AppBootstrapError::InstallationExists);
    }
    let staging = root.join(STAGING);
    remove_leftover(&staging)?;
    files::create_private_directory(&staging)?;
    if let Err(error) = build(&staging, controller, initial_profiles) {
        // Nothing outside the staging directory refers to it. A failure to
        // remove it is repaired by the next creation.
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    std::fs::rename(&staging, directory(root))?;
    files::sync_directory(root)?;
    Ok(())
}

fn remove_leftover(staging: &Path) -> Result<()> {
    match std::fs::symlink_metadata(staging) {
        // `remove_dir_all` removes a symlink itself, never its target.
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(staging)?,
        Ok(_) => std::fs::remove_file(staging)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn build(
    staging: &Path,
    controller: &Controller<'_>,
    initial_profiles: InitialProfiles,
) -> Result<()> {
    let marker = Marker {
        controller: controller.create(&staging.join(CONTROLLER))?,
        management_target: KeyOwner::create_new(staging.join(MANAGEMENT_TARGET))
            .map_err(AppBootstrapError::management_target_key)?
            .identity_hash(),
    };
    files::create_private_directory(&staging.join(HOST))?;
    let profiles = ProfileOwner::create_new(
        staging.join(CONNECTIONS),
        initial_profiles()?,
        policy::connection_options(),
    )?;
    block_on(profiles.close())?;
    let catalog = service::ServiceRuntime::open(
        staging.join(IDENTITIES),
        OpenMode::CreateNew,
        Networking::Offline,
        policy::offline_options(),
    )
    .map_err(runtime)?;
    let opened = block_on(catalog.ready());
    let closed = block_on(catalog.close().wait());
    opened.map_err(runtime)?;
    closed.map_err(runtime)?;
    marker.write(staging)
}

/// Check an existing installation: its directories, its marker and both keys.
/// Offline preparation keeps no key open; a network start opens them again.
pub(super) fn check(root: &Path) -> Result<Marker> {
    let directory = directory(root);
    files::check_private_directory(&directory)?;
    let marker = Marker::read(&directory)?;
    files::check_private_directory(&directory.join(HOST))?;
    let keys = open_keys(&directory, &marker)?;
    drop(keys);
    Ok(marker)
}

fn open_keys(directory: &Path, marker: &Marker) -> Result<(KeyOwner, KeyOwner)> {
    Ok((
        KeyOwner::open_existing(directory.join(CONTROLLER), marker.controller)
            .map_err(AppBootstrapError::controller_key)?,
        KeyOwner::open_existing(directory.join(MANAGEMENT_TARGET), marker.management_target)
            .map_err(AppBootstrapError::management_target_key)?,
    ))
}

/// Open the saved connections of a checked installation.
pub(super) fn open_profiles(root: &Path) -> Result<Arc<ProfileOwner>> {
    Ok(Arc::new(ProfileOwner::open_existing(
        directory(root).join(CONNECTIONS),
        policy::connection_options(),
    )?))
}

/// Start opening the runtime of a checked installation, with networking if
/// `start` is given. Returns before local data is open.
pub(super) fn open_runtime(
    root: &Path,
    profiles: &Arc<ProfileOwner>,
    start: Option<NetworkStart>,
) -> Result<Arc<ServiceRuntime>> {
    let networking = match start {
        Some(start) => Networking::Start(start),
        None => Networking::Offline,
    };
    let runtime = service::ServiceRuntime::open(
        directory(root).join(IDENTITIES),
        OpenMode::OpenExisting,
        networking,
        policy::bound_options(profiles),
    )
    .map_err(runtime)?;
    Ok(Arc::new(ServiceRuntime::from_runtime(runtime)))
}

/// A host start as the phone's controller identity, with the installation's
/// Remote Control keys. The keys are opened again and checked against the
/// marker; the host keeps them until it has stopped.
pub(super) fn network_start(root: &Path, mut embedding: HostEmbedding) -> Result<NetworkStart> {
    let directory = directory(root);
    files::check_private_directory(&directory)?;
    let marker = Marker::read(&directory)?;
    let (controller, target) = open_keys(&directory, &marker)?;
    let controller = controller.lease();
    let host = HostConfig {
        identity: IdentityConfig::Existing(IdentitySecret::new(*controller.material().as_bytes())),
        persistence: PersistenceConfig::Directory {
            path: directory
                .join(HOST)
                .to_str()
                .ok_or(AppBootstrapError::InvalidPath)?
                .to_owned(),
        },
        role: HostRole::Endpoint,
        destinations: vec![],
        required_capabilities: vec![],
        limits: PrnsLimits::balanced(),
    };
    crate::remote_control::configure(&mut embedding, controller, target.lease());
    Ok(NetworkStart { host, embedding })
}

/// Wake the waiting thread when the future can make progress.
struct ThreadWake(std::thread::Thread);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Run `future` to completion on the calling thread. The runtime and the
/// connection store complete their futures from their own threads.
pub(super) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::park();
    }
}
