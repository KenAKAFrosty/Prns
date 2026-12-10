//! Millisecond clock readings and spans for announce scheduling.

/// A span of time in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Millis(u64);

impl Millis {
    pub const fn new(milliseconds: u64) -> Self {
        Self(milliseconds)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// This span plus a uniformly random 0–25% of it.
    pub fn with_jitter(self, jitter: Jitter) -> Self {
        // The product is exact in u128, and the quotient is at most a quarter
        // of the span, so it fits in u64.
        let extra = (u128::from(self.0) * u128::from(jitter.0)) / (4 * u128::from(u16::MAX));
        Self(self.0.saturating_add(extra as u64))
    }
}

/// A reading of the host's monotonic clock, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonotonicMillis(u64);

impl MonotonicMillis {
    pub const fn new(milliseconds: u64) -> Self {
        Self(milliseconds)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub(crate) const fn saturating_add(self, span: Millis) -> Self {
        Self(self.0.saturating_add(span.0))
    }

    pub(crate) const fn checked_add(self, span: Millis) -> Option<Self> {
        match self.0.checked_add(span.0) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    /// The span from `earlier` to this reading, or zero if `earlier` is later.
    pub(crate) const fn saturating_since(self, earlier: Self) -> Millis {
        Millis(self.0.saturating_sub(earlier.0))
    }
}

/// A reading of the host's wall clock, in milliseconds since the Unix epoch.
/// Hosts that cannot read a trustworthy wall clock pass `None` instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WallMillis(u64);

impl WallMillis {
    pub const fn new(milliseconds: u64) -> Self {
        Self(milliseconds)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// A uniformly random sample that stretches a periodic interval by 0–25%.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jitter(u16);

impl Jitter {
    pub const fn new(sample: u16) -> Self {
        Self(sample)
    }
}
