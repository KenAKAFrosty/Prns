/// Local admission and persistence limits. Upstream MLS may allocate and derive
/// keys before an expanded snapshot is checked against its storage limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_members: usize,
    pub max_groups: usize,
    pub max_wire_bytes: usize,
    pub max_plaintext_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub max_key_packages: usize,
    /// Prior epochs kept to decrypt late messages after an Add. A Remove
    /// purges them all.
    pub max_retained_epochs: usize,
    /// A retained prior epoch is dropped this long after it ended.
    pub max_retained_epoch_secs: u64,
    pub max_pending_proposals: usize,
    pub max_pending_outputs: usize,
}

/// Nine bounds and the retained epoch age, each a big-endian `u64`.
pub(crate) const STORED_LIMITS_BYTES: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Limit {
    #[error("MLS limits are invalid")]
    Configuration,
    #[error("MLS member limit exceeded")]
    Members,
    #[error("MLS group limit exceeded")]
    Groups,
    #[error("MLS wire size limit exceeded")]
    WireBytes,
    #[error("MLS plaintext size limit exceeded")]
    PlaintextBytes,
    #[error("MLS group state size limit exceeded")]
    SnapshotBytes,
    #[error("MLS key package limit exceeded")]
    KeyPackages,
    #[error("MLS retained epoch limit exceeded")]
    RetainedEpochs,
    #[error("MLS proposal limit exceeded")]
    Proposals,
    #[error("MLS pending output limit exceeded")]
    PendingOutputs,
    #[error("MLS allocation failed")]
    Allocation,
}

impl Limits {
    pub fn validate(&self) -> Result<(), Limit> {
        if self.max_members == 0
            || self.max_members >= u32::MAX as usize
            || self.max_groups == 0
            || self.max_key_packages == 0
            || self.max_wire_bytes == 0
            || self.max_plaintext_bytes == 0
            || self.max_snapshot_bytes == 0
            || self.max_pending_outputs == 0
            || self.max_pending_proposals == 0
            || self.max_plaintext_bytes > self.max_wire_bytes
            || self.fields().iter().any(|n| *n > u32::MAX as usize)
        {
            return Err(Limit::Configuration);
        }
        Ok(())
    }

    /// Every bound that stored state was admitted under, with the limit it
    /// reports. A reopen may raise these and never lower them: stored groups,
    /// key packages, outputs, proposals and epochs could exceed a lower one.
    /// `max_retained_epoch_secs` only shortens or lengthens a lazy expiry, so
    /// it may move either way.
    fn bounds(&self) -> [(Limit, u64); 9] {
        [
            (Limit::Members, self.max_members as u64),
            (Limit::Groups, self.max_groups as u64),
            (Limit::WireBytes, self.max_wire_bytes as u64),
            (Limit::PlaintextBytes, self.max_plaintext_bytes as u64),
            (Limit::SnapshotBytes, self.max_snapshot_bytes as u64),
            (Limit::KeyPackages, self.max_key_packages as u64),
            (Limit::RetainedEpochs, self.max_retained_epochs as u64),
            (Limit::Proposals, self.max_pending_proposals as u64),
            (Limit::PendingOutputs, self.max_pending_outputs as u64),
        ]
    }

    pub(crate) fn encode(&self) -> [u8; STORED_LIMITS_BYTES] {
        let mut bytes = [0; STORED_LIMITS_BYTES];
        let values = self
            .bounds()
            .map(|(_, value)| value)
            .into_iter()
            .chain([self.max_retained_epoch_secs]);
        for (chunk, value) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(values) {
            *chunk = value.to_be_bytes();
        }
        bytes
    }

    /// The first bound that `stored` holds higher than these limits.
    pub(crate) fn reduced_from(&self, stored: &[u8; STORED_LIMITS_BYTES]) -> Option<Limit> {
        self.bounds()
            .into_iter()
            .zip(stored.as_chunks::<8>().0)
            .find_map(|((limit, value), stored)| {
                (value < u64::from_be_bytes(*stored)).then_some(limit)
            })
    }

    pub(crate) fn fields(&self) -> [usize; 9] {
        [
            self.max_members,
            self.max_groups,
            self.max_wire_bytes,
            self.max_plaintext_bytes,
            self.max_snapshot_bytes,
            self.max_key_packages,
            self.max_retained_epochs,
            self.max_pending_proposals,
            self.max_pending_outputs,
        ]
    }
}
