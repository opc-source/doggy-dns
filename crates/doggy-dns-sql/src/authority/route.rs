//! Zone routing over the configured set and installed handlers.

use super::{Inner, ZoneHandler};
use crate::backend::SqlBackend;
use hickory_proto::rr::{LowerName, RecordType};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// The rest needs no read-layer bounds: it routes on config and the handlers
/// already installed.
impl<DB: SqlBackend> Inner<DB> {
    pub(super) fn unloaded_authoritative(&self, origin: &LowerName) -> bool {
        self.default_authoritative
            || self
                .blocked
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(origin)
    }

    pub(super) async fn explain_route(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<doggy_dns_plugin::explain::AuthorityExplain> {
        use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
        if !self.set_known.load(Ordering::Relaxed) {
            return Some(AuthorityExplain {
                matched_zone: None,
                authoritative: Some(self.default_authoritative),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some("zone_set_unknown"),
            });
        }
        let origin = self.owner(name)?;
        let Some(handler) = self.handler(&origin) else {
            let tombstoned = self
                .blocked
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&origin);
            return Some(AuthorityExplain {
                matched_zone: Some(origin.clone()),
                authoritative: Some(self.default_authoritative || tombstoned),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some(if tombstoned {
                    "zone_tombstoned"
                } else {
                    "zone_not_loaded"
                }),
            });
        };
        match handler.as_ref() {
            ZoneHandler::Lazy(lazy) => lazy.explain_read_only(name, record_type, view),
            ZoneHandler::Snapshot(snapshot) => snapshot.explain(name, record_type, view).await,
        }
    }

    /// The served zone that owns `name`: the longest served suffix.
    pub(super) fn owner(&self, name: &LowerName) -> Option<LowerName> {
        let configured = self
            .configured
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut probe = name.clone();
        loop {
            if configured.contains(&probe) {
                return Some(probe);
            }
            if probe.num_labels() == 0 {
                return None;
            }
            probe = probe.base_name();
        }
    }

    pub(super) fn handler(&self, origin: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.zones
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(origin)
            .cloned()
    }

    /// The loaded handler for the longest served suffix of `name`. A tombstone
    /// (configured but unloaded) has no handler and therefore no answer.
    pub(super) fn owner_handler(&self, name: &LowerName) -> Option<Arc<ZoneHandler>> {
        self.owner(name).and_then(|origin| self.handler(&origin))
    }
}
