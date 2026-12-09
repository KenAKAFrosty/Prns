//! A durable catalog of local Reticulum identities and their private keys.
//!
//! [`IdentityStore`] keeps one catalog file and one plaintext key file per
//! identity in a private directory that a single process owns at a time.
//! Private file permissions are not encryption. Unix local filesystems with
//! durable rename and directory sync are supported.
#![forbid(unsafe_code)]

pub mod announces;
#[cfg(feature = "owner")]
pub mod api;
#[cfg(feature = "uniffi-bindings")]
uniffi::setup_scaffolding!();
#[cfg(feature = "uniffi-bindings")]
mod bindings;
#[cfg(feature = "contact-card")]
pub mod contact_card;
pub mod creation;
mod files;
pub mod keys;
#[cfg(feature = "owner")]
pub mod owned;
mod runtime_authority;
#[cfg(all(test, unix))]
mod tests;
mod vault;

use prns_core::crypto::sha256;
use prns_core::entropy::{EntropySource, RuntimeEntropy};
use prns_identities_core::{Catalog, Coordinator, EffectTicket, Fault, Storage};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use prns_core::identity::vault::IdentitySecretKey;
pub use runtime_authority::CatalogAuthority;
pub use vault::NewKey;

pub type Result<T> = std::result::Result<T, Error>;

const CATALOG_MAGIC: &[u8; 8] = b"PNICAT01";
const ENVELOPE_OVERHEAD: usize = 8 + 8 + 32;
const CATALOG_FILE: &str = "catalog.bin";
const CATALOG_STAGE_FILE: &str = "catalog.next";
const KEYS_DIRECTORY: &str = "keys";
const RETAINED_DIRECTORY: &str = "retained";

/// The largest encoded catalog this store reads or writes.
pub const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
/// The largest in-memory catalog, including creation records, that the store
/// builds. Larger capacities are rejected before any file is touched.
pub const MAX_CATALOG_MEMORY_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Codec(prns_identities_codec::Error),
    Entropy(getrandom::Error),
    Authority(Fault),
    /// Another owner holds the root's lock.
    Busy,
    Bounds,
    /// Bytes read from disk failed an integrity or consistency check.
    Corrupt,
    /// The store's own in-memory state contradicted itself while writing.
    Invariant,
    MissingCatalog,
    MissingKey,
    KeyMismatch,
    /// The key passed in does not match the key source the catalog recorded.
    KeySourceMismatch,
    /// The effect ticket does not belong to the requested action.
    WrongAction,
    UnsafePath,
    UnsafePermissions,
    UnsafeOwner,
    UnsupportedPlatform,
    /// The catalog on disk is not the revision this store last wrote.
    RevisionMismatch {
        expected: u64,
        found: u64,
    },
    ForeignCatalog,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "identity storage I/O failed: {error}"),
            Self::Codec(error) => write!(f, "identity catalog encoding failed: {error}"),
            Self::Entropy(error) => write!(f, "identity entropy failed: {error}"),
            Self::Authority(fault) => write!(f, "identity catalog refused the change: {fault}"),
            Self::Busy => f.write_str("another owner holds the identity store"),
            Self::Bounds => f.write_str("identity data exceeds its size bound"),
            Self::Corrupt => f.write_str("stored identity data failed its integrity check"),
            Self::Invariant => f.write_str("the identity store broke an internal invariant"),
            Self::MissingCatalog => f.write_str("the identity store has no catalog"),
            Self::MissingKey => f.write_str("an identity key file is missing"),
            Self::KeyMismatch => f.write_str("an identity key does not match its catalog entry"),
            Self::KeySourceMismatch => {
                f.write_str("the key passed in does not match the creation's key source")
            }
            Self::WrongAction => f.write_str("the effect does not match the requested action"),
            Self::UnsafePath => f.write_str("an identity store path is unsafe"),
            Self::UnsafePermissions => f.write_str("identity store permissions are unsafe"),
            Self::UnsafeOwner => f.write_str("an identity store path is owned by another user"),
            Self::UnsupportedPlatform => {
                f.write_str("this platform does not provide the required durability guarantees")
            }
            Self::RevisionMismatch { expected, found } => write!(
                f,
                "identity catalog revision is {found}, expected {expected}"
            ),
            Self::ForeignCatalog => {
                f.write_str("the identity catalog belongs to another installation")
            }
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Codec(error) => Some(error),
            Self::Authority(fault) => Some(fault),
            Self::Entropy(_)
            | Self::Busy
            | Self::Bounds
            | Self::Corrupt
            | Self::Invariant
            | Self::MissingCatalog
            | Self::MissingKey
            | Self::KeyMismatch
            | Self::KeySourceMismatch
            | Self::WrongAction
            | Self::UnsafePath
            | Self::UnsafePermissions
            | Self::UnsafeOwner
            | Self::UnsupportedPlatform
            | Self::RevisionMismatch { .. }
            | Self::ForeignCatalog => None,
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<prns_identities_codec::Error> for Error {
    fn from(error: prns_identities_codec::Error) -> Self {
        Self::Codec(error)
    }
}

struct OsEntropy;
impl EntropySource for OsEntropy {
    type Error = getrandom::Error;
    fn try_fill_entropy(&mut self, output: &mut [u8]) -> std::result::Result<(), Self::Error> {
        getrandom::fill(output)
    }
}

/// The identity catalog and key files in one private directory.
///
/// Holding a store holds the directory's advisory lock; dropping the last
/// handle to it releases the lock. The store is not `Clone`. Do not delete the
/// lock file or let another program write to the directory.
pub struct IdentityStore<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize> {
    root: PathBuf,
    _lock: Arc<DirectoryLock>,
    maximum_body: usize,
    head: Head,
    interrupt: files::Interrupt,
}

/// The identifying fields of the catalog this store last read or wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Head {
    incarnation: [u8; 16],
    revision: u64,
    session: u64,
    creation_epoch: u64,
}

impl Head {
    fn of<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
        catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
        evidence: &creation::Evidence<SERVICES>,
    ) -> Self {
        Self {
            incarnation: catalog.incarnation(),
            revision: catalog.revision(),
            session: catalog.session(),
            creation_epoch: evidence.epoch(),
        }
    }
}

// Unlocks explicitly: closing one of several descriptors that share the open
// file description does not release a flock.
struct DirectoryLock(File);
impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    IdentityStore<IDENTITIES, OPERATIONS, SERVICES>
{
    /// Create a store in a new directory at `path`. The directory is built
    /// beside `path` and renamed into place once its catalog is durable, so an
    /// interrupted call leaves nothing at `path` and can be repeated.
    /// An existing `path` is an error, even an empty directory.
    pub fn create_new(path: impl AsRef<Path>) -> Result<Self> {
        Self::create_with(path.as_ref(), files::Interrupt::default())
    }

    fn create_with(path: &Path, interrupt: files::Interrupt) -> Result<Self> {
        let maximum_body = body_bound::<IDENTITIES, OPERATIONS, SERVICES>()?;
        let root = absolute_new(path)?;
        let (lock, head) = Self::initialize(&root, maximum_body, &interrupt)?;
        Ok(Self {
            root,
            _lock: Arc::new(DirectoryLock(lock)),
            maximum_body,
            head,
            interrupt,
        })
    }

    // Not inlined, so that the catalog temporaries stay out of the caller's
    // stack frame until `body_bound` has accepted the capacities.
    #[inline(never)]
    fn initialize(
        root: &Path,
        maximum_body: usize,
        interrupt: &files::Interrupt,
    ) -> Result<(File, Head)> {
        let mut entropy = RuntimeEntropy::try_new(OsEntropy).map_err(Error::Entropy)?;
        let mut incarnation = [0; 16];
        entropy.fill_random(&mut incarnation);
        let catalog = Box::new(
            Catalog::<IDENTITIES, OPERATIONS, SERVICES>::new(incarnation)
                .map_err(Error::Authority)?,
        );
        let evidence = creation::Evidence::<SERVICES>::new();
        let (lock, ()) = files::create_root(root, interrupt, |partial| {
            files::new_directory(&partial.join(KEYS_DIRECTORY))?;
            files::new_directory(&partial.join(RETAINED_DIRECTORY))?;
            write_envelope(
                partial,
                &catalog,
                &evidence,
                maximum_body,
                files::CatalogChange::Initial,
                interrupt,
            )
        })?;
        Ok((lock, Head::of(&catalog, &evidence)))
    }

    /// Open an existing store. A missing or corrupt catalog is an error; the
    /// store never replaces it with a staged or empty catalog.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path.as_ref(), files::Interrupt::default())
    }

    fn open_with(path: &Path, interrupt: files::Interrupt) -> Result<Self> {
        let maximum_body = body_bound::<IDENTITIES, OPERATIONS, SERVICES>()?;
        files::check_directory(path)?;
        let root = fs::canonicalize(path)?;
        let lock = files::lock_root(&root)?.ok_or(Error::MissingCatalog)?;
        let lock = Arc::new(DirectoryLock(lock));
        files::check_directory(&root.join(KEYS_DIRECTORY))?;
        files::check_directory(&root.join(RETAINED_DIRECTORY))?;
        let head = read_head::<IDENTITIES, OPERATIONS, SERVICES>(&root, maximum_body)?;
        Ok(Self {
            root,
            _lock: lock,
            maximum_body,
            head,
            interrupt,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn read_envelope(
        &self,
        into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<creation::Evidence<SERVICES>> {
        read_envelope(&self.root, self.maximum_body, into)
    }

    fn write_catalog(
        &mut self,
        catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
        evidence: &creation::Evidence<SERVICES>,
        change: files::CatalogChange,
    ) -> Result<()> {
        write_envelope(
            &self.root,
            catalog,
            evidence,
            self.maximum_body,
            change,
            &self.interrupt,
        )?;
        self.head = Head::of(catalog, evidence);
        Ok(())
    }

    /// Check that `ticket` is current for `authority` and that `authority`
    /// matches the catalog this store last read or wrote.
    pub fn validate_effect(
        &self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        ticket: EffectTicket,
    ) -> Result<()> {
        authority
            .validate_effect(ticket)
            .map_err(Error::Authority)?;
        self.validate_owner(authority)
    }

    /// Reject a coordinator whose catalog is not the one this store last read
    /// or wrote, such as one opened before another coordinator wrote through
    /// this store. Reads trust the in-memory copy; see `verify_durable`.
    pub(crate) fn validate_owner(
        &self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<()> {
        if authority.is_poisoned() {
            return Err(Error::Authority(Fault::Poisoned));
        }
        let known = authority.snapshot();
        if known.incarnation() != self.head.incarnation {
            return Err(Error::ForeignCatalog);
        }
        if known.revision() != self.head.revision || known.session() != self.head.session {
            return Err(Error::RevisionMismatch {
                expected: known.revision(),
                found: self.head.revision,
            });
        }
        Ok(())
    }

    /// Before writing a key file, re-read the catalog and check that it is
    /// still the one this store last wrote. The lock is advisory, so this
    /// catches a second writer that ignored it before key files diverge from
    /// the catalog. Catalog writes make the same check in `compare_and_store`.
    fn verify_durable(&self) -> Result<()> {
        let current = read_head::<IDENTITIES, OPERATIONS, SERVICES>(&self.root, self.maximum_body)?;
        if current.incarnation != self.head.incarnation {
            return Err(Error::ForeignCatalog);
        }
        if current != self.head {
            return Err(Error::RevisionMismatch {
                expected: self.head.revision,
                found: current.revision,
            });
        }
        Ok(())
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    Storage<IDENTITIES, OPERATIONS, SERVICES> for IdentityStore<IDENTITIES, OPERATIONS, SERVICES>
{
    type Error = Error;
    fn load(&mut self, into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>) -> Result<()> {
        let evidence = self.read_envelope(into)?;
        self.head = Head::of(into, &evidence);
        Ok(())
    }
    fn compare_and_store(
        &mut self,
        expected_revision: u64,
        next: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<()> {
        self.compare_and_store_creation(expected_revision, next, None)
    }
}

fn absolute_new(requested: &Path) -> Result<PathBuf> {
    let parent = requested
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(fs::canonicalize(parent)?.join(requested.file_name().ok_or(Error::UnsafePath)?))
}

// Not inlined, for the same reason as `IdentityStore::initialize`.
#[inline(never)]
fn read_head<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    root: &Path,
    maximum_body: usize,
) -> Result<Head> {
    let mut catalog = Box::new(Catalog::<IDENTITIES, OPERATIONS, SERVICES>::unloaded());
    let evidence = read_envelope(root, maximum_body, &mut catalog)?;
    Ok(Head::of(&catalog, &evidence))
}

fn read_envelope<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    root: &Path,
    maximum_body: usize,
    into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<creation::Evidence<SERVICES>> {
    let bytes = files::read_bounded(&root.join(CATALOG_FILE), maximum_body + ENVELOPE_OVERHEAD)?
        .ok_or(Error::MissingCatalog)?;
    let body = unwrap(&bytes, CATALOG_MAGIC, maximum_body)?;
    creation::decode_envelope(body, into)
}

fn write_envelope<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    root: &Path,
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    evidence: &creation::Evidence<SERVICES>,
    maximum_body: usize,
    change: files::CatalogChange,
    interrupt: &files::Interrupt,
) -> Result<()> {
    let body = creation::encode_envelope(catalog, evidence, maximum_body)?;
    let wrapped = wrap(CATALOG_MAGIC, &body)?;
    files::replace(
        &root.join(CATALOG_FILE),
        &root.join(CATALOG_STAGE_FILE),
        &wrapped,
        files::Family::Catalog(change),
        interrupt,
    )
}

fn body_bound<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
) -> Result<usize> {
    // Zero-capacity arrays can hide very large element types. The codec still
    // monomorphizes per-record temporaries, so bound those before entering it.
    if std::mem::size_of::<Catalog<IDENTITIES, OPERATIONS, SERVICES>>() > MAX_CATALOG_MEMORY_BYTES
        || std::mem::size_of::<prns_identities_core::IdentityRecord<SERVICES>>()
            > MAX_CATALOG_MEMORY_BYTES
        || std::mem::size_of::<prns_identities_core::OperationRecord<SERVICES>>()
            > MAX_CATALOG_MEMORY_BYTES
    {
        return Err(Error::Bounds);
    }
    let native_memory = OPERATIONS
        .checked_mul(std::mem::size_of::<creation::Record<SERVICES>>())
        .ok_or(Error::Bounds)?;
    if native_memory
        .checked_add(std::mem::size_of::<Catalog<IDENTITIES, OPERATIONS, SERVICES>>())
        .ok_or(Error::Bounds)?
        > MAX_CATALOG_MEMORY_BYTES
    {
        return Err(Error::Bounds);
    }
    let maximum = creation::envelope_bound::<IDENTITIES, OPERATIONS, SERVICES>()?;
    if maximum > MAX_CATALOG_BYTES {
        return Err(Error::Bounds);
    }
    Ok(maximum)
}

/// Frame `body` as magic, big-endian length, body and a SHA-256 of all three.
pub(crate) fn wrap(magic: &[u8; 8], body: &[u8]) -> Result<Vec<u8>> {
    let size = body
        .len()
        .checked_add(ENVELOPE_OVERHEAD)
        .ok_or(Error::Bounds)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| Error::Bounds)?;
    bytes.extend_from_slice(magic);
    bytes.extend_from_slice(&(body.len() as u64).to_be_bytes());
    bytes.extend_from_slice(body);
    bytes.extend_from_slice(&sha256(&bytes));
    Ok(bytes)
}

pub(crate) fn unwrap<'a>(bytes: &'a [u8], magic: &[u8; 8], maximum: usize) -> Result<&'a [u8]> {
    if bytes.len() < ENVELOPE_OVERHEAD || &bytes[..8] != magic {
        return Err(Error::Corrupt);
    }
    let length = u64::from_be_bytes(bytes[8..16].try_into().map_err(|_| Error::Corrupt)?);
    let length = usize::try_from(length).map_err(|_| Error::Bounds)?;
    if length > maximum || length.checked_add(ENVELOPE_OVERHEAD) != Some(bytes.len()) {
        return Err(Error::Corrupt);
    }
    let end = bytes.len() - 32;
    if sha256(&bytes[..end]).as_slice() != &bytes[end..] {
        return Err(Error::Corrupt);
    }
    Ok(&bytes[16..end])
}
