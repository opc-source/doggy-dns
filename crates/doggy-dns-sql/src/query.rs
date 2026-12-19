//! The answer algorithm shared by the lazy and snapshot stores.

use crate::error::SignedZoneError;
use crate::limits::{
    MAX_ADDITIONAL_RECORDS, MAX_ADDITIONAL_TARGETS, MAX_ANY_RECORDS, MAX_CNAME_LINKS,
    MAX_RRSETS_PER_NAME,
};
use crate::zone::ZoneRow;
use anyhow::{Context, Result};
use doggy_dns_basic::{AnyPolicy, MINIMAL_ANY_TTL};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::HINFO;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

/// The limits one answer is derived under. `Default` is the test configuration;
/// a plugin builds this from its `[[plugins]]` fields.
#[derive(Clone, Copy, Default)]
pub struct SqlSourceConfig {
    pub negative_ttl_cap: Option<u32>,
    pub any: AnyPolicy,
}

/// The data one answer is derived from. Lazy lookups implement this over the
/// read transaction; a snapshot implements it over its in-memory maps, so both
/// modes run the exact same answer algorithm.
pub(crate) trait ZoneStore: Send {
    async fn is_cut(&mut self, name: &LowerName) -> Result<bool>;
    async fn names_has(&mut self, name: &LowerName) -> Result<bool>;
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
    ) -> Result<Option<Vec<Record>>>;
    /// Full ANY in numeric type and ordinal order, capped as records load.
    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>>;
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
                if let Some(mut set) = self.rrset(target, target, record_type).await? {
                    set.truncate(remaining);
                    total += set.len();
                    records.extend(set);
                }
            }
            out.push(records);
        }
        Ok(out)
    }
    async fn has_dnssec(&mut self) -> Result<bool>;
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

/// The answer for a name at or below a delegation. The parent owns only the DS
/// at the cut; every other query is referred to the child, including the NS at
/// the cut and glue stored below it.
pub(crate) async fn route_cut<S: ZoneStore>(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    store: &mut S,
    cut: &LowerName,
    name: &LowerName,
    record_type: RecordType,
) -> Result<AuthorityResponse> {
    if cut == name && record_type == RecordType::DS {
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    referral(store, zone, cut).await
}

fn is_dnssec_type(record_type: RecordType) -> bool {
    matches!(
        record_type,
        RecordType::DS
            | RecordType::RRSIG
            | RecordType::NSEC
            | RecordType::DNSKEY
            | RecordType::NSEC3
            | RecordType::NSEC3PARAM
    )
}

/// One in-zone name, in this order: a delegation cut (the NS call yields the
/// referral, every name at or below it is routed by the lazy handler); `ANY`
/// (one synthesized `HINFO`, or all RRsets under `any = "full"`); the exact
/// RRset of the queried type; an in-zone CNAME
/// chased to the queried type; NODATA when the name exists without any of
/// those; then wildcard synthesis — a synthesized CNAME is chased like an exact
/// one — and NXDOMAIN when no wildcard matches.
pub(crate) async fn answer<S: ZoneStore>(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    store: &mut S,
    name: &LowerName,
    record_type: RecordType,
) -> Result<AuthorityResponse> {
    // Spec §8.4: signatures committed after load must fail closed, not be
    // served as ordinary data. A lazy zone re-reads this on every DNSSEC/`ANY`
    // source read, so a cache miss answers `SERVFAIL` while the rows exist (a
    // cached answer, a stale one within `max_stale_secs` included, keeps
    // serving until it is evicted); a snapshot checks only
    // when it is built, so its store always answers `false` and the rows stay
    // invisible until a serial bump rebuilds it.
    if (record_type == RecordType::ANY || is_dnssec_type(record_type)) && store.has_dnssec().await?
    {
        return Err(anyhow::Error::new(SignedZoneError {
            origin: zone.origin_lower.clone(),
        }));
    }
    // The cut is a delegation, not data: the parent is not authoritative for
    // anything at or below it, so a caller that reaches the source for the cut
    // (the lazy handler calls it with `NS`) gets the referral, never the parent's
    // copy of a record below the cut. The type is tested first so a non-NS
    // lookup — every ordinary query — pays no extra read.
    if record_type == RecordType::NS && store.is_cut(name).await? {
        return referral(store, zone, name).await;
    }
    // The `zones` row is the only SOA source (spec §6.4/§7.3), so an apex `SOA`
    // query is answered from it before the `names` check: the apex need not have
    // a `names` row of its own, and a stored SOA RRset is ignored.
    let at_apex = name == &zone.origin_lower;
    if at_apex && record_type == RecordType::SOA {
        return Ok(AuthorityResponse::Answer {
            answers: vec![apex_soa(zone)].into(),
            additionals: [].into(),
        });
    }
    // An exact RRset is the common answer, and trying it first removes two
    // reads (`names_has` and the CNAME probe) from
    // every positive hit; a chase or a miss pays one probe more instead. A node
    // holding a CNAME must not hold anything else (RFC 1034 §3.6.2), so a
    // compliant zone gets the same answer either way; only a non-canonical node
    // now answers the queried type instead of its CNAME. The probe also answers
    // a name whose `rrsets` rows exist without its `names` row: the writer
    // contract requires that row, and `ANY`/chain lookups still key on it, so
    // only non-conforming data sees this.
    if record_type != RecordType::ANY
        && let Some(answers) = store.rrset(name, name, record_type).await?
    {
        return positive_answer(store, zone, answers).await;
    }
    // The apex exists even without a `names` row of its own: the `zones` row
    // makes it. Falling through to wildcard synthesis there would walk above
    // the zone and answer NXDOMAIN for every non-SOA type.
    if at_apex || store.names_has(name).await? {
        if record_type == RecordType::ANY {
            return any_answer(config, store, zone, name).await;
        }
        // A CNAME query is answered with the CNAME alone: following the chain
        // would answer a question the client did not ask.
        if record_type != RecordType::CNAME
            && let Some(chain) = store.rrset(name, name, RecordType::CNAME).await?
        {
            let target = cname_target_of(&chain)?;
            return chase_chain(config, store, zone, name, chain, target, record_type).await;
        }
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    let Some(WildcardMatch {
        answers,
        cname_target,
    }) = wildcard_synthesis(config, store, zone, name, record_type).await?
    else {
        return Ok(negative(config, zone, ResponseCode::NXDomain));
    };
    match cname_target {
        Some(target) => chase_chain(config, store, zone, name, answers, target, record_type).await,
        // A wildcard without the queried type is NODATA, not NXDOMAIN: the name
        // was syntactically answered, so it is not "not found".
        _ if answers.is_empty() => Ok(negative(config, zone, ResponseCode::NoError)),
        _ => positive_answer(store, zone, answers).await,
    }
}

/// The records a wildcard synthesizes at a qname: every owner is the qname, not
/// the `*` label, and `cname_target` is set when the synthesized RRset is a
/// CNAME so the caller can chase it. `None` means no wildcard matched, so the
/// name is NXDOMAIN; empty `answers` mean the wildcard exists without the
/// queried type, which is NODATA — the name was syntactically answered, so it is
/// not "not found".
struct WildcardMatch {
    answers: Vec<Record>,
    cname_target: Option<LowerName>,
}

/// Synthesizes the wildcard answer for `qname`, shared by the exact-name-absent
/// path and a CNAME chase whose target has no `names` row of its own (RFC 4592:
/// the wildcard applies wherever the name does not exist).
async fn wildcard_synthesis<S: ZoneStore>(
    config: &SqlSourceConfig,
    store: &mut S,
    zone: &ZoneRow,
    qname: &LowerName,
    qtype: RecordType,
) -> Result<Option<WildcardMatch>> {
    let origin = zone.origin_lower.clone();
    // The qname does not exist, so the search starts at its parent and walks up
    // to the closest encloser. The apex is the encloser of last resort even when
    // it has no `names` row of its own (a zone's apex always exists).
    let encloser = store.closest_existing_encloser(qname, &origin).await?;
    if encloser.num_labels() == 0 {
        return Ok(None);
    }
    let wildcard = wildcard_name(&encloser)?;
    if !store.names_has(&wildcard).await? {
        return Ok(None);
    }
    if qtype == RecordType::ANY {
        if config.any == AnyPolicy::Minimal {
            // Same CNAME carve-out as the exact-name path: the wildcard's CNAME
            // is synthesized at the qname instead of the HINFO, and not chased
            // (the full-`ANY` answer never chases either).
            let answers = match store.rrset(&wildcard, qname, RecordType::CNAME).await? {
                Some(cname) => cname,
                None => vec![minimal_any_record(qname)],
            };
            return Ok(Some(WildcardMatch {
                answers,
                cname_target: None,
            }));
        }
        let answers = store.all_rrsets(&wildcard, qname).await?;
        return Ok(Some(WildcardMatch {
            answers,
            cname_target: None,
        }));
    }
    // A wildcard node holding a CNAME cannot hold anything else, so the CNAME is
    // synthesized for every qtype but CNAME itself (which answers the link alone).
    if qtype != RecordType::CNAME
        && let Some(answers) = store.rrset(&wildcard, qname, RecordType::CNAME).await?
    {
        let target = cname_target_of(&answers)?;
        return Ok(Some(WildcardMatch {
            answers,
            cname_target: Some(target),
        }));
    }
    if let Some(answers) = store.rrset(&wildcard, qname, qtype).await? {
        // `rrset` stamps the owner, so the records already carry the qname; the
        // `*` label itself never reaches the wire.
        return Ok(Some(WildcardMatch {
            answers,
            cname_target: None,
        }));
    }
    Ok(Some(WildcardMatch {
        answers: Vec::new(),
        cname_target: None,
    }))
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

/// Both exact and wildcard lookups supply the first link. Only targets inside
/// this zone and above delegation cuts can produce an authoritative negative.
async fn chase_chain<S: ZoneStore>(
    config: &SqlSourceConfig,
    store: &mut S,
    zone: &ZoneRow,
    start: &LowerName,
    mut answers: Vec<Record>,
    mut current: LowerName,
    qtype: RecordType,
) -> Result<AuthorityResponse> {
    let mut seen = HashSet::with_capacity(MAX_CNAME_LINKS + 1);
    seen.insert(start.clone());
    let mut links = 1;
    let response_code = loop {
        if !seen.insert(current.clone()) {
            warn!(zone = %zone.origin_lower, "CNAME loop while chasing {start}");
            anyhow::bail!("CNAME loop at {current}");
        }
        if !zone.origin_lower.zone_of(&current)
            || store.any_cut_between(&zone.origin_lower, &current).await?
        {
            return positive_answer(store, zone, answers).await;
        }
        let at_apex = current == zone.origin_lower;
        if at_apex && qtype == RecordType::SOA {
            answers.push(apex_soa(zone));
            return positive_answer(store, zone, answers).await;
        }
        if at_apex || store.names_has(&current).await? {
            if let Some(records) = store.rrset(&current, &current, qtype).await? {
                answers.extend(records);
                return positive_answer(store, zone, answers).await;
            }
            let Some(chain) = store.rrset(&current, &current, RecordType::CNAME).await? else {
                break ResponseCode::NoError;
            };
            current = cname_target_of(&chain)?;
            answers.extend(chain);
        } else {
            let Some(synthesized) =
                wildcard_synthesis(config, store, zone, &current, qtype).await?
            else {
                break ResponseCode::NXDomain;
            };
            if synthesized.answers.is_empty() {
                break ResponseCode::NoError;
            }
            answers.extend(synthesized.answers);
            let Some(next) = synthesized.cname_target else {
                return positive_answer(store, zone, answers).await;
            };
            current = next;
        }
        links += 1;
        if links > MAX_CNAME_LINKS {
            warn!(zone = %zone.origin_lower, "CNAME chain from {start} exceeds {MAX_CNAME_LINKS} links");
            anyhow::bail!("CNAME chain exceeds {MAX_CNAME_LINKS} links");
        }
    };
    Ok(AuthorityResponse::ChainedNegative {
        response_code,
        answers: answers.into(),
        soa: negative_soa(config, zone),
    })
}

/// The `ANY` answer at a name that exists: the full expansion, or the RFC 8482
/// minimal `HINFO` — which keeps one small query from expanding the whole name
/// while still giving a client something cacheable, so it is not retried
/// elsewhere.
async fn any_answer<S: ZoneStore>(
    config: &SqlSourceConfig,
    store: &mut S,
    zone: &ZoneRow,
    name: &LowerName,
) -> Result<AuthorityResponse> {
    if config.any == AnyPolicy::Full {
        let mut answers = store.all_rrsets(name, name).await?;
        if name == &zone.origin_lower {
            answers.insert(0, apex_soa(zone));
        } else if answers.is_empty() {
            return Ok(negative(config, zone, ResponseCode::NoError));
        }
        return positive_answer(store, zone, answers).await;
    }
    // RFC 8482 §4.2 only synthesizes the HINFO when the name has no CNAME; a
    // CNAME answers every qtype, ANY included.
    if let Some(cname) = store.rrset(name, name, RecordType::CNAME).await? {
        return positive_answer(store, zone, cname).await;
    }
    Ok(AuthorityResponse::Answer {
        answers: vec![minimal_any_record(name)].into(),
        additionals: [].into(),
    })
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

fn wildcard_name(encloser: &LowerName) -> Result<LowerName> {
    // Build the label structurally: formatting the name and re-parsing it can
    // fail for a label the display has to escape (`$`, a space, a backslash),
    // and a stored zone may hold one. An over-long name is an error here, not a
    // panic in the DNS worker.
    Name::from(encloser.clone())
        .prepend_label("*")
        .map(LowerName::from)
        .with_context(|| format!("wildcard name for {encloser}"))
}

/// An answer plus the in-bailiwick address records its answer records point at
/// (MX, SRV and NS targets). Records of any other type add nothing, so the
/// common `A`/`AAAA` answer pays no extra query.
async fn positive_answer<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: Vec<Record>,
) -> Result<AuthorityResponse> {
    let additionals = additionals_for(store, zone, &answers).await?;
    Ok(AuthorityResponse::Answer {
        answers: answers.into(),
        additionals: additionals.into(),
    })
}

/// The delegation at `cut`: its NS RRset in the authority section and glue for
/// the in-zone target names in the additional one. `AA=0` — the parent is not
/// authoritative for the child.
async fn referral<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    cut: &LowerName,
) -> Result<AuthorityResponse> {
    let Some(authorities) = store.rrset(cut, cut, RecordType::NS).await? else {
        anyhow::bail!("cut {cut} has no NS rrset");
    };
    let additionals = additionals_for(store, zone, &authorities).await?;
    Ok(AuthorityResponse::Referral {
        authorities: authorities.into(),
        additionals: additionals.into(),
    })
}

/// Address records for the in-bailiwick targets of `answers`, in answer order.
/// A target outside the zone gets no glue: this source holds the parent's data,
/// so a row filed under an out-of-zone name is not the parent's to serve. Both
/// address families are added — a target offering only `AAAA` still needs its
/// address on the wire. A target named twice is read once, so no record is
/// repeated in the additional section.
async fn additionals_for<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: &[Record],
) -> Result<Vec<Record>> {
    // Most answers are A/AAAA/CNAME and carry no additional target; allocate
    // the target list and seen set only on the first matching record.
    let mut targets: Vec<LowerName> = Vec::new();
    let mut seen: HashSet<LowerName> = HashSet::new();
    'collect: for record in answers {
        let Some(target) = targets_of(&record.data) else {
            continue;
        };
        if !zone.origin.zone_of(target) {
            continue;
        }
        if targets.is_empty() {
            targets.reserve(MAX_ADDITIONAL_TARGETS + 1);
            seen.reserve(MAX_ADDITIONAL_TARGETS + 1);
        }
        let target = LowerName::from(target.clone());
        if !seen.insert(target.clone()) {
            continue;
        }
        targets.push(target);
        if targets.len() > MAX_ADDITIONAL_TARGETS {
            warn!(
                zone = %zone.origin_lower,
                name = %record.name,
                "truncating additional-section targets to {MAX_ADDITIONAL_TARGETS}"
            );
            break 'collect;
        }
    }
    let targets = &targets[..targets.len().min(MAX_ADDITIONAL_TARGETS)];
    // One over the cap tells us whether the section was cut, without letting
    // the store decode a whole excess.
    let records_by_target = store
        .additional_records(targets, MAX_ADDITIONAL_RECORDS + 1)
        .await?;
    let total: usize = records_by_target.iter().map(Vec::len).sum();
    if total > MAX_ADDITIONAL_RECORDS {
        warn!(
            zone = %zone.origin_lower,
            "truncating additional-section records to {MAX_ADDITIONAL_RECORDS}"
        );
    }
    let mut additionals = Vec::with_capacity(total.min(MAX_ADDITIONAL_RECORDS));
    for records in records_by_target {
        let remaining = MAX_ADDITIONAL_RECORDS - additionals.len();
        additionals.extend(records.into_iter().take(remaining));
    }
    Ok(additionals)
}

/// The name an answer record points at, when the type carries a target the
/// additional section may hold addresses for. Every such type has exactly one
/// target, so this borrows it instead of building a list per record.
fn targets_of(data: &RData) -> Option<&Name> {
    match data {
        RData::MX(mx) => Some(&mx.exchange),
        RData::SRV(srv) => Some(&srv.target),
        RData::NS(ns) => Some(&ns.0),
        _ => None,
    }
}

/// Build a negative answer with the zone's SOA clamped to the negative TTL.
fn negative(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    response_code: ResponseCode,
) -> AuthorityResponse {
    AuthorityResponse::Negative {
        response_code,
        soa: negative_soa(config, zone),
    }
}

fn negative_soa(config: &SqlSourceConfig, zone: &ZoneRow) -> Arc<Record> {
    let mut negative_ttl = zone.minimum.min(zone.soa_ttl);
    if let Some(cap) = config.negative_ttl_cap {
        negative_ttl = negative_ttl.min(cap);
    }
    Arc::new(Record::from_rdata(
        zone.origin.clone(),
        negative_ttl,
        RData::SOA(zone.soa.clone()),
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use crate::LoadMode;
    use crate::limits::MAX_ADDITIONAL_RECORDS;
    use hickory_proto::rr::rdata::{A, MX, SOA};
    use std::net::Ipv4Addr;
    use std::str::FromStr;

    struct ManyA;

    impl ZoneStore for ManyA {
        async fn is_cut(&mut self, _name: &LowerName) -> Result<bool> {
            Ok(false)
        }
        async fn names_has(&mut self, _name: &LowerName) -> Result<bool> {
            Ok(false)
        }
        async fn rrset(
            &mut self,
            _lookup: &LowerName,
            owner: &LowerName,
            record_type: RecordType,
        ) -> Result<Option<Vec<Record>>> {
            if record_type != RecordType::A {
                return Ok(None);
            }
            let records = (0u32..1024)
                .map(|index| {
                    let ip = Ipv4Addr::from(0x0a00_0000 + index);
                    Record::from_rdata(Name::from(owner.clone()), 60, RData::A(A(ip)))
                })
                .collect();
            Ok(Some(records))
        }
        async fn all_rrsets(
            &mut self,
            _lookup: &LowerName,
            _owner: &LowerName,
        ) -> Result<Vec<Record>> {
            Ok(Vec::new())
        }
        async fn has_dnssec(&mut self) -> Result<bool> {
            Ok(false)
        }
    }

    fn zone_row() -> ZoneRow {
        let origin = Name::from_str("example.com.").unwrap();
        let origin_lower = LowerName::from(origin.clone());
        let soa = SOA::new(origin.clone(), origin.clone(), 1, 60, 60, 60, 60);
        ZoneRow {
            id: 1,
            origin,
            origin_lower,
            soa,
            soa_ttl: 60,
            serial: 1,
            minimum: 60,
            authoritative: true,
            load_mode: LoadMode::Lazy,
        }
    }

    #[tokio::test]
    async fn additional_records_are_capped_in_total() {
        let answers: Vec<Record> = (0..8)
            .map(|index| {
                Record::from_rdata(
                    Name::from_str("www.example.com.").unwrap(),
                    60,
                    RData::MX(MX::new(
                        10,
                        Name::from_str(&format!("mx{index}.example.com.")).unwrap(),
                    )),
                )
            })
            .collect();
        let mut store = ManyA;
        let zone = zone_row();
        let additionals = additionals_for(&mut store, &zone, &answers)
            .await
            .expect("additional records");
        assert_eq!(additionals.len(), MAX_ADDITIONAL_RECORDS);
        assert_eq!(MAX_ADDITIONAL_RECORDS, 4096);
    }
}
