//! In-memory snapshot authority for one SQL zone.
//!
//! The query path only touches the published [`ZoneSnapshot`]; the database is
//! read by the plugin-level refresh task when the zone is built or its serial
//! moves. `flush_cache` cannot purge immutable zone data, so it is a no-op here.

use crate::limits::MAX_RRSETS_PER_NAME;
use crate::query::{
    SqlSourceConfig, ZoneStore, answer, ensure_any_record_cap, nearest_cut, route_cut,
};
use crate::zone::ZoneRow;
use crate::{LoadMode, SnapshotZoneStats};
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_ID;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// One zone loaded into memory. The query path only reads this structure; it
/// holds no connection and no source, so a database outage cannot reach it.
pub struct ZoneSnapshot {
    zone: ZoneRow,
    /// Every view's rows, keyed by the view id the configuration assigned.
    /// `default` is always present (possibly empty) and answers whatever a
    /// selected view does not hold (spec §7.1).
    views: HashMap<u32, ViewData>,
    records: usize,
    bytes: usize,
}

/// One view's rows within a snapshot. Its names and cuts are the union partners
/// of `default`'s; its RRsets shadow `default`'s per type.
pub(crate) struct ViewData {
    pub(crate) names: HashSet<LowerName>,
    pub(crate) cuts: HashSet<LowerName>,
    pub(crate) rrsets: HashMap<LowerName, Vec<SnapshotRrset>>,
}

pub(crate) struct SnapshotRrset {
    pub(crate) record_type: RecordType,
    pub(crate) records: Arc<[Record]>,
}

/// The selected view's rows layered over `default`'s. Every read tries the view
/// first and falls back to `default`; cuts and names are unions, because a view
/// adds to `default` rather than replacing it.
struct MergedSnapshotStore<'a> {
    view: &'a ViewData,
    default: &'a ViewData,
}

fn rrset_at<'a>(
    data: &'a ViewData,
    lookup: &LowerName,
    record_type: RecordType,
) -> Option<&'a SnapshotRrset> {
    data.rrsets
        .get(lookup)?
        .iter()
        .find(|rrset| rrset.record_type == record_type && !rrset.records.is_empty())
}

impl ZoneStore for MergedSnapshotStore<'_> {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.view.cuts.contains(name) || self.default.cuts.contains(name))
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.view.names.contains(name) || self.default.names.contains(name))
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<Vec<Record>>> {
        let Some(rrset) = rrset_at(self.view, lookup, record_type)
            .or_else(|| rrset_at(self.default, lookup, record_type))
        else {
            return Ok(None);
        };
        let rewritten = (lookup != owner).then(|| Name::from(owner.clone()));
        Ok(Some(copied_records(rrset, rewritten.as_ref())))
    }

    async fn all_rrsets(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_cap: usize,
    ) -> Result<Vec<(RecordType, Vec<Record>)>> {
        let rewritten = (lookup != owner).then(|| Name::from(owner.clone()));
        let mut seen = HashSet::with_capacity(8);
        let mut chosen = Vec::with_capacity(8);
        for rrset in self.view.rrsets.get(lookup).map_or(&[][..], Vec::as_slice) {
            if rrset.records.is_empty() {
                continue;
            }
            seen.insert(rrset.record_type);
            chosen.push((rrset.record_type, rrset));
        }
        for rrset in self
            .default
            .rrsets
            .get(lookup)
            .map_or(&[][..], Vec::as_slice)
        {
            if rrset.records.is_empty() {
                continue;
            }
            if seen.insert(rrset.record_type) {
                chosen.push((rrset.record_type, rrset));
            }
        }
        // The merged set is the name's real RRset count. It can exceed what one
        // view holds — the build caps each view, not the pair — so the documented
        // per-name cap is applied here, exactly where the lazy source applies it
        // after its own merge.
        anyhow::ensure!(
            chosen.len() <= MAX_RRSETS_PER_NAME,
            "{lookup} holds more than {MAX_RRSETS_PER_NAME} RRsets in the merged view"
        );
        let mut out = Vec::with_capacity(chosen.len());
        let mut loaded = 0usize;
        for (record_type, rrset) in chosen {
            loaded += rrset.records.len();
            ensure_any_record_cap(owner, loaded, record_cap)?;
            out.push((record_type, copied_records(rrset, rewritten.as_ref())));
        }
        out.sort_by_key(|(record_type, _)| u16::from(*record_type));
        Ok(out)
    }

    async fn has_dnssec(&mut self) -> Result<bool> {
        // A snapshot is refused when it is built if any DNSSEC RRset exists, so
        // a loaded one never holds signatures to fail closed on. A signature
        // committed after the build stays invisible, because only a serial bump
        // rebuilds the zone — and that rebuild then refuses the signed zone
        // instead of serving it.
        Ok(false)
    }
}

/// Copy one stored RRset onto the wire owner. `rewritten` is `None` when the
/// lookup name is already the owner; a wildcard synthesis passes the qname.
fn copied_records(rrset: &SnapshotRrset, rewritten: Option<&Name>) -> Vec<Record> {
    rrset
        .records
        .iter()
        .map(|record| match rewritten {
            Some(owner) => Record::from_rdata(owner.clone(), record.ttl, record.data.clone()),
            None => record.clone(),
        })
        .collect()
}

impl ZoneSnapshot {
    pub fn serial(&self) -> u32 {
        self.zone.serial
    }

    pub fn authoritative(&self) -> bool {
        self.zone.authoritative
    }

    pub fn load_mode(&self) -> LoadMode {
        self.zone.load_mode
    }

    pub fn origin(&self) -> &LowerName {
        &self.zone.origin_lower
    }

    pub fn records(&self) -> usize {
        self.records
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Assemble a snapshot from what [`crate::zone::Reads::build_snapshot`]
    /// read: the zone row and its rows already grouped by view. `default` is
    /// inserted when the zone holds no row for it, so every answer has a
    /// baseline to fall back to.
    pub(crate) fn assemble(
        zone: ZoneRow,
        mut views: HashMap<u32, ViewData>,
        records: usize,
        bytes: usize,
    ) -> Self {
        views.entry(DEFAULT_VIEW_ID).or_insert_with(|| ViewData {
            names: HashSet::new(),
            cuts: HashSet::new(),
            rrsets: HashMap::new(),
        });
        Self {
            zone,
            views,
            records,
            bytes,
        }
    }

    pub async fn answer(
        &self,
        config: &SqlSourceConfig,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<AuthorityResponse> {
        let default = self
            .views
            .get(&DEFAULT_VIEW_ID)
            .expect("assemble inserts the default view");
        // An id the configuration never assigned (or a stale one) answers from
        // `default`, exactly as [`crate::source::GenericSource`] maps it.
        let view_data = self.views.get(&view).unwrap_or(default);
        let mut store = MergedSnapshotStore {
            view: view_data,
            default,
        };
        // The lazy handler routes names at or below a cut before it reaches the
        // answer algorithm; a snapshot owns the same cut sets in memory, so it
        // must route too or a delegated name would look like the parent's. A
        // default cut applies to every view; a view's own cuts are added on top.
        if let Some(cut) = nearest_cut(
            Some(&view_data.cuts),
            Some(&default.cuts),
            &self.zone.origin_lower,
            name,
        ) {
            return route_cut(config, &self.zone, &mut store, &cut, name, record_type).await;
        }
        answer(config, &self.zone, &mut store, name, record_type).await
    }
}

pub struct SnapshotZoneHandler {
    origin: LowerName,
    config: SqlSourceConfig,
    state: RwLock<SnapshotState>,
    lookups: AtomicU64,
    lookup_failures: AtomicU64,
    builds: AtomicU64,
    build_failures: AtomicU64,
}

struct SnapshotState {
    snapshot: Arc<ZoneSnapshot>,
    generation: u64,
    built_at: Instant,
}

impl SnapshotZoneHandler {
    pub fn new(snapshot: ZoneSnapshot, config: SqlSourceConfig) -> Self {
        let origin = snapshot.origin().clone();
        Self {
            origin,
            config,
            state: RwLock::new(SnapshotState {
                snapshot: Arc::new(snapshot),
                generation: 0,
                built_at: Instant::now(),
            }),
            lookups: AtomicU64::new(0),
            lookup_failures: AtomicU64::new(0),
            builds: AtomicU64::new(1),
            build_failures: AtomicU64::new(0),
        }
    }

    /// Publish a rebuilt snapshot. The caller has already compared serials.
    pub fn replace(&self, snapshot: ZoneSnapshot) {
        // This runs on the refresh task, so a poisoned lock must not panic it.
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation += 1;
        state.snapshot = Arc::new(snapshot);
        state.built_at = Instant::now();
        self.builds.fetch_add(1, Ordering::Relaxed);
    }

    /// A rebuild that failed but left the previous snapshot answering.
    pub fn record_build_failure(&self) {
        self.build_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn serial(&self) -> u32 {
        self.current().serial()
    }

    pub fn authoritative(&self) -> bool {
        self.current().authoritative()
    }

    fn current(&self) -> Arc<ZoneSnapshot> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .clone()
    }

    pub fn stats_with_age(&self) -> (SnapshotZoneStats, Duration) {
        let (snapshot, generation, built_at) = {
            let state = self
                .state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                Arc::clone(&state.snapshot),
                state.generation,
                state.built_at,
            )
        };
        let age = built_at.elapsed();
        let stats = SnapshotZoneStats {
            serial: snapshot.serial(),
            authoritative: snapshot.authoritative(),
            epoch: generation,
            records: snapshot.records(),
            bytes: snapshot.bytes(),
            builds: self.builds.load(Ordering::Relaxed),
            build_failures: self.build_failures.load(Ordering::Relaxed),
            lookups: self.lookups.load(Ordering::Relaxed),
            lookup_failures: self.lookup_failures.load(Ordering::Relaxed),
        };
        (stats, age)
    }
}

#[async_trait::async_trait]
impl AuthorityHandler for SnapshotZoneHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.origin.zone_of(name) {
            return LookupControlFlow::Skip;
        }
        let snapshot = self.current();
        let authoritative = snapshot.authoritative();
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let outcome = snapshot
            .answer(&self.config, view, name, record_type)
            .await
            .map_err(|error| {
                self.lookup_failures.fetch_add(1, Ordering::Relaxed);
                // The explicit caps and CNAME loop guard are the only failures
                // left after a snapshot is built. Logged like the lazy path's
                // lookup failure, so a name that trips one is diagnosable.
                warn!(
                    zone = %self.origin,
                    name = %name,
                    record_type = %record_type,
                    error = %error,
                    "zone source lookup failed"
                );
                LookupError::ResponseCode(ResponseCode::ServFail)
            });
        enter_chain(authoritative, outcome)
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative()
    }
}

impl CachePurge for SnapshotZoneHandler {
    fn clear_all(&self) {}

    fn clear_name(&self, _name: &Name, _record_types: &[RecordType]) {}
}
