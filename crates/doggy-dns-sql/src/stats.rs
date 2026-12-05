//! Per-zone runtime statistics, kept separate by load mode.

use crate::LoadMode;

/// A point-in-time view of one lazy zone's cache and source counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LazyZoneStats {
    /// The serial of the metadata the zone is currently answering under.
    pub serial: u32,
    /// The zone's current authoritative/overlay mode.
    pub authoritative: bool,
    pub epoch: u64,
    pub entries: usize,
    pub bytes: usize,
    pub retired_entries: usize,
    pub retired_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub stale_hits: u64,
    /// Stale answers served while the source is confirmed unavailable.
    pub outage_stale_hits: u64,
    /// Answers served from the generation retired by the latest serial move.
    pub retired_hits: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub rejected_stale: u64,
    /// Lookups refused because `max_inflight_lookups` was already reached.
    pub rejected_inflight: u64,
    /// Lookups currently holding an in-flight permit.
    pub in_flight: usize,
}

/// A point-in-time view of one in-memory snapshot zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotZoneStats {
    pub serial: u32,
    pub authoritative: bool,
    pub epoch: u64,
    pub records: usize,
    pub bytes: usize,
    pub builds: u64,
    pub build_failures: u64,
    pub lookups: u64,
    pub lookup_failures: u64,
}

/// One loaded zone's stats, tagged by the handler that produced them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneStats {
    Lazy(LazyZoneStats),
    Snapshot(SnapshotZoneStats),
}

impl ZoneStats {
    pub fn mode(&self) -> LoadMode {
        match self {
            Self::Lazy(_) => LoadMode::Lazy,
            Self::Snapshot(_) => LoadMode::Snapshot,
        }
    }

    pub fn serial(&self) -> u32 {
        match self {
            Self::Lazy(stats) => stats.serial,
            Self::Snapshot(stats) => stats.serial,
        }
    }

    pub fn authoritative(&self) -> bool {
        match self {
            Self::Lazy(stats) => stats.authoritative,
            Self::Snapshot(stats) => stats.authoritative,
        }
    }

    pub fn epoch(&self) -> u64 {
        match self {
            Self::Lazy(stats) => stats.epoch,
            Self::Snapshot(stats) => stats.epoch,
        }
    }
}
