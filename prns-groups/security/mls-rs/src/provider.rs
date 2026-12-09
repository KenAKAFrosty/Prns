use crate::{Limit, Limits};
use alloc::{sync::Arc, vec::Vec};
use mls_rs_codec::{MlsDecode, MlsEncode};
use mls_rs_core::{
    error::IntoAnyError,
    group::{EpochRecord, GroupState, GroupStateStorage},
    key_package::{KeyPackageData, KeyPackageStorage},
};
use prns_groups_core::ClockReading;
use prns_groups_store::{AtomicBackend, StoreError, Transaction};
use spin::Mutex;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Capacity(Limit),
    #[error("MLS state exceeds the transaction capacity")]
    StoreCapacity(#[source] prns_groups_core::CapacityError),
    #[error("stored MLS state is corrupt")]
    CorruptState,
    /// mls-rs passed a group or key package id that is not 32 bytes.
    #[error("MLS group or key package id is not 32 bytes")]
    InvalidId,
    #[error("MLS state does not encode")]
    Encoding,
    #[error("MLS state transaction failed")]
    Transaction,
}
impl IntoAnyError for ProviderError {}

pub(crate) fn key(prefix: u8, id: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(id.len() + 1);
    key.push(prefix);
    key.extend_from_slice(id);
    key
}
fn epoch_key(group: &[u8], epoch: u64) -> Vec<u8> {
    let mut key = key(crate::keys::EPOCH, group);
    key.extend_from_slice(&epoch.to_be_bytes());
    key
}

/// When a retained prior epoch stopped being current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// No trusted clock was available; the next trusted operation stamps it.
    Unobserved,
    At(u64),
}

/// One prior epoch kept for late messages, in the per-group `H` index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetainedEpoch {
    epoch: u64,
    ended: Ended,
}
const RETAINED_EPOCH_BYTES: usize = 17;
const UNOBSERVED: u8 = 0;
const OBSERVED: u8 = 1;

impl RetainedEpoch {
    fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.epoch.to_be_bytes());
        match self.ended {
            Ended::Unobserved => {
                bytes.push(UNOBSERVED);
                bytes.extend_from_slice(&[0; 8]);
            }
            Ended::At(seconds) => {
                bytes.push(OBSERVED);
                bytes.extend_from_slice(&seconds.to_be_bytes());
            }
        }
    }
    fn decode(bytes: &[u8; RETAINED_EPOCH_BYTES]) -> Result<Self, ProviderError> {
        let (epoch, rest) = bytes.split_at(8);
        let (tag, seconds) = rest.split_at(1);
        let seconds = u64::from_be_bytes(
            seconds
                .try_into()
                .map_err(|_| ProviderError::CorruptState)?,
        );
        let ended = match (tag[0], seconds) {
            (UNOBSERVED, 0) => Ended::Unobserved,
            (OBSERVED, seconds) => Ended::At(seconds),
            _ => return Err(ProviderError::CorruptState),
        };
        Ok(Self {
            epoch: u64::from_be_bytes(epoch.try_into().map_err(|_| ProviderError::CorruptState)?),
            ended,
        })
    }
}

pub(crate) struct Providers<B> {
    pub tx: Transaction<B>,
    pub limits: Limits,
    fault: Arc<Mutex<Option<ProviderError>>>,
    clock: Arc<Mutex<ClockReading>>,
}
impl<B> Clone for Providers<B> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            limits: self.limits,
            fault: self.fault.clone(),
            clock: self.clock.clone(),
        }
    }
}
impl<B: AtomicBackend> Providers<B> {
    pub fn new(tx: Transaction<B>, limits: Limits) -> Self {
        Self {
            tx,
            limits,
            fault: Arc::new(Mutex::new(None)),
            clock: Arc::new(Mutex::new(ClockReading::Unknown)),
        }
    }
    /// The operation's time, used to age retained prior epochs. Operations
    /// without a trusted clock neither stamp nor expire them.
    pub fn observe(&self, clock: ClockReading) {
        *self.clock.lock() = clock;
    }
    pub fn fault(&self) -> Option<ProviderError> {
        *self.fault.lock()
    }
    /// Clear a recorded fault that the caller handles itself. Only a fault
    /// raised before any write, such as `write`'s size check, may be cleared.
    pub fn take_fault(&self) -> Option<ProviderError> {
        self.fault.lock().take()
    }
    fn checked<T>(&self, result: Result<T, ProviderError>) -> Result<T, ProviderError> {
        if let Err(error) = &result {
            *self.fault.lock() = Some(*error);
        }
        result
    }
    fn storage<T>(&self, result: Result<T, StoreError<B::Error>>) -> Result<T, ProviderError> {
        self.checked(result.map_err(|error| match error {
            StoreError::Capacity(error) => ProviderError::StoreCapacity(error),
            StoreError::AllocationFailed => ProviderError::Capacity(Limit::Allocation),
            _ => ProviderError::Transaction,
        }))
    }
    pub fn read(&self, key: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, ProviderError> {
        self.storage(self.tx.read(key))
            .map(|value| value.map(Zeroizing::new))
    }
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<(), ProviderError> {
        self.storage(self.tx.put(key, value))
    }
    pub fn delete(&self, key: &[u8]) -> Result<(), ProviderError> {
        self.storage(self.tx.delete(key))
    }
    pub fn index(&self, name: &[u8], width: usize, max: usize) -> Result<Vec<u8>, ProviderError> {
        let value = self.storage(self.tx.read(name))?.unwrap_or_default();
        if value.len() % width != 0 || value.len() / width > max {
            return self.checked(Err(ProviderError::CorruptState));
        }
        // An index is canonical and duplicate-free; corrupt local metadata fails closed.
        if value.chunks_exact(width).enumerate().any(|(i, id)| {
            value[..i * width]
                .chunks_exact(width)
                .any(|prior| prior == id)
        }) {
            return self.checked(Err(ProviderError::CorruptState));
        }
        Ok(value)
    }
    pub fn add_index(
        &self,
        name: &[u8],
        id: &[u8],
        max: usize,
        limit: Limit,
    ) -> Result<(), ProviderError> {
        let mut index = self.index(name, id.len(), max)?;
        if index.chunks_exact(id.len()).any(|item| item == id) {
            return Ok(());
        }
        if index.len() / id.len() >= max {
            return self.checked(Err(ProviderError::Capacity(limit)));
        }
        index
            .try_reserve_exact(id.len())
            .map_err(|_| ProviderError::Capacity(Limit::Allocation))?;
        index.extend_from_slice(id);
        self.put(name, &index)
    }
    pub fn remove_index(&self, name: &[u8], id: &[u8], max: usize) -> Result<(), ProviderError> {
        let mut index = self.index(name, id.len(), max)?;
        if let Some(position) = index.chunks_exact(id.len()).position(|item| item == id) {
            index.drain(position * id.len()..(position + 1) * id.len());
        }
        self.put(name, &index)
    }
    pub fn purge_epochs(&self, group: &[u8]) -> Result<(), ProviderError> {
        for retained in self.retained_epochs(group)? {
            self.delete(&epoch_key(group, retained.epoch))?;
        }
        self.put(&key(crate::keys::RETAINED_EPOCHS, group), &[])
    }
    fn retained_epochs(&self, group: &[u8]) -> Result<Vec<RetainedEpoch>, ProviderError> {
        let value = self
            .read(&key(crate::keys::RETAINED_EPOCHS, group))?
            .unwrap_or_default();
        let (entries, rest) = value.as_chunks::<RETAINED_EPOCH_BYTES>();
        if !rest.is_empty() || entries.len() > self.limits.max_retained_epochs {
            return self.checked(Err(ProviderError::CorruptState));
        }
        let mut retained: Vec<RetainedEpoch> = Vec::new();
        retained
            .try_reserve_exact(entries.len())
            .map_err(|_| ProviderError::Capacity(Limit::Allocation))?;
        for entry in entries {
            let entry = self.checked(RetainedEpoch::decode(entry))?;
            if retained
                .last()
                .is_some_and(|last| last.epoch >= entry.epoch)
            {
                return self.checked(Err(ProviderError::CorruptState));
            }
            retained.push(entry);
        }
        Ok(retained)
    }
    fn aged_out(&self, entry: &RetainedEpoch, clock: ClockReading) -> bool {
        match (entry.ended, clock) {
            (Ended::At(ended), ClockReading::Trusted(now)) => {
                ended.saturating_add(self.limits.max_retained_epoch_secs) <= now.lower().0
            }
            (Ended::At(_) | Ended::Unobserved, _) => false,
        }
    }
    /// Stamp epochs that ended without a trusted clock, then drop those older
    /// than the age bound and, oldest first, those beyond the count bound.
    fn expire_epochs(
        &self,
        group: &[u8],
        retained: &mut Vec<RetainedEpoch>,
    ) -> Result<(), ProviderError> {
        let mut expired = Vec::new();
        if let ClockReading::Trusted(now) = *self.clock.lock() {
            for entry in retained.iter_mut() {
                if entry.ended == Ended::Unobserved {
                    entry.ended = Ended::At(now.upper().0);
                }
            }
            retained.retain(|entry| {
                let aged = self.aged_out(entry, ClockReading::Trusted(now));
                if aged {
                    expired.push(entry.epoch);
                }
                !aged
            });
        }
        while retained.len() > self.limits.max_retained_epochs {
            expired.push(retained.remove(0).epoch);
        }
        for epoch in expired {
            // `self` may be mutable at the call site: an unqualified call would
            // resolve to KeyPackageStorage::delete and interpret this epoch key
            // as a key-package identifier instead of deleting the stored value.
            Providers::delete(self, &epoch_key(group, epoch))?;
        }
        Ok(())
    }
}
impl<B: AtomicBackend + Send> GroupStateStorage for Providers<B> {
    type Error = ProviderError;
    fn state(&self, group: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, Self::Error> {
        if group.len() != 32 {
            return self.checked(Err(ProviderError::InvalidId));
        }
        let value = self.read(&key(crate::keys::GROUP_STATE, group))?;
        if value
            .as_ref()
            .is_some_and(|value| value.len() > self.limits.max_snapshot_bytes)
        {
            return self.checked(Err(ProviderError::Capacity(Limit::SnapshotBytes)));
        }
        Ok(value)
    }
    fn epoch(&self, group: &[u8], epoch: u64) -> Result<Option<Zeroizing<Vec<u8>>>, Self::Error> {
        let clock = *self.clock.lock();
        if !self
            .retained_epochs(group)?
            .iter()
            .any(|retained| retained.epoch == epoch && !self.aged_out(retained, clock))
        {
            return Ok(None);
        }
        let value = self.read(&epoch_key(group, epoch))?;
        if value
            .as_ref()
            .is_some_and(|value| value.len() > self.limits.max_snapshot_bytes)
        {
            return self.checked(Err(ProviderError::Capacity(Limit::SnapshotBytes)));
        }
        Ok(value)
    }
    fn write(
        &mut self,
        state: GroupState,
        inserts: Vec<EpochRecord>,
        updates: Vec<EpochRecord>,
    ) -> Result<(), Self::Error> {
        if state.id.len() != 32 {
            return self.checked(Err(ProviderError::InvalidId));
        }
        // Every size is checked before the first write, so a state that would
        // exceed its bound leaves the transaction unchanged.
        if state.data.len() > self.limits.max_snapshot_bytes
            || inserts
                .iter()
                .chain(&updates)
                .any(|record| record.data.len() > self.limits.max_snapshot_bytes)
        {
            return self.checked(Err(ProviderError::Capacity(Limit::SnapshotBytes)));
        }
        self.put(&key(crate::keys::GROUP_STATE, &state.id), &state.data)?;
        let mut retained = self.retained_epochs(&state.id)?;
        let ended = match *self.clock.lock() {
            ClockReading::Trusted(now) => Ended::At(now.upper().0),
            ClockReading::Unknown => Ended::Unobserved,
        };
        let mut records = Vec::new();
        for record in inserts.into_iter().chain(updates) {
            if !retained.iter().any(|entry| entry.epoch == record.id) {
                retained.push(RetainedEpoch {
                    epoch: record.id,
                    ended,
                });
                retained.sort_unstable_by_key(|entry| entry.epoch);
            }
            records.push(record);
        }
        // Removal barriers separately purge every previous epoch in the
        // enclosing transaction.
        self.expire_epochs(&state.id, &mut retained)?;
        for record in records {
            if retained.iter().any(|entry| entry.epoch == record.id) {
                self.put(&epoch_key(&state.id, record.id), &record.data)?;
            }
        }
        let mut encoded = Vec::new();
        encoded
            .try_reserve_exact(retained.len() * RETAINED_EPOCH_BYTES)
            .map_err(|_| ProviderError::Capacity(Limit::Allocation))?;
        for entry in retained {
            entry.encode(&mut encoded);
        }
        self.put(&key(crate::keys::RETAINED_EPOCHS, &state.id), &encoded)
    }
    fn max_epoch_id(&self, group: &[u8]) -> Result<Option<u64>, Self::Error> {
        Ok(self
            .retained_epochs(group)?
            .last()
            .map(|retained| retained.epoch))
    }
}
impl<B: AtomicBackend + Send> KeyPackageStorage for Providers<B> {
    type Error = ProviderError;
    fn delete(&mut self, id: &[u8]) -> Result<(), Self::Error> {
        if id.len() != 32 {
            return self.checked(Err(ProviderError::InvalidId));
        }
        Providers::delete(self, &key(crate::keys::KEY_PACKAGE, id))?;
        self.remove_index(b"key-packages", id, self.limits.max_key_packages)
    }
    fn insert(&mut self, id: Vec<u8>, package: KeyPackageData) -> Result<(), Self::Error> {
        if id.len() != 32 {
            return self.checked(Err(ProviderError::InvalidId));
        }
        let data = Zeroizing::new(
            package
                .mls_encode_to_vec()
                .map_err(|_| ProviderError::Encoding)?,
        );
        if data.len() > self.limits.max_snapshot_bytes {
            return self.checked(Err(ProviderError::Capacity(Limit::SnapshotBytes)));
        }
        self.add_index(
            b"key-packages",
            &id,
            self.limits.max_key_packages,
            Limit::KeyPackages,
        )?;
        self.put(&key(crate::keys::KEY_PACKAGE, &id), &data)
    }
    fn get(&self, id: &[u8]) -> Result<Option<KeyPackageData>, Self::Error> {
        let Some(data) = self.read(&key(crate::keys::KEY_PACKAGE, id))? else {
            return Ok(None);
        };
        if data.len() > self.limits.max_snapshot_bytes {
            return self.checked(Err(ProviderError::Capacity(Limit::SnapshotBytes)));
        }
        let mut cursor = data.as_slice();
        let package =
            KeyPackageData::mls_decode(&mut cursor).map_err(|_| ProviderError::CorruptState)?;
        if !cursor.is_empty() {
            return self.checked(Err(ProviderError::CorruptState));
        }
        Ok(Some(package))
    }
}
