//! One Reticulum identity in its own directory, without a catalog.
//!
//! [`KeyOwner`] creates or opens a directory holding one plaintext key file
//! and keeps the directory's lock while it or any [`KeyOwnerLease`] is alive.

use crate::files::{self, Interrupt};
use crate::vault::{self, KeyPaths, NewKey};
use crate::{DirectoryLock, Error, IdentitySecretKey, Result};
use prns_core::identity::{IdentityHash, PrivateIdentityMaterial, PublicIdentityMaterial};
use prns_identities_core::KeyReference;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The only key in a standalone directory. It reuses the catalog's key file
/// format with a fixed reference.
const KEY_REFERENCE: KeyReference = KeyReference::from_bytes([0; 32]);
const KEY_FILE: &str = "identity.key";

/// The owner of a directory holding one identity's key. Not `Clone`.
///
/// Leases keep the key and the directory lock after the owner is dropped.
/// When the last owner or lease is dropped the in-memory key is zeroized and
/// the lock released. Do not delete the lock file or put other files in the
/// directory.
pub struct KeyOwner {
    state: Arc<KeyState>,
}

/// Shared access to a [`KeyOwner`]'s key. Cloning a lease does not copy the
/// key.
#[derive(Clone)]
pub struct KeyOwnerLease {
    state: Arc<KeyState>,
}

struct KeyState {
    root: PathBuf,
    material: PrivateIdentityMaterial,
    // Fields drop in declaration order: zeroize the key before unlocking.
    _lock: DirectoryLock,
}

impl KeyOwner {
    /// Generate an identity in a new directory at `path`. The directory is
    /// built beside `path` and renamed into place once the key is durable, so
    /// an interrupted call leaves nothing at `path` and can be repeated. An
    /// existing `path` is an error.
    pub fn create_new(path: impl AsRef<Path>) -> Result<Self> {
        Self::create(path.as_ref(), NewKey::Generate, &Interrupt::default())
    }

    /// Store a copy of `secret` in a new directory at `path`, as
    /// [`KeyOwner::create_new`] does for a generated key.
    pub fn create_imported(path: impl AsRef<Path>, secret: &IdentitySecretKey) -> Result<Self> {
        Self::create(path.as_ref(), NewKey::Import(secret), &Interrupt::default())
    }

    pub(crate) fn create(requested: &Path, key: NewKey<'_>, interrupt: &Interrupt) -> Result<Self> {
        let root = crate::absolute_new(requested)?;
        let (lock, secret) = files::create_root(&root, interrupt, |partial| {
            vault::publish(
                &KeyPaths::new(partial.join(KEY_FILE)),
                KEY_REFERENCE,
                key,
                interrupt,
            )
        })?;
        Ok(Self::from_locked_key(root, DirectoryLock(lock), secret))
    }

    /// Open the identity at `path` without knowing its hash, for when a
    /// [`KeyOwner::create_new`] call succeeded but its result was lost. Record
    /// the returned identity hash, then use [`KeyOwner::open_existing`].
    pub fn recover_creation(path: impl AsRef<Path>) -> Result<Self> {
        let (root, lock) = lock_existing(path.as_ref())?;
        let secret = read_published(&root, None)?;
        Ok(Self::from_locked_key(root, lock, secret))
    }

    /// Open the identity at `path` after a [`KeyOwner::create_imported`] call
    /// whose result was lost. The stored key must be exactly `secret`.
    pub fn recover_import(path: impl AsRef<Path>, secret: &IdentitySecretKey) -> Result<Self> {
        let (root, lock) = lock_existing(path.as_ref())?;
        let stored = read_published(&root, Some(vault::hash(secret)))?;
        if stored.as_ref() != secret.as_ref() {
            return Err(Error::KeyMismatch);
        }
        Ok(Self::from_locked_key(root, lock, stored))
    }

    /// Open the identity at `path` and check that its hash is `expected`.
    /// This never creates, repairs or replaces anything.
    pub fn open_existing(path: impl AsRef<Path>, expected: IdentityHash) -> Result<Self> {
        let (root, lock) = lock_existing(path.as_ref())?;
        let secret = read_published(&root, Some(expected))?;
        Ok(Self::from_locked_key(root, lock, secret))
    }

    fn from_locked_key(root: PathBuf, lock: DirectoryLock, secret: IdentitySecretKey) -> Self {
        Self {
            state: Arc::new(KeyState {
                root,
                material: PrivateIdentityMaterial::from(secret),
                _lock: lock,
            }),
        }
    }

    pub fn root(&self) -> &Path {
        &self.state.root
    }

    pub fn public_identity(&self) -> PublicIdentityMaterial {
        self.state.material.public()
    }

    pub fn identity_hash(&self) -> IdentityHash {
        self.state.material.identity_hash()
    }

    pub fn lease(&self) -> KeyOwnerLease {
        KeyOwnerLease {
            state: Arc::clone(&self.state),
        }
    }
}

impl KeyOwnerLease {
    /// Sign a contact card for `service_name_hash` with this identity.
    #[cfg(feature = "contact-card")]
    pub fn contact_card(
        &self,
        service_name_hash: crate::contact_card::ServiceNameHash,
        display_name: &str,
    ) -> std::result::Result<Vec<u8>, crate::contact_card::IssueError> {
        crate::contact_card::issue(&self.state.material, service_name_hash, display_name)
    }

    pub fn public_identity(&self) -> PublicIdentityMaterial {
        self.state.material.public()
    }

    pub fn identity_hash(&self) -> IdentityHash {
        self.state.material.identity_hash()
    }

    /// The private key, for Rust code that signs or decrypts as this identity.
    /// Keep the lease for as long as the key is in use.
    pub fn material(&self) -> &PrivateIdentityMaterial {
        &self.state.material
    }
}

fn read_published(root: &Path, expected: Option<IdentityHash>) -> Result<IdentitySecretKey> {
    let path = root.join(KEY_FILE);
    let secret = vault::read_key(&path, KEY_REFERENCE, expected)?.ok_or(Error::MissingKey)?;
    files::sync_published(&path)?;
    Ok(secret)
}

fn lock_existing(path: &Path) -> Result<(PathBuf, DirectoryLock)> {
    files::check_directory(path)?;
    let root = fs::canonicalize(path)?;
    let lock = files::lock_root(&root)?.ok_or(Error::MissingKey)?;
    Ok((root, DirectoryLock(lock)))
}
