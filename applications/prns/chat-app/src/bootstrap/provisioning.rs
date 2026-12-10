//! Choosing the phone's controller identity for a new installation: a fresh
//! key, or a key file the user imports.
//!
//! An imported key stays in native memory. The platform reviews the file,
//! keeps the review in the registry and passes only its public selection to
//! JavaScript; starting the import names that selection.
use super::error::{AppBootstrapError, Result};
use super::{Registry, Slot, State, PROCESS};
use prns_core::identity::{IdentityHash, PrivateIdentityMaterial, IDENTITY_SECRET_KEY_LEN};
use prns_host_runtime::HostEmbedding;
use prns_service_runtime_uniffi::{
    identity::{keys::KeyOwner, IdentitySecretKey},
    ServiceLocalStatus, ServiceRuntime,
};
use std::{fs::File, io::Read, path::Path, sync::Arc};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PhoneIdentityImportError {
    /// The path is relative, or names something other than a regular file.
    #[error("the key file path is not an absolute path to a regular file")]
    InvalidPath,
    /// The file is not exactly one 64-byte Reticulum private identity.
    #[error("the file is not a 64-byte Reticulum identity")]
    InvalidKeyFile,
    /// A start is in progress, or the review was already used to start one.
    #[error("the import review is in use")]
    Busy,
    /// The review was replaced or cancelled.
    #[error("the import review is no longer pending")]
    StaleReview,
    /// The system random source failed.
    #[error("no randomness was available for the review ID")]
    EntropyUnavailable,
    /// Reading the file failed.
    #[error("reading the key file failed: {detail}")]
    Io { code: Option<i32>, detail: String },
}
impl From<std::io::Error> for PhoneIdentityImportError {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            code: error.raw_os_error(),
            detail: error.to_string(),
        }
    }
}

/// A reviewed key file. It holds the private key in native memory; JavaScript
/// sees only its public hash.
#[derive(uniffi::Object)]
pub struct PhoneIdentityImport {
    secret: IdentitySecretKey,
}
#[uniffi::export]
impl PhoneIdentityImport {
    pub fn identity_hash(&self) -> Vec<u8> {
        self.hash().as_bytes().to_vec()
    }
}
impl PhoneIdentityImport {
    fn hash(&self) -> IdentityHash {
        PrivateIdentityMaterial::from(self.secret.clone()).identity_hash()
    }
}

/// Read a key file the platform's picker copied to an absolute local path.
/// The file must hold exactly one raw 64-byte Reticulum private identity.
/// Starting the import later uses this copy and never reads the path again.
#[uniffi::export]
pub fn app_review_phone_identity_file(
    path: String,
) -> std::result::Result<Arc<PhoneIdentityImport>, PhoneIdentityImportError> {
    let path = Path::new(&path);
    if !path.is_absolute() || !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(PhoneIdentityImportError::InvalidPath);
    }
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != IDENTITY_SECRET_KEY_LEN as u64 {
        return Err(PhoneIdentityImportError::InvalidKeyFile);
    }
    let mut secret = IdentitySecretKey::new([0; IDENTITY_SECRET_KEY_LEN]);
    file.read_exact(secret.as_mut())?;
    if file.read(&mut [0_u8; 1])? != 0 {
        return Err(PhoneIdentityImportError::InvalidKeyFile);
    }
    Ok(Arc::new(PhoneIdentityImport { secret }))
}

/// The public side of a kept review. `id` is 64 lowercase hexadecimal
/// characters, valid in this process only; it is neither a key nor a way to
/// restore one.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PhoneIdentityImportSelection {
    pub id: String,
    pub identity_hash: Vec<u8>,
}

/// The review the registry keeps until it is cancelled, replaced or reset.
pub(super) struct RetainedImport {
    selection: PhoneIdentityImportSelection,
    imported: Arc<PhoneIdentityImport>,
    /// The runtime of the installation this review created. The review stays
    /// until that runtime's local data is ready.
    admitted: Option<Arc<ServiceRuntime>>,
}

/// Where a new installation's controller key comes from.
pub(super) enum Controller<'a> {
    Generate,
    Import(&'a PhoneIdentityImport),
    Retained {
        selection: PhoneIdentityImportSelection,
        imported: Arc<PhoneIdentityImport>,
    },
}
impl Controller<'_> {
    pub(super) fn imports(&self) -> bool {
        !matches!(self, Self::Generate)
    }

    /// Create the controller key at `path` and return its identity hash.
    pub(super) fn create(&self, path: &Path) -> Result<IdentityHash> {
        let key = match self {
            Self::Generate => KeyOwner::create_new(path),
            Self::Import(imported) => KeyOwner::create_imported(path, &imported.secret),
            Self::Retained { imported, .. } => KeyOwner::create_imported(path, &imported.secret),
        };
        Ok(key
            .map_err(AppBootstrapError::controller_key)?
            .identity_hash())
    }
}

/// What a start does with the installation's files.
pub(super) enum Provisioning<'a> {
    Open,
    Create(Controller<'a>),
}
impl Provisioning<'_> {
    pub(super) fn imports(&self) -> bool {
        matches!(self, Self::Create(controller) if controller.imports())
    }

    /// A kept review must still be the pending one when its start is admitted.
    pub(super) fn check_review(&self, state: &State) -> Result<()> {
        if let Self::Create(Controller::Retained {
            selection,
            imported,
        }) = self
        {
            let pending = state.pending_import.as_ref().is_some_and(|pending| {
                pending.selection == *selection && Arc::ptr_eq(&pending.imported, imported)
            });
            if !pending {
                return Err(AppBootstrapError::StaleImportReview);
            }
        }
        Ok(())
    }

    /// Record a registered runtime against the pending review. An ordinary
    /// new installation discards the review; a kept review stays until its
    /// installation is ready. Returns what the caller drops outside the lock.
    pub(super) fn finish(
        &self,
        state: &mut State,
        runtime: &Arc<ServiceRuntime>,
    ) -> Option<RetainedImport> {
        match self {
            Self::Open => None,
            Self::Create(Controller::Retained { .. }) => {
                if let Some(pending) = &mut state.pending_import {
                    pending.admitted = Some(Arc::clone(runtime));
                }
                None
            }
            Self::Create(Controller::Generate | Controller::Import(_)) => {
                state.pending_import.take()
            }
        }
    }
}

impl Registry {
    pub fn retain_phone_identity_import(
        &self,
        imported: Arc<PhoneIdentityImport>,
    ) -> std::result::Result<PhoneIdentityImportSelection, PhoneIdentityImportError> {
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|_| PhoneIdentityImportError::EntropyUnavailable)?;
        let id = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let selection = PhoneIdentityImportSelection {
            id,
            identity_hash: imported.identity_hash(),
        };
        let replaced = {
            let mut state = self.lock();
            let admitted = state
                .pending_import
                .as_ref()
                .is_some_and(|pending| pending.admitted.is_some());
            if state.claimed || admitted {
                return Err(PhoneIdentityImportError::Busy);
            }
            state.pending_import.replace(RetainedImport {
                selection: selection.clone(),
                imported,
                admitted: None,
            })
        };
        drop(replaced);
        Ok(selection)
    }

    pub fn pending_phone_identity_import(&self) -> Option<PhoneIdentityImportSelection> {
        self.lock()
            .pending_import
            .as_ref()
            .map(|pending| pending.selection.clone())
    }

    /// Cancel a review that has not started an installation, or release one
    /// whose installation's local data is ready. A review whose installation
    /// failed to open stays until a reset.
    pub fn cancel_phone_identity_import(
        &self,
        id: &str,
    ) -> std::result::Result<(), PhoneIdentityImportError> {
        let cancelled = {
            let mut state = self.lock();
            if state.claimed {
                return Err(PhoneIdentityImportError::Busy);
            }
            let pending = state
                .pending_import
                .as_ref()
                .filter(|pending| pending.selection.id == id)
                .ok_or(PhoneIdentityImportError::StaleReview)?;
            if let Some(runtime) = &pending.admitted {
                let registered = match &state.slot {
                    Slot::Open(installation) => Arc::ptr_eq(&installation.runtime, runtime),
                    Slot::Empty | Slot::Failed { .. } => false,
                };
                if !registered {
                    return Err(PhoneIdentityImportError::StaleReview);
                }
                if runtime.status().local != ServiceLocalStatus::Ready {
                    return Err(PhoneIdentityImportError::Busy);
                }
            }
            state.pending_import.take()
        };
        drop(cancelled);
        Ok(())
    }

    fn retained_import(&self, id: &str) -> Result<Provisioning<'static>> {
        let state = self.lock();
        let pending = state
            .pending_import
            .as_ref()
            .filter(|pending| pending.selection.id == id)
            .ok_or(AppBootstrapError::StaleImportReview)?;
        Ok(Provisioning::Create(Controller::Retained {
            selection: pending.selection.clone(),
            imported: Arc::clone(&pending.imported),
        }))
    }

    /// Create an installation with an imported controller and start its
    /// networking, for native code that keeps the review itself.
    pub fn start_imported(
        &self,
        root: impl AsRef<Path>,
        imported: &PhoneIdentityImport,
        embedding: HostEmbedding,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(
            root.as_ref(),
            Provisioning::Create(Controller::Import(imported)),
            Some(embedding),
        )
    }

    pub fn prepare_imported(
        &self,
        root: impl AsRef<Path>,
        imported: &PhoneIdentityImport,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(
            root.as_ref(),
            Provisioning::Create(Controller::Import(imported)),
            None,
        )
    }

    pub fn prepare_retained_phone_identity_import(
        &self,
        root: impl AsRef<Path>,
        id: &str,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(root.as_ref(), self.retained_import(id)?, None)
    }

    pub fn start_retained_phone_identity_import(
        &self,
        root: impl AsRef<Path>,
        id: &str,
        embedding: HostEmbedding,
    ) -> Result<Arc<ServiceRuntime>> {
        self.start(root.as_ref(), self.retained_import(id)?, Some(embedding))
    }
}

/// Keep a review in this process and return its public selection. It
/// replaces an earlier review that has not started an installation.
#[uniffi::export]
pub fn app_retain_phone_identity_import(
    imported: Arc<PhoneIdentityImport>,
) -> std::result::Result<PhoneIdentityImportSelection, PhoneIdentityImportError> {
    PROCESS.retain_phone_identity_import(imported)
}

#[uniffi::export]
pub fn app_pending_phone_identity_import() -> Option<PhoneIdentityImportSelection> {
    PROCESS.pending_phone_identity_import()
}

#[uniffi::export]
pub fn app_cancel_phone_identity_import(
    id: String,
) -> std::result::Result<(), PhoneIdentityImportError> {
    PROCESS.cancel_phone_identity_import(&id)
}

/// Create the installation with the kept review's key and open its local data,
/// without networking. The platform calls this with its private root.
#[uniffi::export]
pub fn app_prepare_retained_phone_identity_import(
    storage_root: String,
    id: String,
) -> std::result::Result<Arc<ServiceRuntime>, AppBootstrapError> {
    PROCESS.prepare_retained_phone_identity_import(storage_root, &id)
}

/// As `app_prepare_retained_phone_identity_import`, and start networking.
#[uniffi::export]
pub fn app_start_retained_phone_identity_import(
    storage_root: String,
    id: String,
) -> std::result::Result<Arc<ServiceRuntime>, AppBootstrapError> {
    PROCESS.start_retained_phone_identity_import(storage_root, &id, super::platform_embedding())
}
