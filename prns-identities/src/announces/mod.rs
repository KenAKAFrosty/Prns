//! A file-backed store for the announce scheduler in
//! `prns_identities_runtime::announce`.
//!
//! [`FileAnnounceScheduler`] keeps the schedule in one checksummed file,
//! replaced atomically, in a directory it locks. The file records when each
//! identity's services last announced, not whether an announce was delivered.
//! Manual requests that have not been reserved are kept in memory only and are
//! lost on restart; a reserved attempt is never handed out again.

#[cfg(feature = "owner")]
mod client;
#[cfg(all(test, unix))]
mod tests;
#[cfg(feature = "owner")]
pub use client::{
    AnnounceJob, AnnounceReply, AnnounceRequest, IdentityAnnounceClient, SubmitAnnounceJob,
};

/// The persisted announce policy of one identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Record))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityAnnounceSettings"))]
pub struct Settings {
    pub interval: Interval,
}
impl Settings {
    pub fn validate(self) -> std::result::Result<(), prns_identities_core::ApiError> {
        match self.interval {
            Interval::Manual => Ok(()),
            Interval::Every(period) if (COOLDOWN..=MAX_INTERVAL).contains(&period) => Ok(()),
            Interval::Every(_) => Err(prns_identities_core::ApiError::InvalidInput),
        }
    }
}

use crate::{files, Error as StoreError};
use prns_identities_core::{LocalIdentityId, ServiceId};
pub use prns_identities_runtime::announce::{
    AnnounceKey, Configuration, Error, InterfaceAvailability, Interval, Jitter, ManualRequest,
    Millis, MonotonicMillis, Reservation, WallMillis,
};
use prns_identities_runtime::announce::{
    Attempt, Entry, Runtime, Scheduler, Snapshot, Storage, COOLDOWN, MAX_INTERVAL,
};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"PNIANN01";
pub(crate) const STATE_FILE: &str = "state.bin";
pub(crate) const STATE_STAGE_FILE: &str = "state.next";
const MAX_SLOTS: usize = 256;
type Result<T> = std::result::Result<T, Error<StoreError>>;

/// The announce schedule of one Reticulum host, shared by all of its local
/// identities and services. Use one per host: a separate scheduler per
/// identity would not share the cooldown between them.
pub struct FileAnnounceScheduler<const ENTRIES: usize> {
    storage: FileStorage<ENTRIES>,
    snapshot: Snapshot<ENTRIES>,
    scratch: Snapshot<ENTRIES>,
    runtime: Runtime<ENTRIES>,
}

impl<const ENTRIES: usize> FileAnnounceScheduler<ENTRIES> {
    pub fn create_new(
        path: impl AsRef<Path>,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<Self> {
        let storage = FileStorage::create_new(path.as_ref()).map_err(Error::Storage)?;
        Self::from_storage(storage, now, wall)
    }

    /// Open an existing schedule. A missing or corrupt state file is an
    /// error; it is never replaced with an empty schedule.
    pub fn open(
        path: impl AsRef<Path>,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<Self> {
        let storage = FileStorage::open(path.as_ref()).map_err(Error::Storage)?;
        Self::from_storage(storage, now, wall)
    }

    fn from_storage(
        storage: FileStorage<ENTRIES>,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<Self> {
        let mut owner = Self {
            storage,
            snapshot: Snapshot::empty(),
            scratch: Snapshot::empty(),
            runtime: Runtime::empty(),
        };
        owner.reload(now, wall)?;
        Ok(owner)
    }

    pub fn root(&self) -> &Path {
        &self.storage.root
    }
    pub fn snapshot(&self) -> &Snapshot<ENTRIES> {
        &self.snapshot
    }

    /// Read the schedule from disk again, for example after a storage error.
    /// It starts the same cooldown as a restart.
    pub fn reload(&mut self, now: MonotonicMillis, wall: Option<WallMillis>) -> Result<()> {
        self.controller().reload(now, wall)
    }

    pub fn configure(
        &mut self,
        key: AnnounceKey,
        configuration: Configuration,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<()> {
        self.controller().configure(key, configuration, now, wall)
    }

    pub fn request_manual(
        &mut self,
        key: AnnounceKey,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<ManualRequest> {
        self.controller().request_manual(key, now, wall)
    }

    pub fn next_ready_at(&mut self, now: MonotonicMillis) -> Result<Option<MonotonicMillis>> {
        self.controller().next_ready_at(now)
    }

    pub fn reserve_next(
        &mut self,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
        interface: InterfaceAvailability,
        jitter: Jitter,
    ) -> Result<Option<Reservation>> {
        self.controller().reserve_next(now, wall, interface, jitter)
    }

    pub fn reserve_next_matching(
        &mut self,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
        interface: InterfaceAvailability,
        jitter: Jitter,
        available: impl FnMut(AnnounceKey) -> bool,
    ) -> Result<Option<Reservation>> {
        self.controller()
            .reserve_next_matching(now, wall, interface, jitter, available)
    }

    pub fn complete(
        &mut self,
        reservation: Reservation,
        requested_mask: u64,
        failed_mask: u64,
    ) -> Result<()> {
        self.controller()
            .complete(reservation, requested_mask, failed_mask)
    }

    #[cfg(test)]
    pub(crate) fn interrupt_with(&mut self, interrupt: files::Interrupt) {
        self.storage.interrupt = interrupt;
    }

    fn controller(&mut self) -> Scheduler<'_, ENTRIES, FileStorage<ENTRIES>> {
        Scheduler {
            storage: &mut self.storage,
            snapshot: &mut self.snapshot,
            scratch: &mut self.scratch,
            runtime: &mut self.runtime,
        }
    }
}

struct FileStorage<const ENTRIES: usize> {
    root: PathBuf,
    lock: File,
    interrupt: files::Interrupt,
}

impl<const ENTRIES: usize> Drop for FileStorage<ENTRIES> {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl<const ENTRIES: usize> FileStorage<ENTRIES> {
    fn create_new(path: &Path) -> crate::Result<Self> {
        Self::check_capacity()?;
        let root = crate::absolute_new(path)?;
        let interrupt = files::Interrupt::default();
        let (lock, ()) = files::create_root(&root, &interrupt, |partial| {
            write_state(partial, &Snapshot::<ENTRIES>::empty(), &interrupt)
        })?;
        Ok(Self {
            root,
            lock,
            interrupt,
        })
    }

    fn open(path: &Path) -> crate::Result<Self> {
        Self::check_capacity()?;
        files::check_directory(path)?;
        let root = fs::canonicalize(path)?;
        let lock = files::lock_root(&root)?.ok_or(StoreError::MissingCatalog)?;
        Ok(Self {
            root,
            lock,
            interrupt: files::Interrupt::default(),
        })
    }

    fn check_capacity() -> crate::Result<()> {
        if ENTRIES == 0 || ENTRIES > MAX_SLOTS {
            Err(StoreError::Bounds)
        } else {
            Ok(())
        }
    }

    fn maximum_body() -> usize {
        32 + ENTRIES * 128
    }

    fn write(&self, snapshot: &Snapshot<ENTRIES>) -> crate::Result<()> {
        write_state(&self.root, snapshot, &self.interrupt)
    }
}

fn write_state<const ENTRIES: usize>(
    root: &Path,
    snapshot: &Snapshot<ENTRIES>,
    interrupt: &files::Interrupt,
) -> crate::Result<()> {
    snapshot.validate().map_err(|_| StoreError::Corrupt)?;
    let bytes = crate::wrap(MAGIC, &encode(snapshot))?;
    files::replace(
        &root.join(STATE_FILE),
        &root.join(STATE_STAGE_FILE),
        &bytes,
        files::Family::AnnounceState,
        interrupt,
    )
}

impl<const ENTRIES: usize> Storage<ENTRIES> for FileStorage<ENTRIES> {
    type Error = StoreError;
    fn load(&mut self, into: &mut Snapshot<ENTRIES>) -> crate::Result<()> {
        let bytes = files::read_bounded(
            &self.root.join(STATE_FILE),
            Self::maximum_body() + crate::ENVELOPE_OVERHEAD,
        )?
        .ok_or(StoreError::MissingCatalog)?;
        let body = crate::unwrap(&bytes, MAGIC, Self::maximum_body())?;
        decode(body, into)
    }

    fn compare_and_store(
        &mut self,
        expected_revision: u64,
        next: &Snapshot<ENTRIES>,
    ) -> crate::Result<()> {
        let mut current = Snapshot::empty();
        self.load(&mut current)?;
        if current.revision != expected_revision {
            return Err(StoreError::RevisionMismatch {
                expected: expected_revision,
                found: current.revision,
            });
        }
        if expected_revision.checked_add(1) != Some(next.revision) {
            return Err(StoreError::Corrupt);
        }
        self.write(next)
    }
}

fn encode<const ENTRIES: usize>(snapshot: &Snapshot<ENTRIES>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32 + ENTRIES * 128);
    bytes.extend_from_slice(&(ENTRIES as u32).to_le_bytes());
    bytes.extend_from_slice(&snapshot.revision.to_le_bytes());
    bytes.extend_from_slice(&snapshot.last_sequence.to_le_bytes());
    bytes.extend_from_slice(&(snapshot.cursor as u32).to_le_bytes());
    for slot in snapshot.entries {
        bytes.push(u8::from(slot.is_some()));
        let Some(entry) = slot else { continue };
        bytes.extend_from_slice(&entry.key.identity.incarnation);
        bytes.extend_from_slice(&entry.key.identity.sequence.to_le_bytes());
        bytes.extend_from_slice(&entry.key.service.0.to_le_bytes());
        bytes.extend_from_slice(&entry.configuration.channels.to_le_bytes());
        put_optional(
            &mut bytes,
            match entry.configuration.interval {
                Interval::Manual => None,
                Interval::Every(period) => Some(period.as_u64()),
            },
        );
        bytes.push(u8::from(entry.configuration.enabled));
        bytes.push(u8::from(entry.last_attempt.is_some()));
        if let Some(attempt) = entry.last_attempt {
            bytes.extend_from_slice(&attempt.sequence.to_le_bytes());
            put_optional(&mut bytes, attempt.wall.map(WallMillis::as_u64));
            bytes.extend_from_slice(&attempt.channels.to_le_bytes());
            bytes.extend_from_slice(&attempt.requested_mask.to_le_bytes());
            bytes.extend_from_slice(&attempt.failed_mask.to_le_bytes());
            bytes.push(u8::from(attempt.completed));
        }
    }
    bytes
}

fn put_optional(bytes: &mut Vec<u8>, value: Option<u64>) {
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

fn decode<const ENTRIES: usize>(bytes: &[u8], into: &mut Snapshot<ENTRIES>) -> crate::Result<()> {
    let mut reader = Reader(bytes);
    if reader.u32()? as usize != ENTRIES {
        return Err(StoreError::Bounds);
    }
    *into = Snapshot::empty();
    into.revision = reader.u64()?;
    into.last_sequence = reader.u64()?;
    into.cursor = reader.u32()? as usize;
    for slot in &mut into.entries {
        if !reader.boolean()? {
            continue;
        }
        let key = AnnounceKey {
            identity: LocalIdentityId {
                incarnation: reader.take()?,
                sequence: reader.u64()?,
            },
            service: ServiceId(reader.u32()?),
        };
        let configuration = Configuration {
            channels: reader.u64()?,
            interval: reader.optional()?.map_or(Interval::Manual, |period| {
                Interval::Every(Millis::new(period))
            }),
            enabled: reader.boolean()?,
        };
        let last_attempt = if reader.boolean()? {
            Some(Attempt {
                sequence: reader.u64()?,
                wall: reader.optional()?.map(WallMillis::new),
                channels: reader.u64()?,
                requested_mask: reader.u64()?,
                failed_mask: reader.u64()?,
                completed: reader.boolean()?,
            })
        } else {
            None
        };
        *slot = Some(Entry {
            key,
            configuration,
            last_attempt,
        });
    }
    if !reader.0.is_empty() {
        return Err(StoreError::Corrupt);
    }
    into.validate().map_err(|_| StoreError::Corrupt)
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const LENGTH: usize>(&mut self) -> crate::Result<[u8; LENGTH]> {
        let (value, remaining) = self.0.split_at_checked(LENGTH).ok_or(StoreError::Corrupt)?;
        self.0 = remaining;
        value.try_into().map_err(|_| StoreError::Corrupt)
    }
    fn boolean(&mut self) -> crate::Result<bool> {
        match self.take::<1>()?[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(StoreError::Corrupt),
        }
    }
    fn u64(&mut self) -> crate::Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn u32(&mut self) -> crate::Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn optional(&mut self) -> crate::Result<Option<u64>> {
        if self.boolean()? {
            Ok(Some(self.u64()?))
        } else {
            Ok(None)
        }
    }
}
