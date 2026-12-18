//! Zone-scoped entries: a chain plugin that is only tried for the names it
//! claims.
//!
//! The scope is a prefix filter in front of an [`AuthorityHandler`]. The owner
//! still decides what it answers; this only keeps a query for another zone from
//! reaching it. An empty set is the resolver's "every name" spelling.

use crate::authority::AuthorityHandler;
use crate::explain::AuthorityExplain;
use crate::response::AuthorityResponse;
use async_trait::async_trait;
use hickory_proto::rr::{LowerName, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;

/// A configured set of zone origins.
///
/// Matching is a label suffix (`zone_of`), never a string suffix, so
/// `evil-example.com.` does not match `example.com.`. An empty set matches every
/// name; `longest_match` on it returns `None`.
#[derive(Debug, Clone, Default)]
pub struct ZoneSet {
    zones: Vec<LowerName>,
}

impl ZoneSet {
    pub fn new(zones: Vec<LowerName>) -> Self {
        Self { zones }
    }

    pub fn is_empty(&self) -> bool {
        self.zones.is_empty()
    }

    /// Whether this entry claims `name`. An empty set claims every name.
    pub fn contains(&self, name: &LowerName) -> bool {
        self.zones.is_empty() || self.zones.iter().any(|zone| zone.zone_of(name))
    }

    /// The most specific configured zone that owns `name`.
    pub fn longest_match(&self, name: &LowerName) -> Option<&LowerName> {
        self.zones
            .iter()
            .filter(|zone| zone.zone_of(name))
            .max_by_key(|zone| zone.num_labels())
    }
}

/// An [`AuthorityHandler`] that is only tried for names inside a [`ZoneSet`].
pub struct ZoneScopedAuthority {
    inner: Arc<dyn AuthorityHandler>,
    zones: ZoneSet,
}

impl ZoneScopedAuthority {
    pub fn new(inner: Arc<dyn AuthorityHandler>, zones: ZoneSet) -> Self {
        Self { inner, zones }
    }
}

#[async_trait]
impl AuthorityHandler for ZoneScopedAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.zones.contains(name) {
            return LookupControlFlow::Skip;
        }
        self.inner
            .lookup(name, record_type, request_info, options, view)
            .await
    }

    fn is_authoritative(&self) -> bool {
        self.inner.is_authoritative()
    }

    fn is_recursive(&self) -> bool {
        self.inner.is_recursive()
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        self.zones.contains(name) && self.inner.is_authoritative_for(name)
    }

    async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.zones.contains(name) {
            return None;
        }
        let mut explain = self
            .inner
            .explain(name, record_type, view)
            .await
            .unwrap_or_else(|| AuthorityExplain::unsupported(Some(self.inner.is_authoritative())));
        if explain.matched_zone.is_none() {
            explain.matched_zone = self.zones.longest_match(name).cloned();
        }
        Some(explain)
    }
}
