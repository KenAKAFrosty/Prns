use super::*;

impl LocalGroups {
    /// Check at most one interrupted carrier effect per call, including while
    /// the owner is closing. This never admits new work.
    pub(crate) fn poll_recovery(
        &mut self,
        context: &mut Context<'_>,
        authority: &mut dyn owned::RecoveryAdmission,
    ) {
        let count = self.entries.len();
        if count == 0 {
            return;
        }
        let Some(index) = (0..count)
            .map(|offset| (self.next_recovery + offset) % count)
            .find(|&index| {
                self.entries[index].carrier.is_some()
                    || self.entries[index].attachment.pending_carrier().is_some()
            })
        else {
            return;
        };
        self.next_recovery = (index + 1) % count;
        let entry = &mut self.entries[index];
        let result: Result<bool, SchemaError> =
            self.stores.with_existing(entry.identity, |database| {
                // Both halves must exist. A missing record never proves that the
                // original permit settled.
                if entry.carrier.is_none() || entry.attachment.pending_carrier().is_none() {
                    return Err(SchemaError::Group(groups::Error::Configuration));
                }
                entry
                    .attachment
                    .recover_carrier(
                        database,
                        &mut admission::RecoveryGate {
                            identity: entry.identity,
                            admission: authority,
                            pending: &mut entry.carrier,
                        },
                    )
                    .map_err(SchemaError::Group)
            });
        match result {
            Ok(true) => {
                entry.dirty = true;
                entry.failure = None;
                // Read the changed state, and give another pending identity
                // its turn before the lifecycle releases anything.
                context.waker().wake_by_ref();
            }
            Ok(false) => (),
            Err(error) => {
                // Keep the permit and key, and expose the failure. The next
                // owner wake retries; this never spins on I/O.
                entry.failure = Some(Arc::new(error));
            }
        }
    }
}
