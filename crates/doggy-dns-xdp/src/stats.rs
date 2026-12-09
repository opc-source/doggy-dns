//! XDP fast-path counters.
//!
//! The delta math compiles on every platform so it can be unit-tested without
//! root or eBPF. The map reader and poller are Linux-only.

use crate::types::XdpStats;

/// Difference between two [`XdpStats`] snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XdpStatsDelta {
    pub hit: u64,
    pub negative_hit: u64,
    pub stale_hit: u64,
    pub miss: u64,
    pub expired: u64,
    pub drop: u64,
    pub acl_refused: u64,
    pub acl_dropped: u64,
    pub rrl_dropped: u64,
    pub rrl_truncated: u64,
    pub rrl_logged: u64,
    /// Set when at least one counter went backwards, which only happens when
    /// the BPF map is recreated by a program reload.
    pub reset: bool,
}

impl XdpStatsDelta {
    /// Non-zero counters as `(dns.xdp.result label, count)` pairs.
    pub fn entries(&self) -> impl Iterator<Item = (&'static str, u64)> {
        [
            ("hit", self.hit),
            ("negative_hit", self.negative_hit),
            ("stale_hit", self.stale_hit),
            ("miss", self.miss),
            ("expired", self.expired),
            ("drop", self.drop),
            ("acl_refused", self.acl_refused),
            ("acl_dropped", self.acl_dropped),
            ("rrl_dropped", self.rrl_dropped),
            ("rrl_truncated", self.rrl_truncated),
            ("rrl_logged", self.rrl_logged),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
    }
}

/// Delta math for [`XdpStats`] snapshots.
///
/// `XdpStats` is defined in `doggy-dns-xdp-abi`, so this stays a trait: an
/// inherent `impl` on a foreign type would break the orphan rule.
pub trait XdpStatsExt {
    /// Subtract a previous snapshot, handling counter resets per field.
    ///
    /// A field that went backwards is treated as a freshly recreated map: the
    /// current value becomes the delta instead of underflowing, and `reset` is
    /// set so the caller can log it.
    fn delta_from(&self, previous: &XdpStats) -> XdpStatsDelta;
}

impl XdpStatsExt for XdpStats {
    fn delta_from(&self, previous: &XdpStats) -> XdpStatsDelta {
        fn step(current: u64, previous: u64) -> (u64, bool) {
            if current >= previous {
                (current - previous, false)
            } else {
                (current, true)
            }
        }

        let (hit, hit_reset) = step(self.hit, previous.hit);
        let (negative_hit, negative_reset) = step(self.negative_hit, previous.negative_hit);
        let (stale_hit, stale_reset) = step(self.stale_hit, previous.stale_hit);
        let (miss, miss_reset) = step(self.miss, previous.miss);
        let (expired, expired_reset) = step(self.expired, previous.expired);
        let (drop, drop_reset) = step(self.drop, previous.drop);
        let (acl_refused, acl_refused_reset) = step(self.acl_refused, previous.acl_refused);
        let (acl_dropped, acl_dropped_reset) = step(self.acl_dropped, previous.acl_dropped);
        let (rrl_dropped, rrl_dropped_reset) = step(self.rrl_dropped, previous.rrl_dropped);
        let (rrl_truncated, rrl_truncated_reset) = step(self.rrl_truncated, previous.rrl_truncated);
        let (rrl_logged, rrl_logged_reset) = step(self.rrl_logged, previous.rrl_logged);

        XdpStatsDelta {
            hit,
            negative_hit,
            stale_hit,
            miss,
            expired,
            drop,
            acl_refused,
            acl_dropped,
            rrl_dropped,
            rrl_truncated,
            rrl_logged,
            reset: hit_reset
                || negative_reset
                || stale_reset
                || miss_reset
                || expired_reset
                || drop_reset
                || acl_refused_reset
                || acl_dropped_reset
                || rrl_dropped_reset
                || rrl_truncated_reset
                || rrl_logged_reset,
        }
    }
}

// ---------------------------------------------------------------------------
// Linux-only: map reader and periodic poller
//
// Gated as a submodule so the delta math above can be unit-tested on any
// platform without root or eBPF.
// ---------------------------------------------------------------------------

/// Apply a snapshot to the running baseline and forward non-zero deltas.
pub fn emit_delta(
    previous: &mut XdpStats,
    current: XdpStats,
    sink: &mut impl FnMut(&'static str, u64),
) {
    let delta = current.delta_from(previous);
    if delta.reset {
        tracing::debug!("XDP stats counters reset (program reloaded)");
    }
    for (label, count) in delta.entries() {
        sink(label, count);
    }
    *previous = current;
}

#[cfg(target_os = "linux")]
mod reader;
#[cfg(target_os = "linux")]
pub use reader::{XdpStatsReader, spawn_stats_poller};
