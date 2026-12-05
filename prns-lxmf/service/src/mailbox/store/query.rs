//! Read-only queries and the full consistency check.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::vec::Vec;

use redb::{ReadTransaction, ReadableTable, ReadableTableMetadata};

use super::{decode_entry, records_in};
use crate::mailbox::error::{MailboxCorruption, MailboxFailure};
use crate::mailbox::format::{
    Header, MetaKey, OutboundState, RecordState, StoredRecord, DELETED_INBOUND, INBOUND_IDS, QUEUED,
};
use crate::mailbox::limits::MailboxLimits;
use crate::mailbox::request::{AttemptKey, ConversationQuery, MailboxQuery, QueuedAttempt};
use crate::record::{LocalRecordId, LxmfMessage, LxmfVerification};

fn page_rows(header: &Header, requested: u32) -> usize {
    usize::try_from(requested.min(header.limits.max_page_rows)).unwrap_or(usize::MAX)
}

fn older_than(before: Option<LocalRecordId>) -> (Bound<u64>, Bound<u64>) {
    (
        Bound::Unbounded,
        before.map_or(Bound::Unbounded, |id| Bound::Excluded(id.get())),
    )
}

pub(super) fn list(
    read: &ReadTransaction,
    header: &Header,
    query: MailboxQuery,
) -> Result<Vec<LxmfMessage>, MailboxFailure> {
    let rows = page_rows(header, query.limit);
    let mut messages = Vec::new();
    if rows == 0 {
        return Ok(messages);
    }
    let records = records_in(read)?;
    for entry in records.range::<u64>(older_than(query.before))?.rev() {
        let (id, record) = decode_entry(entry)?;
        let message = record.message(id)?;
        let direction_matches = query
            .direction
            .is_none_or(|direction| direction == message.direction());
        let peer_matches = query
            .peer
            .is_none_or(|peer| peer == message.source || peer == message.destination);
        if direction_matches && peer_matches {
            messages.push(message);
            if messages.len() >= rows {
                break;
            }
        }
    }
    Ok(messages)
}

/// The newest message per peer. Visits records until the page is full, which
/// can be the whole mailbox.
pub(super) fn conversations(
    read: &ReadTransaction,
    header: &Header,
    query: ConversationQuery,
) -> Result<Vec<LxmfMessage>, MailboxFailure> {
    let rows = page_rows(header, query.limit);
    let mut messages = Vec::new();
    if rows == 0 {
        return Ok(messages);
    }
    let mut seen = BTreeSet::new();
    let records = records_in(read)?;
    for entry in records.iter()?.rev() {
        let (id, record) = decode_entry(entry)?;
        let peer = record.facts(id)?.peer;
        let newest_for_peer = seen.insert(*peer.as_bytes());
        let in_page = query.before.is_none_or(|before| id < before);
        if newest_for_peer && in_page {
            messages.push(record.message(id)?);
            if messages.len() >= rows {
                break;
            }
        }
    }
    Ok(messages)
}

pub(super) fn replay(
    read: &ReadTransaction,
    header: &Header,
    after: Option<LocalRecordId>,
    limit: u32,
) -> Result<Vec<QueuedAttempt>, MailboxFailure> {
    let rows = page_rows(header, limit);
    let queued = read.open_table(QUEUED)?;
    let records = records_in(read)?;
    let lower = after.map_or(Bound::Unbounded, |id| Bound::Excluded(id.get()));
    let mut attempts = Vec::new();
    for entry in queued.range::<u64>((lower, Bound::Unbounded))? {
        if attempts.len() >= rows {
            break;
        }
        let id = LocalRecordId::new(entry?.0.value());
        let Some(bytes) = records.get(id.get())? else {
            return Err(MailboxCorruption::QueuedIndex(id).into());
        };
        let record = StoredRecord::decode(id, bytes.value())?;
        let RecordState::Outbound {
            generation,
            state: OutboundState::Queued,
        } = record.state
        else {
            return Err(MailboxCorruption::QueuedIndex(id).into());
        };
        attempts.push(QueuedAttempt {
            key: AttemptKey {
                local_record_id: id,
                generation,
            },
            destination: record.facts(id)?.peer,
            exact_wire: record.exact_wire,
        });
    }
    Ok(attempts)
}

#[derive(Default)]
struct Counts {
    outbound: u64,
    inbound: u64,
    unverified: u64,
    queued: u64,
}

pub(super) fn validate(
    read: &ReadTransaction,
    header: &Header,
) -> Result<MailboxLimits, MailboxFailure> {
    let records = records_in(read)?;
    let inbound_ids = read.open_table(INBOUND_IDS)?;
    let deleted = read.open_table(DELETED_INBOUND)?;
    let queued = read.open_table(QUEUED)?;
    let mut counts = Counts::default();
    for entry in records.iter()? {
        let (id, record) = decode_entry(entry)?;
        if id.get() >= header.next_record_id {
            return Err(MailboxCorruption::Counter(MetaKey::NextRecordId).into());
        }
        let facts = record.facts(id)?;
        match record.state {
            RecordState::Received(receipt) => {
                counts.inbound += 1;
                match receipt.verification {
                    LxmfVerification::SourceUnknown => counts.unverified += 1,
                    LxmfVerification::Verified => {}
                }
                let indexed = inbound_ids
                    .get(facts.message_id.as_bytes())?
                    .map(|indexed| indexed.value());
                if indexed != Some(id.get()) || deleted.get(id.get())?.is_some() {
                    return Err(MailboxCorruption::InboundIndex(id).into());
                }
            }
            RecordState::Outbound { .. } => {
                counts.outbound += 1;
                let is_queued = queued.get(id.get())?.is_some();
                if is_queued != record.state.is_queued() {
                    return Err(MailboxCorruption::QueuedIndex(id).into());
                }
                if is_queued {
                    counts.queued += 1;
                }
            }
        }
    }
    let expected = [
        (counts.outbound, header.outbound, MetaKey::OutboundRecords),
        (counts.inbound, header.inbound, MetaKey::InboundRecords),
        (
            counts.unverified,
            header.unverified,
            MetaKey::UnverifiedInboundRecords,
        ),
        (
            deleted.len()?,
            header.deleted_inbound_ids,
            MetaKey::DeletedInboundIds,
        ),
        (
            inbound_ids.len()?,
            header.inbound + header.deleted_inbound_ids,
            MetaKey::InboundRecords,
        ),
    ];
    if let Some((_, _, key)) = expected.iter().find(|(found, stored, _)| found != stored) {
        return Err(MailboxCorruption::Counter(*key).into());
    }
    if queued.len()? != counts.queued {
        for entry in queued.iter()? {
            let id = LocalRecordId::new(entry?.0.value());
            let is_queued = match records.get(id.get())? {
                Some(bytes) => StoredRecord::decode(id, bytes.value())?.state.is_queued(),
                None => false,
            };
            if !is_queued {
                return Err(MailboxCorruption::QueuedIndex(id).into());
            }
        }
    }
    for entry in deleted.iter()? {
        let (key, message_id) = entry?;
        let id = LocalRecordId::new(key.value());
        let indexed = inbound_ids
            .get(message_id.value())?
            .map(|indexed| indexed.value());
        if records.get(id.get())?.is_some() || indexed != Some(id.get()) {
            return Err(MailboxCorruption::InboundIndex(id).into());
        }
    }
    Ok(header.limits)
}
