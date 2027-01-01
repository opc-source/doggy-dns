//! The answer algorithm shared by the lazy and snapshot stores.

use crate::limits::{MAX_ANY_RECORDS, MAX_RRSETS_PER_NAME};
use crate::zone::ZoneRow;
use anyhow::{Context, Result};
use doggy_dns_basic::{AnyPolicy, MINIMAL_ANY_TTL};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::HINFO;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::collections::HashSet;
use std::sync::Arc;

mod answer;
mod chase;
mod wildcard;

pub(crate) use answer::{answer, route_cut};

/// The limits one answer is derived under. `Default` is the test configuration;
/// a plugin builds this from its `[[plugins]]` fields.
#[derive(Clone, Copy, Default)]
pub struct SqlSourceConfig {
    pub negative_ttl_cap: Option<u32>,
    pub any: AnyPolicy,
}

/// One RRset returned by a store. A snapshot hands out a shared slice without
/// copying; a lazy read owns the freshly decoded records.
pub(crate) enum RecordSet {
    Shared {
        records: Arc<[Record]>,
        weights: Arc<[u32]>,
        weighted: bool,
    },
    Owned {
        records: Vec<Record>,
        weights: Vec<u32>,
        weighted: bool,
    },
}

impl RecordSet {
    pub(crate) fn as_slice(&self) -> &[Record] {
        match self {
            Self::Shared { records, .. } => records,
            Self::Owned { records, .. } => records,
        }
    }

    pub(crate) fn weights(&self) -> &[u32] {
        match self {
            Self::Shared { weights, .. } => weights,
            Self::Owned { weights, .. } => weights,
        }
    }

    pub(crate) fn weighted(&self) -> bool {
        match self {
            Self::Shared { weighted, .. } | Self::Owned { weighted, .. } => *weighted,
        }
    }

    fn map<T>(
        self,
        shared: impl FnOnce(Arc<[Record]>, Arc<[u32]>) -> T,
        owned: impl FnOnce(Vec<Record>, Vec<u32>) -> T,
    ) -> T {
        match self {
            Self::Shared {
                records, weights, ..
            } => shared(records, weights),
            Self::Owned {
                records, weights, ..
            } => owned(records, weights),
        }
    }

    pub(crate) fn into_vec(self) -> Vec<Record> {
        self.map(|records, _| records.to_vec(), |records, _| records)
    }

    pub(crate) fn into_weighted(self) -> (Arc<[Record]>, Arc<[u32]>) {
        self.map(
            |records, weights| (records, weights),
            |records, weights| (records.into(), weights.into()),
        )
    }

    pub(crate) fn into_vec_and_weights(self) -> (Vec<Record>, Arc<[u32]>) {
        self.map(
            |records, weights| (records.to_vec(), weights),
            |records, weights| (records, weights.into()),
        )
    }
}

impl From<RecordSet> for Arc<[Record]> {
    fn from(records: RecordSet) -> Self {
        records.map(|records, _| records, |records, _| records.into())
    }
}

/// The data one answer is derived from. Lazy lookups implement this over the
/// read transaction; a snapshot implements it over its in-memory maps, so both
/// modes run the exact same answer algorithm.
pub(crate) trait ZoneStore: Send {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool>;
    async fn names_has(&mut self, name: &LowerName) -> Result<bool>;
    /// Reject a corrupt `names.weighted` switch for a stored owner. A snapshot
    /// build validates every declared-view row up front, so its store no-ops.
    async fn check_weighted_switch(&mut self, _name: &LowerName) -> Result<()> {
        Ok(())
    }
    /// Whether any label strictly below `origin` on `name`'s path is a cut.
    async fn any_cut_between(&mut self, origin: &LowerName, name: &LowerName) -> Result<bool> {
        if !origin.zone_of(name) {
            return Ok(false);
        }
        let mut probe = name.clone();
        while probe != *origin {
            if self.is_cut(&probe).await? {
                return Ok(true);
            }
            probe = probe.base_name();
        }
        Ok(false)
    }
    /// The closest existing ancestor of `name` at or below `origin`; the apex
    /// is the encloser of last resort even without a names row.
    async fn closest_existing_encloser(
        &mut self,
        name: &LowerName,
        origin: &LowerName,
    ) -> Result<LowerName> {
        let mut encloser = name.base_name();
        while encloser != *origin {
            if encloser.num_labels() == 0 {
                return Ok(origin.clone());
            }
            if self.names_has(&encloser).await? {
                return Ok(encloser);
            }
            encloser = encloser.base_name();
        }
        Ok(origin.clone())
    }
    /// The records of `record_type` stored at `lookup`, stamped with `owner`.
    /// `lookup` and `owner` differ for wildcard synthesis, where the `*` label
    /// is read but the qname is what reaches the wire.
    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>>;
    /// Full ANY in numeric type and ordinal order, capped as records load.
    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>>;
    /// The negative-answer SOA. Snapshots precompute it per zone; the default
    /// builds it from the zone row for every answer.
    fn negative_soa(&self, config: &SqlSourceConfig, zone: &ZoneRow) -> Arc<Record> {
        negative_soa(config, zone)
    }
    /// Address records for each additional target, in target order (A before
    /// AAAA), returning at most `limit` records in total. The default performs
    /// two `rrset` reads per target; a remote store can batch them into one
    /// statement.
    async fn additional_records(
        &mut self,
        targets: &[LowerName],
        limit: usize,
    ) -> Result<Vec<Vec<Record>>> {
        let mut out = Vec::with_capacity(targets.len());
        let mut total = 0usize;
        for target in targets {
            let mut records = Vec::new();
            for record_type in [RecordType::A, RecordType::AAAA] {
                let remaining = limit - total;
                if remaining == 0 {
                    break;
                }
                if let Some(set) = self.rrset(target, target, record_type).await? {
                    let records_slice = set.as_slice();
                    let take = records_slice.len().min(remaining);
                    total += take;
                    records.extend_from_slice(&records_slice[..take]);
                }
            }
            out.push(records);
        }
        Ok(out)
    }
    async fn has_dnssec(&mut self) -> Result<bool>;
}

/// Whether a query type consumes the owner name's weight switch. Only A/AAAA
/// answers are weighted; full `ANY`, glue and referrals keep every stored
/// record regardless of the switch or its weights.
pub(crate) fn is_weighted_type(record_type: RecordType) -> bool {
    matches!(record_type, RecordType::A | RecordType::AAAA)
}

/// Whether an answer of `record_type` is returned as weighted candidates: the
/// type must consume the switch and the stored owner's switch must be on.
pub(crate) fn weighted_for(record_type: RecordType, switch_on: bool) -> bool {
    is_weighted_type(record_type) && switch_on
}

enum AnswerChoice {
    Plain(RecordSet),
    Weighted(RecordSet),
    Empty,
}

fn answer_choice(record_type: RecordType, set: RecordSet) -> AnswerChoice {
    if !weighted_for(record_type, set.weighted()) {
        return AnswerChoice::Plain(set);
    }
    if set.weights().iter().all(|&weight| weight == 0) {
        return AnswerChoice::Empty;
    }
    AnswerChoice::Weighted(set)
}

/// The closest delegation cut at or above `name`, in the selected view or in
/// `default`: a default cut applies to every view, and a view can only add its
/// own, never cancel default's. The apex is never a delegation of itself, so
/// the walk stops before it.
pub(crate) fn nearest_cut(
    view_cuts: Option<&HashSet<LowerName>>,
    default_cuts: Option<&HashSet<LowerName>>,
    origin: &LowerName,
    name: &LowerName,
) -> Option<LowerName> {
    if !origin.zone_of(name) {
        return None;
    }
    if view_cuts.is_none_or(HashSet::is_empty) && default_cuts.is_none_or(HashSet::is_empty) {
        return None;
    }
    let mut probe = name.clone();
    while probe != *origin {
        if view_cuts.is_some_and(|cuts| cuts.contains(&probe))
            || default_cuts.is_some_and(|cuts| cuts.contains(&probe))
        {
            return Some(probe);
        }
        probe = probe.base_name();
    }
    None
}

/// DS, RRSIG, NSEC, DNSKEY, NSEC3, NSEC3PARAM. The SQL predicate and the
/// Rust-side check share this list so a signed zone cannot slip past one of
/// them.
pub(crate) const DNSSEC_TYPE_CODES: [u16; 6] = [43, 46, 47, 48, 50, 51];

fn is_dnssec_type(record_type: RecordType) -> bool {
    DNSSEC_TYPE_CODES.contains(&u16::from(record_type))
}

/// The target of the first CNAME in `records`.
fn cname_target_of(records: &[Record]) -> Result<LowerName> {
    let target = records
        .iter()
        .find_map(|record| match &record.data {
            RData::CNAME(cname) => Some(cname.0.clone()),
            _ => None,
        })
        .context("CNAME record without CNAME rdata")?;
    Ok(LowerName::from(target))
}

fn minimal_any_record(qname: &LowerName) -> Record {
    Record::from_rdata(
        Name::from(qname.clone()),
        MINIMAL_ANY_TTL,
        RData::HINFO(HINFO::new("RFC8482".to_owned(), String::new())),
    )
}

/// Charge the synthesized SOA as one set and one record before copying more rows.
pub(crate) fn ensure_any_limits(
    label: &LowerName,
    sets: usize,
    records: usize,
    apex: bool,
) -> Result<()> {
    let soa = usize::from(apex);
    anyhow::ensure!(
        sets + soa <= MAX_RRSETS_PER_NAME,
        "{label} holds more than {MAX_RRSETS_PER_NAME} RRsets"
    );
    anyhow::ensure!(
        records + soa <= MAX_ANY_RECORDS,
        "ANY answer at {label} exceeds {MAX_ANY_RECORDS} records"
    );
    Ok(())
}

/// The apex SOA the `zones` row holds, at the row's own TTL.
pub(crate) fn apex_soa(zone: &ZoneRow) -> Record {
    Record::from_rdata(
        zone.origin.clone(),
        zone.soa_ttl,
        RData::SOA(zone.soa.clone()),
    )
}

/// Build a negative answer with the zone's SOA clamped to the negative TTL.
fn negative(soa: Arc<Record>, response_code: ResponseCode) -> AuthorityResponse {
    AuthorityResponse::Negative { response_code, soa }
}

pub(crate) fn negative_ttl(base: u32, cap: Option<u32>) -> u32 {
    cap.map_or(base, |cap| base.min(cap))
}

pub(crate) fn negative_ttl_of_soa(soa: &Record) -> u32 {
    match &soa.data {
        RData::SOA(data) => data.minimum.min(soa.ttl),
        _ => soa.ttl,
    }
}

pub(crate) fn negative_soa(config: &SqlSourceConfig, zone: &ZoneRow) -> Arc<Record> {
    let ttl = negative_ttl(zone.minimum.min(zone.soa_ttl), config.negative_ttl_cap);
    Arc::new(Record::from_rdata(
        zone.origin.clone(),
        ttl,
        RData::SOA(zone.soa.clone()),
    ))
}

#[cfg(test)]
mod tests;
