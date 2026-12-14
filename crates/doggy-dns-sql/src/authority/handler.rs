//! One loaded zone: the lazy handler or the in-memory snapshot handler.

use crate::lazy::LazyZoneHandler;
use crate::snapshot::SnapshotZoneHandler;
use crate::{LoadMode, ZoneStats};
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;
use std::time::Duration;

/// The variant is the zone's `zones.load_mode`; a mode flip on a serial move
/// replaces the entry with the other variant — snapshot to lazy immediately,
/// lazy to snapshot once its build succeeds (a failed flip leaves the lazy
/// handler on the new serial).
pub(crate) enum ZoneHandler {
    Lazy(Arc<LazyZoneHandler>),
    Snapshot(Arc<SnapshotZoneHandler>),
}

impl ZoneHandler {
    pub(super) fn mode(&self) -> LoadMode {
        match self {
            Self::Lazy(_) => LoadMode::Lazy,
            Self::Snapshot(_) => LoadMode::Snapshot,
        }
    }

    pub(super) fn serial(&self) -> u32 {
        match self {
            Self::Lazy(handler) => handler.serial(),
            Self::Snapshot(handler) => handler.serial(),
        }
    }

    pub(super) fn authoritative(&self) -> bool {
        match self {
            Self::Lazy(handler) => handler.authoritative(),
            Self::Snapshot(handler) => handler.authoritative(),
        }
    }

    pub(super) fn stats_with_age(&self) -> (ZoneStats, Duration) {
        match self {
            Self::Lazy(handler) => {
                let (stats, age) = handler.stats_with_age();
                (ZoneStats::Lazy(stats), age)
            }
            Self::Snapshot(handler) => {
                let (stats, age) = handler.stats_with_age();
                (ZoneStats::Snapshot(stats), age)
            }
        }
    }

    pub(super) fn as_lazy(&self) -> Option<&LazyZoneHandler> {
        match self {
            Self::Lazy(handler) => Some(handler),
            Self::Snapshot(_) => None,
        }
    }

    pub(super) fn as_snapshot(&self) -> Option<&SnapshotZoneHandler> {
        match self {
            Self::Snapshot(handler) => Some(handler),
            Self::Lazy(_) => None,
        }
    }

    pub(super) fn is_lazy(&self) -> bool {
        matches!(self, Self::Lazy(_))
    }

    /// Count a failed build against an already-installed snapshot. A lazy
    /// predecessor (a dropped flip) and a first load have no snapshot counter.
    pub(super) fn record_build_failure(&self) {
        if let Self::Snapshot(handler) = self {
            handler.record_build_failure();
        }
    }

    pub(super) async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match self {
            Self::Lazy(handler) => {
                handler
                    .lookup(name, record_type, request_info, options, view)
                    .await
            }
            Self::Snapshot(handler) => {
                handler
                    .lookup(name, record_type, request_info, options, view)
                    .await
            }
        }
    }
}

impl CachePurge for ZoneHandler {
    fn clear_all(&self) {
        match self {
            Self::Lazy(handler) => CachePurge::clear_all(handler.as_ref()),
            Self::Snapshot(handler) => CachePurge::clear_all(handler.as_ref()),
        }
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        match self {
            Self::Lazy(handler) => CachePurge::clear_name(handler.as_ref(), name, record_types),
            Self::Snapshot(handler) => CachePurge::clear_name(handler.as_ref(), name, record_types),
        }
    }
}
