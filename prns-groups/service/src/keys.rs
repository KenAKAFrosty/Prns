//! Every storage key prefix of the service. A key is one prefix byte, then
//! the group and, where the row is per item, a record, operation, envelope or
//! position. The MLS adapter stores them under its application prefix, apart
//! from its own keys.

/// Per group: the stored identity and limits.
pub(crate) const CONFIGURATION: u8 = b'g';
/// Per group: the number of stored records.
pub(crate) const RECORD_COUNT: u8 = b'n';
/// Per group: the change feed head.
pub(crate) const CHANGE_HEAD: u8 = b'c';
/// Per group: the authorization era the reservations were counted under.
pub(crate) const ERA: u8 = b'E';
/// Per group: receipt outputs reserved for the group's records.
pub(crate) const RESERVED: u8 = b'R';
/// Per group: the maintenance time floor.
pub(crate) const FLOOR: u8 = b'T';
/// Per group: the last maintenance plan fingerprint.
pub(crate) const LAST: u8 = b'M';
/// Per group: the inventory generation.
pub(crate) const GENERATION: u8 = b'G';
/// Per group: the inventory head.
pub(crate) const HEAD: u8 = b'H';
/// Per group: retained inventory bytes.
pub(crate) const BYTES: u8 = b'B';
/// Per group: the next inventory sequence.
pub(crate) const SEQUENCE: u8 = b'I';
/// Per envelope: inventory metadata.
pub(crate) const INFO: u8 = b'J';
/// Per envelope: retained wire bytes.
pub(crate) const WIRE: u8 = b'W';
/// Per group: the change position index.
pub(crate) const CHANGES: u8 = b'L';
/// Per group: the envelope position index.
pub(crate) const ENVELOPES: u8 = b'V';
/// Per group: authored records still owed to a reader.
pub(crate) const OUTBOX: u8 = b'U';
/// Per group: received records whose receipt is owed but not yet emitted.
pub(crate) const OWED: u8 = b'Q';
/// Per group: the earliest time anything stored for the group can expire.
pub(crate) const DUE: u8 = b'D';
/// Per change: the change feed entry.
pub(crate) const FEED: u8 = b'F';
/// Per record: the stored record.
pub(crate) const RECORD: u8 = b'r';
/// Per record: reader progress flags.
pub(crate) const PROGRESS: u8 = b'p';
/// Per record: a receipt that is owed but not yet emitted.
pub(crate) const RECEIPT_INTENT: u8 = b'q';
/// Per record: the expiry tombstone.
pub(crate) const EXPIRY: u8 = b'e';
/// Per operation: the pending result fact.
pub(crate) const OPERATION: u8 = b'o';
/// Per operation: when its result was applied.
pub(crate) const APPLIED: u8 = b'a';
/// Per operation: the record its receive expired.
pub(crate) const EXPIRED: u8 = b'z';
/// Per envelope: the received result.
pub(crate) const RECEIVED: u8 = b'd';
