//! Mailbox transactions, run on the application's database owner.

mod query;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::vec::Vec;

use prns_lxmf_wire::WIRE_HEADER_LENGTH;
use redb::{
    Database, ReadTransaction, ReadableDatabase, ReadableTable, TableHandle, WriteTransaction,
};

use super::error::{MailboxCorruption, MailboxFailure, MailboxQuota};
use super::format::{
    Header, MetaKey, OutboundState, RecordState, StoredRecord, DELETED_INBOUND, INBOUND_IDS, META,
    QUEUED, RECORDS, TABLE_NAMES,
};
use super::limits::MailboxLimits;
use super::request::{
    AttemptCompletion, AttemptKey, CancelOutcome, InboundInsert, MailboxReply, MailboxRequest,
    Reply, Request, RetryOutcome,
};
use crate::direct::DeleteMessageOutcome;
use crate::record::{InboundReceipt, LocalRecordId, LxmfDirection, LxmfMessage, LxmfVerification};

/// Create the mailbox tables inside the application's own first-create
/// transaction. Refuses if any mailbox table already exists.
pub fn initialize_mailbox(
    write: &WriteTransaction,
    limits: MailboxLimits,
) -> Result<(), MailboxFailure> {
    limits.validate()?;
    if write
        .list_tables()?
        .any(|table| TABLE_NAMES.contains(&table.name()))
    {
        return Err(MailboxFailure::AlreadyInitialized);
    }
    Header::new(limits).write(&mut write.open_table(META)?)?;
    write.open_table(RECORDS)?;
    write.open_table(INBOUND_IDS)?;
    write.open_table(DELETED_INBOUND)?;
    write.open_table(QUEUED)?;
    Ok(())
}

/// Run one request. Call this on the thread or task that owns `database`.
pub fn execute_mailbox_request(
    database: &Database,
    request: MailboxRequest,
) -> Result<MailboxReply, MailboxFailure> {
    let reply = match request.0 {
        Request::Start => Reply::Limits(write(database, |tables, header| {
            tables.restart_queued()?;
            Ok(header.limits)
        })?),
        Request::InsertOutbound { exact_wire } => {
            Reply::Inserted(write(database, |tables, header| {
                tables.insert_outbound(header, exact_wire)
            })?)
        }
        Request::InsertInbound {
            exact_wire,
            receipt,
        } => Reply::Inbound(write(database, |tables, header| {
            tables.insert_inbound(header, exact_wire, receipt)
        })?),
        Request::CompleteAttempt { key, completion } => {
            write(database, |tables, _| tables.complete(key, completion))?;
            Reply::Completed
        }
        Request::Retry(id) => Reply::Retried(write(database, |tables, _| tables.retry(id))?),
        Request::Cancel(id) => Reply::Cancelled(write(database, |tables, _| tables.cancel(id))?),
        Request::Delete(id) => {
            Reply::Deleted(write(database, |tables, header| tables.delete(header, id))?)
        }
        Request::Prune { direction, keep } => Reply::Pruned(write(database, |tables, header| {
            tables.prune(header, direction, keep)
        })?),
        Request::List(query) => Reply::Messages(read(database, |read, header| {
            query::list(read, header, query)
        })?),
        Request::Conversations(query) => Reply::Messages(read(database, |read, header| {
            query::conversations(read, header, query)
        })?),
        Request::Replay { after, limit } => Reply::Queued(read(database, |read, header| {
            query::replay(read, header, after, limit)
        })?),
    };
    Ok(MailboxReply(reply))
}

/// Check every record, index and counter. Returns the stored limits.
pub fn validate_mailbox(database: &Database) -> Result<MailboxLimits, MailboxFailure> {
    read(database, query::validate)
}

fn require_tables(names: impl Iterator<Item = String>) -> Result<(), MailboxFailure> {
    let present: BTreeSet<String> = names.collect();
    if TABLE_NAMES.iter().all(|name| present.contains(*name)) {
        return Ok(());
    }
    Err(MailboxCorruption::MissingTable.into())
}

fn read<T>(
    database: &Database,
    operation: impl FnOnce(&ReadTransaction, &Header) -> Result<T, MailboxFailure>,
) -> Result<T, MailboxFailure> {
    let transaction = database.begin_read()?;
    require_tables(
        transaction
            .list_tables()?
            .map(|table| table.name().to_owned()),
    )?;
    let header = Header::read(&transaction.open_table(META)?)?;
    operation(&transaction, &header)
}

/// Run `operation` in one write transaction. Any error aborts the transaction.
fn write<T>(
    database: &Database,
    operation: impl FnOnce(&mut Tables<'_>, &mut Header) -> Result<T, MailboxFailure>,
) -> Result<T, MailboxFailure> {
    let transaction = database.begin_write()?;
    require_tables(
        transaction
            .list_tables()?
            .map(|table| table.name().to_owned()),
    )?;
    let value = {
        let mut meta = transaction.open_table(META)?;
        let mut header = Header::read(&meta)?;
        let before = header;
        let mut tables = Tables::open(&transaction)?;
        let value = operation(&mut tables, &mut header)?;
        if header != before {
            header.write(&mut meta)?;
        }
        value
    };
    transaction.commit()?;
    Ok(value)
}

struct Tables<'txn> {
    records: redb::Table<'txn, u64, &'static [u8]>,
    inbound_ids: redb::Table<'txn, &'static [u8; 32], u64>,
    deleted: redb::Table<'txn, u64, &'static [u8; 32]>,
    queued: redb::Table<'txn, u64, ()>,
}

impl<'txn> Tables<'txn> {
    fn open(transaction: &'txn WriteTransaction) -> Result<Self, MailboxFailure> {
        Ok(Self {
            records: transaction.open_table(RECORDS)?,
            inbound_ids: transaction.open_table(INBOUND_IDS)?,
            deleted: transaction.open_table(DELETED_INBOUND)?,
            queued: transaction.open_table(QUEUED)?,
        })
    }

    fn record(&self, id: LocalRecordId) -> Result<Option<StoredRecord>, MailboxFailure> {
        let Some(bytes) = self.records.get(id.get())? else {
            return Ok(None);
        };
        Ok(Some(StoredRecord::decode(id, bytes.value())?))
    }

    fn put(&mut self, id: LocalRecordId, record: &StoredRecord) -> Result<(), MailboxFailure> {
        self.records.insert(id.get(), record.encode().as_slice())?;
        Ok(())
    }

    fn insert_outbound(
        &mut self,
        header: &mut Header,
        exact_wire: Vec<u8>,
    ) -> Result<LxmfMessage, MailboxFailure> {
        if header.outbound >= header.limits.max_outbound_records {
            return Err(MailboxFailure::Capacity(MailboxQuota::OutboundRecords));
        }
        let record = StoredRecord {
            state: RecordState::Outbound {
                generation: 1,
                state: OutboundState::Queued,
            },
            exact_wire,
        };
        let id = header.allocate_record_id()?;
        let message = record.message(id)?;
        self.put(id, &record)?;
        self.queued.insert(id.get(), ())?;
        header.outbound += 1;
        Ok(message)
    }

    fn insert_inbound(
        &mut self,
        header: &mut Header,
        exact_wire: Vec<u8>,
        receipt: InboundReceipt,
    ) -> Result<InboundInsert, MailboxFailure> {
        let record = StoredRecord {
            state: RecordState::Received(receipt),
            exact_wire,
        };
        let next = LocalRecordId::new(header.next_record_id);
        let message_id = record.facts(next)?.message_id;
        let existing = self
            .inbound_ids
            .get(message_id.as_bytes())?
            .map(|id| LocalRecordId::new(id.value()));
        if let Some(existing) = existing {
            return self.replace_unverified(header, existing, record);
        }
        if header.inbound >= header.limits.max_inbound_records {
            return Err(MailboxFailure::Capacity(MailboxQuota::InboundRecords));
        }
        let unverified = receipt.verification == LxmfVerification::SourceUnknown;
        if unverified && header.unverified >= header.limits.max_unverified_inbound_records {
            return Err(MailboxFailure::Capacity(
                MailboxQuota::UnverifiedInboundRecords,
            ));
        }
        let id = header.allocate_record_id()?;
        self.put(id, &record)?;
        self.inbound_ids.insert(message_id.as_bytes(), id.get())?;
        header.inbound += 1;
        if unverified {
            header.unverified += 1;
        }
        Ok(InboundInsert::Inserted)
    }

    /// A verified copy replaces an unverified record with the same signed body.
    /// Anything else with a known message ID, including a deleted one, is a duplicate.
    fn replace_unverified(
        &mut self,
        header: &mut Header,
        existing: LocalRecordId,
        copy: StoredRecord,
    ) -> Result<InboundInsert, MailboxFailure> {
        let Some(stored) = self.record(existing)? else {
            return Ok(InboundInsert::Duplicate);
        };
        let RecordState::Received(current) = stored.state else {
            return Err(MailboxCorruption::InboundIndex(existing).into());
        };
        let RecordState::Received(arrived) = copy.state else {
            return Ok(InboundInsert::Duplicate);
        };
        let replaces = current.verification == LxmfVerification::SourceUnknown
            && arrived.verification == LxmfVerification::Verified
            && stored.exact_wire.get(WIRE_HEADER_LENGTH..)
                == copy.exact_wire.get(WIRE_HEADER_LENGTH..);
        if !replaces {
            return Ok(InboundInsert::Duplicate);
        }
        self.put(
            existing,
            &StoredRecord {
                state: RecordState::Received(InboundReceipt {
                    verification: LxmfVerification::Verified,
                    ..current
                }),
                exact_wire: copy.exact_wire,
            },
        )?;
        header.unverified = header
            .unverified
            .checked_sub(1)
            .ok_or(MailboxCorruption::Counter(
                MetaKey::UnverifiedInboundRecords,
            ))?;
        Ok(InboundInsert::VerifiedReplacement)
    }

    fn complete(
        &mut self,
        key: AttemptKey,
        completion: AttemptCompletion,
    ) -> Result<(), MailboxFailure> {
        let Some(record) = self.record(key.local_record_id)? else {
            return Ok(());
        };
        let current = RecordState::Outbound {
            generation: key.generation,
            state: OutboundState::Queued,
        };
        if record.state != current {
            return Ok(());
        }
        let state = match completion {
            AttemptCompletion::Delivered => OutboundState::Delivered,
            AttemptCompletion::Failed(failure) => OutboundState::Failed(failure),
        };
        self.put(
            key.local_record_id,
            &StoredRecord {
                state: RecordState::Outbound {
                    generation: key.generation,
                    state,
                },
                exact_wire: record.exact_wire,
            },
        )?;
        self.queued.remove(key.local_record_id.get())?;
        Ok(())
    }

    fn retry(&mut self, id: LocalRecordId) -> Result<RetryOutcome, MailboxFailure> {
        let Some(record) = self.record(id)? else {
            return Ok(RetryOutcome::NotFound);
        };
        let RecordState::Outbound {
            generation,
            state: OutboundState::Failed(_),
        } = record.state
        else {
            return Ok(RetryOutcome::NotFailed);
        };
        let generation = generation
            .checked_add(1)
            .ok_or(MailboxCorruption::RecordMetadata(id))?;
        self.put(
            id,
            &StoredRecord {
                state: RecordState::Outbound {
                    generation,
                    state: OutboundState::Queued,
                },
                exact_wire: record.exact_wire,
            },
        )?;
        self.queued.insert(id.get(), ())?;
        Ok(RetryOutcome::Requeued)
    }

    /// Begin a new generation for every queued record, so a send an earlier
    /// service left running cannot settle a record this one sends again.
    fn restart_queued(&mut self) -> Result<(), MailboxFailure> {
        let mut queued = Vec::new();
        for entry in self.queued.iter()? {
            queued.push(LocalRecordId::new(entry?.0.value()));
        }
        for id in queued {
            let Some(record) = self.record(id)? else {
                return Err(MailboxCorruption::QueuedIndex(id).into());
            };
            let RecordState::Outbound {
                generation,
                state: OutboundState::Queued,
            } = record.state
            else {
                return Err(MailboxCorruption::QueuedIndex(id).into());
            };
            let generation = generation
                .checked_add(1)
                .ok_or(MailboxCorruption::RecordMetadata(id))?;
            self.put(
                id,
                &StoredRecord {
                    state: RecordState::Outbound {
                        generation,
                        state: OutboundState::Queued,
                    },
                    exact_wire: record.exact_wire,
                },
            )?;
        }
        Ok(())
    }

    fn cancel(&mut self, id: LocalRecordId) -> Result<CancelOutcome, MailboxFailure> {
        let Some(record) = self.record(id)? else {
            return Ok(CancelOutcome::NotFound);
        };
        let RecordState::Outbound {
            generation,
            state: OutboundState::Queued,
        } = record.state
        else {
            return Ok(CancelOutcome::NotQueued);
        };
        self.put(
            id,
            &StoredRecord {
                state: RecordState::Outbound {
                    generation,
                    state: OutboundState::Cancelled,
                },
                exact_wire: record.exact_wire,
            },
        )?;
        self.queued.remove(id.get())?;
        Ok(CancelOutcome::Cancelled)
    }

    fn delete(
        &mut self,
        header: &mut Header,
        id: LocalRecordId,
    ) -> Result<DeleteMessageOutcome, MailboxFailure> {
        let Some(record) = self.record(id)? else {
            return Ok(DeleteMessageOutcome::NotFound);
        };
        let counter = |count: u64, key: MetaKey| {
            count
                .checked_sub(1)
                .ok_or(MailboxFailure::Corrupt(MailboxCorruption::Counter(key)))
        };
        match record.state {
            RecordState::Outbound {
                state: OutboundState::Queued,
                ..
            } => return Ok(DeleteMessageOutcome::Sending),
            RecordState::Outbound {
                state:
                    OutboundState::Delivered | OutboundState::Failed(_) | OutboundState::Cancelled,
                ..
            } => {
                header.outbound = counter(header.outbound, MetaKey::OutboundRecords)?;
            }
            RecordState::Received(receipt) => {
                let message_id = record.facts(id)?.message_id;
                header.inbound = counter(header.inbound, MetaKey::InboundRecords)?;
                match receipt.verification {
                    LxmfVerification::SourceUnknown => {
                        header.unverified =
                            counter(header.unverified, MetaKey::UnverifiedInboundRecords)?;
                    }
                    LxmfVerification::Verified => {}
                }
                self.remember_deleted(header, id, message_id.as_bytes())?;
            }
        }
        self.records.remove(id.get())?;
        Ok(DeleteMessageOutcome::Deleted)
    }

    /// Keep a deleted message's ID so a redelivery stays deleted, forgetting
    /// the oldest once `max_inbound_records` are remembered.
    fn remember_deleted(
        &mut self,
        header: &mut Header,
        id: LocalRecordId,
        message_id: &[u8; 32],
    ) -> Result<(), MailboxFailure> {
        self.deleted.insert(id.get(), message_id)?;
        header.deleted_inbound_ids += 1;
        while header.deleted_inbound_ids > header.limits.max_inbound_records {
            let forgotten = self.deleted.pop_first()?.map(|(_, id)| *id.value());
            let Some(forgotten) = forgotten else {
                return Err(MailboxCorruption::Counter(MetaKey::DeletedInboundIds).into());
            };
            self.inbound_ids.remove(&forgotten)?;
            header.deleted_inbound_ids -= 1;
        }
        Ok(())
    }

    fn prune(
        &mut self,
        header: &mut Header,
        direction: LxmfDirection,
        keep: u64,
    ) -> Result<u64, MailboxFailure> {
        let count = match direction {
            LxmfDirection::Inbound => header.inbound,
            LxmfDirection::Outbound => header.outbound,
        };
        let excess = count.saturating_sub(keep);
        let mut oldest = Vec::new();
        for entry in self.records.iter()? {
            if u64::try_from(oldest.len()).is_ok_and(|selected| selected >= excess) {
                break;
            }
            let (key, bytes) = entry?;
            let id = LocalRecordId::new(key.value());
            let state = StoredRecord::decode(id, bytes.value())?.state;
            let prunable = !state.is_queued() && state.direction() == direction;
            if prunable {
                oldest.push(id);
            }
        }
        for id in &oldest {
            self.delete(header, *id)?;
        }
        Ok(u64::try_from(oldest.len()).unwrap_or(u64::MAX))
    }
}

fn records_in(
    transaction: &ReadTransaction,
) -> Result<redb::ReadOnlyTable<u64, &'static [u8]>, MailboxFailure> {
    Ok(transaction.open_table(RECORDS)?)
}

type RecordEntry<'a> = Result<
    (
        redb::AccessGuard<'a, u64>,
        redb::AccessGuard<'a, &'static [u8]>,
    ),
    redb::StorageError,
>;

fn decode_entry(entry: RecordEntry<'_>) -> Result<(LocalRecordId, StoredRecord), MailboxFailure> {
    let (key, bytes) = entry?;
    let id = LocalRecordId::new(key.value());
    if id.get() == 0 {
        return Err(MailboxCorruption::ReservedRecordId.into());
    }
    Ok((id, StoredRecord::decode(id, bytes.value())?))
}
