//! In-memory snapshot authority for one SQL zone.
//!
//! The query path only touches the published [`ZoneSnapshot`]; the database is
//! read by the plugin-level refresh task when the zone is built or its serial
//! moves. `flush_cache` cannot purge immutable zone data, so it is a no-op here.

use crate::authority::classify;
use crate::query::{SqlSourceConfig, ZoneStore, answer, nearest_cut, route_cut};
use crate::zone::ZoneRow;
use crate::{LoadMode, SnapshotZoneStats};
use anyhow::Result;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;

/// One zone loaded into memory. The query path only reads this structure; it
/// holds no connection and no source, so a database outage cannot reach it.
pub struct ZoneSnapshot {
    zone: ZoneRow,
    cuts: HashSet<LowerName>,
    names: HashSet<LowerName>,
    rrsets: HashMap<LowerName, Vec<SnapshotRrset>>,
    records: usize,
    bytes: usize,
}

struct SnapshotRrset {
    record_type: RecordType,
    records: Arc<[Record]>,
}

struct SnapshotStore<'a> {
    names: &'a HashSet<LowerName>,
    cuts: &'a HashSet<LowerName>,
    rrsets: &'a HashMap<LowerName, Vec<SnapshotRrset>>,
}

impl SnapshotStore<'_> {
    fn rrset_at(&self, lookup: &LowerName, record_type: RecordType) -> Option<&SnapshotRrset> {
        self.rrsets
            .get(lookup)?
            .iter()
            .find(|rrset| rrset.record_type == record_type)
    }
}

impl ZoneStore for SnapshotStore<'_> {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.cuts.contains(name))
    }

    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.names.contains(name))
    }

    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<Vec<Record>>> {
        let Some(rrset) = self.rrset_at(lookup, record_type) else {
            return Ok(None);
        };
        let rewritten = (lookup != owner).then(|| Name::from(owner.clone()));
        Ok(Some(copied_records(rrset, rewritten.as_ref())))
    }

    async fn all_rrsets(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
    ) -> Result<Vec<(RecordType, Vec<Record>)>> {
        let Some(rrsets) = self.rrsets.get(lookup) else {
            return Ok(Vec::new());
        };
        let rewritten = (lookup != owner).then(|| Name::from(owner.clone()));
        Ok(rrsets
            .iter()
            .map(|rrset| (rrset.record_type, copied_records(rrset, rewritten.as_ref())))
            .collect())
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
    /// read: the zone row, its cut and name sets, and every RRset collected by
    /// owner with its type, TTL and records.
    pub(crate) fn assemble(
        zone: ZoneRow,
        cuts: HashSet<LowerName>,
        names: HashSet<LowerName>,
        rrsets: HashMap<LowerName, Vec<(RecordType, u32, Vec<Record>)>>,
        records: usize,
        bytes: usize,
    ) -> Self {
        let rrsets = rrsets
            .into_iter()
            .map(|(name, mut rrsets)| {
                // Keep ANY and wildcard-ANY order in step with the lazy source,
                // which reads types in ascending order.
                rrsets.sort_by_key(|(record_type, _, _)| u16::from(*record_type));
                let rrsets = rrsets
                    .into_iter()
                    .map(|(record_type, _, records)| SnapshotRrset {
                        record_type,
                        records: records.into(),
                    })
                    .collect();
                (name, rrsets)
            })
            .collect();
        Self {
            zone,
            cuts,
            names,
            rrsets,
            records,
            bytes,
        }
    }

    pub async fn answer(
        &self,
        config: &SqlSourceConfig,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<AuthorityResponse> {
        let mut store = SnapshotStore {
            names: &self.names,
            cuts: &self.cuts,
            rrsets: &self.rrsets,
        };
        // The lazy handler routes names at or below a cut before it reaches the
        // answer algorithm; a snapshot owns the same cut set in memory, so it
        // must route too or a delegated name would look like the parent's.
        if let Some(cut) = nearest_cut(&self.cuts, &self.zone.origin_lower, name) {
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
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.origin.zone_of(name) {
            return LookupControlFlow::Skip;
        }
        let snapshot = self.current();
        let authoritative = snapshot.authoritative();
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let outcome = snapshot
            .answer(&self.config, name, record_type)
            .await
            .map_err(|_| {
                self.lookup_failures.fetch_add(1, Ordering::Relaxed);
                // The explicit caps and CNAME loop guard are the only failures
                // left after a snapshot is built.
                LookupError::ResponseCode(ResponseCode::ServFail)
            });
        classify(authoritative, outcome)
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative()
    }
}

impl CachePurge for SnapshotZoneHandler {
    fn clear_all(&self) {}

    fn clear_name(&self, _name: &Name, _record_types: &[RecordType]) {}
}
