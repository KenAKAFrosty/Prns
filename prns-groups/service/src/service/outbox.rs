//! Authored records that still lack a receipt from at least one target, in
//! envelope order. The entries derive from the record progress flags and change
//! in the same transaction, so the outbox probe reads only unfinished authored
//! work instead of walking every retained envelope.
use super::*;

pub(super) use crate::keys::OUTBOX;
const VERSION: u8 = 1;
const ENTRY_BYTES: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) position: InventoryCursor,
    pub(super) record: RecordId,
}

fn decode(bytes: &[u8], bound: usize) -> Result<Vec<Entry>, Fault> {
    let Some((&VERSION, body)) = bytes.split_first() else {
        return Err(Fault::Corrupt);
    };
    let (chunks, rest) = body.as_chunks::<ENTRY_BYTES>();
    if !rest.is_empty() || chunks.len() > bound {
        return Err(Fault::Corrupt);
    }
    let mut entries: Vec<Entry> = Vec::new();
    entries
        .try_reserve_exact(chunks.len())
        .map_err(|_| Fault::Allocation)?;
    for chunk in chunks {
        let (position, record) = chunk.split_at(8);
        let entry = Entry {
            position: InventoryCursor(counter(position)?),
            record: RecordId(record.try_into().map_err(|_| Fault::Corrupt)?),
        };
        if entry.position.0 == 0
            || entries
                .last()
                .is_some_and(|last| last.position >= entry.position)
        {
            return Err(Fault::Corrupt);
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn encode(entries: &[Entry]) -> Result<Vec<u8>, Fault> {
    let size = entries
        .len()
        .checked_mul(ENTRY_BYTES)
        .and_then(|bytes| bytes.checked_add(1))
        .ok_or(Fault::Capacity)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Fault::Allocation)?;
    bytes.push(VERSION);
    for entry in entries {
        bytes.extend_from_slice(&entry.position.0.to_be_bytes());
        bytes.extend_from_slice(&entry.record.0);
    }
    Ok(bytes)
}

impl<B: AtomicBackend + Send> GroupService<'_, B> {
    /// An uninitialized ledger has authored nothing yet.
    pub(super) fn outbox(&self) -> ServiceResult<Vec<Entry>, B> {
        match self.read(&key(OUTBOX, &self.group().0))? {
            Some(bytes) => Ok(decode(&bytes, self.limits.max_records)?),
            None if self
                .read(&key(crate::keys::CONFIGURATION, &self.group().0))?
                .is_none() =>
            {
                Ok(Vec::new())
            }
            None => Err(Fault::Corrupt.into()),
        }
    }

    fn tx_outbox(&self, tx: &ApplicationTransaction<'_, B>) -> ServiceResult<Vec<Entry>, B> {
        let bytes = tx
            .read(&key(OUTBOX, &self.group().0))?
            .ok_or(Fault::MissingRow(StoredRow::Outbox))?;
        Ok(decode(&bytes, self.limits.max_records)?)
    }

    pub(super) fn initialize_outbox(
        &self,
        tx: &ApplicationTransaction<'_, B>,
    ) -> ServiceResult<(), B> {
        tx.put(&key(OUTBOX, &self.group().0), &encode(&[])?)?;
        Ok(())
    }

    /// Positions grow monotonically, so a new authored envelope appends.
    pub(super) fn outbox_insert(
        &self,
        tx: &ApplicationTransaction<'_, B>,
        entry: Entry,
    ) -> ServiceResult<(), B> {
        let mut entries = self.tx_outbox(tx)?;
        if entries.len() >= self.limits.max_records
            || entries
                .last()
                .is_some_and(|last| last.position >= entry.position)
        {
            return Err(Fault::Corrupt.into());
        }
        entries.push(entry);
        tx.put(&key(OUTBOX, &self.group().0), &encode(&entries)?)?;
        Ok(())
    }

    pub(super) fn outbox_remove(
        &self,
        tx: &ApplicationTransaction<'_, B>,
        records: &[RecordId],
    ) -> ServiceResult<(), B> {
        let mut entries = self.tx_outbox(tx)?;
        let before = entries.len();
        entries.retain(|entry| !records.contains(&entry.record));
        if entries.len() != before {
            tx.put(&key(OUTBOX, &self.group().0), &encode(&entries)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(position: u64, record: u8) -> Entry {
        Entry {
            position: InventoryCursor(position),
            record: RecordId([record; 32]),
        }
    }

    #[test]
    fn entries_round_trip_and_reject_unordered_or_oversized_lists() {
        let entries = [entry(3, 1), entry(9, 2)];
        let bytes = encode(&entries).unwrap();
        assert_eq!(decode(&bytes, 2), Ok(entries.to_vec()));
        assert_eq!(decode(&bytes, 1), Err(Fault::Corrupt));
        assert_eq!(
            decode(&encode(&[entry(9, 2), entry(3, 1)]).unwrap(), 2),
            Err(Fault::Corrupt)
        );
        assert_eq!(
            decode(&encode(&[entry(0, 1)]).unwrap(), 2),
            Err(Fault::Corrupt)
        );
        assert_eq!(decode(&bytes[..bytes.len() - 1], 2), Err(Fault::Corrupt));
        assert_eq!(decode(&[], 2), Err(Fault::Corrupt));
    }
}
