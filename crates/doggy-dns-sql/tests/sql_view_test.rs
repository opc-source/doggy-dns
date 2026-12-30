#![allow(clippy::disallowed_methods)]

//! The SQL layer under views: a view's rows override `default`, and every read
//! that misses in the view falls back to `default` (spec §7.1, §7.2). The lazy
//! cases pin the rules one read at a time; a snapshot runs the same set in both
//! modes over one fixture, and the snapshot-only cases pin the build itself.

use doggy_dns_basic::AnyPolicy;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig, ViewPolicy};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use doggy_dns_sql::{LoadMode, SourceHealth};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, AAAA, CNAME, NS, TXT};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::SqliteConnection;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

mod common;
use common::*;

const CITY: &str = "city";

fn catalog() -> Arc<ViewCatalog> {
    Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: CITY.into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .unwrap(),
    )
}

/// The id the compiled catalog assigns to the `city` view.
fn city_of(views: &ViewCatalog) -> u32 {
    views.id(CITY).expect("the catalog declares city")
}

fn source_config(any: AnyPolicy) -> SqlSourceConfig {
    SqlSourceConfig {
        negative_ttl_cap: None,
        any,
    }
}

async fn authority_with(url: &str, views: Arc<ViewCatalog>, any: AnyPolicy) -> Arc<SqlAuthority> {
    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, source_config(any), Arc::clone(&views))
                    .expect("connect source"),
            ),
            vec![lower("example.com.")],
            LazyZoneConfig::default(),
            views,
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    )
}

async fn authority(url: &str, views: Arc<ViewCatalog>) -> Arc<SqlAuthority> {
    authority_with(url, views, AnyPolicy::Minimal).await
}

async fn lookup(
    authority: &SqlAuthority,
    view: u32,
    name: &str,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse, LookupError> {
    authority
        .lookup(
            &lower(name),
            record_type,
            None,
            LookupOptions::default(),
            view,
        )
        .await
}

/// The records of a positive answer; panics on anything else.
fn answer_records(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<Record> {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Answer { answers, .. })) => {
            answers.to_vec()
        }
        other => panic!("expected an answer, got {other}"),
    }
}

fn addresses_of(records: &[Record]) -> Vec<Ipv4Addr> {
    records
        .iter()
        .filter_map(|record| match &record.data {
            RData::A(A(ip)) => Some(*ip),
            _ => None,
        })
        .collect()
}

fn v6_addresses_of(records: &[Record]) -> Vec<Ipv6Addr> {
    records
        .iter()
        .filter_map(|record| match &record.data {
            RData::AAAA(AAAA(ip)) => Some(*ip),
            _ => None,
        })
        .collect()
}

fn types_of(records: &[Record]) -> Vec<RecordType> {
    records.iter().map(Record::record_type).collect()
}

fn addresses(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<Ipv4Addr> {
    addresses_of(&answer_records(control))
}

fn v6_addresses(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<Ipv6Addr> {
    v6_addresses_of(&answer_records(control))
}

fn answer_types(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<RecordType> {
    types_of(&answer_records(control))
}

/// The response code: `NoError` for an answer or a referral, else the negative's.
fn rcode(control: LookupControlFlow<AuthorityResponse, LookupError>) -> ResponseCode {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Answer { .. }))
        | LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Referral { .. })) => {
            ResponseCode::NoError
        }
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            response_code
        }
        other => panic!("expected a response, got {other}"),
    }
}

/// The SOA of a negative answer; panics on anything else.
fn negative_soa(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Record {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Negative { soa, .. })) => {
            Record::clone(&soa)
        }
        other => panic!("expected a negative answer, got {other}"),
    }
}

/// Assert that a lookup answered NODATA: a `Negative` with `NoError`. An empty
/// `Answer` or a `Referral` also reports `NoError` through [`rcode`], so a
/// NODATA claim needs the variant, not the response code.
fn assert_nodata(control: LookupControlFlow<AuthorityResponse, LookupError>) {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        })) => {}
        other => panic!("expected a NODATA negative, got {other}"),
    }
}

/// The NS targets of a referral's authority section.
fn referral_targets(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<Name> {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { authorities, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Referral { authorities, .. })) => {
            authorities
                .iter()
                .filter_map(|record| match &record.data {
                    RData::NS(NS(target)) => Some(target.clone()),
                    _ => None,
                })
                .collect()
        }
        other => panic!("expected a referral, got {other}"),
    }
}

/// The addresses in a referral's additional (glue) section.
fn referral_glue(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Vec<Ipv4Addr> {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { additionals, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Referral { additionals, .. })) => {
            addresses_of(&additionals)
        }
        other => panic!("expected a referral, got {other}"),
    }
}

/// Rewrite the single `A` record of one view's RRset, as a zone writer would.
async fn set_view_a(conn: &mut SqliteConnection, view: &str, name: &str, ip: Ipv4Addr) {
    let blob = rdata::encode(&RData::A(A(ip))).expect("encode a");
    sqlx::query(
        "UPDATE records SET rdata = ?1 WHERE rrset_id IN \
         (SELECT id FROM rrsets WHERE name = ?2 AND record_type = ?3 AND view = ?4)",
    )
    .bind(blob)
    .bind(name)
    .bind(i64::from(u16::from(RecordType::A)))
    .bind(view)
    .execute(&mut *conn)
    .await
    .expect("update a view record");
}

fn mode_of(authority: &SqlAuthority, zone: &str) -> LoadMode {
    authority
        .snapshot()
        .zones
        .into_iter()
        .find(|loaded| loaded.origin == lower(zone))
        .expect("zone has stats")
        .stats
        .mode()
}

/// The same queries answered by a lazy and a snapshot authority must be the
/// same response, field for field: both modes hand one zone to one algorithm.
async fn assert_modes_agree(
    lazy: &SqlAuthority,
    snapshot: &SqlAuthority,
    queries: &[(u32, &str, RecordType)],
    label: &str,
) {
    for &(view, name, record_type) in queries {
        let slow = lookup(lazy, view, name, record_type).await;
        let fast = lookup(snapshot, view, name, record_type).await;
        assert_eq!(
            outcome(&slow),
            outcome(&fast),
            "{label}: {name} {record_type} in view {view}"
        );
    }
}

/// The full text of one handler outcome: `LookupControlFlow` has no `Debug`, so
/// the flow tag and the response (or error) are formatted together.
fn outcome(control: &LookupControlFlow<AuthorityResponse, LookupError>) -> String {
    match control {
        LookupControlFlow::Break(Ok(response)) => format!("Break {response:?}"),
        LookupControlFlow::Continue(Ok(response)) => format!("Continue {response:?}"),
        LookupControlFlow::Break(Err(error)) => format!("Break error {error}"),
        LookupControlFlow::Continue(Err(error)) => format!("Continue error {error}"),
        LookupControlFlow::Skip => "Skip".to_owned(),
    }
}

#[tokio::test]
async fn a_view_overrides_then_falls_back_to_default_per_type() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))],
    )
    .await;
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::AAAA,
        60,
        &[RData::AAAA(AAAA(Ipv6Addr::new(
            0x2001, 0xdb8, 0, 0, 0, 0, 0, 1,
        )))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    insert_name(&mut conn, zone, "only-default.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "only-default.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 1)],
        "the view's A overrides the default one"
    );
    assert_eq!(
        addresses(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "the default view keeps its own A"
    );
    assert_eq!(
        v6_addresses(lookup(&authority, city, "www.example.com.", RecordType::AAAA).await),
        vec![Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)],
        "a type the view does not override falls back to default"
    );
    assert_eq!(
        addresses(lookup(&authority, city, "only-default.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(192, 0, 2, 2)],
        "a name only default holds is served to the view"
    );
}

#[tokio::test]
async fn an_empty_view_rrset_falls_back_to_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    // An `rrsets` row a writer created but never filled: no `records` rows. It
    // carries no data, so it must be absent, not an empty answer.
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let full = authority_with(&db.url(), Arc::clone(&views), AnyPolicy::Full).await;

    assert_eq!(
        addresses(lookup(&full, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "the empty view rrset is absent, so the typed read falls back to default"
    );
    let merged = answer_records(lookup(&full, city, "www.example.com.", RecordType::ANY).await);
    assert_eq!(
        (types_of(&merged), addresses_of(&merged)),
        (vec![RecordType::A], vec![Ipv4Addr::new(192, 0, 2, 1)]),
        "the full ANY read already skipped the empty row and sees default's A"
    );
    assert_nodata(lookup(&full, city, "www.example.com.", RecordType::AAAA).await);
    assert_eq!(
        addresses(lookup(&full, DEFAULT_VIEW_ID, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "the default view is unaffected by the empty view row"
    );
}

#[tokio::test]
async fn negatives_are_the_union_of_the_view_and_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name_in(&mut conn, zone, CITY, "view-only.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "view-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 3)))],
    )
    .await;
    insert_name(&mut conn, zone, "default-only.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "default-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    // A view-only name without the queried type is NODATA for the view, and
    // invisible (NXDOMAIN) to a client that did not select it.
    assert_nodata(lookup(&authority, city, "view-only.example.com.", RecordType::AAAA).await);
    assert_eq!(
        rcode(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "view-only.example.com.",
                RecordType::AAAA
            )
            .await
        ),
        ResponseCode::NXDomain,
        "a view's name is not part of the default view"
    );
    assert_eq!(
        addresses(lookup(&authority, city, "view-only.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 3)]
    );
    // A default-only name is NODATA for the absent type in both views.
    for view in [city, DEFAULT_VIEW_ID] {
        assert_nodata(
            lookup(
                &authority,
                view,
                "default-only.example.com.",
                RecordType::AAAA,
            )
            .await,
        );
    }
    assert_eq!(
        addresses(lookup(&authority, city, "default-only.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(192, 0, 2, 4)]
    );
    // A name in neither is NXDOMAIN for both views.
    for view in [city, DEFAULT_VIEW_ID] {
        assert_eq!(
            rcode(lookup(&authority, view, "missing.example.com.", RecordType::A).await),
            ResponseCode::NXDomain
        );
    }
}

#[tokio::test]
async fn a_view_cname_chases_a_default_target() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name_in(&mut conn, zone, CITY, "alias.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "alias.example.com.",
        RecordType::CNAME,
        60,
        &[RData::CNAME(CNAME(
            Name::from_str("target.example.com.").expect("valid target"),
        ))],
    )
    .await;
    insert_name(&mut conn, zone, "target.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "target.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 9)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    let records =
        answer_records(lookup(&authority, city, "alias.example.com.", RecordType::A).await);
    assert_eq!(
        types_of(&records),
        vec![RecordType::CNAME, RecordType::A],
        "the chain is the view's CNAME followed by the target's address"
    );
    assert_eq!(
        addresses_of(&records),
        vec![Ipv4Addr::new(192, 0, 2, 9)],
        "the view's CNAME resolves at the target default holds"
    );
    assert_eq!(
        rcode(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "alias.example.com.",
                RecordType::A
            )
            .await
        ),
        ResponseCode::NXDomain,
        "the view's CNAME is invisible to the default view"
    );
}

#[tokio::test]
async fn a_view_wildcard_does_not_steal_a_default_exact_name() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "exact.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "exact.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 20)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "*.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "*.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 20)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    assert_eq!(
        addresses(lookup(&authority, city, "exact.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(192, 0, 2, 20)],
        "default's exact name wins over the view's wildcard"
    );
    assert_eq!(
        addresses(lookup(&authority, city, "other.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 20)],
        "a name only the default wildcard would miss is synthesized by the view's"
    );
    assert_eq!(
        rcode(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "other.example.com.",
                RecordType::A
            )
            .await
        ),
        ResponseCode::NXDomain,
        "the view's wildcard is invisible to the default view"
    );
}

#[tokio::test]
async fn any_full_merges_the_view_and_default_types() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "merge.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "merge.example.com.",
        RecordType::TXT,
        60,
        &[RData::TXT(
            TXT::try_new(["hello".as_bytes().to_vec()].into_iter()).expect("one TXT string"),
        )],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "merge.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "merge.example.com.",
        RecordType::A,
        42,
        &[
            RData::A(A(Ipv4Addr::new(10, 0, 0, 30))),
            RData::A(A(Ipv4Addr::new(10, 0, 0, 10))),
        ],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let full = authority_with(&db.url(), Arc::clone(&views), AnyPolicy::Full).await;

    let records = answer_records(lookup(&full, city, "merge.example.com.", RecordType::ANY).await);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].data, RData::A(A(Ipv4Addr::new(10, 0, 0, 30))));
    assert_eq!(records[1].data, RData::A(A(Ipv4Addr::new(10, 0, 0, 10))));
    assert!(matches!(records[2].data, RData::TXT(_)));
    assert_eq!(
        [records[0].ttl, records[1].ttl, records[2].ttl],
        [42, 42, 60]
    );
    assert_eq!(
        answer_types(
            lookup(
                &full,
                DEFAULT_VIEW_ID,
                "merge.example.com.",
                RecordType::ANY
            )
            .await
        ),
        vec![RecordType::TXT],
        "the default view's ANY answer holds only its own types"
    );

    // The RFC 8482 minimal answer is unchanged: the name exists in the union,
    // so one synthesized HINFO stands in for the whole name.
    let minimal = authority(&db.url(), Arc::clone(&views)).await;
    let minimal_answer =
        answer_records(lookup(&minimal, city, "merge.example.com.", RecordType::ANY).await);
    assert_eq!(minimal_answer.len(), 1);
    assert!(
        matches!(minimal_answer[0].data, RData::HINFO(_)),
        "the minimal ANY answer is one HINFO, got {minimal_answer:?}"
    );
}

#[tokio::test]
async fn a_default_cut_applies_to_every_view_and_the_view_overrides_its_ns() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.default.example.com.").expect("valid ns")
        ))],
    )
    .await;
    insert_name(&mut conn, zone, "ns1.default.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "ns1.default.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 53)))],
    )
    .await;
    // A view NS RRset at the same cut: it overrides the default delegation data.
    // Its `names` row is not a cut, and a view cannot cancel `default`'s cut, so
    // the cut itself stays default's.
    insert_name_in(&mut conn, zone, CITY, "sub.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.city.example.com.").expect("valid ns")
        ))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "ns1.city.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "ns1.city.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 53)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    assert_eq!(
        referral_targets(lookup(&authority, city, "www.sub.example.com.", RecordType::A).await),
        vec![Name::from_str("ns1.city.example.com.").expect("valid ns")],
        "the view's NS overrides the default NS at default's cut"
    );
    assert_eq!(
        referral_targets(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.sub.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Name::from_str("ns1.default.example.com.").expect("valid ns")],
        "the default view keeps its own NS at the cut"
    );
    // The glue is read through the same merged view: the view's NS target has
    // its address only in the view, and default's only in default.
    assert_eq!(
        referral_glue(lookup(&authority, city, "www.sub.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 53)],
        "the referral carries the view's glue for the view's NS target"
    );
    assert_eq!(
        referral_glue(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.sub.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Ipv4Addr::new(192, 0, 2, 53)],
        "the default view's referral carries default's glue"
    );
}

/// A cut that exists only in a view applies to that view alone: `default` has
/// no cut and answers NXDOMAIN, while the view gets a referral with its glue.
#[tokio::test]
async fn a_view_only_cut_delegates_for_that_view_only() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name_in(&mut conn, zone, CITY, "sub.example.com.", true).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.city.example.com.").expect("valid ns")
        ))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "ns1.city.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "ns1.city.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 53)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    assert_eq!(
        referral_targets(lookup(&authority, city, "www.sub.example.com.", RecordType::A).await),
        vec![Name::from_str("ns1.city.example.com.").expect("valid ns")],
        "the view's own cut delegates its subtree"
    );
    assert_eq!(
        referral_glue(lookup(&authority, city, "www.sub.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 53)],
        "the view's cut carries the view's glue"
    );
    assert_eq!(
        rcode(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.sub.example.com.",
                RecordType::A
            )
            .await
        ),
        ResponseCode::NXDomain,
        "a view-only cut does not apply to default"
    );
}

#[tokio::test]
async fn a_negative_under_a_view_carries_the_zone_soa() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 7).await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    for view in [city, DEFAULT_VIEW_ID] {
        let soa =
            negative_soa(lookup(&authority, view, "missing.example.com.", RecordType::A).await);
        assert_eq!(soa.name, lower("example.com.").into());
        match soa.data {
            RData::SOA(soa) => assert_eq!(
                soa.serial, 7,
                "the negative SOA comes from the one zones row, for every view"
            ),
            other => panic!("expected a SOA, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_serial_bump_exposes_the_new_view_data() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 1)]
    );
    assert_eq!(epoch(&authority, "example.com."), 0);

    let mut conn = writer(&db.url()).await;
    set_view_a(
        &mut conn,
        CITY,
        "www.example.com.",
        Ipv4Addr::new(10, 0, 0, 2),
    )
    .await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");

    assert_eq!(epoch(&authority, "example.com."), 1, "the epoch advanced");
    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 2)],
        "the advanced epoch drops the entry cached from the old serial"
    );
}

#[tokio::test]
async fn rows_of_an_unknown_view_are_invisible() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    // A view name no catalog declares: a writer typo, invisible to every lookup.
    insert_name_in(&mut conn, zone, "nowhere", "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        "nowhere",
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 9, 9, 9)))],
    )
    .await;
    insert_name_in(
        &mut conn,
        zone,
        "nowhere",
        "nowhere-only.example.com.",
        false,
    )
    .await;
    insert_rrset_in(
        &mut conn,
        zone,
        "nowhere",
        "nowhere-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 9, 9, 8)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;

    for view in [city, DEFAULT_VIEW_ID] {
        assert_eq!(
            addresses(lookup(&authority, view, "www.example.com.", RecordType::A).await),
            vec![Ipv4Addr::new(192, 0, 2, 1)],
            "an undeclared view's row must not override default"
        );
        assert_eq!(
            rcode(lookup(&authority, view, "nowhere-only.example.com.", RecordType::A).await),
            ResponseCode::NXDomain,
            "an undeclared view's name does not exist for any lookup"
        );
    }
}

#[tokio::test]
async fn snapshot_mode_uses_the_same_overlay() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    assert_eq!(mode_of(&authority, "example.com."), LoadMode::Snapshot);

    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 1)],
        "a snapshot serves the view's A, not only default's"
    );
    assert_eq!(
        addresses(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "the default view keeps its own A"
    );
}

/// A snapshot view whose only rows are RRset overrides (it has no `names` row
/// of its own) must survive the build: the assembly unions the three key sets,
/// so the view keeps answering its own data and `default` keeps its own.
#[tokio::test]
async fn a_snapshot_keeps_a_view_that_holds_only_rrset_rows() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    // The view writes the RRset only: no `insert_name_in` for `city`.
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    assert_eq!(mode_of(&authority, "example.com."), LoadMode::Snapshot);

    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 1)],
        "an RRset-only view is not dropped by the snapshot build"
    );
    assert_eq!(
        addresses(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "default answers its own value"
    );
}

/// Every shape the lazy cases above assert, written once and given a mode at
/// the end, so the same zone serves a lazy and a snapshot authority.
async fn view_fixture(load_mode: &str) -> TempDb {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;

    // A view override plus a type only default holds.
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))],
    )
    .await;
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::AAAA,
        60,
        &[RData::AAAA(AAAA(Ipv6Addr::new(
            0x2001, 0xdb8, 0, 0, 0, 0, 0, 1,
        )))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;

    // Names only one side holds.
    insert_name(&mut conn, zone, "only-default.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "only-default.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "view-only.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "view-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 3)))],
    )
    .await;
    insert_name(&mut conn, zone, "default-only.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "default-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))],
    )
    .await;

    // A view CNAME into a default-only target.
    insert_name_in(&mut conn, zone, CITY, "alias.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "alias.example.com.",
        RecordType::CNAME,
        60,
        &[RData::CNAME(CNAME(
            Name::from_str("target.example.com.").expect("valid target"),
        ))],
    )
    .await;
    insert_name(&mut conn, zone, "target.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "target.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 9)))],
    )
    .await;

    // A default exact name beside a view wildcard.
    insert_name(&mut conn, zone, "exact.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "exact.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 20)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "*.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "*.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 20)))],
    )
    .await;

    // A full ANY that merges the view's A with default's TXT.
    insert_name(&mut conn, zone, "merge.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "merge.example.com.",
        RecordType::TXT,
        60,
        &[RData::TXT(
            TXT::try_new(["hello".as_bytes().to_vec()].into_iter()).expect("one TXT string"),
        )],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "merge.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "merge.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 30)))],
    )
    .await;

    // An rrset row a writer created but never filled carries no data.
    insert_name(&mut conn, zone, "empty-view.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "empty-view.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 5)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "empty-view.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "empty-view.example.com.",
        RecordType::A,
        60,
        &[],
    )
    .await;

    // A default cut whose NS the view overrides. The view's `names` row at the
    // cut is not a cut and cannot cancel default's, so the delegation stands.
    insert_name(&mut conn, zone, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.default.example.com.").expect("valid ns")
        ))],
    )
    .await;
    insert_name(&mut conn, zone, "ns1.default.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "ns1.default.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 53)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "sub.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.city.example.com.").expect("valid ns")
        ))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "ns1.city.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "ns1.city.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 53)))],
    )
    .await;

    set_load_mode(&mut conn, zone, load_mode).await;
    drop(conn);
    db
}

/// Spec §13.2: lazy and snapshot run the same case set. One fixture holds every
/// shape the lazy cases above assert, and both modes must answer each query
/// identically at the handler, which is where routing and the answer algorithm
/// meet.
#[tokio::test]
async fn snapshot_mode_answers_like_lazy() {
    let lazy_db = view_fixture("lazy").await;
    let snapshot_db = view_fixture("snapshot").await;
    let views = catalog();
    let city = city_of(&views);

    let lazy = authority_with(&lazy_db.url(), Arc::clone(&views), AnyPolicy::Full).await;
    let snapshot = authority_with(&snapshot_db.url(), Arc::clone(&views), AnyPolicy::Full).await;
    assert_eq!(mode_of(&lazy, "example.com."), LoadMode::Lazy);
    assert_eq!(
        mode_of(&snapshot, "example.com."),
        LoadMode::Snapshot,
        "the second fixture must be served from memory for this to prove anything"
    );

    let queries: Vec<(u32, &str, RecordType)> = vec![
        (city, "www.example.com.", RecordType::A),
        (DEFAULT_VIEW_ID, "www.example.com.", RecordType::A),
        (city, "www.example.com.", RecordType::AAAA),
        (city, "www.example.com.", RecordType::ANY),
        (city, "only-default.example.com.", RecordType::A),
        (city, "view-only.example.com.", RecordType::A),
        (city, "view-only.example.com.", RecordType::AAAA),
        (DEFAULT_VIEW_ID, "view-only.example.com.", RecordType::A),
        (DEFAULT_VIEW_ID, "view-only.example.com.", RecordType::AAAA),
        (city, "default-only.example.com.", RecordType::A),
        (city, "default-only.example.com.", RecordType::AAAA),
        (
            DEFAULT_VIEW_ID,
            "default-only.example.com.",
            RecordType::AAAA,
        ),
        (city, "alias.example.com.", RecordType::A),
        (city, "alias.example.com.", RecordType::CNAME),
        (DEFAULT_VIEW_ID, "alias.example.com.", RecordType::A),
        (city, "exact.example.com.", RecordType::A),
        (city, "exact.example.com.", RecordType::ANY),
        (city, "other.example.com.", RecordType::A),
        (city, "other.example.com.", RecordType::ANY),
        (DEFAULT_VIEW_ID, "other.example.com.", RecordType::A),
        (city, "merge.example.com.", RecordType::ANY),
        (DEFAULT_VIEW_ID, "merge.example.com.", RecordType::ANY),
        (city, "empty-view.example.com.", RecordType::A),
        (city, "empty-view.example.com.", RecordType::AAAA),
        (city, "empty-view.example.com.", RecordType::ANY),
        (DEFAULT_VIEW_ID, "empty-view.example.com.", RecordType::A),
        (city, "missing.example.com.", RecordType::A),
        (DEFAULT_VIEW_ID, "missing.example.com.", RecordType::A),
        (city, "www.sub.example.com.", RecordType::A),
        (DEFAULT_VIEW_ID, "www.sub.example.com.", RecordType::A),
        (city, "sub.example.com.", RecordType::NS),
        (city, "sub.example.com.", RecordType::DS),
        (DEFAULT_VIEW_ID, "sub.example.com.", RecordType::DS),
    ];
    assert_modes_agree(&lazy, &snapshot, &queries, "full ANY").await;

    // The default minimal ANY policy must agree as well: one synthesized HINFO
    // at a name existing in either side, and the CNAME carve-out.
    let lazy_min = authority(&lazy_db.url(), Arc::clone(&views)).await;
    let snapshot_min = authority(&snapshot_db.url(), Arc::clone(&views)).await;
    let minimal: Vec<(u32, &str, RecordType)> = vec![
        (city, "www.example.com.", RecordType::ANY),
        (city, "merge.example.com.", RecordType::ANY),
        (DEFAULT_VIEW_ID, "merge.example.com.", RecordType::ANY),
        (city, "exact.example.com.", RecordType::ANY),
        (city, "other.example.com.", RecordType::ANY),
        (city, "empty-view.example.com.", RecordType::ANY),
    ];
    assert_modes_agree(&lazy_min, &snapshot_min, &minimal, "minimal ANY").await;
}

/// A snapshot build skips rows of a view the configuration does not declare,
/// and the zone still builds and answers exactly as it would without them.
#[tokio::test]
async fn a_snapshot_ignores_rows_of_an_unknown_view() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    // A view name no catalog declares: a writer typo, invisible to every lookup.
    insert_name_in(&mut conn, zone, "ghost", "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        "ghost",
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 9, 9, 9)))],
    )
    .await;
    insert_name_in(&mut conn, zone, "ghost", "ghost-only.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        "ghost",
        "ghost-only.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 9, 9, 8)))],
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    assert_eq!(mode_of(&authority, "example.com."), LoadMode::Snapshot);

    for view in [city, DEFAULT_VIEW_ID] {
        assert_eq!(
            addresses(lookup(&authority, view, "www.example.com.", RecordType::A).await),
            vec![Ipv4Addr::new(192, 0, 2, 1)],
            "an undeclared view's row must not override default in a snapshot"
        );
        assert_eq!(
            rcode(lookup(&authority, view, "ghost-only.example.com.", RecordType::A).await),
            ResponseCode::NXDomain,
            "an undeclared view's name does not exist for any snapshot lookup"
        );
    }
}

/// A snapshot is rebuilt only on a forward serial move, and the rebuild picks up
/// the whole zone again: a changed view record and a view-only name written with
/// the bump must both appear, while default keeps what it had.
#[tokio::test]
async fn a_snapshot_serial_bump_exposes_the_new_view_data() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    assert_eq!(mode_of(&authority, "example.com."), LoadMode::Snapshot);
    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 1)]
    );
    assert_eq!(epoch(&authority, "example.com."), 0);

    let mut conn = writer(&db.url()).await;
    set_view_a(
        &mut conn,
        CITY,
        "www.example.com.",
        Ipv4Addr::new(10, 0, 0, 2),
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "new.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "new.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 7)))],
    )
    .await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");

    assert_eq!(epoch(&authority, "example.com."), 1, "the epoch advanced");
    assert_eq!(
        addresses(lookup(&authority, city, "www.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 2)],
        "the rebuild carries the rewritten view record"
    );
    assert_eq!(
        addresses(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "www.example.com.",
                RecordType::A
            )
            .await
        ),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "default is untouched by the view's rewrite"
    );
    assert_eq!(
        addresses(lookup(&authority, city, "new.example.com.", RecordType::A).await),
        vec![Ipv4Addr::new(10, 0, 0, 7)],
        "a view-only name added with the bump appears"
    );
    assert_eq!(
        rcode(
            lookup(
                &authority,
                DEFAULT_VIEW_ID,
                "new.example.com.",
                RecordType::A
            )
            .await
        ),
        ResponseCode::NXDomain,
        "the new name belongs to the view, not to default"
    );
}

#[tokio::test]
async fn prepare_views_loads_rows_for_a_new_view_without_a_serial_bump() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy_zone = insert_zone(&mut conn, "example.com.", 7).await;
    insert_name(&mut conn, lazy_zone, "www.example.com.", false).await;
    insert_name_in(&mut conn, lazy_zone, "town", "www.example.com.", false).await;
    insert_rrset(
        &mut conn,
        lazy_zone,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))],
    )
    .await;
    insert_rrset_in(
        &mut conn,
        lazy_zone,
        "town",
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))],
    )
    .await;
    let snap_zone = insert_zone(&mut conn, "snap.example.com.", 9).await;
    set_load_mode(&mut conn, snap_zone, "snapshot").await;
    insert_name(&mut conn, snap_zone, "www.snap.example.com.", false).await;
    insert_name_in(&mut conn, snap_zone, "town", "www.snap.example.com.", false).await;
    insert_rrset(
        &mut conn,
        snap_zone,
        "www.snap.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))],
    )
    .await;
    insert_rrset_in(
        &mut conn,
        snap_zone,
        "town",
        "www.snap.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))],
    )
    .await;

    let policy = ViewPolicy::empty();
    let source = Arc::new(
        SqlZoneSource::connect_with_policy(
            &db.url(),
            2,
            source_config(AnyPolicy::Minimal),
            policy.clone(),
        )
        .expect("connect source"),
    );
    let authority = Arc::new(
        SqlAuthority::build_with_policy(
            source,
            vec![lower("example.com."), lower("snap.example.com.")],
            LazyZoneConfig::default(),
            policy.clone(),
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    );
    let lazy = lookup(&authority, 0, "www.example.com.", RecordType::A).await;
    assert_eq!(
        addresses_of(&answer_records(lazy)),
        vec![Ipv4Addr::new(192, 0, 2, 1)]
    );
    let snap = lookup(&authority, 0, "www.snap.example.com.", RecordType::A).await;
    assert_eq!(
        addresses_of(&answer_records(snap)),
        vec![Ipv4Addr::new(192, 0, 2, 3)]
    );

    let next = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "town".into(),
            match_clients: vec!["10.20.0.0/16".into()],
        }])
        .unwrap(),
    );
    let town = town_of(&next);
    let prepared = authority.prepare_views(&next).await.expect("prepare views");
    prepared.commit();
    policy.replace_validated(Arc::clone(&next));

    let lazy = lookup(&authority, town, "www.example.com.", RecordType::A).await;
    assert_eq!(
        addresses_of(&answer_records(lazy)),
        vec![Ipv4Addr::new(192, 0, 2, 2)]
    );
    let snap = lookup(&authority, town, "www.snap.example.com.", RecordType::A).await;
    assert_eq!(
        addresses_of(&answer_records(snap)),
        vec![Ipv4Addr::new(192, 0, 2, 4)]
    );
    let default = lookup(&authority, 0, "www.snap.example.com.", RecordType::A).await;
    assert_eq!(
        addresses_of(&answer_records(default)),
        vec![Ipv4Addr::new(192, 0, 2, 3)]
    );
}

#[tokio::test]
async fn a_view_reload_keeps_a_snapshot_whose_serial_is_not_forward() {
    for (rolled, label) in [
        (8i64, "went backwards"),
        (9 + 0x8000_0000, "differs by 2^31"),
    ] {
        let db = TempDb::new().await;
        let mut conn = writer(&db.url()).await;
        let snap_zone = insert_zone(&mut conn, "snap.example.com.", 9).await;
        set_load_mode(&mut conn, snap_zone, "snapshot").await;
        insert_name(&mut conn, snap_zone, "www.snap.example.com.", false).await;
        insert_name_in(&mut conn, snap_zone, "town", "www.snap.example.com.", false).await;
        insert_rrset(
            &mut conn,
            snap_zone,
            "www.snap.example.com.",
            RecordType::A,
            60,
            &[RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))],
        )
        .await;
        insert_rrset_in(
            &mut conn,
            snap_zone,
            "town",
            "www.snap.example.com.",
            RecordType::A,
            60,
            &[RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))],
        )
        .await;

        let policy = ViewPolicy::empty();
        let source = Arc::new(
            SqlZoneSource::connect_with_policy(
                &db.url(),
                2,
                source_config(AnyPolicy::Minimal),
                policy.clone(),
            )
            .expect("connect source"),
        );
        let authority = Arc::new(
            SqlAuthority::build_with_policy(
                source,
                vec![lower("snap.example.com.")],
                LazyZoneConfig::default(),
                policy.clone(),
                Arc::new(SourceHealth::default()),
                true,
            )
            .await
            .expect("build authority"),
        );
        let before = lookup(&authority, 0, "www.snap.example.com.", RecordType::A).await;
        assert_eq!(
            addresses_of(&answer_records(before)),
            vec![Ipv4Addr::new(192, 0, 2, 3)]
        );

        set_a(
            &mut conn,
            "www.snap.example.com.",
            Ipv4Addr::new(192, 0, 2, 99),
        )
        .await;
        set_serial(&mut conn, "snap.example.com.", rolled).await;

        let next = Arc::new(
            ViewCatalog::compile(&[ViewConfig {
                name: "town".into(),
                match_clients: vec!["10.20.0.0/16".into()],
            }])
            .unwrap(),
        );
        let prepared = authority.prepare_views(&next).await.expect("prepare views");
        prepared.commit();
        policy.replace_validated(Arc::clone(&next));

        let kept = lookup(&authority, 0, "www.snap.example.com.", RecordType::A).await;
        assert_eq!(
            addresses_of(&answer_records(kept)),
            vec![Ipv4Addr::new(192, 0, 2, 3)],
            "a view reload whose snapshot serial {label} must keep the served snapshot"
        );
    }
}

#[tokio::test]
async fn view_additional_glue_uses_the_selected_view() {
    use hickory_proto::rr::rdata::MX;

    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 5).await;
    for name in ["www.example.com.", "mail.example.com."] {
        insert_name(&mut conn, zone, name, false).await;
        insert_name_in(&mut conn, zone, CITY, name, false).await;
    }
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::MX,
        60,
        &[RData::MX(MX::new(
            10,
            Name::from_str("mail.example.com.").unwrap(),
        ))],
    )
    .await;
    insert_a_record(
        &mut conn,
        zone,
        "mail.example.com.",
        Ipv4Addr::new(192, 0, 2, 10),
    )
    .await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "mail.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 1, 0, 10)))],
    )
    .await;
    drop(conn);

    let views = catalog();
    let city = city_of(&views);
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    let response = authority
        .lookup(
            &lower("www.example.com."),
            RecordType::MX,
            None,
            LookupOptions::default(),
            city,
        )
        .await;
    let LookupControlFlow::Break(Ok(AuthorityResponse::Answer { additionals, .. })) = response
    else {
        panic!("expected an MX answer with glue");
    };
    assert_eq!(
        addresses_of(&additionals),
        vec![Ipv4Addr::new(10, 1, 0, 10)],
        "additional-section reads must merge the selected view"
    );
}

#[tokio::test]
async fn removed_view_falls_back_to_default_in_lazy_and_snapshot() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy_zone = insert_zone(&mut conn, "example.com.", 7).await;
    insert_name(&mut conn, lazy_zone, "www.example.com.", false).await;
    insert_name_in(&mut conn, lazy_zone, CITY, "www.example.com.", false).await;
    insert_rrset(
        &mut conn,
        lazy_zone,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))],
    )
    .await;
    insert_rrset_in(
        &mut conn,
        lazy_zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 1, 0, 1)))],
    )
    .await;
    let snap_zone = insert_zone(&mut conn, "snap.example.com.", 9).await;
    set_load_mode(&mut conn, snap_zone, "snapshot").await;
    insert_name(&mut conn, snap_zone, "www.snap.example.com.", false).await;
    insert_name_in(&mut conn, snap_zone, CITY, "www.snap.example.com.", false).await;
    insert_rrset(
        &mut conn,
        snap_zone,
        "www.snap.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))],
    )
    .await;
    insert_rrset_in(
        &mut conn,
        snap_zone,
        CITY,
        "www.snap.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 1, 0, 2)))],
    )
    .await;
    drop(conn);

    let first = catalog();
    let city = city_of(&first);
    let policy = ViewPolicy::new(Arc::clone(&first));
    let authority = Arc::new(
        SqlAuthority::build_with_policy(
            Arc::new(
                SqlZoneSource::connect_with_policy(
                    &db.url(),
                    2,
                    source_config(AnyPolicy::Minimal),
                    policy.clone(),
                )
                .expect("connect source"),
            ),
            vec![lower("example.com."), lower("snap.example.com.")],
            LazyZoneConfig::default(),
            policy.clone(),
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    );
    assert_eq!(
        addresses_of(&answer_records(
            lookup(&authority, city, "www.example.com.", RecordType::A).await
        )),
        vec![Ipv4Addr::new(10, 1, 0, 1)]
    );
    assert_eq!(
        addresses_of(&answer_records(
            lookup(&authority, city, "www.snap.example.com.", RecordType::A).await
        )),
        vec![Ipv4Addr::new(10, 1, 0, 2)]
    );

    let mut next = ViewCatalog::compile(&[ViewConfig {
        name: "town".into(),
        match_clients: vec!["10.2.0.0/16".into()],
    }])
    .unwrap();
    next.extend_history(&first).expect("history");
    let next = Arc::new(next);
    let prepared = authority.prepare_views(&next).await.expect("prepare views");
    prepared.commit();
    policy.replace_validated(Arc::clone(&next));

    assert_eq!(
        addresses_of(&answer_records(
            lookup(&authority, city, "www.example.com.", RecordType::A).await
        )),
        vec![Ipv4Addr::new(192, 0, 2, 1)],
        "a removed view's lazy rows are invisible"
    );
    assert_eq!(
        addresses_of(&answer_records(
            lookup(&authority, city, "www.snap.example.com.", RecordType::A).await
        )),
        vec![Ipv4Addr::new(192, 0, 2, 2)],
        "a removed view's snapshot rows are invisible"
    );
}

#[tokio::test]
async fn metadata_refresh_waits_for_the_reload_barrier() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let views = catalog();
    let authority = authority(&db.url(), Arc::clone(&views)).await;
    let before = authority.reload_epoch();

    let barrier = authority.reload_barrier();
    let guard = barrier.clone().lock_owned().await;
    let mut refresh_conn = writer(&db.url()).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            authority.refresh_metadata_sqlite(&mut refresh_conn)
        )
        .await
        .is_err(),
        "a metadata round must wait for the reload barrier"
    );
    drop(guard);
    tokio::time::timeout(
        Duration::from_secs(1),
        authority.refresh_metadata_sqlite(&mut refresh_conn),
    )
    .await
    .expect("refresh finishes once the barrier is released")
    .expect("refresh succeeds");
    assert!(
        authority.reload_epoch() > before,
        "a metadata round bumps the reload epoch so a prepared view sees the interleave"
    );
}

fn town_of(views: &ViewCatalog) -> u32 {
    views.id("town").expect("the catalog declares town")
}
