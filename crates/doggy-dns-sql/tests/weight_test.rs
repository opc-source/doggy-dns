#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::AnyPolicy;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::{AuthorityResponse, pick_weighted_index};
use doggy_dns_sql::ZoneSource;
use doggy_dns_sql::snapshot::ZoneSnapshot;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, AAAA, CNAME, MX, NS};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

mod common;
use common::suite::build_authority;
use common::*;

const FULL_ANY: SqlSourceConfig = SqlSourceConfig {
    negative_ttl_cap: None,
    any: AnyPolicy::Full,
};

async fn snapshot_of(source: &SqlZoneSource) -> ZoneSnapshot {
    source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone")
}

fn weighted_tail(response: &AuthorityResponse) -> (&[Record], usize, &[u32]) {
    let AuthorityResponse::Weighted {
        answers,
        start,
        weights,
        ..
    } = response
    else {
        panic!("expected a weighted response, got {response:?}");
    };
    (answers, *start, weights)
}

fn a_ip(record: &Record) -> Ipv4Addr {
    match &record.data {
        RData::A(address) => address.0,
        other => panic!("expected A, got {other:?}"),
    }
}

fn aaaa_ip(record: &Record) -> Ipv6Addr {
    match &record.data {
        RData::AAAA(address) => address.0,
        other => panic!("expected AAAA, got {other:?}"),
    }
}

async fn weighted_name(conn: &mut SqliteConnection, zone_id: i64, name: &str) {
    insert_name(conn, zone_id, name, false).await;
    set_name_weighted(conn, zone_id, "default", name, true).await;
}

async fn weighted_a(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    entries: &[(i64, Ipv4Addr)],
) {
    weighted_a_in(conn, zone_id, "default", name, entries).await;
}

async fn weighted_a_in(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    entries: &[(i64, Ipv4Addr)],
) {
    let records: Vec<(i64, RData)> = entries
        .iter()
        .map(|&(weight, ip)| (weight, RData::A(A(ip))))
        .collect();
    insert_rrset_weighted(conn, zone_id, view, name, RecordType::A, 60, &records).await;
}

#[tokio::test]
async fn sql_keeps_all_candidates_and_original_ttl() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
            (0, Ipv4Addr::new(192, 0, 2, 3)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let lazy = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&lazy, &fast] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 3, "all candidates survive to userspace");
        assert_eq!(weights, &[0, 5, 0]);
        assert!(
            answers.iter().all(|record| record.ttl == 60),
            "the service keeps the stored rrset TTL"
        );
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(index, 1);
        assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 2));
    }
}

#[tokio::test]
async fn lazy_cache_hits_keep_every_candidate() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (1, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let authority = build_authority(&db.url()).await;
    for _ in 0..2 {
        let LookupControlFlow::Break(Ok(response)) = authority
            .lookup(
                &lower("www.example.com."),
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await
        else {
            panic!("expected a weighted answer");
        };
        let (answers, start, weights) = weighted_tail(&response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2, "cache hits do not freeze one record");
        assert_eq!(weights, &[0, 1]);
    }
}

#[tokio::test]
async fn switch_off_returns_all_and_all_zero_answers_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "plain.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone_id,
        "plain.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "drained.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "drained.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (0, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let plain = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let AuthorityResponse::Answer { answers, .. } = &plain else {
        panic!("switch off must return a plain answer, got {plain:?}");
    };
    assert_eq!(answers.len(), 2);
    let plain_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let AuthorityResponse::Answer { answers, .. } = &plain_fast else {
        panic!("switch off snapshot answer, got {plain_fast:?}");
    };
    assert_eq!(answers.len(), 2);

    let drained = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let drained_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&drained, &drained_fast] {
        assert!(
            matches!(
                response,
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }
            ),
            "all-zero weights answer NODATA, got {response:?}"
        );
    }
}

#[tokio::test]
async fn cname_chain_and_wildcard_carry_start_and_weights() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "*.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "*.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (1, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    weighted_name(&mut conn, zone_id, "target.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "target.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (5, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let wildcard = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&wildcard);
    assert_eq!(start, 0);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 1]);
    let wildcard_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let (_, start, weights) = weighted_tail(&wildcard_fast);
    assert_eq!(start, 0);
    assert_eq!(weights, &[0, 1]);

    let alias = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("alias.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&alias);
    assert_eq!(start, 1, "CNAME link stays ahead of the weighted tail");
    assert!(matches!(answers[0].data, RData::CNAME(CNAME(_))));
    assert_eq!(answers.len(), 3);
    assert_eq!(weights, &[0, 5]);
    let index =
        pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
    assert_eq!(index, start + 1);
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));
}

#[tokio::test]
async fn views_union_the_name_switch_and_invalid_data_fails_closed() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone_id, "city", "www.example.com.", false).await;
    weighted_a_in(
        &mut conn,
        zone_id,
        "city",
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (5, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "other.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "other.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    conn.close().await.expect("close writer");

    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("catalog"),
    );
    let city = views.id("city").expect("city view");
    let source =
        SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default(), Arc::clone(&views))
            .expect("connect");
    let response = source
        .lookup(
            &lower("example.com."),
            city,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, _, weights) = weighted_tail(&response);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 5]);
    let index = pick_weighted_index(answers.len(), 0, weights).expect("one positive weight wins");
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));

    let snapshot = snapshot_of(&source).await;
    let response = snapshot
        .answer(
            &SqlSourceConfig::default(),
            city,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot city answer");
    let (answers, _, weights) = weighted_tail(&response);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 5]);
    let index = pick_weighted_index(answers.len(), 0, weights).expect("one positive weight wins");
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'www.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt name switch");
    corrupt.close().await.expect("close corrupt writer");

    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .err()
        .expect("corrupt weighted must fail lazy lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    // Lazy failure is scoped to the corrupt name; a sibling name still answers.
    let other = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("other.example.com."),
            RecordType::A,
        )
        .await
        .expect("a sibling name is unaffected by another name's corrupt switch");
    assert!(matches!(other.response, AuthorityResponse::Answer { .. }));
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("corrupt weighted must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn aaaa_shares_the_owner_name_switch() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "dual.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "dual.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    let v6 = |last: u16| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last);
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "dual.example.com.",
        RecordType::AAAA,
        60,
        &[(0, RData::AAAA(AAAA(v6(1)))), (7, RData::AAAA(AAAA(v6(2))))],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("dual.example.com.");
    let lazy_a = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::A)
        .await
        .expect("lazy A lookup")
        .response;
    let fast_a = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::A,
        )
        .await
        .expect("snapshot A answer");
    for response in [&lazy_a, &fast_a] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2);
        assert_eq!(weights, &[0, 5]);
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(index, 1);
        assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 2));
    }
    let lazy_aaaa = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::AAAA)
        .await
        .expect("lazy AAAA lookup")
        .response;
    let fast_aaaa = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::AAAA,
        )
        .await
        .expect("snapshot AAAA answer");
    for response in [&lazy_aaaa, &fast_aaaa] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2);
        assert_eq!(weights, &[0, 7]);
        assert!(
            answers
                .iter()
                .all(|record| record.record_type() == RecordType::AAAA)
        );
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(aaaa_ip(&answers[index]), v6(2));
    }
}

#[tokio::test]
async fn switch_on_keeps_non_address_any_glue_and_referral_records() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    weighted_name(&mut conn, zone_id, "multi.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "multi.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (0, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    let mx = |target: &str| RData::MX(MX::new(10, Name::from_str(target).expect("mx target")));
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "multi.example.com.",
        RecordType::MX,
        60,
        &[(0, mx("mail1.example.com.")), (0, mx("mail2.example.com."))],
    )
    .await;
    weighted_name(&mut conn, zone_id, "mail1.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail1.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 11)),
            (0, Ipv4Addr::new(192, 0, 2, 12)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "mail2.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail2.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 21))],
    )
    .await;

    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    set_name_weighted(&mut conn, zone_id, "default", "sub.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "sub.example.com.",
        RecordType::NS,
        60,
        &[
            (
                0,
                RData::NS(NS(
                    Name::from_str("ns1.sub.example.com.").expect("ns target")
                )),
            ),
            (
                0,
                RData::NS(NS(
                    Name::from_str("ns2.sub.example.com.").expect("ns target")
                )),
            ),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "ns1.sub.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "ns1.sub.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 53)),
            (0, Ipv4Addr::new(192, 0, 2, 54)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "ns2.sub.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "ns2.sub.example.com.",
        &[(0, Ipv4Addr::new(192, 0, 2, 55))],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), FULL_ANY);
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("multi.example.com.");

    let lazy_mx = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::MX)
        .await
        .expect("lazy MX lookup")
        .response;
    let fast_mx = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::MX)
        .await
        .expect("snapshot MX answer");
    for response in [&lazy_mx, &fast_mx] {
        let AuthorityResponse::Answer {
            answers,
            additionals,
        } = response
        else {
            panic!("non-A/AAAA must stay a plain answer, got {response:?}");
        };
        assert_eq!(
            answers.len(),
            2,
            "a non-address RRset keeps every zero-weight record"
        );
        assert!(
            answers
                .iter()
                .all(|record| record.record_type() == RecordType::MX)
        );
        assert_eq!(
            additionals.len(),
            3,
            "additional glue keeps every zero-weight record"
        );
        assert!(
            additionals
                .iter()
                .all(|record| record.record_type() == RecordType::A)
        );
    }

    let lazy_any = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("lazy ANY lookup")
        .response;
    let fast_any = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &query, RecordType::ANY)
        .await
        .expect("snapshot ANY answer");
    for response in [&lazy_any, &fast_any] {
        let AuthorityResponse::Answer { answers, .. } = response else {
            panic!("full ANY must stay a plain answer, got {response:?}");
        };
        assert_eq!(
            answers
                .iter()
                .filter(|record| record.record_type() == RecordType::A)
                .count(),
            2,
            "full ANY keeps every zero-weight address record"
        );
        assert_eq!(answers.len(), 4, "full ANY keeps every stored record");
    }

    let referral_query = lower("sub.example.com.");
    let lazy_referral = source
        .lookup(&origin, DEFAULT_VIEW_ID, &referral_query, RecordType::NS)
        .await
        .expect("lazy referral")
        .response;
    let fast_referral = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &referral_query, RecordType::NS)
        .await
        .expect("snapshot referral");
    for response in [&lazy_referral, &fast_referral] {
        let AuthorityResponse::Referral {
            authorities,
            additionals,
        } = response
        else {
            panic!("a cut must stay a referral, got {response:?}");
        };
        assert_eq!(
            authorities.len(),
            2,
            "the referral keeps every zero-weight NS record"
        );
        assert_eq!(
            additionals.len(),
            3,
            "the referral glue keeps every zero-weight record"
        );
    }
}

#[tokio::test]
async fn cname_chain_with_all_zero_weights_answers_chained_negative() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    weighted_name(&mut conn, zone_id, "target.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "target.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (0, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("alias.example.com.");
    let lazy = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::A)
        .await
        .expect("lazy lookup")
        .response;
    let fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&lazy, &fast] {
        let AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            soa,
        } = response
        else {
            panic!(
                "all-zero weights through a CNAME chain must be ChainedNegative, got {response:?}"
            );
        };
        assert_eq!(*response_code, ResponseCode::NoError);
        assert_eq!(answers.len(), 1, "the chain keeps its CNAME link");
        assert_eq!(answers[0].record_type(), RecordType::CNAME);
        assert_eq!(soa.record_type(), RecordType::SOA);
    }
}

#[tokio::test]
async fn corrupt_owner_record_weight_fails_closed_in_lazy_and_snapshot() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[(5, Ipv4Addr::new(192, 0, 2, 1))],
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query(
        "UPDATE records SET weight = 101 WHERE rrset_id IN (\
         SELECT id FROM rrsets WHERE zone_id = ?1 AND name = 'www.example.com.' \
         AND record_type = 1)",
    )
    .bind(zone_id)
    .execute(&mut corrupt)
    .await
    .expect("corrupt record weight");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .err()
        .expect("corrupt record weight must fail lazy lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("corrupt record weight must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn corrupt_glue_record_weight_fails_closed_in_lazy_mx_lookup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "mx.example.com.", false).await;
    weighted_name(&mut conn, zone_id, "mail.example.com.").await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "mx.example.com.",
        RecordType::MX,
        60,
        &[(
            1,
            RData::MX(MX::new(
                10,
                Name::from_str("mail.example.com.").expect("mx target"),
            )),
        )],
    )
    .await;
    weighted_a(
        &mut conn,
        zone_id,
        "mail.example.com.",
        &[(1, Ipv4Addr::new(192, 0, 2, 25))],
    )
    .await;
    conn.close().await.expect("close writer");

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query(
        "UPDATE records SET weight = 101 WHERE rrset_id IN (\
         SELECT id FROM rrsets WHERE zone_id = ?1 AND name = 'mail.example.com.' \
         AND record_type = 1)",
    )
    .bind(zone_id)
    .execute(&mut corrupt)
    .await
    .expect("corrupt glue weight");
    corrupt.close().await.expect("close corrupt writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("mx.example.com."),
            RecordType::MX,
        )
        .await
        .err()
        .expect("corrupt glue weight must fail lazy MX lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .err()
        .expect("corrupt glue weight must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}
