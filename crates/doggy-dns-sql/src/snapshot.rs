//! In-memory snapshot authority for one SQL zone.
//!
//! The query path only touches the published [`ZoneSnapshot`]; the database is
//! read by the plugin-level refresh task when the zone is built or its serial
//! moves. Cache purge targets the lazy cache; immutable snapshot data is
//! untouched.

use crate::query::{
    RecordSet, SqlSourceConfig, ZoneStore, answer, ensure_any_limits, nearest_cut, negative_soa,
    route_cut, weighted_for,
};
use crate::zone::ZoneRow;
use crate::{LoadMode, SnapshotZoneStats};
use anyhow::Result;
use doggy_dns_basic::view::DEFAULT_VIEW_ID;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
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
    /// selected view does not hold (see `docs/views.md#merged-read`).
    views: HashMap<u32, ViewData>,
    /// The zone's SOA at its uncapped negative TTL: NXDOMAIN and NODATA reuse
    /// this allocation instead of rebuilding the record on every query.
    negative_soa: Arc<Record>,
    records: usize,
    bytes: usize,
}

/// One view's rows within a snapshot. Its names and cuts are the union partners
/// of `default`'s; its RRsets shadow `default`'s per type.
#[derive(Default)]
pub(crate) struct ViewData {
    pub(crate) names: HashSet<LowerName>,
    pub(crate) cuts: HashSet<LowerName>,
    pub(crate) weighted_names: HashSet<LowerName>,
    pub(crate) rrsets: HashMap<LowerName, Vec<SnapshotRrset>>,
}

pub(crate) struct SnapshotRrset {
    pub(crate) record_type: RecordType,
    pub(crate) records: Arc<[Record]>,
    pub(crate) weights: Arc<[u32]>,
}

/// Build-time rows before they are frozen into [`SnapshotRrset`]s.
pub(crate) struct SnapshotRrsetBuilder {
    pub(crate) record_type: RecordType,
    pub(crate) records: Vec<Record>,
    pub(crate) weights: Vec<u32>,
}

/// The selected view's rows layered over `default`'s. Every read tries the view
/// first and falls back to `default`; cuts and names are unions, because a view
/// adds to `default` rather than replacing it.
struct MergedSnapshotStore<'a> {
    origin: &'a LowerName,
    view: Option<&'a ViewData>,
    default: &'a ViewData,
    negative_soa: &'a Arc<Record>,
}

impl ViewData {
    fn sets(&self, name: &LowerName) -> &[SnapshotRrset] {
        self.rrsets.get(name).map_or(&[], Vec::as_slice)
    }

    fn rrset(&self, name: &LowerName, ty: RecordType) -> Option<&SnapshotRrset> {
        let sets = self.sets(name);
        let index = sets
            .binary_search_by_key(&u16::from(ty), |set| u16::from(set.record_type))
            .ok()?;
        Some(&sets[index])
    }
}

impl ZoneStore for MergedSnapshotStore<'_> {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.view.is_some_and(|v| v.cuts.contains(name)) || self.default.cuts.contains(name))
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.view.is_some_and(|v| v.names.contains(name)) || self.default.names.contains(name))
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>> {
        let Some(set) = self
            .view
            .and_then(|v| v.rrset(lookup, record_type))
            .or_else(|| self.default.rrset(lookup, record_type))
        else {
            return Ok(None);
        };
        let switch_on = self
            .view
            .is_some_and(|view| view.weighted_names.contains(lookup))
            || self.default.weighted_names.contains(lookup);
        let weighted = weighted_for(record_type, switch_on);
        if lookup == owner {
            return Ok(Some(RecordSet::Shared {
                records: Arc::clone(&set.records),
                weights: Arc::clone(&set.weights),
                weighted,
            }));
        }
        // Wildcard synthesis rewrites every owner, so this path still copies.
        let owner = Name::from(owner.clone());
        Ok(Some(RecordSet::Owned {
            records: set
                .records
                .iter()
                .map(|record| Record::from_rdata(owner.clone(), record.ttl, record.data.clone()))
                .collect(),
            weights: set.weights.to_vec(),
            weighted,
        }))
    }

    fn negative_soa(&self, _config: &SqlSourceConfig, _zone: &ZoneRow) -> Arc<Record> {
        Arc::clone(self.negative_soa)
    }

    async fn additional_records(
        &mut self,
        targets: &[LowerName],
        limit: usize,
    ) -> Result<Vec<Vec<Record>>> {
        let mut out = Vec::with_capacity(targets.len());
        let mut total = 0usize;
        for target in targets {
            let mut records = Vec::new();
            let mut remaining = limit.saturating_sub(total);
            if remaining > 0 {
                for record_type in [RecordType::A, RecordType::AAAA] {
                    if remaining == 0 {
                        break;
                    }
                    // The view's RRset shadows `default`'s per type only when it
                    // holds records; weight never applies to glue.
                    let Some(set) = self
                        .view
                        .and_then(|view| {
                            view.rrset(target, record_type)
                                .filter(|set| !set.records.is_empty())
                        })
                        .or_else(|| self.default.rrset(target, record_type))
                    else {
                        continue;
                    };
                    let take = set.records.len().min(remaining);
                    records.extend_from_slice(&set.records[..take]);
                    remaining -= take;
                    total += take;
                }
            }
            out.push(records);
        }
        Ok(out)
    }

    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>> {
        let rewritten = (lookup != owner).then(|| Name::from(owner.clone()));
        // Both slices are sorted at build time. Equal types consume both
        // heads and emit only the override, preserving each RRset's order.
        let mut overrides = self
            .view
            .map_or(&[][..], |v| v.sets(lookup))
            .iter()
            .peekable();
        let mut defaults = self.default.sets(lookup).iter().peekable();
        let mut out = Vec::new();
        let apex = lookup == self.origin;
        let mut count = 0;
        loop {
            let next = match (overrides.peek(), defaults.peek()) {
                (Some(a), Some(b)) if u16::from(a.record_type) <= u16::from(b.record_type) => {
                    if a.record_type == b.record_type {
                        defaults.next();
                    }
                    overrides.next()
                }
                (_, Some(_)) => defaults.next(),
                _ => overrides.next(),
            };
            let Some(set) = next else { break };
            count += 1;
            ensure_any_limits(owner, count, out.len() + set.records.len(), apex)?;
            out.extend(copied_records(set, rewritten.as_ref()));
        }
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
fn copied_records<'a>(
    rrset: &'a SnapshotRrset,
    rewritten: Option<&'a Name>,
) -> impl Iterator<Item = Record> + 'a {
    rrset.records.iter().map(move |record| match rewritten {
        Some(owner) => Record::from_rdata(owner.clone(), record.ttl, record.data.clone()),
        None => record.clone(),
    })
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
        views.entry(DEFAULT_VIEW_ID).or_default();
        let negative_ttl = zone.minimum.min(zone.soa_ttl);
        let negative_soa = Arc::new(Record::from_rdata(
            zone.origin.clone(),
            negative_ttl,
            RData::SOA(zone.soa.clone()),
        ));
        Self {
            zone,
            views,
            negative_soa,
            records,
            bytes,
        }
    }

    /// The negative SOA for `config`: the precomputed record when the cap
    /// leaves its TTL unchanged, otherwise one record built for the cap. The
    /// handler caches the result once per installed snapshot; this method is
    /// for direct callers and tests.
    fn negative_soa_for(&self, config: &SqlSourceConfig) -> Arc<Record> {
        let base_ttl = self.zone.minimum.min(self.zone.soa_ttl);
        if crate::query::negative_ttl(base_ttl, config.negative_ttl_cap) < base_ttl {
            negative_soa(config, &self.zone)
        } else {
            Arc::clone(&self.negative_soa)
        }
    }

    pub async fn answer(
        &self,
        config: &SqlSourceConfig,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<AuthorityResponse> {
        let negative_soa = self.negative_soa_for(config);
        self.answer_with_soa(config, &negative_soa, view, name, record_type)
            .await
    }

    async fn answer_with_soa(
        &self,
        config: &SqlSourceConfig,
        negative_soa: &Arc<Record>,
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
        let view_data = if view == DEFAULT_VIEW_ID {
            None
        } else {
            self.views.get(&view)
        };
        let mut store = MergedSnapshotStore {
            origin: &self.zone.origin_lower,
            view: view_data,
            default,
            negative_soa,
        };
        // The lazy handler routes names at or below a cut before it reaches the
        // answer algorithm; a snapshot owns the same cut sets in memory, so it
        // must route too or a delegated name would look like the parent's. A
        // default cut applies to every view; a view's own cuts are added on top.
        if let Some(cut) = nearest_cut(
            view_data.map(|v| &v.cuts),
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
    /// `snapshot`'s negative SOA for this handler's fixed [`SqlSourceConfig`],
    /// computed when the snapshot is installed so negative answers never
    /// rebuild the record.
    negative_soa: Arc<Record>,
    generation: u64,
    built_at: Instant,
}

impl SnapshotZoneHandler {
    pub fn new(snapshot: ZoneSnapshot, config: SqlSourceConfig) -> Self {
        let origin = snapshot.origin().clone();
        let negative_soa = snapshot.negative_soa_for(&config);
        Self {
            origin,
            config,
            state: RwLock::new(SnapshotState {
                snapshot: Arc::new(snapshot),
                negative_soa,
                generation: 0,
                built_at: Instant::now(),
            }),
            lookups: AtomicU64::new(0),
            lookup_failures: AtomicU64::new(0),
            builds: AtomicU64::new(1),
            build_failures: AtomicU64::new(0),
        }
    }

    /// Snapshot generation, bumped by every [`Self::replace`]. A pending build
    /// captures it so a view reload's replacement cannot be overwritten.
    pub fn generation(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    /// Publish a rebuilt snapshot. The caller has already compared serials.
    pub fn replace(&self, snapshot: ZoneSnapshot) {
        self.install(snapshot, None);
    }

    /// Publish a rebuilt snapshot only if no view reload replaced it since
    /// `expected`. The generation check and swap share one write lock, so a
    /// concurrent reload cannot slip between them.
    pub fn replace_if_generation(&self, expected: u64, snapshot: ZoneSnapshot) -> bool {
        self.install(snapshot, Some(expected))
    }

    fn install(&self, snapshot: ZoneSnapshot, expected: Option<u64>) -> bool {
        // This runs on the refresh task, so a poisoned lock must not panic it.
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if expected.is_some_and(|generation| state.generation != generation) {
            return false;
        }
        state.generation += 1;
        state.negative_soa = snapshot.negative_soa_for(&self.config);
        state.snapshot = Arc::new(snapshot);
        state.built_at = Instant::now();
        self.builds.fetch_add(1, Ordering::Relaxed);
        true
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
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&state.snapshot)
    }

    fn current_with_soa(&self) -> (Arc<ZoneSnapshot>, Arc<Record>) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (Arc::clone(&state.snapshot), Arc::clone(&state.negative_soa))
    }

    pub(crate) async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.origin.zone_of(name) {
            return None;
        }
        let (snapshot, negative_soa) = self.current_with_soa();
        let authoritative = snapshot.authoritative();
        let (result, reason) = match snapshot
            .answer_with_soa(&self.config, &negative_soa, view, name, record_type)
            .await
        {
            Ok(response) => crate::explain::classify_response(&response, authoritative),
            Err(_) => (None, Some("lookup_error")),
        };
        Some(AuthorityExplain {
            matched_zone: Some(self.origin.clone()),
            authoritative: Some(authoritative),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("snapshot"),
                cache: None,
                soa_serial: Some(snapshot.serial()),
                result,
            }),
            reason,
        })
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
        let (snapshot, negative_soa) = self.current_with_soa();
        let authoritative = snapshot.authoritative();
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let outcome = snapshot
            .answer_with_soa(&self.config, &negative_soa, view, name, record_type)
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

#[cfg(test)]
mod tests;
