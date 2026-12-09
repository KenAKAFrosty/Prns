//! The stored service configuration: the group and local endpoint it was
//! created for, which never change, and its limits as data. A bound that
//! stored records were admitted under may grow across a reopen, never shrink.
use super::*;

const VERSION: u8 = 1;
const LIMIT_COUNT: usize = 8;
const BYTES: usize = 1 + 32 + LIMIT_COUNT * 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stored {
    Current,
    /// A bound grew or `future_skew` moved; the next transaction rewrites it.
    Changed,
}

/// Every stored record, change and envelope was admitted under the first
/// seven. `future_skew` only bounds admission of new records.
fn values(limits: &Limits) -> Result<[u64; LIMIT_COUNT], Fault> {
    let size = |value: usize| u64::try_from(value).map_err(|_| Fault::Configuration);
    Ok([
        size(limits.max_records)?,
        size(limits.max_targets)?,
        size(limits.max_body_bytes)?,
        size(limits.max_changes)?,
        size(limits.max_envelopes)?,
        size(limits.max_retained_wire_bytes)?,
        limits.maximum_window.0,
        limits.future_skew.0,
    ])
}

pub(super) fn encode(identity: &[u8; 32], limits: &Limits) -> Result<[u8; BYTES], Fault> {
    let mut bytes = [0; BYTES];
    bytes[0] = VERSION;
    bytes[1..33].copy_from_slice(identity);
    for (chunk, value) in bytes[33..]
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(values(limits)?)
    {
        *chunk = value.to_be_bytes();
    }
    Ok(bytes)
}

pub(super) fn admit(stored: &[u8], identity: &[u8; 32], limits: &Limits) -> Result<Stored, Fault> {
    let current = encode(identity, limits)?;
    if stored.len() != BYTES || stored[0] != VERSION {
        return Err(Fault::Corrupt);
    }
    if stored[1..33] != current[1..33] {
        return Err(Fault::ConfigurationChanged);
    }
    let bounds = LIMIT_COUNT - 1;
    if stored[33..]
        .as_chunks::<8>()
        .0
        .iter()
        .zip(current[33..].as_chunks::<8>().0)
        .take(bounds)
        .any(|(stored, current)| u64::from_be_bytes(*current) < u64::from_be_bytes(*stored))
    {
        return Err(Fault::LimitReduced);
    }
    Ok(if stored == current {
        Stored::Current
    } else {
        Stored::Changed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            max_records: 8,
            max_targets: 4,
            max_body_bytes: 64,
            max_changes: 16,
            max_envelopes: 16,
            max_retained_wire_bytes: 4096,
            maximum_window: Seconds(60),
            future_skew: Seconds(5),
        }
    }

    #[test]
    fn bounds_may_grow_and_skew_may_move_but_identity_is_fixed() {
        let stored = encode(&[1; 32], &limits()).unwrap();
        assert_eq!(admit(&stored, &[1; 32], &limits()), Ok(Stored::Current));
        assert_eq!(
            admit(&stored, &[2; 32], &limits()),
            Err(Fault::ConfigurationChanged)
        );
        let grown = Limits {
            max_records: 9,
            future_skew: Seconds(0),
            ..limits()
        };
        assert_eq!(admit(&stored, &[1; 32], &grown), Ok(Stored::Changed));
        let shrunk = Limits {
            maximum_window: Seconds(59),
            ..limits()
        };
        assert_eq!(admit(&stored, &[1; 32], &shrunk), Err(Fault::LimitReduced));
        assert_eq!(
            admit(&stored[..BYTES - 1], &[1; 32], &limits()),
            Err(Fault::Corrupt)
        );
    }
}
