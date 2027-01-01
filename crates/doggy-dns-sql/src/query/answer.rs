//! Positive, negative and referral answers for an in-zone name.

use super::chase::chase_chain;
use super::wildcard::{WildcardMatch, wildcard_synthesis};
use super::{
    AnswerChoice, SqlSourceConfig, ZoneStore, answer_choice, apex_soa, cname_target_of,
    is_dnssec_type, is_weighted_type, minimal_any_record, negative,
};
use crate::error::SignedZoneError;
use crate::limits::{MAX_ADDITIONAL_RECORDS, MAX_ADDITIONAL_TARGETS};
use crate::zone::ZoneRow;
use anyhow::Result;
use doggy_dns_basic::AnyPolicy;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::sync::Arc;
use tracing::warn;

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
    // `docs/sql-zones.md#the-writers-contract`: signatures committed after load must fail closed, not be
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
    // The `zones` row is the only SOA source (see `docs/sql-zones.md`), so an apex `SOA`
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
        return match answer_choice(record_type, answers) {
            AnswerChoice::Plain(records) => positive_answer(store, zone, records).await,
            AnswerChoice::Weighted(records) => {
                let (answers, weights) = records.into_weighted();
                positive_weighted_answer(store, zone, answers, 0, weights).await
            }
            AnswerChoice::Empty => Ok(negative(
                store.negative_soa(config, zone),
                ResponseCode::NoError,
            )),
        };
    }
    // The apex exists even without a `names` row of its own: the `zones` row
    // makes it. Falling through to wildcard synthesis there would walk above
    // the zone and answer NXDOMAIN for every non-SOA type.
    if at_apex || store.names_has(name).await? {
        // A corrupt weight switch fails closed even when the name has no
        // address RRset to carry it through the record read above. Names that
        // do not exist cannot hold a switch row, so NXDOMAIN pays no extra read.
        if is_weighted_type(record_type) {
            store.check_weighted_switch(name).await?;
        }
        if record_type == RecordType::ANY {
            return any_answer(config, store, zone, name).await;
        }
        // A CNAME query is answered with the CNAME alone: following the chain
        // would answer a question the client did not ask.
        if record_type != RecordType::CNAME
            && let Some(chain) = store.rrset(name, name, RecordType::CNAME).await?
        {
            let target = cname_target_of(chain.as_slice())?;
            return chase_chain(
                config,
                store,
                zone,
                name,
                chain.into_vec(),
                target,
                record_type,
            )
            .await;
        }
        return Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NoError,
        ));
    }
    let Some(WildcardMatch {
        answers,
        weights,
        cname_target,
    }) = wildcard_synthesis(config, store, zone, name, record_type).await?
    else {
        return Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NXDomain,
        ));
    };
    match cname_target {
        Some(target) => chase_chain(config, store, zone, name, answers, target, record_type).await,
        // A wildcard without the queried type is NODATA, not NXDOMAIN: the name
        // was syntactically answered, so it is not "not found".
        _ if answers.is_empty() => Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NoError,
        )),
        _ => match weights {
            Some(weights) => positive_weighted_answer(store, zone, answers, 0, weights).await,
            None => positive_answer(store, zone, answers).await,
        },
    }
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
        return Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NoError,
        ));
    }
    referral(store, zone, cut).await
}

pub(super) async fn positive_weighted_answer<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: impl Into<Arc<[Record]>>,
    start: usize,
    weights: Arc<[u32]>,
) -> Result<AuthorityResponse> {
    let answers: Arc<[Record]> = answers.into();
    let additionals = additionals_for(store, zone, &answers).await?;
    Ok(AuthorityResponse::Weighted {
        answers,
        additionals: additionals.into(),
        start,
        weights,
        overlay: false,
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
            return Ok(negative(
                store.negative_soa(config, zone),
                ResponseCode::NoError,
            ));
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

/// An answer plus the in-bailiwick address records its answer records point at
/// (MX, SRV and NS targets). Records of any other type add nothing, so the
/// common `A`/`AAAA` answer pays no extra query.
pub(super) async fn positive_answer<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: impl Into<Arc<[Record]>>,
) -> Result<AuthorityResponse> {
    let answers: Arc<[Record]> = answers.into();
    let additionals = additionals_for(store, zone, &answers).await?;
    Ok(AuthorityResponse::Answer {
        answers,
        additionals: additionals.into(),
    })
}

/// The delegation at `cut`: its NS RRset in the authority section and glue for
/// the in-zone target names in the additional one. `AA=0` — the parent is not
/// authoritative for the child.
pub(super) async fn referral<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    cut: &LowerName,
) -> Result<AuthorityResponse> {
    let Some(authorities) = store.rrset(cut, cut, RecordType::NS).await? else {
        anyhow::bail!("cut {cut} has no NS rrset");
    };
    let additionals = additionals_for(store, zone, authorities.as_slice()).await?;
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
pub(crate) async fn additionals_for<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: &[Record],
) -> Result<Vec<Record>> {
    // Most answers are A/AAAA/CNAME and carry no additional target; allocate
    // the target list only on the first matching record. The list is capped at
    // MAX_ADDITIONAL_TARGETS, so a linear duplicate check beats a second set
    // allocation.
    let mut targets: Vec<LowerName> = Vec::new();
    'collect: for record in answers {
        let Some(target) = targets_of(&record.data) else {
            continue;
        };
        if !zone.origin.zone_of(target) {
            continue;
        }
        if targets.is_empty() {
            targets.reserve(MAX_ADDITIONAL_TARGETS + 1);
        }
        let target = LowerName::new(target);
        if targets.contains(&target) {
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
