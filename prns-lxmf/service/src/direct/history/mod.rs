//! Retained messages with separate inbound, unverified and outbound quotas.

use std::collections::{BTreeMap, VecDeque};
use std::vec::Vec;

use prns_lxmf_wire::{LxmfMessageId, WIRE_HEADER_LENGTH};

use personal_rns::wire::DestinationHash;

use super::limits::{content_bytes, record_bytes, HistoryLimits};
use crate::health::InboundRejection;
use crate::record::{
    DirectSendFailure, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection, LxmfMessage,
    LxmfTimestamp, LxmfVerification,
};

/// Result of [`crate::DirectLxmfService::delete_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMessageOutcome {
    /// The record is gone.
    Deleted,
    /// No record has this ID.
    NotFound,
    /// The message is queued or being sent; it can be deleted once it settles
    /// or, in a mailbox, once it is cancelled.
    Sending,
}

/// A message before admission gives it an ID and a delivery state.
pub(crate) struct MessageContent {
    pub(crate) message_id: LxmfMessageId,
    pub(crate) source: DestinationHash,
    pub(crate) destination: DestinationHash,
    pub(crate) timestamp: LxmfTimestamp,
    pub(crate) title: Vec<u8>,
    pub(crate) content: Vec<u8>,
    pub(crate) exact_wire: Vec<u8>,
}

impl MessageContent {
    fn into_record(self, local_record_id: LocalRecordId, delivery: LxmfDelivery) -> LxmfMessage {
        LxmfMessage {
            local_record_id,
            message_id: self.message_id,
            source: self.source,
            destination: self.destination,
            timestamp: self.timestamp,
            title: self.title,
            content: self.content,
            exact_wire: self.exact_wire,
            delivery,
        }
    }

    fn retained_bytes(&self) -> usize {
        content_bytes(&self.title, &self.content, &self.exact_wire)
    }
}

pub(crate) enum InboundAdmission {
    Admitted,
    Duplicate,
    VerifiedReplacement,
    Rejected(InboundRejection),
}

pub(crate) enum OutboundAdmission {
    Admitted(LocalRecordId),
    HistoryFull,
}

#[derive(Default)]
struct Counts {
    outbound: usize,
    inbound: usize,
    unverified: usize,
}

pub(crate) struct History {
    limits: HistoryLimits,
    records: BTreeMap<LocalRecordId, LxmfMessage>,
    inbound_ids: BTreeMap<LxmfMessageId, LocalRecordId>,
    deleted_inbound_ids: VecDeque<LxmfMessageId>,
    next_record_id: u64,
    counts: Counts,
    retained_bytes: usize,
}

impl History {
    pub(crate) fn new(limits: HistoryLimits) -> Self {
        Self {
            limits,
            records: BTreeMap::new(),
            inbound_ids: BTreeMap::new(),
            deleted_inbound_ids: VecDeque::new(),
            next_record_id: 0,
            counts: Counts::default(),
            retained_bytes: 0,
        }
    }

    pub(crate) fn messages(&self) -> Vec<LxmfMessage> {
        self.records.values().cloned().collect()
    }

    pub(crate) fn admit_outbound(&mut self, message: MessageContent) -> OutboundAdmission {
        if self.counts.outbound >= self.limits.max_outbound_messages {
            return OutboundAdmission::HistoryFull;
        }
        let Some(retained_bytes) = self.bytes_after_adding(&message) else {
            return OutboundAdmission::HistoryFull;
        };
        let id = self.allocate_id();
        self.records
            .insert(id, message.into_record(id, LxmfDelivery::Sending));
        self.counts.outbound += 1;
        self.retained_bytes = retained_bytes;
        OutboundAdmission::Admitted(id)
    }

    pub(crate) fn admit_inbound(
        &mut self,
        message: MessageContent,
        receipt: InboundReceipt,
    ) -> InboundAdmission {
        if let Some(existing) = self.inbound_ids.get(&message.message_id).copied() {
            return self.replace_unverified(existing, message, receipt);
        }
        if self.deleted_inbound_ids.contains(&message.message_id) {
            return InboundAdmission::Duplicate;
        }
        if self.counts.inbound >= self.limits.max_inbound_messages {
            return InboundAdmission::Rejected(InboundRejection::InboundHistoryFull);
        }
        let unverified = receipt.verification == LxmfVerification::SourceUnknown;
        if unverified && self.counts.unverified >= self.limits.max_unverified_inbound_messages {
            return InboundAdmission::Rejected(InboundRejection::UnverifiedHistoryFull);
        }
        let Some(retained_bytes) = self.bytes_after_adding(&message) else {
            return InboundAdmission::Rejected(InboundRejection::RetainedBytesFull);
        };
        let id = self.allocate_id();
        self.inbound_ids.insert(message.message_id, id);
        self.records
            .insert(id, message.into_record(id, LxmfDelivery::Received(receipt)));
        self.counts.inbound += 1;
        if unverified {
            self.counts.unverified += 1;
        }
        self.retained_bytes = retained_bytes;
        InboundAdmission::Admitted
    }

    fn replace_unverified(
        &mut self,
        existing: LocalRecordId,
        message: MessageContent,
        receipt: InboundReceipt,
    ) -> InboundAdmission {
        let Some(record) = self.records.get_mut(&existing) else {
            return InboundAdmission::Duplicate;
        };
        let LxmfDelivery::Received(current) = record.delivery else {
            return InboundAdmission::Duplicate;
        };
        let replaces = current.verification == LxmfVerification::SourceUnknown
            && receipt.verification == LxmfVerification::Verified
            && record.exact_wire.get(WIRE_HEADER_LENGTH..)
                == message.exact_wire.get(WIRE_HEADER_LENGTH..)
            && record.source == message.source;
        if !replaces {
            return InboundAdmission::Duplicate;
        }
        let retained_bytes = self
            .retained_bytes
            .saturating_sub(record.exact_wire.len())
            .saturating_add(message.exact_wire.len());
        if retained_bytes > self.limits.max_retained_bytes {
            return InboundAdmission::Rejected(InboundRejection::RetainedBytesFull);
        }
        record.exact_wire = message.exact_wire;
        record.delivery = LxmfDelivery::Received(InboundReceipt {
            verification: LxmfVerification::Verified,
            ..current
        });
        self.retained_bytes = retained_bytes;
        self.counts.unverified = self.counts.unverified.saturating_sub(1);
        InboundAdmission::VerifiedReplacement
    }

    pub(crate) fn settle(&mut self, id: LocalRecordId, delivery: LxmfDelivery) {
        if let Some(record) = self.records.get_mut(&id) {
            record.delivery = delivery;
        }
    }

    pub(crate) fn fail_sending(&mut self, failure: DirectSendFailure) -> usize {
        let mut failed = 0;
        for record in self.records.values_mut() {
            if record.delivery == LxmfDelivery::Sending {
                record.delivery = LxmfDelivery::Failed(failure);
                failed += 1;
            }
        }
        failed
    }

    pub(crate) fn delete(&mut self, id: LocalRecordId) -> DeleteMessageOutcome {
        match self.records.get(&id).map(|record| record.delivery) {
            None => DeleteMessageOutcome::NotFound,
            Some(LxmfDelivery::Queued | LxmfDelivery::Sending) => DeleteMessageOutcome::Sending,
            Some(
                LxmfDelivery::Received(_)
                | LxmfDelivery::Delivered
                | LxmfDelivery::Failed(_)
                | LxmfDelivery::Cancelled,
            ) => {
                self.remove(id);
                DeleteMessageOutcome::Deleted
            }
        }
    }

    /// Delete the oldest settled records of `direction` until at most `keep` remain.
    pub(crate) fn prune(&mut self, direction: LxmfDirection, keep: usize) -> usize {
        let retained = match direction {
            LxmfDirection::Inbound => self.counts.inbound,
            LxmfDirection::Outbound => self.counts.outbound,
        };
        let excess = retained.saturating_sub(keep);
        let oldest: Vec<LocalRecordId> = self
            .records
            .values()
            .filter(|record| record.direction() == direction)
            .filter(|record| record.delivery != LxmfDelivery::Sending)
            .map(|record| record.local_record_id)
            .take(excess)
            .collect();
        for id in &oldest {
            self.remove(*id);
        }
        oldest.len()
    }

    fn remove(&mut self, id: LocalRecordId) {
        let Some(record) = self.records.remove(&id) else {
            return;
        };
        self.retained_bytes = self.retained_bytes.saturating_sub(record_bytes(&record));
        match record.delivery {
            LxmfDelivery::Received(receipt) => {
                self.counts.inbound = self.counts.inbound.saturating_sub(1);
                if receipt.verification == LxmfVerification::SourceUnknown {
                    self.counts.unverified = self.counts.unverified.saturating_sub(1);
                }
                self.inbound_ids.remove(&record.message_id);
                self.remember_deleted(record.message_id);
            }
            LxmfDelivery::Queued
            | LxmfDelivery::Sending
            | LxmfDelivery::Delivered
            | LxmfDelivery::Failed(_)
            | LxmfDelivery::Cancelled => {
                self.counts.outbound = self.counts.outbound.saturating_sub(1);
            }
        }
    }

    fn remember_deleted(&mut self, message_id: LxmfMessageId) {
        if self.deleted_inbound_ids.len() >= self.limits.max_inbound_messages {
            self.deleted_inbound_ids.pop_front();
        }
        self.deleted_inbound_ids.push_back(message_id);
    }

    fn allocate_id(&mut self) -> LocalRecordId {
        self.next_record_id = self.next_record_id.saturating_add(1);
        LocalRecordId::new(self.next_record_id)
    }

    fn bytes_after_adding(&self, message: &MessageContent) -> Option<usize> {
        self.retained_bytes
            .checked_add(message.retained_bytes())
            .filter(|bytes| *bytes <= self.limits.max_retained_bytes)
    }
}

#[cfg(test)]
mod tests;
