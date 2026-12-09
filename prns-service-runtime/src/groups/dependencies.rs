use super::*;

/// Namespaces read per dependency scan step.
const SCAN_STEP_NAMESPACES: usize = 4;

fn read_stamp(
    database: &redb::Database,
) -> Result<prns_groups_store_redb::change::Stamp, SchemaError> {
    prns_groups_store_redb::change::read(database)
        .map_err(|error| SchemaError::Group(groups::Error::Storage(error)))?
        .ok_or(SchemaError::Group(groups::Error::NotProvisioned))
}

/// Where one bounded step left an identity's dependency scan.
enum ScanStep {
    /// The dependencies match the store's change stamp.
    Current,
    /// Pages remain.
    Partial,
    /// A write moved the stamp during the scan, which starts again.
    Restarted,
}

/// Advance one identity's dependency scan by one bounded page. The durable
/// change stamp detects writes that happened during the scan. A failure is
/// kept on the entry, and the result is None.
fn scan_step(stores: &mut Stores, entry: &mut Entry) -> Option<ScanStep> {
    let result: Result<ScanStep, SchemaError> = stores.with_existing(entry.identity, |database| {
        let stamp = read_stamp(database)?;
        if entry
            .dependencies
            .as_ref()
            .is_some_and(|value| value.stamp == stamp)
        {
            entry.dirty = false;
            return Ok(ScanStep::Current);
        }
        entry.dependencies = None;
        let mut manager = groups::GroupManager::open_attached(database, &mut entry.attachment)
            .map_err(SchemaError::Group)?;
        let scan = match entry.scan.take() {
            Some(scan) => scan,
            None => manager
                .begin_dependency_scan()
                .map_err(SchemaError::Group)?,
        };
        let scan = entry.scan.insert(scan);
        match manager.advance_dependency_scan(scan, SCAN_STEP_NAMESPACES) {
            Ok(Some(value)) => {
                entry.dependencies = Some(value);
                entry.scan = None;
                entry.dirty = false;
                Ok(ScanStep::Current)
            }
            Ok(None) => Ok(ScanStep::Partial),
            Err(groups::Error::Busy) => {
                entry.scan = None;
                Ok(ScanStep::Restarted)
            }
            Err(error) => Err(SchemaError::Group(error)),
        }
    });
    match result {
        Ok(step) => Some(step),
        Err(error) => {
            entry.scan = None;
            entry.dependencies = None;
            entry.failure = Some(Arc::new(error));
            None
        }
    }
}

impl LocalGroups {
    /// Advance the next stale identity's dependency scan by one page.
    pub(crate) fn poll_observations(&mut self, context: &mut Context<'_>) {
        let count = self.entries.len();
        if count == 0 {
            return;
        }
        let Some(index) = (0..count)
            .map(|offset| (self.next_scan + offset) % count)
            .find(|&index| self.entries[index].dirty && self.entries[index].failure.is_none())
        else {
            return;
        };
        self.next_scan = (index + 1) % count;
        scan_step(&mut self.stores, &mut self.entries[index]);
        if self
            .entries
            .iter()
            .any(|entry| entry.dirty && entry.failure.is_none())
        {
            context.waker().wake_by_ref();
        }
    }

    /// The dependency report `prepare` asks for. The identity runtime asks
    /// for it synchronously and has no pending result, so a stale report is
    /// read to the end in this worker turn instead of refused.
    pub(super) fn current_dependency(
        &mut self,
        identity: core::IdentityReference,
    ) -> Result<core::ServiceDependency, LocalGroupsError> {
        match self.dependency(identity) {
            Err(LocalGroupsError::Observing) => {
                if let Some(entry) = self
                    .entries
                    .iter_mut()
                    .find(|entry| entry.identity == identity)
                {
                    // Only this thread writes the store, so the scan cannot
                    // restart here; if it does, the report is refused.
                    while let Some(ScanStep::Partial) = scan_step(&mut self.stores, entry) {}
                }
                self.dependency(identity)
            }
            result => result,
        }
    }

    pub(crate) fn dependency(
        &mut self,
        identity: core::IdentityReference,
    ) -> Result<core::ServiceDependency, LocalGroupsError> {
        self.attach(identity)?;
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity == identity)
            .ok_or(LocalGroupsError::Capacity)?;
        if let Some(error) = entry.failure.take() {
            // A fresh query retries a failed read. Report the original failure
            // instead of an empty result.
            entry.dirty = true;
            self.wake.wake_by_ref();
            return Err(LocalGroupsError::Observation(error));
        }
        let current = self.stores.with_existing(identity, read_stamp)?;
        let Some(facts) = entry
            .dependencies
            .as_ref()
            .filter(|value| value.stamp == current)
        else {
            entry.dirty = true;
            self.wake.wake_by_ref();
            return Err(LocalGroupsError::Observing);
        };
        let pending_messages = u32::try_from(
            facts
                .pending_publication_targets
                .checked_add(facts.pending_receipts)
                .ok_or(LocalGroupsError::Capacity)?,
        )
        .map_err(|_| LocalGroupsError::Capacity)?;
        let unsettled_control = [
            facts.pending_enrollment,
            facts.pending_departures,
            facts.pending_terminal_notices,
            facts.pending_local_purges,
        ]
        .into_iter()
        .try_fold(0u64, |sum, value| sum.checked_add(value))
        .ok_or(LocalGroupsError::Capacity)?;
        Ok(core::ServiceDependency {
            service: GROUP_SERVICE,
            revision: facts.stamp.revision,
            pending_messages,
            unsettled_control: u32::try_from(unsettled_control)
                .map_err(|_| LocalGroupsError::Capacity)?,
            // Every active membership has protocol obligations, including a
            // member who is not the owner. Archives and fences do not.
            authority_count: u32::try_from(facts.active_memberships)
                .map_err(|_| LocalGroupsError::Capacity)?,
            recovery_pending: facts.incomplete_setup != 0 || facts.unresolved_operations != 0,
            quiescence_supported: true,
        })
    }

    pub(crate) fn quiesce(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<runtime::Progress<runtime::Evidence<runtime::QuiescedService>>, LocalGroupsError>
    {
        let identity = reference(scope.identity);
        let dependency = match self.dependency(identity) {
            Ok(value) => value,
            Err(LocalGroupsError::Observing) => return Ok(runtime::Progress::Pending),
            Err(error) => return Err(error),
        };
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.identity == identity)
            .ok_or(LocalGroupsError::Capacity)?;
        entry.quiesced = Some(scope.owner);
        // The local attachment registers no host resources and holds no key
        // uses of its own. Durable obligations above stay visible and can still
        // block retirement or removal.
        Ok(runtime::Progress::Complete(runtime::Evidence {
            scope,
            value: runtime::QuiescedService {
                evidence: runtime::QuiescenceEvidence::COMPLETE,
                dependencies: dependency,
            },
        }))
    }

    pub(crate) fn released_dependency(
        &mut self,
        scope: runtime::Scope,
    ) -> Result<Option<core::ServiceDependency>, LocalGroupsError> {
        let identity = reference(scope.identity);
        if self
            .entries
            .iter()
            .any(|entry| entry.identity == identity && entry.quiesced == Some(scope.owner))
        {
            self.dependency(identity).map(Some)
        } else {
            Ok(None)
        }
    }
}
