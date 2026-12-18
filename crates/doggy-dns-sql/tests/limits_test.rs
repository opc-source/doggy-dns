#![allow(clippy::disallowed_methods)]

//! The documented lookup bounds: 128 RRsets per name, 4096 records for a full
//! `ANY` and 32 additional-section targets.

use doggy_dns_basic::AnyPolicy;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use doggy_dns_sql::{SourceHealth, ZoneSource};
use hickory_proto::rr::rdata::{A, MX, NULL};
use hickory_proto::rr::{Name, RData, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;

mod common;
use common::*;

const FULL_ANY: SqlSourceConfig = SqlSourceConfig {
    negative_ttl_cap: None,
    any: AnyPolicy::Full,
};

fn source(url: &str, config: SqlSourceConfig) -> SqlZoneSource {
    SqlZoneSource::connect(url, 4, config, Arc::new(ViewCatalog::empty())).expect("connect")
}

fn unknown(record_type: RecordType) -> RData {
    RData::Unknown {
        code: record_type,
        rdata: NULL::new(),
    }
}

/// Insert one RRset holding `count` repeated records in one transaction, so the
/// multi-thousand-record cap fixtures do not pay one autocommit per row.
async fn insert_repeated_rrset(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    record_type: RecordType,
    count: usize,
) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
         VALUES (?1, 'default', ?2, ?3, 60)",
    )
    .bind(zone_id)
    .bind(name)
    .bind(i64::from(u16::from(record_type)))
    .execute(&mut *conn)
    .await
    .expect("insert rrset")
    .last_insert_rowid();
    let blob = rdata::encode(&unknown(record_type)).expect("encode unknown rdata");
    let mut tx = conn.begin().await.expect("begin record batch");
    for ordinal in 0..count {
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, ?2, ?3)")
            .bind(rrset_id)
            .bind(ordinal as i64)
            .bind(blob.clone())
            .execute(&mut *tx)
            .await
            .expect("insert record");
    }
    tx.commit().await.expect("commit record batch");
}

fn answer_count(response: AuthorityResponse) -> usize {
    match response {
        AuthorityResponse::Answer { answers, .. } => answers.len(),
        other => panic!("expected an answer, got {other:?}"),
    }
}

async fn lazy_any_is_servfail(url: &str, name: &str) -> bool {
    let views = Arc::new(ViewCatalog::empty());
    let authority = SqlAuthority::build(
        Arc::new(
            SqlZoneSource::connect(url, 4, FULL_ANY, Arc::clone(&views)).expect("connect source"),
        ),
        vec![lower("example.com.")],
        LazyZoneConfig {
            any: AnyPolicy::Full,
            ..LazyZoneConfig::default()
        },
        views,
        Arc::new(SourceHealth::default()),
        true,
    )
    .await
    .expect("build lazy authority");
    matches!(
        authority
            .lookup(
                &lower(name),
                RecordType::ANY,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(
            hickory_proto::op::ResponseCode::ServFail
        )))
    )
}

#[tokio::test]
async fn a_name_allows_128_rrsets_and_refuses_129() {
    check_rrset_limit("many.example.com.", 0).await;
}

#[tokio::test]
async fn apex_soa_counts_towards_the_rrset_limit() {
    check_rrset_limit("example.com.", 1).await;
}

async fn check_rrset_limit(name: &str, synthesized: u16) {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let extra = 0x3080u16 - synthesized;
    insert_name(&mut conn, zone, name, false).await;
    for code in 0x3000..extra {
        let record_type = RecordType::from(code);
        insert_rrset(
            &mut conn,
            zone,
            name,
            record_type,
            60,
            &[unknown(record_type)],
        )
        .await;
    }

    let source = source(&db.url(), FULL_ANY);
    let origin = lower("example.com.");
    let query = lower(name);
    let lazy = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("lookup at the RRset cap");
    assert_eq!(answer_count(lazy.response), 128);
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot build")
        .expect("zone");
    let fast = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("snapshot answer at the RRset cap");
    assert_eq!(answer_count(fast), 128);

    let record_type = RecordType::from(extra);
    insert_rrset(
        &mut conn,
        zone,
        name,
        record_type,
        60,
        &[unknown(record_type)],
    )
    .await;
    match source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
    {
        Ok(_) => panic!("a 129th RRset must fail the lazy ANY read"),
        Err(error) => assert!(
            error.to_string().contains("more than 128 RRsets"),
            "{error:#}"
        ),
    }
    assert!(
        lazy_any_is_servfail(&db.url(), name).await,
        "the lazy handler answers SERVFAIL over the RRset cap"
    );
    match source.snapshot(&origin).await {
        Ok(Some(snapshot)) if synthesized == 1 => {
            // The stored sets fit. Only the expanded answer is over budget.
            assert!(
                snapshot
                    .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
                    .await
                    .is_err_and(|e| e.to_string().contains("more than 128 RRsets"))
            );
        }
        Ok(_) => panic!("a 129th stored RRset must fail the snapshot build"),
        Err(error) => assert!(synthesized == 0 && is_invalid_zone(&error), "{error:#}"),
    }
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn apex_rrset_limit_applies_after_view_overrides() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let apex = "example.com.";
    let zone = insert_zone(&mut conn, apex, 1).await;
    insert_name(&mut conn, zone, apex, false).await;
    insert_name_in(&mut conn, zone, "city", apex, false).await;
    for code in 0x3000..0x307fu16 {
        let ty = RecordType::from(code);
        insert_rrset(&mut conn, zone, apex, ty, 60, &[unknown(ty)]).await;
    }
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("view"),
    );
    let city = views.id("city").expect("city");
    let src = SqlZoneSource::connect(&db.url(), 2, FULL_ANY, views).expect("source");
    let origin = lower(apex);
    for (code, fits) in [(0x3000u16, true), (0x307f, false)] {
        let ty = RecordType::from(code);
        insert_rrset_in(&mut conn, zone, "city", apex, ty, 42, &[unknown(ty)]).await;
        let snapshot = src.snapshot(&origin).await.expect("build").expect("zone");
        for view in [DEFAULT_VIEW_ID, city] {
            let lazy = src
                .lookup(&origin, view, &origin, RecordType::ANY)
                .await
                .map(|v| v.response);
            let fast = snapshot
                .answer(&FULL_ANY, view, &origin, RecordType::ANY)
                .await;
            for result in [lazy, fast] {
                if fits || view == DEFAULT_VIEW_ID {
                    assert_eq!(answer_count(result.expect("127 types and SOA")), 128);
                } else {
                    assert!(result.is_err_and(|e| e.to_string().contains("more than 128 RRsets")));
                }
            }
        }
    }
}

#[tokio::test]
async fn full_any_allows_4096_records_and_refuses_4097() {
    check_full_any_limit("full.example.com.", 0).await;
}

#[tokio::test]
async fn apex_soa_counts_towards_the_full_any_limit() {
    check_full_any_limit("example.com.", 1).await;
}

async fn check_full_any_limit(name: &str, synthesized: usize) {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, name, false).await;
    for code in 0x4000..0x4003u16 {
        insert_repeated_rrset(&mut conn, zone, name, RecordType::from(code), 1024).await;
    }
    insert_repeated_rrset(
        &mut conn,
        zone,
        name,
        RecordType::from(0x4003u16),
        1024 - synthesized,
    )
    .await;

    let source = source(&db.url(), FULL_ANY);
    let origin = lower("example.com.");
    let query = lower(name);
    let lazy = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("lookup at the ANY record cap");
    assert_eq!(answer_count(lazy.response), 4096);
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot build")
        .expect("zone");
    let fast = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("snapshot answer at the ANY record cap");
    assert_eq!(answer_count(fast), 4096);

    let extra = RecordType::from(0x4004u16);
    insert_repeated_rrset(&mut conn, zone, name, extra, 1).await;
    match source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
    {
        Ok(_) => panic!("a 4097th record must fail the lazy ANY read"),
        Err(error) => assert!(
            error.to_string().contains("exceeds 4096 records"),
            "{error:#}"
        ),
    }
    assert!(
        lazy_any_is_servfail(&db.url(), name).await,
        "the lazy handler answers SERVFAIL over the ANY record cap"
    );
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot build")
        .expect("zone");
    match snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
    {
        Ok(_) => panic!("a 4097th record must fail the snapshot ANY answer"),
        Err(error) => assert!(
            error.to_string().contains("exceeds 4096 records"),
            "{error:#}"
        ),
    }
    conn.close().await.expect("close writer");
}

async fn add_mx_set(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    prefix: &str,
    count: usize,
) {
    insert_name(conn, zone_id, name, false).await;
    let mut rdatas = Vec::with_capacity(count);
    for index in 0..count {
        let target = format!("{prefix}{index}.example.com.");
        insert_name(conn, zone_id, &target, false).await;
        insert_a_record(
            conn,
            zone_id,
            &target,
            Ipv4Addr::new(192, 0, 2, (index + 1) as u8),
        )
        .await;
        rdatas.push(RData::MX(MX::new(
            10,
            Name::from_str(&target).expect("valid MX target"),
        )));
    }
    insert_rrset(conn, zone_id, name, RecordType::MX, 60, &rdatas).await;
}

fn additional_addresses(response: AuthorityResponse, expected_answers: usize) -> Vec<Ipv4Addr> {
    match response {
        AuthorityResponse::Answer {
            answers,
            additionals,
        } => {
            assert_eq!(answers.len(), expected_answers);
            assert_eq!(
                additionals.len(),
                32,
                "only the first 32 additional targets get glue"
            );
            additionals
                .iter()
                .map(|record| match &record.data {
                    RData::A(A(ip)) => *ip,
                    other => panic!("expected an A glue record, got {other:?}"),
                })
                .collect()
        }
        other => panic!("expected an answer, got {other:?}"),
    }
}

#[tokio::test]
async fn additional_targets_stop_at_32() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    add_mx_set(&mut conn, zone, "cap.example.com.", "cap", 32).await;
    add_mx_set(&mut conn, zone, "over.example.com.", "over", 33).await;

    let source = source(&db.url(), FULL_ANY);
    let origin = lower("example.com.");
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot build")
        .expect("zone");
    let expected: Vec<Ipv4Addr> = (1..=32u8)
        .map(|last| Ipv4Addr::new(192, 0, 2, last))
        .collect();
    for (name, answers) in [("cap.example.com.", 32), ("over.example.com.", 33)] {
        let query = lower(name);
        let lazy = source
            .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::MX)
            .await
            .expect("lazy MX lookup")
            .response;
        assert_eq!(
            additional_addresses(lazy, answers),
            expected,
            "lazy glue for {name}"
        );
        let fast = snapshot
            .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::MX)
            .await
            .expect("snapshot MX answer");
        assert_eq!(
            additional_addresses(fast, answers),
            expected,
            "snapshot glue for {name}"
        );
    }
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn typed_and_full_any_enforce_the_same_rrset_limit() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let name = "large.example.com.";
    let ty = RecordType::from(0x3000u16);
    insert_name(&mut conn, zone, name, false).await;
    insert_repeated_rrset(&mut conn, zone, name, ty, 1025).await;
    let source = source(&db.url(), FULL_ANY);
    let origin = lower("example.com.");
    for query in [ty, RecordType::ANY] {
        let result = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(name), query)
            .await;
        assert!(result.is_err_and(|e| e.to_string().contains("more than 1024 records")));
    }
    assert!(
        source
            .snapshot(&origin)
            .await
            .is_err_and(|e| is_invalid_zone(&e))
    );
}
