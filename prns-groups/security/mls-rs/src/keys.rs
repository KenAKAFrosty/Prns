//! Every storage key prefix of the MLS adapter. Per-group keys are one
//! prefix byte and the group; key packages use the package reference.

/// Per group: the MLS group state.
pub(crate) const GROUP_STATE: u8 = b'G';
/// Per group: the retained receive epochs, with when each ended.
pub(crate) const RETAINED_EPOCHS: u8 = b'H';
/// Per group and epoch: retained epoch secrets.
pub(crate) const EPOCH: u8 = b'E';
/// Per key package: its private material.
pub(crate) const KEY_PACKAGE: u8 = b'K';
/// Per group: the epoch below which retries and authorizations are refused.
/// Only a removal moves it.
pub(crate) const FLOOR: u8 = b'B';
/// Per group: the fence of a retired group.
pub(crate) const RETIRED: u8 = b'R';
/// Per group: the number of cached proposals.
pub(crate) const PROPOSALS: u8 = b'P';
/// Per operation: the committed output, kept for an exact retry.
pub(crate) const OPERATION: u8 = b'O';
/// The stored configuration: limits, identity and owner.
pub(crate) const CONFIGURATION: &[u8] = b"configuration";
