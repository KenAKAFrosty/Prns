//! Mailbox format 1: tables, metadata and the binary record layout.
//!
//! Every table name ends in `_v1`:
//!
//! - `prns_lxmf_meta_v1`: the format number, the [`MailboxLimits`] and the
//!   counters, keyed by [`MetaKey`].
//! - `prns_lxmf_records_v1`: record ID to [`RECORD_METADATA_BYTES`] of metadata
//!   followed by the exact LXMF wire. Title, content, addresses, timestamp and
//!   message ID are read from the wire, not stored again.
//! - `prns_lxmf_inbound_ids_v1`: message ID to record ID for every received
//!   message, kept or deleted.
//! - `prns_lxmf_deleted_inbound_v1`: record ID to message ID of deleted received
//!   messages, oldest first, at most `max_inbound_records` of them.
//! - `prns_lxmf_queued_v1`: IDs of records waiting to be sent.
//!
//! Metadata layout, by state tag in byte 0:
//!
//! | Tag | State | Byte 1 | Byte 2 | Bytes 4..12 |
//! | --- | --- | --- | --- | --- |
//! | 1 | Received | verification | carrier | interface ID |
//! | 2 | Queued | 0 | 0 | attempt generation |
//! | 3 | Delivered | 0 | 0 | attempt generation |
//! | 4 | Failed | failure | 0 | attempt generation |
//! | 5 | Cancelled | 0 | 0 | attempt generation |
//!
//! Byte 3 is zero. Integers are big-endian.

use std::vec::Vec;

use personal_rns::interfaces::InterfaceId;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{LxmfMessageId, MessageView};
use redb::{ReadableTable, TableDefinition};

use super::error::{MailboxCorruption, MailboxFailure};
use super::limits::MailboxLimits;
use crate::direct::WIRE_LIMITS;
use crate::record::{
    DirectSendFailure, InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection,
    LxmfMessage, LxmfTimestamp, LxmfVerification,
};

/// The only mailbox format this crate reads and writes.
pub const MAILBOX_FORMAT: u64 = 1;

const META_NAME: &str = "prns_lxmf_meta_v1";
const RECORDS_NAME: &str = "prns_lxmf_records_v1";
const INBOUND_IDS_NAME: &str = "prns_lxmf_inbound_ids_v1";
const DELETED_INBOUND_NAME: &str = "prns_lxmf_deleted_inbound_v1";
const QUEUED_NAME: &str = "prns_lxmf_queued_v1";

/// Every mailbox table, so the store can tell a fresh database from one
/// already holding a mailbox.
pub(crate) const TABLE_NAMES: [&str; 5] = [
    META_NAME,
    RECORDS_NAME,
    INBOUND_IDS_NAME,
    DELETED_INBOUND_NAME,
    QUEUED_NAME,
];

pub(crate) const META: TableDefinition<&str, u64> = TableDefinition::new(META_NAME);
pub(crate) const RECORDS: TableDefinition<u64, &[u8]> = TableDefinition::new(RECORDS_NAME);
pub(crate) const INBOUND_IDS: TableDefinition<&[u8; 32], u64> =
    TableDefinition::new(INBOUND_IDS_NAME);
pub(crate) const DELETED_INBOUND: TableDefinition<u64, &[u8; 32]> =
    TableDefinition::new(DELETED_INBOUND_NAME);
pub(crate) const QUEUED: TableDefinition<u64, ()> = TableDefinition::new(QUEUED_NAME);

/// Bytes of metadata before the wire in every record.
pub const RECORD_METADATA_BYTES: usize = 12;

const TAG_RECEIVED: u8 = 1;
const TAG_QUEUED: u8 = 2;
const TAG_DELIVERED: u8 = 3;
const TAG_FAILED: u8 = 4;
const TAG_CANCELLED: u8 = 5;

/// A key in `prns_lxmf_meta_v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaKey {
    Format,
    MaxOutboundRecords,
    MaxInboundRecords,
    MaxUnverifiedInboundRecords,
    MaxPageRows,
    NextRecordId,
    OutboundRecords,
    InboundRecords,
    UnverifiedInboundRecords,
    DeletedInboundIds,
}

impl MetaKey {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Format => "format",
            Self::MaxOutboundRecords => "max_outbound_records",
            Self::MaxInboundRecords => "max_inbound_records",
            Self::MaxUnverifiedInboundRecords => "max_unverified_inbound_records",
            Self::MaxPageRows => "max_page_rows",
            Self::NextRecordId => "next_record_id",
            Self::OutboundRecords => "outbound_records",
            Self::InboundRecords => "inbound_records",
            Self::UnverifiedInboundRecords => "unverified_inbound_records",
            Self::DeletedInboundIds => "deleted_inbound_ids",
        }
    }
}

/// Limits and counters, read at the start of every transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) limits: MailboxLimits,
    pub(crate) next_record_id: u64,
    pub(crate) outbound: u64,
    pub(crate) inbound: u64,
    pub(crate) unverified: u64,
    pub(crate) deleted_inbound_ids: u64,
}

impl Header {
    pub(crate) const fn new(limits: MailboxLimits) -> Self {
        Self {
            limits,
            next_record_id: 1,
            outbound: 0,
            inbound: 0,
            unverified: 0,
            deleted_inbound_ids: 0,
        }
    }

    pub(crate) fn read(
        meta: &impl ReadableTable<&'static str, u64>,
    ) -> Result<Self, MailboxFailure> {
        let read = |key: MetaKey| -> Result<u64, MailboxFailure> {
            meta.get(key.name())?
                .map(|value| value.value())
                .ok_or(MailboxFailure::Corrupt(MailboxCorruption::MissingMetadata(
                    key,
                )))
        };
        let format = read(MetaKey::Format)?;
        if format != MAILBOX_FORMAT {
            return Err(MailboxCorruption::UnsupportedFormat { found: format }.into());
        }
        let limits = MailboxLimits {
            max_outbound_records: read(MetaKey::MaxOutboundRecords)?,
            max_inbound_records: read(MetaKey::MaxInboundRecords)?,
            max_unverified_inbound_records: read(MetaKey::MaxUnverifiedInboundRecords)?,
            max_page_rows: u32::try_from(read(MetaKey::MaxPageRows)?)
                .map_err(|_| MailboxCorruption::InvalidLimits)?,
        };
        limits
            .validate()
            .map_err(|_| MailboxCorruption::InvalidLimits)?;
        let header = Self {
            limits,
            next_record_id: read(MetaKey::NextRecordId)?,
            outbound: read(MetaKey::OutboundRecords)?,
            inbound: read(MetaKey::InboundRecords)?,
            unverified: read(MetaKey::UnverifiedInboundRecords)?,
            deleted_inbound_ids: read(MetaKey::DeletedInboundIds)?,
        };
        if header.next_record_id == 0 {
            return Err(MailboxCorruption::ReservedRecordId.into());
        }
        Ok(header)
    }

    pub(crate) fn write(
        &self,
        meta: &mut redb::Table<&'static str, u64>,
    ) -> Result<(), MailboxFailure> {
        let entries = [
            (MetaKey::Format, MAILBOX_FORMAT),
            (
                MetaKey::MaxOutboundRecords,
                self.limits.max_outbound_records,
            ),
            (MetaKey::MaxInboundRecords, self.limits.max_inbound_records),
            (
                MetaKey::MaxUnverifiedInboundRecords,
                self.limits.max_unverified_inbound_records,
            ),
            (MetaKey::MaxPageRows, u64::from(self.limits.max_page_rows)),
            (MetaKey::NextRecordId, self.next_record_id),
            (MetaKey::OutboundRecords, self.outbound),
            (MetaKey::InboundRecords, self.inbound),
            (MetaKey::UnverifiedInboundRecords, self.unverified),
            (MetaKey::DeletedInboundIds, self.deleted_inbound_ids),
        ];
        for (key, value) in entries {
            meta.insert(key.name(), value)?;
        }
        Ok(())
    }

    pub(crate) fn allocate_record_id(&mut self) -> Result<LocalRecordId, MailboxCorruption> {
        let id = self.next_record_id;
        self.next_record_id = id
            .checked_add(1)
            .ok_or(MailboxCorruption::RecordIdsExhausted)?;
        Ok(LocalRecordId::new(id))
    }
}

/// Where an outbound record stands in the mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundState {
    Queued,
    Delivered,
    Failed(DirectSendFailure),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordState {
    Received(InboundReceipt),
    Outbound {
        generation: u64,
        state: OutboundState,
    },
}

impl RecordState {
    pub(crate) const fn is_queued(self) -> bool {
        match self {
            Self::Outbound {
                state: OutboundState::Queued,
                ..
            } => true,
            Self::Outbound {
                state:
                    OutboundState::Delivered | OutboundState::Failed(_) | OutboundState::Cancelled,
                ..
            }
            | Self::Received(_) => false,
        }
    }

    pub(crate) const fn direction(self) -> LxmfDirection {
        match self {
            Self::Received(_) => LxmfDirection::Inbound,
            Self::Outbound { .. } => LxmfDirection::Outbound,
        }
    }

    pub(crate) const fn delivery(self) -> LxmfDelivery {
        match self {
            Self::Received(receipt) => LxmfDelivery::Received(receipt),
            Self::Outbound { state, .. } => match state {
                OutboundState::Queued => LxmfDelivery::Queued,
                OutboundState::Delivered => LxmfDelivery::Delivered,
                OutboundState::Failed(failure) => LxmfDelivery::Failed(failure),
                OutboundState::Cancelled => LxmfDelivery::Cancelled,
            },
        }
    }
}

/// One stored record: metadata plus the exact wire.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoredRecord {
    pub(crate) state: RecordState,
    pub(crate) exact_wire: Vec<u8>,
}

/// The parts of a record's wire the store needs for indexing.
pub(crate) struct WireFacts {
    pub(crate) message_id: LxmfMessageId,
    pub(crate) peer: DestinationHash,
}

impl StoredRecord {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut metadata = [0_u8; RECORD_METADATA_BYTES];
        match self.state {
            RecordState::Received(receipt) => {
                metadata[0] = TAG_RECEIVED;
                metadata[1] = verification_code(receipt.verification);
                metadata[2] = carrier_code(receipt.carrier);
                metadata[4..].copy_from_slice(receipt.source_interface.as_bytes());
            }
            RecordState::Outbound { generation, state } => {
                let (tag, detail) = match state {
                    OutboundState::Queued => (TAG_QUEUED, 0),
                    OutboundState::Delivered => (TAG_DELIVERED, 0),
                    OutboundState::Failed(failure) => (TAG_FAILED, failure_code(failure)),
                    OutboundState::Cancelled => (TAG_CANCELLED, 0),
                };
                metadata[0] = tag;
                metadata[1] = detail;
                metadata[4..].copy_from_slice(&generation.to_be_bytes());
            }
        }
        [&metadata[..], &self.exact_wire].concat()
    }

    pub(crate) fn decode(id: LocalRecordId, bytes: &[u8]) -> Result<Self, MailboxCorruption> {
        let invalid = MailboxCorruption::RecordMetadata(id);
        let (metadata, exact_wire) = bytes
            .split_first_chunk::<RECORD_METADATA_BYTES>()
            .ok_or(invalid)?;
        let [tag, detail, carrier, reserved, rest @ ..] = *metadata;
        if reserved != 0 {
            return Err(invalid);
        }
        let generation = u64::from_be_bytes(rest);
        let outbound = |state: OutboundState| -> Result<RecordState, MailboxCorruption> {
            if carrier != 0 || generation == 0 {
                return Err(invalid);
            }
            Ok(RecordState::Outbound { generation, state })
        };
        let plain = |state: OutboundState| -> Result<RecordState, MailboxCorruption> {
            if detail != 0 {
                return Err(invalid);
            }
            outbound(state)
        };
        let state = match tag {
            TAG_RECEIVED => RecordState::Received(InboundReceipt {
                verification: verification_from(detail).ok_or(invalid)?,
                carrier: carrier_from(carrier).ok_or(invalid)?,
                source_interface: InterfaceId::new(rest),
            }),
            TAG_QUEUED => plain(OutboundState::Queued)?,
            TAG_DELIVERED => plain(OutboundState::Delivered)?,
            TAG_FAILED => outbound(OutboundState::Failed(failure_from(detail).ok_or(invalid)?))?,
            TAG_CANCELLED => plain(OutboundState::Cancelled)?,
            _ => return Err(invalid),
        };
        let record = Self {
            state,
            exact_wire: exact_wire.to_vec(),
        };
        record.facts(id)?;
        Ok(record)
    }

    pub(crate) fn facts(&self, id: LocalRecordId) -> Result<WireFacts, MailboxCorruption> {
        let view = MessageView::parse_complete(&self.exact_wire, WIRE_LIMITS)
            .map_err(|_| MailboxCorruption::RecordWire(id))?;
        let peer = match self.state {
            RecordState::Received(_) => view.source_hash(),
            RecordState::Outbound { .. } => view.destination_hash(),
        };
        Ok(WireFacts {
            message_id: view.message_id(),
            peer: DestinationHash::new(*peer),
        })
    }

    pub(crate) fn message(&self, id: LocalRecordId) -> Result<LxmfMessage, MailboxCorruption> {
        let view = MessageView::parse_complete(&self.exact_wire, WIRE_LIMITS)
            .map_err(|_| MailboxCorruption::RecordWire(id))?;
        let payload = view.payload();
        Ok(LxmfMessage {
            local_record_id: id,
            message_id: view.message_id(),
            source: DestinationHash::new(*view.source_hash()),
            destination: DestinationHash::new(*view.destination_hash()),
            timestamp: LxmfTimestamp::from_seconds(payload.timestamp()),
            title: payload.title().as_bytes().to_vec(),
            content: payload.content().as_bytes().to_vec(),
            exact_wire: self.exact_wire.clone(),
            delivery: self.state.delivery(),
        })
    }
}

const fn verification_code(verification: LxmfVerification) -> u8 {
    match verification {
        LxmfVerification::Verified => 1,
        LxmfVerification::SourceUnknown => 2,
    }
}

const fn verification_from(code: u8) -> Option<LxmfVerification> {
    match code {
        1 => Some(LxmfVerification::Verified),
        2 => Some(LxmfVerification::SourceUnknown),
        _ => None,
    }
}

const fn carrier_code(carrier: InboundCarrier) -> u8 {
    match carrier {
        InboundCarrier::Link => 1,
        InboundCarrier::Opportunistic => 2,
    }
}

const fn carrier_from(code: u8) -> Option<InboundCarrier> {
    match code {
        1 => Some(InboundCarrier::Link),
        2 => Some(InboundCarrier::Opportunistic),
        _ => None,
    }
}

const fn failure_code(failure: DirectSendFailure) -> u8 {
    match failure {
        DirectSendFailure::NoRoute => 1,
        DirectSendFailure::LinkFailed => 2,
        DirectSendFailure::DeliveryTimedOut => 3,
        DirectSendFailure::Busy => 4,
        DirectSendFailure::HostRefused => 5,
        DirectSendFailure::LocalNodeStopped => 6,
    }
}

const fn failure_from(code: u8) -> Option<DirectSendFailure> {
    match code {
        1 => Some(DirectSendFailure::NoRoute),
        2 => Some(DirectSendFailure::LinkFailed),
        3 => Some(DirectSendFailure::DeliveryTimedOut),
        4 => Some(DirectSendFailure::Busy),
        5 => Some(DirectSendFailure::HostRefused),
        6 => Some(DirectSendFailure::LocalNodeStopped),
        _ => None,
    }
}
