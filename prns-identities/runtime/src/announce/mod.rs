//! Scheduling of unsolicited Reticulum announces for every identity and
//! service on one host.
//!
//! The host supplies the slots, clock readings, entropy, durable storage and
//! the actual announce. Answers to path requests are not scheduled here. A
//! reservation spends the budget before the host announces anything; it is not
//! evidence that an announce was sent or received.

mod time;

pub use time::{Jitter, Millis, MonotonicMillis, WallMillis};

use core::fmt;
use prns_identities_core::{LocalIdentityId, ServiceId};

/// Minimum time between two announce batches on one host.
pub const COOLDOWN: Millis = Millis::new(60_000);
/// Longest periodic interval; it keeps every deadline far from overflow.
pub const MAX_INTERVAL: Millis = Millis::new(366 * 24 * 60 * 60 * 1_000);

/// How often an enabled identity and service announce without being asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityAnnounceInterval"))]
pub enum Interval {
    /// Only on explicit request.
    Manual,
    /// Once at startup, then periodically, with up to 25% added jitter. The
    /// period must be within `COOLDOWN..=MAX_INTERVAL`.
    Every(Millis),
}

/// Whether the host currently has an interface that can carry an announce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterfaceAvailability {
    Eligible,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnnounceKey {
    pub identity: LocalIdentityId,
    pub service: ServiceId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    /// A non-zero bit mask of the caller's destinations in one announce batch.
    pub channels: u64,
    pub interval: Interval,
    /// A disabled entry announces neither periodically nor on request.
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub sequence: u64,
    pub wall: Option<WallMillis>,
    pub channels: u64,
    pub requested_mask: u64,
    /// Submission failed or was not confirmed; it may still have taken effect.
    /// Never interpret this as proof that no radio transmission occurred.
    pub failed_mask: u64,
    pub completed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: AnnounceKey,
    pub configuration: Configuration,
    pub last_attempt: Option<Attempt>,
}

/// Caller-owned durable state. Storage adapters may encode these fields, but
/// must validate decoded state before exposing it to a running owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot<const ENTRIES: usize> {
    pub revision: u64,
    pub last_sequence: u64,
    pub cursor: usize,
    pub entries: [Option<Entry>; ENTRIES],
}

impl<const ENTRIES: usize> Snapshot<ENTRIES> {
    pub const fn empty() -> Self {
        Self {
            revision: 0,
            last_sequence: 0,
            cursor: 0,
            entries: [None; ENTRIES],
        }
    }

    pub fn validate(&self) -> Result<(), Fault> {
        if ENTRIES == 0 || self.cursor >= ENTRIES || self.last_sequence > self.revision {
            return Err(Fault::InvalidSnapshot);
        }
        let mut greatest_sequence = 0;
        for (index, slot) in self.entries.iter().enumerate() {
            let Some(entry) = slot else { continue };
            validate_configuration(entry.key, entry.configuration)?;
            if self.entries[..index]
                .iter()
                .flatten()
                .any(|prior| prior.key == entry.key)
            {
                return Err(Fault::InvalidSnapshot);
            }
            if let Some(attempt) = entry.last_attempt {
                if attempt.sequence == 0
                    || attempt.sequence > self.last_sequence
                    || attempt.channels == 0
                    || attempt.requested_mask & attempt.failed_mask != 0
                    || (attempt.requested_mask | attempt.failed_mask) & !attempt.channels != 0
                    || (attempt.completed
                        && (attempt.requested_mask | attempt.failed_mask) != attempt.channels)
                    || (!attempt.completed && (attempt.requested_mask | attempt.failed_mask) != 0)
                    || self.entries[..index].iter().flatten().any(|prior| {
                        prior
                            .last_attempt
                            .is_some_and(|value| value.sequence == attempt.sequence)
                    })
                {
                    return Err(Fault::InvalidSnapshot);
                }
                greatest_sequence = greatest_sequence.max(attempt.sequence);
            }
        }
        if greatest_sequence != self.last_sequence {
            return Err(Fault::InvalidSnapshot);
        }
        Ok(())
    }
}

/// Implementations must durably publish the complete snapshot atomically and
/// reject a stale expected revision. Any write error is potentially committed:
/// this owner becomes unusable until reloaded, and must not dispatch a token.
pub trait Storage<const ENTRIES: usize> {
    type Error;
    fn load(&mut self, into: &mut Snapshot<ENTRIES>) -> Result<(), Self::Error>;
    fn compare_and_store(
        &mut self,
        expected_revision: u64,
        next: &Snapshot<ENTRIES>,
    ) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Capacity,
    InvalidConfiguration,
    InvalidSnapshot,
    UnknownKey,
    Exhausted,
    ReloadRequired,
    StaleReservation,
    InvalidOutcome,
}
impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Capacity => "the announce schedule has no free entry",
            Self::InvalidConfiguration => "the announce configuration is invalid",
            Self::InvalidSnapshot => "the stored announce schedule is invalid",
            Self::UnknownKey => "no announce entry exists for this identity and service",
            Self::Exhausted => "an announce counter or clock reading would overflow",
            Self::ReloadRequired => "the announce scheduler must reload after a storage failure",
            Self::StaleReservation => "the announce reservation is no longer current",
            Self::InvalidOutcome => "the announce outcome does not cover the reserved channels",
        })
    }
}
impl core::error::Error for Fault {}

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Fault(Fault),
    /// The storage adapter failed. The write may still have committed.
    Storage(E),
}
impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(fault) => fault.fmt(formatter),
            Self::Storage(error) => write!(formatter, "announce storage failed: {error}"),
        }
    }
}
impl<E: fmt::Debug + fmt::Display> core::error::Error for Error<E> {}
impl<E> From<Fault> for Error<E> {
    fn from(value: Fault) -> Self {
        Self::Fault(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Enum))]
#[cfg_attr(feature = "uniffi-bindings", uniffi(name = "IdentityManualAnnounce"))]
pub enum ManualRequest {
    Queued,
    /// The request stays queued and becomes eligible after this delay.
    Throttled {
        retry_after: Millis,
    },
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    key: AnnounceKey,
    sequence: u64,
    channels: u64,
}
impl Reservation {
    pub const fn key(self) -> AnnounceKey {
        self.key
    }
    pub const fn sequence(self) -> u64 {
        self.sequence
    }
    pub const fn channels(self) -> u64 {
        self.channels
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    manual: bool,
    automatic: bool,
    ready_at: MonotonicMillis,
    next_auto: Option<MonotonicMillis>,
}
impl Pending {
    const EMPTY: Self = Self {
        manual: false,
        automatic: false,
        ready_at: MonotonicMillis::new(0),
        next_auto: None,
    };
}

/// Volatile state belongs to the same exclusive owner as the durable storage.
/// Reconstruct only through `reload`: recreating it must not bypass cooldowns.
pub struct Runtime<const ENTRIES: usize> {
    slots: [Pending; ENTRIES],
    ready_at: MonotonicMillis,
    last_now: MonotonicMillis,
    last_wall: Option<WallMillis>,
    loaded: bool,
    poisoned: bool,
}
impl<const ENTRIES: usize> Runtime<ENTRIES> {
    pub const fn empty() -> Self {
        Self {
            slots: [Pending::EMPTY; ENTRIES],
            ready_at: MonotonicMillis::new(0),
            last_now: MonotonicMillis::new(0),
            last_wall: None,
            loaded: false,
            poisoned: false,
        }
    }
}

/// Borrowed controller: no allocator, executor, background task or wire format.
pub struct Scheduler<'a, const ENTRIES: usize, Store: Storage<ENTRIES>> {
    pub storage: &'a mut Store,
    pub snapshot: &'a mut Snapshot<ENTRIES>,
    pub scratch: &'a mut Snapshot<ENTRIES>,
    pub runtime: &'a mut Runtime<ENTRIES>,
}

impl<const ENTRIES: usize, Store: Storage<ENTRIES>> Scheduler<'_, ENTRIES, Store> {
    /// An unknown reboot interval always starts a fresh cooldown if any attempt
    /// has ever been reserved. Unfinished attempts are not replayed. Enabled
    /// automatic services coalesce into one startup batch each.
    pub fn reload(
        &mut self,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<(), Error<Store::Error>> {
        self.runtime.poisoned = true;
        validate_clock(now)?;
        self.storage.load(self.scratch).map_err(Error::Storage)?;
        self.scratch.validate()?;
        *self.snapshot = *self.scratch;
        let ready_at = if self.snapshot.last_sequence == 0 {
            now
        } else {
            now.saturating_add(COOLDOWN)
        };
        *self.runtime = Runtime::empty();
        self.runtime.loaded = true;
        self.runtime.ready_at = ready_at;
        self.runtime.last_now = now;
        self.runtime.last_wall = wall;
        for (slot, entry) in self
            .runtime
            .slots
            .iter_mut()
            .zip(self.snapshot.entries.iter())
        {
            slot.ready_at = ready_at;
            slot.automatic = entry.is_some_and(|value| {
                value.configuration.enabled && value.configuration.interval != Interval::Manual
            });
        }
        Ok(())
    }

    pub fn configure(
        &mut self,
        key: AnnounceKey,
        configuration: Configuration,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<(), Error<Store::Error>> {
        self.observe(now, wall)?;
        validate_configuration(key, configuration)?;
        let existing = self.find(key);
        let index = existing
            .or_else(|| self.snapshot.entries.iter().position(Option::is_none))
            .ok_or(Fault::Capacity)?;
        let prior = self.snapshot.entries[index];
        if prior.is_some_and(|entry| entry.configuration == configuration) {
            return Ok(());
        }
        *self.scratch = *self.snapshot;
        self.scratch.entries[index] = Some(Entry {
            key,
            configuration,
            last_attempt: prior.and_then(|entry| entry.last_attempt),
        });
        self.commit()?;
        let pending = &mut self.runtime.slots[index];
        if !configuration.enabled {
            pending.manual = false;
            pending.automatic = false;
            pending.next_auto = None;
        } else if prior.is_none_or(|entry| !entry.configuration.enabled) {
            pending.automatic = configuration.interval != Interval::Manual;
            pending.next_auto = None;
        } else if prior.is_some_and(|entry| entry.configuration.interval != configuration.interval)
        {
            // Changing the interval never announces at once or resets a spent
            // budget. A queued manual request stays queued.
            pending.automatic = false;
            pending.next_auto = next_periodic(now, configuration.interval, None);
        }
        Ok(())
    }

    pub fn request_manual(
        &mut self,
        key: AnnounceKey,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
    ) -> Result<ManualRequest, Error<Store::Error>> {
        self.observe(now, wall)?;
        let index = self.find(key).ok_or(Fault::UnknownKey)?;
        if !self.snapshot.entries[index].is_some_and(|entry| entry.configuration.enabled) {
            return Ok(ManualRequest::Disabled);
        }
        self.runtime.slots[index].manual = true;
        let ready_at = self
            .runtime
            .ready_at
            .max(self.runtime.slots[index].ready_at);
        Ok(if ready_at > now {
            ManualRequest::Throttled {
                retry_after: ready_at.saturating_since(now),
            }
        } else {
            ManualRequest::Queued
        })
    }

    /// Next useful scheduling observation. This is a timer hint, not admission:
    /// reserve_next still rechecks clocks, eligibility and durable reservation.
    pub fn next_ready_at(
        &self,
        now: MonotonicMillis,
    ) -> Result<Option<MonotonicMillis>, Error<Store::Error>> {
        self.check_loaded()?;
        Ok(self
            .snapshot
            .entries
            .iter()
            .zip(&self.runtime.slots)
            .filter_map(|(entry, pending)| {
                let entry = entry.as_ref()?;
                if !entry.configuration.enabled {
                    return None;
                }
                let due = if pending.manual || pending.automatic {
                    now
                } else {
                    pending.next_auto?
                };
                Some(due.max(self.runtime.ready_at).max(pending.ready_at))
            })
            .min())
    }

    /// Reserve at most one batch. The reservation exists only once it is
    /// durably stored.
    pub fn reserve_next(
        &mut self,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
        interface: InterfaceAvailability,
        jitter: Jitter,
    ) -> Result<Option<Reservation>, Error<Store::Error>> {
        self.reserve_next_matching(now, wall, interface, jitter, |_| true)
    }

    /// Skip temporarily unavailable application owners without spending their
    /// pending intent or a shared attempt. The caller predicate owns no storage.
    pub fn reserve_next_matching(
        &mut self,
        now: MonotonicMillis,
        wall: Option<WallMillis>,
        interface: InterfaceAvailability,
        jitter: Jitter,
        mut available: impl FnMut(AnnounceKey) -> bool,
    ) -> Result<Option<Reservation>, Error<Store::Error>> {
        self.observe(now, wall)?;
        for slot in &mut self.runtime.slots {
            if slot.next_auto.is_some_and(|due| due <= now) {
                slot.automatic = true;
            }
        }
        if interface == InterfaceAvailability::Unavailable || self.runtime.ready_at > now {
            return Ok(None);
        }
        let index = (0..ENTRIES)
            .map(|offset| (self.snapshot.cursor + offset) % ENTRIES)
            .find(|&index| {
                let slot = self.runtime.slots[index];
                self.snapshot.entries[index]
                    .is_some_and(|entry| entry.configuration.enabled && available(entry.key))
                    && (slot.manual || slot.automatic)
                    && slot.ready_at <= now
            });
        let Some(index) = index else { return Ok(None) };
        let entry = self.snapshot.entries[index].ok_or(Fault::InvalidSnapshot)?;
        let sequence = self
            .snapshot
            .last_sequence
            .checked_add(1)
            .ok_or(Fault::Exhausted)?;
        let reservation = Reservation {
            key: entry.key,
            sequence,
            channels: entry.configuration.channels,
        };
        *self.scratch = *self.snapshot;
        self.scratch.last_sequence = sequence;
        self.scratch.cursor = (index + 1) % ENTRIES;
        self.scratch.entries[index] = Some(Entry {
            last_attempt: Some(Attempt {
                sequence,
                wall,
                channels: reservation.channels,
                requested_mask: 0,
                failed_mask: 0,
                completed: false,
            }),
            ..entry
        });
        self.commit()?;
        let ready_at = now.saturating_add(COOLDOWN);
        self.runtime.ready_at = ready_at;
        self.runtime.slots[index] = Pending {
            manual: false,
            automatic: false,
            ready_at,
            next_auto: next_periodic(now, entry.configuration.interval, Some(jitter)),
        };
        Ok(Some(reservation))
    }

    /// Outcomes refer to host submission, never radio transmission. Preserve
    /// partial acceptance using disjoint masks covering the reserved batch.
    /// An uncertain crash before this write leaves an incomplete spent attempt.
    pub fn complete(
        &mut self,
        reservation: Reservation,
        requested_mask: u64,
        failed_mask: u64,
    ) -> Result<(), Error<Store::Error>> {
        self.check_loaded()?;
        if requested_mask & failed_mask != 0 || requested_mask | failed_mask != reservation.channels
        {
            return Err(Fault::InvalidOutcome.into());
        }
        let index = self.find(reservation.key).ok_or(Fault::StaleReservation)?;
        let mut entry = self.snapshot.entries[index].ok_or(Fault::StaleReservation)?;
        let mut attempt = entry.last_attempt.ok_or(Fault::StaleReservation)?;
        if attempt.sequence != reservation.sequence || attempt.channels != reservation.channels {
            return Err(Fault::StaleReservation.into());
        }
        if attempt.completed {
            return if attempt.requested_mask == requested_mask && attempt.failed_mask == failed_mask
            {
                Ok(())
            } else {
                Err(Fault::InvalidOutcome.into())
            };
        }
        attempt.completed = true;
        attempt.requested_mask = requested_mask;
        attempt.failed_mask = failed_mask;
        entry.last_attempt = Some(attempt);
        *self.scratch = *self.snapshot;
        self.scratch.entries[index] = Some(entry);
        self.commit()
    }

    fn find(&self, key: AnnounceKey) -> Option<usize> {
        self.snapshot
            .entries
            .iter()
            .position(|entry| entry.is_some_and(|value| value.key == key))
    }

    fn check_loaded(&self) -> Result<(), Fault> {
        if !self.runtime.loaded || self.runtime.poisoned {
            Err(Fault::ReloadRequired)
        } else {
            Ok(())
        }
    }

    fn observe(&mut self, now: MonotonicMillis, wall: Option<WallMillis>) -> Result<(), Fault> {
        self.check_loaded()?;
        validate_clock(now)?;
        let rollback = now < self.runtime.last_now
            || matches!((self.runtime.last_wall, wall), (Some(before), Some(after)) if after < before);
        if rollback {
            self.runtime.ready_at = now.saturating_add(COOLDOWN);
            for (pending, entry) in self
                .runtime
                .slots
                .iter_mut()
                .zip(self.snapshot.entries.iter())
            {
                pending.ready_at = self.runtime.ready_at;
                pending.next_auto =
                    entry.and_then(|value| next_periodic(now, value.configuration.interval, None));
            }
        }
        self.runtime.last_now = now;
        // A missing wall reading does not erase evidence of a rollback.
        if wall.is_some() {
            self.runtime.last_wall = wall;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), Error<Store::Error>> {
        self.scratch.revision = self
            .snapshot
            .revision
            .checked_add(1)
            .ok_or(Fault::Exhausted)?;
        self.scratch.validate()?;
        if let Err(error) = self
            .storage
            .compare_and_store(self.snapshot.revision, self.scratch)
        {
            self.runtime.poisoned = true;
            return Err(Error::Storage(error));
        }
        *self.snapshot = *self.scratch;
        Ok(())
    }
}

fn next_periodic(
    now: MonotonicMillis,
    interval: Interval,
    jitter: Option<Jitter>,
) -> Option<MonotonicMillis> {
    match interval {
        Interval::Manual => None,
        Interval::Every(period) => Some(now.saturating_add(match jitter {
            Some(jitter) => period.with_jitter(jitter),
            None => period,
        })),
    }
}

fn validate_clock(now: MonotonicMillis) -> Result<(), Fault> {
    // A saturated deadline would look immediately due at u64::MAX, so refuse
    // readings this close to overflow rather than bypass the budget.
    now.checked_add(Millis::new(
        MAX_INTERVAL.as_u64() + MAX_INTERVAL.as_u64() / 4,
    ))
    .map(|_| ())
    .ok_or(Fault::Exhausted)
}

fn validate_configuration(key: AnnounceKey, configuration: Configuration) -> Result<(), Fault> {
    let interval_valid = match configuration.interval {
        Interval::Manual => true,
        Interval::Every(period) => (COOLDOWN..=MAX_INTERVAL).contains(&period),
    };
    if key.identity.incarnation == [0; 16]
        || key.identity.sequence == 0
        || configuration.channels == 0
        || !interval_valid
    {
        return Err(Fault::InvalidConfiguration);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
