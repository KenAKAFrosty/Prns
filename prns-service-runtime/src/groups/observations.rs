//! Sync progress of the runner currently attached for each identity.
use super::{core, groups, runtime, LocalGroupsError};
use crate::MAX_IDENTITIES;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

struct Entry {
    identity: core::IdentityReference,
    owner: runtime::OwnerToken,
    source: groups::SyncProgressSource,
}

pub(super) struct Registry {
    entries: Mutex<Vec<Entry>>,
}
impl Registry {
    pub(super) fn new() -> Result<Self, LocalGroupsError> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(MAX_IDENTITIES)
            .map_err(|_| LocalGroupsError::Allocation)?;
        Ok(Self {
            entries: Mutex::new(entries),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn snapshot(
        &self,
        identity: core::IdentityReference,
        group: prns_groups_store::GroupId,
    ) -> groups::GroupSyncProgress {
        let source = self
            .lock()
            .iter()
            .find(|entry| entry.identity == identity)
            .map(|entry| entry.source.clone());
        match source {
            Some(source) => source.snapshot(group),
            None => groups::GroupSyncProgress {
                runner: groups::RunnerState::Stopped,
                coverage: groups::PeerCoverage::Partial,
                control: None,
                peers: Vec::new(),
            },
        }
    }

    pub(super) fn register(
        self: &Arc<Self>,
        identity: core::IdentityReference,
        owner: runtime::OwnerToken,
        source: groups::SyncProgressSource,
    ) -> Result<Registration, groups::Error> {
        let mut entries = self.lock();
        if entries.len() == MAX_IDENTITIES
            || entries
                .iter()
                .any(|entry| entry.identity == identity || entry.owner == owner)
        {
            return Err(groups::Error::Configuration);
        }
        entries.push(Entry {
            identity,
            owner,
            source,
        });
        Ok(Registration {
            registry: self.clone(),
            identity,
            owner,
        })
    }
}

/// Held by the runner task, including while it starts and unwinds. Public
/// clients and unknown identities never create entries.
pub(crate) struct Registration {
    registry: Arc<Registry>,
    identity: core::IdentityReference,
    owner: runtime::OwnerToken,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.registry
            .lock()
            .retain(|entry| entry.identity != self.identity || entry.owner != self.owner);
    }
}
