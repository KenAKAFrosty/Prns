//! Identified sync Links kept open between rounds.
//!
//! A round on a new Link first spends LINKREQUEST, LRPROOF, LRRTT and
//! LINKIDENTIFY and ends with LINKCLOSE: five of an idle round's seven packets.
//! A retained Link carries the next round with only its requests.
//!
//! Reticulum's initiator sends a keepalive (two 20 B packets) after one
//! keepalive interval of silence, and a Link that hears nothing for two
//! intervals is stale. When one and a half intervals cover the path's idle
//! ceiling, every idle round finds the Link, at the cost of at most one
//! keepalive per gap, and it closes well before either side can find it stale.
//! On the 300 s constrained ceiling that holds from about 1 s of Link RTT, and
//! from about 1.46 s no keepalive is needed at all. Otherwise idle rounds would
//! miss the Link anyway, so it closes just before its first keepalive and only
//! serves the quick rounds that follow progress.

use super::Connection;
use personal_rns::routing::links::maintenance::keepalive_ms_from;
use personal_rns::units::RttMillis;
use prns_host::IdentityHash;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Bounded idle Links shared by every Network clone that carries it. One Link
/// per remote identity serves all of that peer's groups; the responder checks
/// group membership on every request, not per Link.
#[derive(Clone)]
pub struct LinkPool(Arc<Mutex<Pool>>);

struct Pool {
    capacity: usize,
    idle: Vec<Idle>,
}

struct Idle {
    local: IdentityHash,
    peer: IdentityHash,
    until: Instant,
    connection: Connection,
}

impl LinkPool {
    /// `capacity` bounds Links held between rounds. Each keeps an outgoing
    /// Link slot of the caller's host scope and a node Link table entry until
    /// Reticulum reports it closed, so it must leave room for the caller's
    /// concurrent exchanges. Zero disables retention.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self(Arc::new(Mutex::new(Pool {
            capacity,
            idle: Vec::with_capacity(capacity),
        })))
    }

    /// Close every Link whose retention has ended and return the earliest
    /// remaining deadline. The owner must call again by then: an unattended
    /// Link would start costing keepalives.
    pub fn expire(&self, now: Instant) -> Option<Instant> {
        let (expired, next) = {
            let mut pool = self.lock();
            let (expired, kept) = std::mem::take(&mut pool.idle)
                .into_iter()
                .partition::<Vec<_>, _>(|idle| idle.until <= now);
            pool.idle = kept;
            (expired, pool.idle.iter().map(|idle| idle.until).min())
        };
        // Dropping queues each close outside the lock.
        drop(expired);
        next
    }

    /// Number of Links currently held idle.
    #[must_use]
    pub fn idle(&self) -> usize {
        self.lock().idle.len()
    }

    pub(super) fn take(
        &self,
        local: IdentityHash,
        peer: IdentityHash,
        now: Instant,
    ) -> Option<Connection> {
        let mut pool = self.lock();
        let index = pool
            .idle
            .iter()
            .position(|idle| idle.local == local && idle.peer == peer)?;
        let idle = pool.idle.swap_remove(index);
        drop(pool);
        (idle.until > now).then_some(idle.connection)
    }

    /// A full pool keeps its incumbents and closes the newcomer. Evicting the
    /// oldest instead would, under round-robin over more peers than slots,
    /// close every Link before its next use. `idle_gap` is the longest wait
    /// between two rounds to this peer on this path.
    pub(super) fn retain(
        &self,
        local: IdentityHash,
        connection: Connection,
        now: Instant,
        idle_gap: Duration,
    ) {
        let peer = connection.peer;
        let until = now + retention(connection.link_rtt_millis, idle_gap);
        let mut pool = self.lock();
        if pool.idle.len() >= pool.capacity
            || pool
                .idle
                .iter()
                .any(|idle| idle.local == local && idle.peer == peer)
        {
            drop(pool);
            drop(connection);
            return;
        }
        pool.idle.push(Idle {
            local,
            peer,
            until,
            connection,
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// From the keepalive interval Reticulum derives from this Link's
/// establishment RTT: one and a half intervals when that bridges `idle_gap`,
/// otherwise nine tenths of one, which no keepalive reaches.
fn retention(link_rtt_millis: u64, idle_gap: Duration) -> Duration {
    let keepalive = Duration::from_millis(keepalive_ms_from(RttMillis::new(link_rtt_millis)));
    let bridging = keepalive + keepalive / 2;
    if bridging > idle_gap {
        bridging
    } else {
        keepalive * 9 / 10
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_bridges_idle_gaps_only_where_one_keepalive_covers_them() {
        let constrained = Duration::from_secs(300);
        assert_eq!(
            [10, 500, 1_000, 1_750, 4_000].map(|rtt| retention(rtt, constrained).as_millis()),
            [4_500, 92_571, 308_571, 540_000, 540_000]
        );
        assert_eq!(retention(10, Duration::from_secs(5)).as_millis(), 7_500);
    }
}
