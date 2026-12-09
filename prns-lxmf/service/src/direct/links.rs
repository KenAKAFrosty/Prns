//! One reusable Link per recipient, closed after an idle timeout.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as SlotsMutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::vec::Vec;

use personal_rns::routing::links::LinkId;
use personal_rns::wire::DestinationHash;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

type DestinationKey = [u8; prns_lxmf_wire::DESTINATION_HASH_LENGTH];

struct PooledLink {
    link: LinkId,
    last_used: Instant,
}

/// The Link slot of one recipient. Holding its guard serializes sends to that recipient.
#[derive(Default)]
pub(crate) struct LinkSlot {
    open: Option<PooledLink>,
}

impl LinkSlot {
    pub(crate) fn link(&self) -> Option<LinkId> {
        self.open.as_ref().map(|open| open.link)
    }

    pub(crate) fn store(&mut self, link: LinkId) {
        self.open = Some(PooledLink {
            link,
            last_used: Instant::now(),
        });
    }

    pub(crate) fn touch(&mut self) {
        if let Some(open) = &mut self.open {
            open.last_used = Instant::now();
        }
    }

    pub(crate) fn take(&mut self) -> Option<LinkId> {
        self.open.take().map(|open| open.link)
    }
}

pub(crate) enum LinkCapacity {
    Available,
    /// Close this idle Link first; its slot has been emptied.
    Evict(LinkId),
    Exhausted,
}

#[derive(Default)]
pub(crate) struct LinkPool {
    slots: SlotsMutex<BTreeMap<DestinationKey, Arc<Mutex<LinkSlot>>>>,
}

impl LinkPool {
    fn slots(&self) -> MutexGuard<'_, BTreeMap<DestinationKey, Arc<Mutex<LinkSlot>>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) async fn lock(&self, destination: DestinationHash) -> OwnedMutexGuard<LinkSlot> {
        let slot = Arc::clone(self.slots().entry(*destination.as_bytes()).or_default());
        slot.lock_owned().await
    }

    /// Make room for one more open Link, evicting the least recently used idle one.
    pub(crate) fn reserve(
        &self,
        requester: DestinationHash,
        max_open_links: usize,
    ) -> LinkCapacity {
        let slots = self.slots();
        let mut open = 0_usize;
        let mut idle: Option<(Instant, OwnedMutexGuard<LinkSlot>)> = None;
        for (destination, slot) in slots.iter() {
            if destination == requester.as_bytes() {
                continue;
            }
            let Ok(guard) = Arc::clone(slot).try_lock_owned() else {
                open += 1;
                continue;
            };
            let Some(last_used) = guard.open.as_ref().map(|pooled| pooled.last_used) else {
                continue;
            };
            open += 1;
            if idle.as_ref().is_none_or(|(oldest, _)| last_used < *oldest) {
                idle = Some((last_used, guard));
            }
        }
        if open < max_open_links {
            return LinkCapacity::Available;
        }
        match idle.and_then(|(_, mut guard)| guard.take()) {
            Some(link) => LinkCapacity::Evict(link),
            None => LinkCapacity::Exhausted,
        }
    }

    /// Take every Link idle for at least `idle_timeout`, and forget empty slots.
    pub(crate) fn take_idle(&self, idle_timeout: Duration) -> Vec<LinkId> {
        let now = Instant::now();
        self.take_where(|pooled| now.saturating_duration_since(pooled.last_used) >= idle_timeout)
    }

    /// Take every Link not in use.
    pub(crate) fn take_all(&self) -> Vec<LinkId> {
        self.take_where(|_| true)
    }

    fn take_where(&self, mut expired: impl FnMut(&PooledLink) -> bool) -> Vec<LinkId> {
        let mut slots = self.slots();
        let mut taken = Vec::new();
        slots.retain(|_, slot| {
            let Ok(mut guard) = Arc::clone(slot).try_lock_owned() else {
                return true;
            };
            if guard.open.as_ref().is_some_and(&mut expired) {
                taken.extend(guard.take());
            }
            guard.open.is_some() || Arc::strong_count(slot) > 2
        });
        taken
    }
}
