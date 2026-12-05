//! Received records whose receipt this member owes and has not emitted, in
//! arrival order. Receive appends; emitting the receipt and maintenance remove
//! in the same transaction, so receipt repair reads only these entries instead
//! of walking the change feed.
use super::*;

use crate::keys::OWED;
const VERSION: u8 = 1;
const ENTRY_BYTES: usize = 32;

fn decode(bytes: &[u8], bound: usize) -> Result<Vec<RecordId>, Fault> {
    let Some((&VERSION, body)) = bytes.split_first() else {
        return Err(Fault::Corrupt);
    };
    let (chunks, rest) = body.as_chunks::<ENTRY_BYTES>();
    if !rest.is_empty() || chunks.len() > bound {
        return Err(Fault::Corrupt);
    }
    let mut records = Vec::new();
    records
        .try_reserve_exact(chunks.len())
        .map_err(|_| Fault::Allocation)?;
    records.extend(chunks.iter().copied().map(RecordId));
    Ok(records)
}

fn encode(records: &[RecordId]) -> Result<Vec<u8>, Fault> {
    let size = records
        .len()
        .checked_mul(ENTRY_BYTES)
        .and_then(|bytes| bytes.checked_add(1))
        .ok_or(Fault::Capacity)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| Fault::Allocation)?;
    bytes.push(VERSION);
    for record in records {
        bytes.extend_from_slice(&record.0);
    }
    Ok(bytes)
}

impl<B: AtomicBackend + Send> GroupService<'_, B> {
    /// Received records whose receipt is still owed, oldest first. A record
    /// from an earlier authorization era stays listed until maintenance
    /// retires it, although `has_pending_receipt` no longer reports it.
    pub fn owed_receipts(&self) -> ServiceResult<Vec<RecordId>, B> {
        match self.read(&key(OWED, &self.group().0))? {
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

    fn tx_owed(&self, tx: &ApplicationTransaction<'_, B>) -> ServiceResult<Vec<RecordId>, B> {
        let bytes = tx
            .read(&key(OWED, &self.group().0))?
            .ok_or(Fault::MissingRow(StoredRow::Owed))?;
        Ok(decode(&bytes, self.limits.max_records)?)
    }

    pub(super) fn initialize_owed(
        &self,
        tx: &ApplicationTransaction<'_, B>,
    ) -> ServiceResult<(), B> {
        tx.put(&key(OWED, &self.group().0), &encode(&[])?)?;
        Ok(())
    }

    pub(super) fn owed_insert(
        &self,
        tx: &ApplicationTransaction<'_, B>,
        record: RecordId,
    ) -> ServiceResult<(), B> {
        let mut records = self.tx_owed(tx)?;
        if records.len() >= self.limits.max_records || records.contains(&record) {
            return Err(Fault::Corrupt.into());
        }
        records.push(record);
        tx.put(&key(OWED, &self.group().0), &encode(&records)?)?;
        Ok(())
    }

    pub(super) fn owed_remove(
        &self,
        tx: &ApplicationTransaction<'_, B>,
        removed: &[RecordId],
    ) -> ServiceResult<(), B> {
        let mut records = self.tx_owed(tx)?;
        let before = records.len();
        records.retain(|record| !removed.contains(record));
        if records.len() != before {
            tx.put(&key(OWED, &self.group().0), &encode(&records)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_round_trip_and_reject_partial_or_oversized_lists() {
        let records = [RecordId([1; 32]), RecordId([2; 32])];
        let bytes = encode(&records).unwrap();
        assert_eq!(decode(&bytes, 2), Ok(records.to_vec()));
        assert_eq!(decode(&bytes, 1), Err(Fault::Corrupt));
        assert_eq!(decode(&bytes[..bytes.len() - 1], 2), Err(Fault::Corrupt));
        assert_eq!(decode(&[], 2), Err(Fault::Corrupt));
        assert_eq!(decode(&[2], 2), Err(Fault::Corrupt));
    }
}
