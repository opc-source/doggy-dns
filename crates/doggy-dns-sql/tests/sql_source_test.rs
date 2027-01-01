#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::AnyPolicy;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use doggy_dns_sql::{LookupResult, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, MX, NS, SOA, TXT};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use sqlx::Connection;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;

mod common;
use common::*;

async fn lookup(source: &SqlZoneSource, qname: &str, rtype: RecordType) -> LookupResult {
    source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower(qname),
            rtype,
        )
        .await
        .expect("lookup")
}

/// The pre-RFC-8482 expansion, still reachable with `any = "full"`.
const FULL_ANY: SqlSourceConfig = SqlSourceConfig {
    negative_ttl_cap: None,
    any: AnyPolicy::Full,
};

#[test]
fn rdata_blob_round_trips_txt_mx_and_a() {
    let txt = RData::TXT(TXT::try_new(["hello".as_bytes()].into_iter()).expect("one TXT string"));
    assert_eq!(
        rdata::decode(RecordType::TXT, &rdata::encode(&txt).unwrap()).unwrap(),
        txt
    );

    // A name inside RDATA must survive on its own: the BLOB is decoded as a
    // standalone buffer, so a compression pointer would not resolve.
    let mx = RData::MX(MX::new(
        10,
        Name::from_str("mail.example.com.").expect("valid exchange"),
    ));
    let encoded = rdata::encode(&mx).expect("encode MX");
    assert!(
        encoded.iter().all(|byte| *byte & 0xc0 != 0xc0),
        "RDATA names are stored uncompressed: {encoded:?}"
    );
    assert_eq!(
        rdata::decode(RecordType::MX, &encoded).expect("decode MX"),
        mx
    );

    let a = RData::A(A(Ipv4Addr::new(192, 0, 2, 1)));
    assert_eq!(
        rdata::decode(RecordType::A, &rdata::encode(&a).unwrap()).unwrap(),
        a
    );
}

#[tokio::test]
async fn an_exact_answer_uses_the_rrset_ttl() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "www.example.com.", RecordType::A).await;
    assert_eq!(result.serial, 1);
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].ttl, 60);
        }
        other => panic!("expected an answer, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missing_name_is_nxdomain_with_a_clamped_soa() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "example.com.", false).await;
    conn.close().await.expect("close");

    let config = SqlSourceConfig {
        negative_ttl_cap: Some(30),
        ..SqlSourceConfig::default()
    };
    let source = SqlZoneSource::connect(&db.url(), 4, config, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    let result = lookup(&source, "missing.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Negative { response_code, soa } => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.ttl, 30);
        }
        other => panic!("expected NXDOMAIN, got {other:?}"),
    }
}

#[tokio::test]
async fn an_existing_name_without_the_type_is_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "www.example.com.", RecordType::AAAA).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }
    ));
}

#[tokio::test]
async fn an_empty_non_terminal_is_nodata_not_nxdomain() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "ent.example.com.", false).await;
    insert_name(&mut conn, zone_id, "child.ent.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "child.ent.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "ent.example.com.", RecordType::A).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }
    ));
}

#[tokio::test]
async fn a_wildcard_synthesizes_at_the_qname() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "*.example.com.",
        Ipv4Addr::new(192, 0, 2, 7),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "foo.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].name, Name::from_str("foo.example.com.").unwrap());
        }
        other => panic!("expected a wildcard answer, got {other:?}"),
    }
}

#[tokio::test]
async fn a_wildcard_without_the_type_is_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "*.example.com.",
        Ipv4Addr::new(192, 0, 2, 7),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "foo.example.com.", RecordType::AAAA).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }
    ));
}

#[tokio::test]
async fn a_cname_chain_stays_inside_the_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_names(
        &mut conn,
        zone_id,
        &["alias.example.com.", "target.example.com."],
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 8),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(answers[1].record_type(), RecordType::A);
        }
        other => panic!("expected a CNAME chain, got {other:?}"),
    }
}

#[tokio::test]
async fn full_any_returns_every_rrset_at_the_name() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_rrset(
        &mut conn,
        zone_id,
        "www.example.com.",
        RecordType::MX,
        60,
        &[RData::MX(MX::new(
            10,
            Name::from_str("mail.example.com.").unwrap(),
        ))],
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, FULL_ANY, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    let result = lookup(&source, "www.example.com.", RecordType::ANY).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            let mut types: Vec<RecordType> = answers.iter().map(|r| r.record_type()).collect();
            types.sort_by_key(|t| u16::from(*t));
            assert_eq!(types, vec![RecordType::A, RecordType::MX]);
        }
        other => panic!("expected an ANY answer, got {other:?}"),
    }
}

/// The default policy: one RFC 8482 HINFO instead of every RRset, so a single
/// small query cannot expand the whole name.
#[tokio::test]
async fn the_default_any_is_a_minimal_hinfo() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_rrset(
        &mut conn,
        zone_id,
        "www.example.com.",
        RecordType::MX,
        60,
        &[RData::MX(MX::new(
            10,
            Name::from_str("mail.example.com.").unwrap(),
        ))],
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "www.example.com.", RecordType::ANY)
        .await
        .response
    {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => {
            assert!(additionals.is_empty());
            assert_eq!(answers.len(), 1, "the answer is synthesized, not expanded");
            let record = &answers[0];
            assert_eq!(
                record.name,
                Name::from_str("www.example.com.").expect("owner")
            );
            assert_eq!(record.ttl, 300, "the documented minimal-ANY TTL");
            match &record.data {
                RData::HINFO(hinfo) => {
                    assert_eq!(&hinfo.cpu[..], b"RFC8482");
                    assert!(hinfo.os.is_empty());
                }
                other => panic!("expected the RFC 8482 HINFO, got {other:?}"),
            }
        }
        other => panic!("expected a minimal ANY answer, got {other:?}"),
    }
}

/// The apex exists without a `names` row, so it still answers — with the
/// minimal HINFO rather than the expanded zone data.
#[tokio::test]
async fn the_default_any_at_the_apex_is_the_minimal_hinfo() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "example.com.", RecordType::ANY)
        .await
        .response
    {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::HINFO);
            assert_eq!(
                answers[0].name,
                Name::from_str("example.com.").expect("apex")
            );
        }
        other => panic!("expected a minimal ANY answer, got {other:?}"),
    }
}

/// A qname answered by a wildcard also gets the minimal HINFO, stamped with
/// the qname rather than the `*` label.
#[tokio::test]
async fn the_default_any_synthesizes_at_a_wildcard() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "*.example.com.",
        Ipv4Addr::new(192, 0, 2, 7),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "host.example.com.", RecordType::ANY)
        .await
        .response
    {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::HINFO);
            assert_eq!(
                answers[0].name,
                Name::from_str("host.example.com.").expect("qname")
            );
        }
        other => panic!("expected a wildcard minimal ANY answer, got {other:?}"),
    }
}

/// RFC 8482 only replaces the RRset expansion. A CNAME answers every qtype,
/// so an ANY at a CNAME still returns the link rather than the HINFO.
#[tokio::test]
async fn the_default_any_at_a_cname_returns_the_link() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_names(
        &mut conn,
        zone_id,
        &["alias.example.com.", "target.example.com."],
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 8),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "alias.example.com.", RecordType::ANY)
        .await
        .response
    {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1, "the link, not the target's address");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(
                answers[0].name,
                Name::from_str("alias.example.com.").expect("owner")
            );
        }
        other => panic!("expected the CNAME alone, got {other:?}"),
    }
}

/// Minimal ANY suppresses data, not the zone's negative semantics: an unknown
/// name is still NXDOMAIN with the SOA, so resolvers keep negative-caching it.
#[tokio::test]
async fn the_default_any_keeps_nxdomain_for_a_missing_name() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "missing.example.com.", RecordType::ANY)
        .await
        .response
    {
        AuthorityResponse::Negative {
            response_code, soa, ..
        } => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.name, Name::from_str("example.com.").expect("zone"));
        }
        other => panic!("expected NXDOMAIN, got {other:?}"),
    }
}

#[tokio::test]
async fn a_cname_query_does_not_chase() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_names(
        &mut conn,
        zone_id,
        &["alias.example.com.", "target.example.com."],
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 8),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::CNAME).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1, "a CNAME query answers the CNAME alone");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
        }
        other => panic!("expected the CNAME alone, got {other:?}"),
    }
}

/// RFC 1034 §3.6.2 forbids a CNAME beside other data. If a writer stores one
/// anyway, the exact probe answers the queried type and a `CNAME` query still
/// answers the link: this pins the order `answer()` relies on.
#[tokio::test]
async fn a_non_canonical_cname_node_answers_its_exact_type() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "both.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "both.example.com.",
        "target.example.com.",
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "both.example.com.",
        Ipv4Addr::new(192, 0, 2, 77),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "both.example.com.", RecordType::A)
        .await
        .response
    {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(
                answers[0].record_type(),
                RecordType::A,
                "the exact type wins over the CNAME"
            );
        }
        other => panic!("expected the exact A, got {other:?}"),
    }
    match lookup(&source, "both.example.com.", RecordType::CNAME)
        .await
        .response
    {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
        }
        other => panic!("expected the CNAME link, got {other:?}"),
    }
}

#[tokio::test]
async fn a_cname_to_an_out_of_zone_target_stops_the_chain() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.net.",
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1, "the chain stops at the zone boundary");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
        }
        other => panic!("expected the chain head, got {other:?}"),
    }
}

#[tokio::test]
async fn a_cname_loop_is_an_error() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    for (name, target) in [
        ("a.example.com.", "b.example.com."),
        ("b.example.com.", "a.example.com."),
    ] {
        insert_name(&mut conn, zone_id, name, false).await;
        insert_cname(&mut conn, zone_id, name, target).await;
    }
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("a.example.com."),
            RecordType::A,
        )
        .await;
    match result {
        Err(err) => assert!(err.to_string().contains("CNAME loop"), "got {err}"),
        Ok(_) => panic!("a CNAME loop must not resolve"),
    }
}

#[tokio::test]
async fn a_cname_to_a_target_without_the_type_returns_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_names(
        &mut conn,
        zone_id,
        &["alias.example.com.", "target.example.com."],
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_rrset(
        &mut conn,
        zone_id,
        "target.example.com.",
        RecordType::MX,
        60,
        &[RData::MX(MX::new(
            10,
            Name::from_str("mail.example.com.").unwrap(),
        ))],
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            ..
        } => {
            assert_eq!(response_code, ResponseCode::NoError);
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
        }
        other => panic!("expected CNAME with NODATA, got {other:?}"),
    }
}

#[tokio::test]
async fn a_wildcard_cname_is_chased() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    insert_cname(&mut conn, zone_id, "*.example.com.", "target.example.com.").await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 8),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "foo.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 2, "the synthesized CNAME and its target");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(
                answers[0].name,
                Name::from_str("foo.example.com.").unwrap(),
                "the CNAME is synthesized at the qname"
            );
            assert_eq!(answers[1].record_type(), RecordType::A);
        }
        other => panic!("expected a chased wildcard CNAME, got {other:?}"),
    }
}

#[tokio::test]
async fn a_wildcard_cname_to_an_out_of_zone_target_returns_the_chain() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_cname(&mut conn, zone_id, "*.example.com.", "lb.example.net.").await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "foo.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1, "the chain stops at the zone boundary");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(answers[0].name, Name::from_str("foo.example.com.").unwrap());
        }
        other => panic!("expected the chain head, got {other:?}"),
    }
}

#[tokio::test]
async fn a_chain_target_can_be_synthesized_by_a_wildcard() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "missing.example.com.",
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "*.example.com.",
        Ipv4Addr::new(192, 0, 2, 7),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 2, "the CNAME and the wildcard-synthesized A");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(answers[1].record_type(), RecordType::A);
            assert_eq!(
                answers[1].name,
                Name::from_str("missing.example.com.").unwrap(),
                "the A is synthesized at the chain target"
            );
        }
        other => panic!("expected the synthesized target, got {other:?}"),
    }
}

#[tokio::test]
async fn apex_soa_comes_from_the_zones_row() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    // No `names` row at the apex: the zone row alone makes the apex exist.
    insert_zone(&mut conn, "example.com.", 7).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "example.com.", RecordType::SOA).await;
    assert_eq!(result.serial, 7);
    match result.response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => {
            assert_eq!(answers.len(), 1, "the SOA alone");
            assert_eq!(answers[0].name, Name::from_str("example.com.").unwrap());
            assert_eq!(answers[0].ttl, 60, "the zones row's soa_ttl");
            assert_eq!(answers[0].record_type(), RecordType::SOA);
            match &answers[0].data {
                RData::SOA(soa) => assert_eq!(soa.serial, 7, "the zones row's serial"),
                other => panic!("expected SOA rdata, got {other:?}"),
            }
            assert!(additionals.is_empty());
        }
        other => panic!("expected an apex SOA answer, got {other:?}"),
    }
}

#[tokio::test]
async fn metadata_defaults_to_authoritative() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 7).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let metadata = source
        .metadata(&lower("example.com."))
        .await
        .expect("metadata")
        .expect("the zone exists");
    assert!(
        metadata.authoritative,
        "the schema default (1) makes the zone an owner"
    );
    assert_eq!(metadata.serial(), 7);
}

#[tokio::test]
async fn metadata_reads_the_overlay_column() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 7).await;
    set_authoritative(&mut conn, zone_id, false).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let metadata = source
        .metadata(&lower("example.com."))
        .await
        .expect("metadata")
        .expect("the zone exists");
    assert!(
        !metadata.authoritative,
        "the row's 0 makes the zone an overlay"
    );
}

/// A label longer than 63 bytes is lowercase and dot-terminated, so the schema
/// `CHECK` accepts it, but it is not a DNS name the parser can read.
fn oversized_label_name() -> String {
    format!("{}.example.com.", "a".repeat(64))
}

/// A declared `city` view, the one the lazy load maps its rows against.
fn city_catalog() -> Arc<ViewCatalog> {
    Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("compile catalog"),
    )
}

/// A cut row under a view the configuration does not declare is invisible to a
/// lazy load: parsing it, and failing on a malformed name, would abort startup
/// and every refresh round for a row no lookup can ever see. `default`'s cuts
/// still load.
#[tokio::test]
async fn a_cut_under_an_undeclared_view_does_not_fail_a_lazy_load() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    // Both a well-formed and a malformed cut under the undeclared view: the
    // view is stale or renamed, and the load must skip all of it.
    insert_name_in(&mut conn, zone_id, "ghost", "hidden.example.com.", true).await;
    insert_name_in(&mut conn, zone_id, "ghost", &oversized_label_name(), true).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default(), city_catalog())
        .expect("connect");
    let metadata = source
        .metadata(&lower("example.com."))
        .await
        .expect("an undeclared view's rows cannot fail the load")
        .expect("the zone exists");
    assert!(
        !metadata.cuts.contains_key("ghost"),
        "an undeclared view's cuts are invisible"
    );
    assert_eq!(
        metadata.cuts.get("default").map(|cuts| cuts.len()),
        Some(1),
        "default's cut still loads"
    );
}

/// The same malformed cut name under `default` stays fail-closed: a canonical
/// cut name is part of the writer contract, and a row breaking it is a data
/// error, not a row to ignore.
#[tokio::test]
async fn a_malformed_cut_under_default_is_an_invalid_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, &oversized_label_name(), true).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default(), city_catalog())
        .expect("connect");
    let error = source
        .metadata(&lower("example.com."))
        .await
        .err()
        .expect("a malformed default cut fails the load");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn apex_any_includes_the_soa() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 11).await;
    insert_name(&mut conn, zone_id, "example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, FULL_ANY, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    let result = lookup(&source, "example.com.", RecordType::ANY).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            let soa = answers
                .iter()
                .find(|record| record.record_type() == RecordType::SOA)
                .expect("ANY at the apex carries the SOA");
            assert_eq!(soa.name, Name::from_str("example.com.").unwrap());
            match &soa.data {
                RData::SOA(soa) => assert_eq!(soa.serial, 11, "the zones row's serial"),
                other => panic!("expected SOA rdata, got {other:?}"),
            }
            assert!(
                answers
                    .iter()
                    .any(|record| record.record_type() == RecordType::A),
                "the apex's other RRsets are still in the answer"
            );
            assert_eq!(
                answers[0].record_type(),
                RecordType::SOA,
                "the synthesized SOA leads the answer"
            );
        }
        other => panic!("expected an apex ANY answer, got {other:?}"),
    }
}

#[tokio::test]
async fn a_stored_soa_rrset_is_ignored() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 3).await;
    insert_name(&mut conn, zone_id, "example.com.", false).await;
    // A stored SOA at the apex must not shadow the zones row, so this one
    // carries a different serial and TTL.
    insert_rrset(
        &mut conn,
        zone_id,
        "example.com.",
        RecordType::SOA,
        30,
        &[RData::SOA(SOA::new(
            Name::from_str("ns.bogus.example.").unwrap(),
            Name::from_str("admin.bogus.example.").unwrap(),
            999,
            3600,
            600,
            86400,
            300,
        ))],
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, FULL_ANY, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    for record_type in [RecordType::SOA, RecordType::ANY] {
        let result = lookup(&source, "example.com.", record_type).await;
        match result.response {
            AuthorityResponse::Answer { answers, .. } => {
                let soa = answers
                    .iter()
                    .find(|record| record.record_type() == RecordType::SOA)
                    .expect("the zones-row SOA is answered");
                assert_eq!(soa.ttl, 60, "the zones row's soa_ttl, not the stored one");
                match &soa.data {
                    RData::SOA(soa) => assert_eq!(soa.serial, 3, "the zones row's serial"),
                    other => panic!("expected SOA rdata, got {other:?}"),
                }
                assert_eq!(
                    answers
                        .iter()
                        .filter(|record| record.record_type() == RecordType::SOA)
                        .count(),
                    1,
                    "the stored row adds no second SOA"
                );
            }
            other => panic!("expected the zones-row SOA for {record_type}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_cut_returns_a_referral_with_glue() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    insert_name(&mut conn, zone_id, "ns1.sub.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone_id,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(hickory_proto::rr::rdata::NS(
            Name::from_str("ns1.sub.example.com.").unwrap(),
        ))],
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "ns1.sub.example.com.",
        Ipv4Addr::new(192, 0, 2, 53),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("sub.example.com."),
            RecordType::NS,
        )
        .await
        .expect("lookup");
    assert_eq!(result.serial, 1);
    match result.response {
        AuthorityResponse::Referral {
            authorities,
            additionals,
        } => {
            assert_eq!(authorities.len(), 1);
            assert_eq!(authorities[0].record_type(), RecordType::NS);
            assert_eq!(additionals.len(), 1, "the in-zone NS target has glue");
            assert_eq!(additionals[0].record_type(), RecordType::A);
            assert_eq!(
                additionals[0].name,
                Name::from_str("ns1.sub.example.com.").unwrap()
            );
        }
        other => panic!("expected a referral, got {other:?}"),
    }
}

#[tokio::test]
async fn mx_targets_add_in_bailiwick_glue() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_names(&mut conn, zone_id, &["example.com.", "mail.example.com."]).await;
    insert_rrset(
        &mut conn,
        zone_id,
        "example.com.",
        RecordType::MX,
        60,
        &[
            RData::MX(MX::new(
                10,
                Name::from_str("mail.example.com.").expect("valid exchange"),
            )),
            RData::MX(MX::new(
                20,
                Name::from_str("mail.example.net.").expect("valid exchange"),
            )),
        ],
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "mail.example.com.",
        Ipv4Addr::new(192, 0, 2, 25),
    )
    .await;
    // An out-of-bailiwick target has no glue even when a row for it exists:
    // the parent serves no address for a name outside its own zone.
    insert_a_record(
        &mut conn,
        zone_id,
        "mail.example.net.",
        Ipv4Addr::new(198, 51, 100, 25),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = lookup(&source, "example.com.", RecordType::MX).await;
    match result.response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => {
            assert_eq!(answers.len(), 2);
            assert_eq!(additionals.len(), 1, "only the in-zone target gets glue");
            assert_eq!(
                additionals[0].name,
                Name::from_str("mail.example.com.").unwrap()
            );
            assert_eq!(additionals[0].record_type(), RecordType::A);
        }
        other => panic!("expected MX with glue, got {other:?}"),
    }
}

#[tokio::test]
async fn a_negative_ttl_cap_above_the_soa_minimum_keeps_the_minimum() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "example.com.", false).await;
    // A SOA TTL far above the MINIMUM (60 in `insert_zone`) so the smaller of
    // the two, not the cap, decides the negative TTL.
    sqlx::query("UPDATE zones SET soa_ttl = 600 WHERE id = ?1")
        .bind(zone_id)
        .execute(&mut conn)
        .await
        .expect("raise soa ttl");
    conn.close().await.expect("close");

    let config = SqlSourceConfig {
        negative_ttl_cap: Some(120),
        ..SqlSourceConfig::default()
    };
    let source = SqlZoneSource::connect(&db.url(), 4, config, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    let result = lookup(&source, "missing.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Negative { response_code, soa } => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.ttl, 60, "the SOA minimum is below the cap");
            assert_eq!(soa.ttl, 60);
        }
        other => panic!("expected NXDOMAIN, got {other:?}"),
    }
}

#[tokio::test]
async fn an_eight_link_cname_chain_resolves() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    // Eight in-zone links: n0 -> n1 -> ... -> n8, and only n8 holds the type.
    for hop in 0..8 {
        let name = format!("n{hop}.example.com.");
        let target = format!("n{}.example.com.", hop + 1);
        insert_name(&mut conn, zone_id, &name, false).await;
        insert_cname(&mut conn, zone_id, &name, &target).await;
    }
    insert_name(&mut conn, zone_id, "n8.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "n8.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    // A synthesized first link consumes the same budget as an exact one.
    for (branch, target) in [("eight", "n1.example.com."), ("nine", "n0.example.com.")] {
        let parent = format!("{branch}.example.com.");
        let wildcard = format!("*.{parent}");
        insert_name(&mut conn, zone_id, &parent, false).await;
        insert_name(&mut conn, zone_id, &wildcard, false).await;
        insert_cname(&mut conn, zone_id, &wildcard, target).await;
    }
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let too_long = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("alias.nine.example.com."),
            RecordType::A,
        )
        .await;
    assert!(matches!(too_long, Err(err) if err.to_string().contains("exceeds 8 links")));
    for qname in ["n0.example.com.", "alias.eight.example.com."] {
        let result = lookup(&source, qname, RecordType::A).await;
        match result.response {
            AuthorityResponse::Answer { answers, .. } => {
                assert_eq!(answers.len(), 9, "eight CNAMEs and the A at the end");
                let cnames = answers
                    .iter()
                    .filter(|record| record.record_type() == RecordType::CNAME)
                    .count();
                assert_eq!(cnames, 8, "all eight links are resolved");
                assert_eq!(
                    answers.last().map(|record| record.record_type()),
                    Some(RecordType::A)
                );
            }
            other => panic!("expected the eight-link chain to resolve, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_cname_chain_longer_than_eight_links_is_an_error() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    // Nine in-zone links: n0 -> n1 -> ... -> n9, and only n9 holds the type.
    for hop in 0..9 {
        let name = format!("n{hop}.example.com.");
        let target = format!("n{}.example.com.", hop + 1);
        insert_name(&mut conn, zone_id, &name, false).await;
        insert_cname(&mut conn, zone_id, &name, &target).await;
    }
    insert_name(&mut conn, zone_id, "n9.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "n9.example.com.",
        Ipv4Addr::new(192, 0, 2, 10),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("n0.example.com."),
            RecordType::A,
        )
        .await;
    match result {
        Err(err) => assert!(err.to_string().contains("exceeds 8 links"), "got {err}"),
        Ok(_) => panic!("a 9-link CNAME chain must not resolve"),
    }
}

#[tokio::test]
async fn an_apex_without_a_names_row_still_exists() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let _zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    // Deliberately no `names` row for the apex: the zones row alone makes it.
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, FULL_ANY, Arc::new(ViewCatalog::empty()))
        .expect("connect");
    for record_type in [RecordType::A, RecordType::NS, RecordType::TXT] {
        let result = lookup(&source, "example.com.", record_type).await;
        match result.response {
            AuthorityResponse::Negative {
                response_code, soa, ..
            } => {
                assert_eq!(response_code, ResponseCode::NoError, "{record_type}");
                assert_eq!(soa.name, Name::from_str("example.com.").expect("zone"));
            }
            other => panic!("apex {record_type} must be NODATA, got {other:?}"),
        }
    }

    let result = lookup(&source, "example.com.", RecordType::ANY).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert!(
                answers
                    .iter()
                    .any(|record| record.record_type() == RecordType::SOA),
                "an apex ANY answer carries the synthesized SOA"
            );
        }
        other => panic!("apex ANY must answer with the SOA, got {other:?}"),
    }
}

#[tokio::test]
async fn a_cname_does_not_resolve_below_a_delegation() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_name(&mut conn, zone_id, "child.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone_id,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns.child.example.com.").expect("ns")
        ))],
    )
    .await;
    // The parent's copy of the child's address is glue, not an authoritative
    // answer the chain may end with.
    insert_name(&mut conn, zone_id, "host.child.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "host.child.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "www.example.com.",
        "host.child.example.com.",
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    match lookup(&source, "www.example.com.", RecordType::A)
        .await
        .response
    {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => {
            assert_eq!(answers.len(), 1, "only the CNAME the parent owns");
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert!(additionals.is_empty());
        }
        other => panic!("expected the chain the parent owns, got {other:?}"),
    }
}

/// The wildcard label is built structurally. A stored zone may hold a label
/// whose display spelling the parser rejects (`a\040b` for `a b`), and the old
/// format-and-reparse path panicked on it; this only has to answer.
#[tokio::test]
async fn a_wildcard_below_a_label_the_parser_cannot_reparse_does_not_panic() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    // `names_has`/`rrset` bind the query name's display spelling, so the rows
    // use the escaped form a client's name stringifies to.
    let encloser = "a\\040b.example.com.";
    let wildcard = "*.a\\040b.example.com.";
    insert_name(&mut conn, zone_id, encloser, false).await;
    insert_name(&mut conn, zone_id, wildcard, false).await;
    insert_a_record(&mut conn, zone_id, wildcard, Ipv4Addr::new(192, 0, 2, 7)).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let qname = LowerName::from(
        Name::from_labels(vec![
            b"z".to_vec(),
            b"a b".to_vec(),
            b"example".to_vec(),
            b"com".to_vec(),
        ])
        .expect("query name"),
    );
    let result = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &qname,
            RecordType::A,
        )
        .await
        .expect("the wildcard must answer, not panic");
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(
                answers[0].name,
                Name::from(qname),
                "the wildcard is synthesized at the qname"
            );
        }
        other => panic!("expected a wildcard answer, got {other:?}"),
    }
}

#[tokio::test]
async fn a_dnssec_rrset_committed_after_load_fails_closed() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    lookup(&source, "www.example.com.", RecordType::A).await;

    // A writer commits a signature row; the metadata poll has not run yet.
    let mut conn = writer(&db.url()).await;
    sqlx::query("INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?1, ?2, 46, 60)")
        .bind(zone_id)
        .bind("www.example.com.")
        .execute(&mut conn)
        .await
        .expect("insert RRSIG row");
    conn.close().await.expect("close");

    for record_type in [RecordType::RRSIG, RecordType::ANY] {
        let result = source
            .lookup(
                &lower("example.com."),
                DEFAULT_VIEW_ID,
                &lower("www.example.com."),
                record_type,
            )
            .await;
        let error = match result {
            Ok(_) => panic!("a signed zone must fail closed for {record_type}"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("DNSSEC"), "got {error}");
    }
    // An ordinary query is unaffected until the refresh task refuses the zone.
    lookup(&source, "www.example.com.", RecordType::A).await;
}

#[cfg(not(feature = "postgres"))]
#[test]
fn postgres_url_reports_the_missing_driver_feature() {
    let error = SqlZoneSource::connect(
        "postgres://doggy:doggy@127.0.0.1:5432/doggy",
        1,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .err()
    .expect("a build without the postgres feature must reject a PostgreSQL URL");
    assert!(
        error.to_string().contains("`postgres` cargo feature"),
        "{error}"
    );
    assert!(error.to_string().contains("`sql-postgres`"), "{error}");
}

#[cfg(not(feature = "mysql"))]
#[test]
fn mysql_url_reports_the_missing_driver_feature() {
    let error = SqlZoneSource::connect(
        "mysql://doggy:doggy@127.0.0.1:3306/doggy",
        1,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .err()
    .expect("a build without the mysql feature must reject a MySQL URL");
    assert!(
        error.to_string().contains("`mysql` cargo feature"),
        "{error}"
    );
    assert!(error.to_string().contains("`sql-mysql`"), "{error}");
}
