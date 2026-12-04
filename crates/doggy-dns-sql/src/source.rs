//! Read-only SQLite zone source.
//!
//! Every read runs on a read-only connection; the zone row, its cuts and the
//! answer come from one read transaction, so the serial returned with an answer
//! is the snapshot that answer was derived from.

use crate::lazy::{LookupResult, ZoneMetadata, ZoneSource};
use crate::rdata;
use anyhow::{Context, Result};
use async_trait::async_trait;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Acquire, Row, SqliteConnection, SqlitePool};
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use tracing::warn;

#[derive(Clone, Copy, Default)]
pub struct SqlSourceConfig {
    pub negative_ttl_cap: Option<u32>,
}

/// A zone this phase refuses to serve because it carries DNSSEC RRsets. It is a
/// property of the data, not of the database's availability: startup fails for
/// such a zone instead of leaving it unloaded and retrying a condition that
/// cannot clear by itself.
#[derive(Debug)]
pub struct SignedZoneError {
    pub origin: LowerName,
}

impl fmt::Display for SignedZoneError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "zone {} contains DNSSEC RRsets; this phase serves unsigned zones only",
            self.origin
        )
    }
}

impl std::error::Error for SignedZoneError {}

/// Whether `error` is the signed-zone refusal rather than a read failure.
pub fn is_signed_zone(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SignedZoneError>().is_some()
}

/// Zone data that can never become readable by waiting: a value outside its
/// column's legal range, or a name that is not canonical. Like a signed zone it
/// is a data error, so startup fails instead of retrying on every poll.
#[derive(Debug)]
pub struct InvalidZoneError {
    pub origin: LowerName,
    pub field: &'static str,
}

impl fmt::Display for InvalidZoneError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "zone {} has an invalid {}",
            self.origin, self.field
        )
    }
}

impl std::error::Error for InvalidZoneError {}

pub fn is_invalid_zone(error: &anyhow::Error) -> bool {
    error.downcast_ref::<InvalidZoneError>().is_some()
}

/// Whether the error is a data condition the refresh loop cannot clear by
/// retrying.
pub fn is_permanent_zone_error(error: &anyhow::Error) -> bool {
    is_signed_zone(error) || is_invalid_zone(error)
}

/// Bounds on the work one lookup may do, so a hostile or accidental row count
/// cannot turn a single query into unbounded reads or memory.
const MAX_ADDITIONAL_TARGETS: usize = 32;
const MAX_RRSETS_PER_NAME: usize = 128;
const MAX_RECORDS_PER_RRSET: usize = 1024;
const MAX_ANY_RECORDS: usize = 4096;

/// The longest CNAME chain this source resolves: exactly this many links are
/// followed, and the link after them is an error.
const MAX_CNAME_LINKS: usize = 8;

pub struct SqlZoneSource {
    pool: SqlitePool,
    options: SqliteConnectOptions,
    config: SqlSourceConfig,
}

struct ZoneRow {
    id: i64,
    origin: Name,
    origin_lower: LowerName,
    soa: SOA,
    soa_ttl: u32,
    serial: u32,
    minimum: u32,
    authoritative: bool,
}

impl SqlZoneSource {
    pub fn connect(url: &str, max_connections: u32, config: SqlSourceConfig) -> Result<Self> {
        let options = SqliteConnectOptions::from_str(url)?.read_only(true);
        // Lazy pool: a temporarily unreachable database must not abort startup;
        // the first metadata/lookup call reports the error and the refresh task
        // installs the zones once the database returns.
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_lazy_with(options.clone());
        Ok(Self {
            pool,
            options,
            config,
        })
    }

    pub fn options(&self) -> &SqliteConnectOptions {
        &self.options
    }

    pub async fn metadata_on(
        &self,
        conn: &mut SqliteConnection,
        origin: &LowerName,
    ) -> Result<Option<ZoneMetadata>> {
        // The zone row supplies the SOA, the serial and the zone's mode
        // (`authoritative`); the cuts come with it from the same snapshot.
        let Some(zone) = load_zone(conn, origin).await? else {
            return Ok(None);
        };
        let cuts = load_cuts(conn, zone.id, origin).await?;
        // Spec §8.4: this phase serves unsigned zones only. A zone carrying any
        // DNSSEC RRset is refused at load, in the same transaction that read the
        // zone and its cuts, so startup (build) fails for it and the refresh logs
        // and skips it, rather than serving a zone whose signatures this source
        // cannot interpret.
        if zone_has_dnssec(conn, zone.id).await? {
            return Err(anyhow::Error::new(SignedZoneError {
                origin: origin.clone(),
            }));
        }
        let soa = Record::from_rdata(zone.origin.clone(), zone.soa_ttl, RData::SOA(zone.soa));
        Ok(Some(ZoneMetadata {
            soa,
            cuts: Arc::new(cuts),
            authoritative: zone.authoritative,
        }))
    }
}

#[async_trait]
impl ZoneSource for SqlZoneSource {
    async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
        let mut conn = self.pool.acquire().await?;
        // The zone row and its cuts must come from one snapshot: a cut list read
        // after a concurrent commit could disagree with the SOA beside it.
        let mut tx = conn.begin().await?;
        let metadata = self.metadata_on(&mut tx, origin).await?;
        tx.commit().await?;
        Ok(metadata)
    }

    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let Some(zone) = load_zone(&mut tx, origin).await? else {
            anyhow::bail!("zone {origin} not found");
        };
        let serial = zone.serial;
        let response = answer(&self.config, &zone, &mut tx, name, record_type).await?;
        tx.commit().await?;
        Ok(LookupResult { serial, response })
    }
}

fn invalid_zone(origin: &LowerName, field: &'static str) -> anyhow::Error {
    anyhow::Error::new(InvalidZoneError {
        origin: origin.clone(),
        field,
    })
}

async fn load_zone(conn: &mut SqliteConnection, origin: &LowerName) -> Result<Option<ZoneRow>> {
    let row = sqlx::query(
        "SELECT id, authoritative, soa_mname, soa_rname, soa_serial, soa_refresh, soa_retry, \
         soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ?1",
    )
    .bind(origin.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let invalid = |field: &'static str| invalid_zone(origin, field);
    let serial =
        u32::try_from(row.try_get::<i64, _>("soa_serial")?).map_err(|_| invalid("soa_serial"))?;
    let minimum =
        u32::try_from(row.try_get::<i64, _>("soa_minimum")?).map_err(|_| invalid("soa_minimum"))?;
    let soa_ttl =
        u32::try_from(row.try_get::<i64, _>("soa_ttl")?).map_err(|_| invalid("soa_ttl"))?;
    let soa = SOA::new(
        Name::from_ascii(row.try_get::<String, _>("soa_mname")?)?,
        Name::from_ascii(row.try_get::<String, _>("soa_rname")?)?,
        serial,
        i32::try_from(row.try_get::<i64, _>("soa_refresh")?).map_err(|_| invalid("soa_refresh"))?,
        i32::try_from(row.try_get::<i64, _>("soa_retry")?).map_err(|_| invalid("soa_retry"))?,
        i32::try_from(row.try_get::<i64, _>("soa_expire")?).map_err(|_| invalid("soa_expire"))?,
        minimum,
    );
    Ok(Some(ZoneRow {
        id: row.try_get("id")?,
        origin: Name::from(origin.clone()),
        origin_lower: origin.clone(),
        soa,
        soa_ttl,
        serial,
        minimum,
        authoritative: row.try_get::<i64, _>("authoritative")? != 0,
    }))
}

async fn load_cuts(
    conn: &mut SqliteConnection,
    zone_id: i64,
    origin: &LowerName,
) -> Result<HashSet<LowerName>> {
    let rows = sqlx::query("SELECT name FROM names WHERE zone_id = ?1 AND is_cut = 1")
        .bind(zone_id)
        .fetch_all(&mut *conn)
        .await?;
    let mut cuts = HashSet::with_capacity(rows.len());
    for row in rows {
        let stored: String = row.try_get("name")?;
        let name = Name::from_ascii(&stored)?;
        let cut = LowerName::from(name);
        // Lookups bind `LowerName`, so a row that is not already lowercase and
        // dot-terminated can never match: the cut would be silently ignored.
        // The schema CHECK rejects such a row, but this defense covers a
        // database built without it; a data error must not retry forever.
        if stored != cut.to_string() {
            return Err(invalid_zone(origin, "cut name"));
        }
        cuts.insert(cut);
    }
    Ok(cuts)
}

/// Whether any DNSSEC RRset exists anywhere in the zone. Served by the
/// `rrsets_type_check` index, and re-run on DNSSEC/`ANY` lookups so a
/// signature row committed after load fails closed instead of being served.
async fn zone_has_dnssec(conn: &mut SqliteConnection, zone_id: i64) -> Result<bool> {
    let found = sqlx::query(
        "SELECT 1 FROM rrsets WHERE zone_id = ?1 \
         AND record_type IN (43, 46, 47, 48, 50, 51) LIMIT 1",
    )
    .bind(zone_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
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
/// referral, every name at or below it is routed by the lazy handler); all
/// RRsets for `ANY`; the exact RRset of the queried type; an in-zone CNAME
/// chased to the queried type; NODATA when the name exists without any of
/// those; then wildcard synthesis — a synthesized CNAME is chased like an exact
/// one — and NXDOMAIN when no wildcard matches.
async fn answer(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    conn: &mut SqliteConnection,
    name: &LowerName,
    record_type: RecordType,
) -> Result<AuthorityResponse> {
    // Spec §8.4: signatures committed after load must fail closed until the
    // refresh task refuses the zone, not be served as ordinary data.
    if (record_type == RecordType::ANY || is_dnssec_type(record_type))
        && zone_has_dnssec(conn, zone.id).await?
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
    if record_type == RecordType::NS && is_cut(conn, zone.id, name).await? {
        return referral(conn, zone, name).await;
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
    // reads (`names_has` and the CNAME probe `chase_cname` starts with) from
    // every positive hit; a chase or a miss pays one probe more instead. A node
    // holding a CNAME must not hold anything else (RFC 1034 §3.6.2), so a
    // compliant zone gets the same answer either way; only a non-canonical node
    // now answers the queried type instead of its CNAME. The probe also answers
    // a name whose `rrsets` rows exist without its `names` row: the writer
    // contract requires that row, and `ANY`/chain lookups still key on it, so
    // only non-conforming data sees this.
    if record_type != RecordType::ANY
        && let Some((rrset_id, ttl)) = load_rrset(conn, zone, name, record_type).await?
    {
        let answers = load_records(conn, rrset_id, name, ttl, record_type).await?;
        return positive_answer(conn, zone, answers).await;
    }
    // The apex exists even without a `names` row of its own: the `zones` row
    // makes it. Falling through to wildcard synthesis there would walk above
    // the zone and answer NXDOMAIN for every non-SOA type.
    if at_apex || names_has(conn, zone.id, name).await? {
        if record_type == RecordType::ANY {
            return all_rrsets_at(conn, config, zone, name, name).await;
        }
        // A CNAME query is answered with the CNAME alone: following the chain
        // would answer a question the client did not ask.
        if record_type != RecordType::CNAME
            && let Some(response) = chase_cname(conn, zone, name, record_type).await?
        {
            return Ok(response);
        }
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    let Some(WildcardMatch {
        mut answers,
        cname_target,
    }) = wildcard_synthesis(conn, zone, name, record_type).await?
    else {
        return Ok(negative(config, zone, ResponseCode::NXDomain));
    };
    match cname_target {
        // A synthesized CNAME is chased like an exact one, so the query is
        // answered at the end of the chain. The `*` label never reaches the wire.
        Some(target) if record_type != RecordType::CNAME => {
            if !zone.origin.zone_of(&Name::from(target.clone())) {
                // Out-of-zone target: this authority can only hand back the
                // link it owns.
                return positive_answer(conn, zone, answers).await;
            }
            chase_chain(conn, zone, &mut answers, target, record_type).await?;
            positive_answer(conn, zone, answers).await
        }
        // A wildcard without the queried type is NODATA, not NXDOMAIN: the name
        // was syntactically answered, so it is not "not found".
        _ if answers.is_empty() => Ok(negative(config, zone, ResponseCode::NoError)),
        _ => positive_answer(conn, zone, answers).await,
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
async fn wildcard_synthesis(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    qname: &LowerName,
    qtype: RecordType,
) -> Result<Option<WildcardMatch>> {
    let origin = zone.origin_lower.clone();
    // The qname does not exist, so the search starts at its parent and walks up
    // to the closest encloser. The apex is the encloser of last resort even when
    // it has no `names` row of its own (a zone's apex always exists).
    let mut encloser = qname.base_name();
    loop {
        if encloser == origin {
            break;
        }
        if encloser.num_labels() == 0 {
            return Ok(None);
        }
        if names_has(conn, zone.id, &encloser).await? {
            break;
        }
        encloser = encloser.base_name();
    }
    let wildcard = wildcard_name(&encloser);
    if !names_has(conn, zone.id, &wildcard).await? {
        return Ok(None);
    }
    if qtype == RecordType::ANY {
        let rrsets = load_all_rrsets(conn, zone, &wildcard).await?;
        let answers = collect_any(conn, rrsets, qname, qname).await?;
        return Ok(Some(WildcardMatch {
            answers,
            cname_target: None,
        }));
    }
    // A wildcard node holding a CNAME cannot hold anything else, so the CNAME is
    // synthesized for every qtype but CNAME itself (which answers the link alone).
    if qtype != RecordType::CNAME
        && let Some((rrset_id, ttl)) = load_rrset(conn, zone, &wildcard, RecordType::CNAME).await?
    {
        let answers = load_records(conn, rrset_id, qname, ttl, RecordType::CNAME).await?;
        let target = cname_target_of(&answers)?;
        return Ok(Some(WildcardMatch {
            answers,
            cname_target: Some(target),
        }));
    }
    if let Some((rrset_id, ttl)) = load_rrset(conn, zone, &wildcard, qtype).await? {
        // `load_records` takes the owner, so the records already carry the
        // qname; the `*` label itself never reaches the wire.
        let answers = load_records(conn, rrset_id, qname, ttl, qtype).await?;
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

/// Follows an in-zone CNAME chain for a non-CNAME qtype. Returns `None` when
/// the start name has no CNAME, so the caller can answer the question directly.
async fn chase_cname(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    start: &LowerName,
    qtype: RecordType,
) -> Result<Option<AuthorityResponse>> {
    let mut answers = Vec::new();
    if !chase_chain(conn, zone, &mut answers, start.clone(), qtype).await? {
        return Ok(None);
    }
    Ok(Some(positive_answer(conn, zone, answers).await?))
}

/// Extends `answers` (the chain so far, possibly seeded by a wildcard-synthesized
/// CNAME) from `current` to the queried type. Returns `false` only when the start
/// name has no CNAME and nothing was added, so the caller answers `NODATA`.
async fn chase_chain(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    answers: &mut Vec<Record>,
    mut current: LowerName,
    qtype: RecordType,
) -> Result<bool> {
    let start = current.clone();
    // A seeded start already owns the chain head: an absent CNAME at `current`
    // then ends the chain instead of leaving it unanswered.
    let mut head_answered = !answers.is_empty();
    // The cap counts links, not iterations: `answers` may already hold the chain
    // head a wildcard synthesized, and resolving the final target takes a turn of
    // its own, so an iteration bound would let the seeded path through with one
    // link more than the exact-name one. Both paths allow exactly
    // `MAX_CNAME_LINKS` links and reject the next one.
    let mut links = answers
        .iter()
        .filter(|record| record.record_type() == RecordType::CNAME)
        .count();
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current.clone()) {
            warn!("CNAME loop while chasing {start}");
            anyhow::bail!("CNAME loop at {current}");
        }
        if head_answered {
            // `current` is a chain target, not the original question: it may
            // hold the queried type directly, be synthesized by a wildcard
            // (RFC 4592 applies to a chain target as to the qname), or carry
            // the next CNAME. A target outside the zone ends the chain.
            if !zone.origin.zone_of(&Name::from(current.clone())) {
                return Ok(true);
            }
            // Data at or below a delegation is glue only (spec §8.1): the
            // parent must not answer from it, so the chain it owns ends here.
            if at_or_below_cut(conn, zone, &current).await? {
                return Ok(true);
            }
            let exists = names_has(conn, zone.id, &current).await?;
            if exists && let Some((rrset_id, ttl)) = load_rrset(conn, zone, &current, qtype).await?
            {
                answers.extend(load_records(conn, rrset_id, &current, ttl, qtype).await?);
                return Ok(true);
            }
            if !exists {
                let Some(WildcardMatch {
                    answers: synthesized,
                    cname_target,
                }) = wildcard_synthesis(conn, zone, &current, qtype).await?
                else {
                    return Ok(true);
                };
                answers.extend(synthesized);
                let Some(next) = cname_target else {
                    return Ok(true);
                };
                current = next;
                links += 1;
                check_chain_len(&start, links)?;
                continue;
            }
        }
        let Some((rrset_id, ttl)) = load_rrset(conn, zone, &current, RecordType::CNAME).await?
        else {
            // The target exists without a CNAME of its own and without the
            // queried type: the chain is the answer, there is nothing to add.
            return Ok(head_answered);
        };
        let chain = load_records(conn, rrset_id, &current, ttl, RecordType::CNAME).await?;
        current = cname_target_of(&chain)?;
        answers.extend(chain);
        head_answered = true;
        links += 1;
        check_chain_len(&start, links)?;
    }
}

/// Rejects the link past [`MAX_CNAME_LINKS`], for both the exact-name path and
/// the wildcard-seeded one.
fn check_chain_len(start: &LowerName, links: usize) -> Result<()> {
    if links > MAX_CNAME_LINKS {
        warn!("CNAME chain from {start} exceeds {MAX_CNAME_LINKS} links");
        anyhow::bail!("CNAME chain exceeds {MAX_CNAME_LINKS} links");
    }
    Ok(())
}

/// Every RRset at `lookup_name` (a `ANY` query), owned by `owner` so a wildcard
/// answer is rewritten to the qname. No RRset at all is NODATA.
///
/// `ANY` at the apex carries the SOA synthesized from the `zones` row first: the
/// apex always exists, so it is never NODATA, and the SOA is not an `rrsets` row
/// this source reads.
async fn all_rrsets_at(
    conn: &mut SqliteConnection,
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    lookup_name: &LowerName,
    owner: &LowerName,
) -> Result<AuthorityResponse> {
    let rrsets = load_all_rrsets(conn, zone, lookup_name).await?;
    let at_apex = lookup_name == &zone.origin_lower;
    if rrsets.is_empty() && !at_apex {
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    let mut answers = if at_apex {
        vec![apex_soa(zone)]
    } else {
        Vec::new()
    };
    answers.extend(collect_any(conn, rrsets, owner, lookup_name).await?);
    positive_answer(conn, zone, answers).await
}

/// Load the records of every RRset at one name, with the `ANY` record cap
/// applied after each RRset. `owner` rewrites a wildcard answer to the qname.
async fn collect_any(
    conn: &mut SqliteConnection,
    rrsets: Vec<(RecordType, u32, i64)>,
    owner: &LowerName,
    label: &LowerName,
) -> Result<Vec<Record>> {
    let mut answers = Vec::new();
    for (record_type, ttl, rrset_id) in rrsets {
        answers.extend(load_records(conn, rrset_id, owner, ttl, record_type).await?);
        anyhow::ensure!(
            answers.len() <= MAX_ANY_RECORDS,
            "ANY answer at {label} exceeds {MAX_ANY_RECORDS} records"
        );
    }
    Ok(answers)
}

/// The apex SOA the `zones` row holds, at the row's own TTL.
fn apex_soa(zone: &ZoneRow) -> Record {
    Record::from_rdata(
        zone.origin.clone(),
        zone.soa_ttl,
        RData::SOA(zone.soa.clone()),
    )
}

fn wildcard_name(encloser: &LowerName) -> LowerName {
    LowerName::from(Name::from_str(&format!("*.{encloser}")).expect("valid wildcard name"))
}

/// An answer plus the in-bailiwick address records its answer records point at
/// (MX, SRV and NS targets). Records of any other type add nothing, so the
/// common `A`/`AAAA` answer pays no extra query.
async fn positive_answer(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    answers: Vec<Record>,
) -> Result<AuthorityResponse> {
    let additionals = additionals_for(conn, zone, &answers).await?;
    Ok(AuthorityResponse::Answer {
        answers: answers.into(),
        additionals: additionals.into(),
    })
}

/// The delegation at `cut`: its NS RRset in the authority section and glue for
/// the in-zone target names in the additional one. `AA=0` — the parent is not
/// authoritative for the child.
async fn referral(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    cut: &LowerName,
) -> Result<AuthorityResponse> {
    let Some((rrset_id, ttl)) = load_rrset(conn, zone, cut, RecordType::NS).await? else {
        anyhow::bail!("cut {cut} has no NS rrset");
    };
    let authorities = load_records(conn, rrset_id, cut, ttl, RecordType::NS).await?;
    let additionals = additionals_for(conn, zone, &authorities).await?;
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
async fn additionals_for(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    answers: &[Record],
) -> Result<Vec<Record>> {
    let mut targets: Vec<LowerName> = Vec::new();
    let mut seen = HashSet::new();
    'collect: for record in answers {
        for target in targets_of(&record.data) {
            if !zone.origin.zone_of(&target) {
                continue;
            }
            let target = LowerName::from(target);
            if !seen.insert(target.clone()) {
                continue;
            }
            targets.push(target);
            if targets.len() > MAX_ADDITIONAL_TARGETS {
                warn!("truncating additional-section targets to {MAX_ADDITIONAL_TARGETS}");
                break 'collect;
            }
        }
    }
    let mut additionals = Vec::new();
    for target in targets.into_iter().take(MAX_ADDITIONAL_TARGETS) {
        for record_type in [RecordType::A, RecordType::AAAA] {
            if let Some((rrset_id, ttl)) = load_rrset(conn, zone, &target, record_type).await? {
                additionals.extend(load_records(conn, rrset_id, &target, ttl, record_type).await?);
            }
        }
    }
    Ok(additionals)
}

/// The names an answer record points at, when the type carries a target the
/// additional section may hold addresses for.
fn targets_of(data: &RData) -> Vec<Name> {
    match data {
        RData::MX(mx) => vec![mx.exchange.clone()],
        RData::SRV(srv) => vec![srv.target.clone()],
        RData::NS(ns) => vec![ns.0.clone()],
        _ => Vec::new(),
    }
}

/// Whether `name` is a delegation cut in this zone. The parent keeps the NS
/// RRset at the cut and is not authoritative for anything at or below it.
async fn is_cut(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 AND is_cut = 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// Whether `name` sits at or below a delegation cut, walking up to the apex.
/// Only a chain target reaches the source below a cut — the lazy handler routes
/// the query name itself — so the source stops the chain here.
async fn at_or_below_cut(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    name: &LowerName,
) -> Result<bool> {
    let origin = zone.origin_lower.clone();
    let mut probe = name.clone();
    while probe != origin {
        if is_cut(conn, zone.id, &probe).await? {
            return Ok(true);
        }
        probe = probe.base_name();
    }
    Ok(false)
}

async fn names_has(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 LIMIT 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// The `rrsets` row for one type at one name. A stored `SOA` RRset is never
/// returned: the `zones` row is the only SOA source (spec §6.4), so a stray row
/// must not shadow the synthesized apex record.
async fn load_rrset(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    name: &LowerName,
    record_type: RecordType,
) -> Result<Option<(i64, u32)>> {
    let row = sqlx::query(
        "SELECT id, ttl FROM rrsets WHERE zone_id = ?1 AND name = ?2 AND record_type = ?3",
    )
    .bind(zone.id)
    .bind(name.to_string())
    .bind(i64::from(u16::from(record_type)))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if record_type == RecordType::SOA {
        warn!(
            zone = %zone.origin,
            name = %name,
            "ignoring a stored SOA rrset; the zones row is the source"
        );
        return Ok(None);
    }
    Ok(Some((
        row.try_get("id")?,
        u32::try_from(row.try_get::<i64, _>("ttl")?)
            .with_context(|| format!("zone {} has an invalid rrset ttl", zone.origin))?,
    )))
}

/// Every `(type, ttl, rrset id)` at one name, for an `ANY` query. A stored `SOA`
/// RRset is skipped for the same reason [`load_rrset`] ignores one; the apex SOA
/// comes from the `zones` row.
async fn load_all_rrsets(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    name: &LowerName,
) -> Result<Vec<(RecordType, u32, i64)>> {
    let rows = sqlx::query(
        "SELECT id, record_type, ttl FROM rrsets WHERE zone_id = ?1 AND name = ?2 LIMIT ?3",
    )
    .bind(zone.id)
    .bind(name.to_string())
    .bind(i64::try_from(MAX_RRSETS_PER_NAME + 1).expect("rrset cap fits i64"))
    .fetch_all(&mut *conn)
    .await?;
    anyhow::ensure!(
        rows.len() <= MAX_RRSETS_PER_NAME,
        "{name} holds more than {MAX_RRSETS_PER_NAME} RRsets"
    );
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let code = u16::try_from(row.try_get::<i64, _>("record_type")?)
            .context("rrset type out of range")?;
        let record_type = RecordType::from(code);
        if record_type == RecordType::SOA {
            warn!(
                zone = %zone.origin,
                name = %name,
                "ignoring a stored SOA rrset; the zones row is the source"
            );
            continue;
        }
        out.push((
            record_type,
            u32::try_from(row.try_get::<i64, _>("ttl")?)
                .with_context(|| format!("zone {} has an invalid rrset ttl", zone.origin))?,
            row.try_get("id")?,
        ));
    }
    Ok(out)
}

async fn load_records(
    conn: &mut SqliteConnection,
    rrset_id: i64,
    name: &LowerName,
    ttl: u32,
    record_type: RecordType,
) -> Result<Vec<Record>> {
    let owner = Name::from(name.clone());
    let rows =
        sqlx::query("SELECT rdata FROM records WHERE rrset_id = ?1 ORDER BY ordinal LIMIT ?2")
            .bind(rrset_id)
            .bind(i64::try_from(MAX_RECORDS_PER_RRSET + 1).expect("record cap fits i64"))
            .fetch_all(&mut *conn)
            .await?;
    anyhow::ensure!(
        rows.len() <= MAX_RECORDS_PER_RRSET,
        "rrset {rrset_id} holds more than {MAX_RECORDS_PER_RRSET} records"
    );
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let blob: Vec<u8> = row.try_get("rdata")?;
        let data = rdata::decode(record_type, &blob)?;
        records.push(Record::from_rdata(owner.clone(), ttl, data));
    }
    Ok(records)
}

/// NXDOMAIN or NODATA carrying the apex SOA. The negative TTL is the smaller
/// of the SOA minimum and the SOA's own TTL, capped by config, so the wire TTL
/// and the downstream negative cache agree.
fn negative(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    response_code: ResponseCode,
) -> AuthorityResponse {
    let mut negative_ttl = zone.minimum.min(zone.soa_ttl);
    if let Some(cap) = config.negative_ttl_cap {
        negative_ttl = negative_ttl.min(cap);
    }
    let soa = Record::from_rdata(
        zone.origin.clone(),
        negative_ttl,
        RData::SOA(zone.soa.clone()),
    );
    AuthorityResponse::Negative {
        response_code,
        soa: Arc::new(soa),
        negative_ttl,
    }
}
