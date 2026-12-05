//! Record quotas chosen when a mailbox is created.

/// Quotas stored in the mailbox when it is created. Reopening uses the stored
/// values. Inbound and outbound records have separate quotas, so peers cannot
/// fill the space for messages this node sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxLimits {
    /// Messages this node sent, in every state.
    pub max_outbound_records: u64,
    /// Received messages, verified or not.
    pub max_inbound_records: u64,
    /// Received messages whose sender's key was unknown. At most `max_inbound_records`.
    pub max_unverified_inbound_records: u64,
    /// Most messages one list or replay request returns.
    pub max_page_rows: u32,
}

/// A [`MailboxLimits`] field that must not be zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxLimit {
    MaxOutboundRecords,
    MaxInboundRecords,
    MaxUnverifiedInboundRecords,
    MaxPageRows,
}

/// Why a [`MailboxLimits`] value was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MailboxLimitsError {
    #[error("{0:?} must not be zero")]
    Zero(MailboxLimit),
    #[error("max_unverified_inbound_records exceeds max_inbound_records")]
    UnverifiedExceedsInbound,
}

impl MailboxLimits {
    /// Check that every quota is usable.
    pub fn validate(self) -> Result<(), MailboxLimitsError> {
        let nonzero = [
            (self.max_outbound_records, MailboxLimit::MaxOutboundRecords),
            (self.max_inbound_records, MailboxLimit::MaxInboundRecords),
            (
                self.max_unverified_inbound_records,
                MailboxLimit::MaxUnverifiedInboundRecords,
            ),
            (u64::from(self.max_page_rows), MailboxLimit::MaxPageRows),
        ];
        if let Some((_, limit)) = nonzero.iter().find(|(value, _)| *value == 0) {
            return Err(MailboxLimitsError::Zero(*limit));
        }
        if self.max_unverified_inbound_records > self.max_inbound_records {
            return Err(MailboxLimitsError::UnverifiedExceedsInbound);
        }
        Ok(())
    }
}
