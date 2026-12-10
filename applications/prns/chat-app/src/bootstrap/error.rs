//! The errors of creating, opening and resetting the installation.
use prns_service_runtime_uniffi::{
    host::connections_value::ConnectionError, identities::KeyError, identity, ServiceLocalStatus,
    ServiceRuntimeError,
};
use prns_storage::files;

/// Why a private file or directory of the installation could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FileFailure {
    /// The operating system refused the operation; `code` has its error number.
    Io,
    /// The path is a symlink, or not the kind of file expected there.
    UnsafePath,
    /// Other users can reach the file, or it has more than one link.
    UnsafePermissions,
    /// Another user owns the file.
    UnsafeOwner,
    /// Private files need a Unix platform.
    UnsupportedPlatform,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum AppBootstrapError {
    /// No installation was started or captured in this process.
    #[error("the installation has not been started")]
    NotStarted,
    /// Another start or a reset holds the installation.
    #[error("another start or reset of the installation is in progress")]
    StartInProgress,
    /// This process already uses another storage root.
    #[error("the storage root differs from the one this process already uses")]
    DifferentInstallation,
    /// A create found an installation. Open it, or reset it first.
    #[error("an installation already exists")]
    InstallationExists,
    /// The installation directory has no marker file.
    #[error("the installation has no marker file")]
    MissingMarker,
    /// The marker is a directory, a symlink or another kind of file.
    #[error("the installation marker is not a regular file")]
    MarkerNotAFile,
    /// The marker is not the size of any marker this app writes.
    #[error("the installation marker has {length} bytes")]
    MarkerWrongLength { length: u64 },
    /// The marker does not start with PRNS Chat's signature.
    #[error("the installation marker was not written by PRNS Chat")]
    MarkerUnrecognized,
    /// An earlier or later build of the app wrote this installation. Reset it
    /// to start again.
    #[error("the installation has format version {version}, which this build cannot open")]
    UnsupportedInstallation { version: u32 },
    /// An imported identity becomes the controller of a new installation only.
    #[error("an imported identity needs a new installation")]
    ImportRequiresNewInstallation,
    /// The import review was replaced or cancelled.
    #[error("the identity import review is no longer pending")]
    StaleImportReview,
    /// The storage root is not valid UTF-8.
    #[error("the storage root is not a UTF-8 path")]
    InvalidPath,
    /// The installation changed after the reset was reviewed. Review it again.
    #[error("the installation changed after the reset was reviewed")]
    StaleResetReview,
    /// This process has started the installation more times than it counts.
    #[error("every start of this process has been used")]
    StartsExhausted,
    /// The previous runtime has not shown that it released its files.
    #[error("the previous runtime has not finished closing")]
    CleanupPending { local: ServiceLocalStatus },
    /// The phone's controller key could not be created or opened.
    #[error("the controller key failed: {error}")]
    ControllerKey { error: KeyError },
    /// The installation's Remote Control target key could not be created or
    /// opened.
    #[error("the management target key failed: {error}")]
    ManagementTargetKey { error: KeyError },
    /// The saved connections could not be created, opened or closed.
    #[error("the saved connections failed: {error}")]
    Connections { error: ConnectionError },
    /// The service runtime refused to open, failed or did not close.
    #[error("the service runtime failed: {error}")]
    Runtime { error: ServiceRuntimeError },
    /// A private file or directory of the installation could not be used.
    #[error("an installation file failed: {detail}")]
    Files {
        failure: FileFailure,
        code: Option<i32>,
        detail: String,
    },
}

pub type Result<T> = std::result::Result<T, AppBootstrapError>;

impl AppBootstrapError {
    pub(super) fn controller_key(error: identity::Error) -> Self {
        Self::ControllerKey {
            error: error.into(),
        }
    }

    pub(super) fn management_target_key(error: identity::Error) -> Self {
        Self::ManagementTargetKey {
            error: error.into(),
        }
    }
}

impl From<files::Error> for AppBootstrapError {
    fn from(error: files::Error) -> Self {
        let failure = match &error {
            files::Error::Io(_) => FileFailure::Io,
            files::Error::UnsafePath => FileFailure::UnsafePath,
            files::Error::UnsafePermissions => FileFailure::UnsafePermissions,
            files::Error::UnsafeOwner => FileFailure::UnsafeOwner,
            files::Error::UnsupportedPlatform => FileFailure::UnsupportedPlatform,
        };
        let code = match &error {
            files::Error::Io(error) => error.raw_os_error(),
            _ => None,
        };
        Self::Files {
            failure,
            code,
            detail: error.to_string(),
        }
    }
}

impl From<std::io::Error> for AppBootstrapError {
    fn from(error: std::io::Error) -> Self {
        files::Error::Io(error).into()
    }
}

impl From<prns_host_runtime::connections::Error> for AppBootstrapError {
    fn from(error: prns_host_runtime::connections::Error) -> Self {
        Self::Connections {
            error: error.into(),
        }
    }
}

impl From<prns_storage::CloseError<prns_host_runtime::connections::Error>> for AppBootstrapError {
    fn from(error: prns_storage::CloseError<prns_host_runtime::connections::Error>) -> Self {
        use prns_host_runtime::connections::Error;
        match error {
            prns_storage::CloseError::Failed(error) => error.as_ref().clone().into(),
            prns_storage::CloseError::Panicked => Error::WorkerFailed.into(),
            prns_storage::CloseError::Reentrant => Error::Reentrant.into(),
        }
    }
}

impl From<ServiceRuntimeError> for AppBootstrapError {
    fn from(error: ServiceRuntimeError) -> Self {
        Self::Runtime { error }
    }
}

/// The runtime's own errors, as the bindings report them.
pub(super) fn runtime(error: impl Into<ServiceRuntimeError>) -> AppBootstrapError {
    AppBootstrapError::Runtime {
        error: error.into(),
    }
}
