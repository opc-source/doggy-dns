#![allow(clippy::disallowed_methods)]

//! Snapshot loading and its answer parity with the lazy source. Both modes run
//! the same answer algorithm; these pin the data they hand it.

use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::snapshot::SnapshotZoneHandler;
use doggy_dns_sql::source::{SqlSourceConfig, is_invalid_zone, is_signed_zone};
use doggy_dns_sql::{LoadMode, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{MX, NS, SOA, TXT};
use hickory_proto::rr::{Name, RData, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use sqlx::Connection;
use std::net::Ipv4Addr;
use std::str::FromStr;

mod common;
use common::*;

async fn rich_zone(db: &TempDb, serial: i64) -> i64 {
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", serial).await;
    insert_names(
        &mut conn,
        zone_id,
        &[
            "www.example.com.",
            "alias.example.com.",
            "other.example.com.",
            "mail.example.com.",
            "ns1.sub.example.com.",
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    insert_cname(&mut conn, zone_id, "alias.example.com.", "www.example.com.").await;
    insert_rrset(
        &mut conn,
        zone_id,
        "other.example.com.",
        RecordType::TXT,
        60,
        &[RData::TXT(
            TXT::try_new(["hello".as_bytes()].into_iter()).expect("txt"),
        )],
    )
    .await;
    insert_rrset(
        &mut conn,
        zone_id,
        "mail.example.com.",
        RecordType::MX,
        60,
        &[RData::MX(MX::new(
            10,
            Name::from_str("mail.example.com.").expect("mx"),
        ))],
    )
    .await;
    insert_a_record(
        &mut conn,
        zone_id,
        "mail.example.com.",
        Ipv4Addr::new(192, 0, 2, 25),
    )
    .await;
    insert_rrset(
        &mut conn,
        zone_id,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.sub.example.com.").expect("ns")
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
    // A stored SOA must be ignored by both modes; the zones row is the source.
    insert_rrset(
        &mut conn,
        zone_id,
        "example.com.",
        RecordType::SOA,
        60,
        &[RData::SOA(SOA::new(
            Name::from_str("wrong.example.com.").expect("mname"),
            Name::from_str("admin.example.com.").expect("rname"),
            99,
            3600,
            600,
            86400,
            30,
        ))],
    )
    .await;
    set_load_mode(&mut conn, zone_id, "snapshot").await;
    conn.close().await.expect("close writer");
    zone_id
}

#[tokio::test]
async fn snapshot_and_lazy_answer_identically() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot")
        .expect("zone");
    assert_eq!(snapshot.serial(), 7);
    assert_eq!(snapshot.load_mode(), LoadMode::Snapshot);
    assert!(snapshot.records() >= 7);

    // `source.lookup` is the raw answer path and does not route names below a cut;
    // the handlers do, so cut names are covered by the dedicated tests below.
    let queries = [
        ("www.example.com.", RecordType::A),
        ("www.example.com.", RecordType::AAAA),
        ("alias.example.com.", RecordType::A),
        ("alias.example.com.", RecordType::CNAME),
        ("other.example.com.", RecordType::A),
        ("other.example.com.", RecordType::ANY),
        ("mail.example.com.", RecordType::MX),
        ("mail.example.com.", RecordType::ANY),
        ("example.com.", RecordType::SOA),
        ("example.com.", RecordType::ANY),
        ("sub.example.com.", RecordType::NS),
        ("sub.example.com.", RecordType::DS),
        ("missing.example.com.", RecordType::A),
    ];
    for (qname, record_type) in queries {
        let lazy = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(qname), record_type)
            .await
            .expect("lazy lookup")
            .response;
        let fast = snapshot
            .answer(
                &SqlSourceConfig::default(),
                DEFAULT_VIEW_ID,
                &lower(qname),
                record_type,
            )
            .await
            .expect("snapshot answer");
        assert_eq!(
            format!("{lazy:?}"),
            format!("{fast:?}"),
            "{qname} {record_type}"
        );
    }
}

/// An rrset row with no records carries no data. The snapshot joins it away,
/// so the lazy store must treat it as absent too: NODATA for an ordinary name
/// and SERVFAIL for a cut whose NS row is empty, never an empty answer.
#[tokio::test]
async fn an_empty_rrset_is_absent_in_both_modes() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "empty.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "empty.example.com.",
        RecordType::A,
        60,
        &[],
    )
    .await;
    insert_name(&mut conn, zone, "cut.example.com.", true).await;
    insert_rrset(&mut conn, zone, "cut.example.com.", RecordType::NS, 60, &[]).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot")
        .expect("zone");
    // `ANY` is left out: under the default minimal policy an existing name
    // answers a synthesized HINFO, not NODATA, so it cannot show a missing
    // rrset; `A` is the query that must stay NODATA.
    for (qname, qtype) in [("empty.example.com.", RecordType::A)] {
        let lazy = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(qname), qtype)
            .await
            .expect("lazy lookup")
            .response;
        let fast = snapshot
            .answer(
                &SqlSourceConfig::default(),
                DEFAULT_VIEW_ID,
                &lower(qname),
                qtype,
            )
            .await
            .expect("snapshot answer");
        assert_eq!(format!("{lazy:?}"), format!("{fast:?}"), "{qname} {qtype}");
        assert!(
            matches!(
                lazy,
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }
            ),
            "{qname} {qtype} is NODATA, not an empty answer"
        );
    }

    // The cut advertises no NS: both modes fail closed instead of returning a
    // referral with an empty authority section.
    assert!(
        source
            .lookup(
                &origin,
                DEFAULT_VIEW_ID,
                &lower("cut.example.com."),
                RecordType::NS,
            )
            .await
            .is_err()
    );
    assert!(
        snapshot
            .answer(
                &SqlSourceConfig::default(),
                DEFAULT_VIEW_ID,
                &lower("cut.example.com."),
                RecordType::NS,
            )
            .await
            .is_err()
    );
}

/// The parent is not authoritative for anything at or below a delegation. A
/// snapshot holds the cuts in memory, so it must route them exactly like the
/// lazy handler: every query there is a referral, except the DS at the cut.
#[tokio::test]
async fn a_snapshot_refers_names_at_or_below_a_cut() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let config = SqlSourceConfig::default();

    // The NS at the cut, the glue below it, and a name the parent never owned
    // all answer the same referral, not the parent's data or NXDOMAIN.
    for (qname, record_type) in [
        ("sub.example.com.", RecordType::A),
        ("sub.example.com.", RecordType::NS),
        ("ns1.sub.example.com.", RecordType::A),
        ("host.sub.example.com.", RecordType::A),
    ] {
        match snapshot
            .answer(&config, DEFAULT_VIEW_ID, &lower(qname), record_type)
            .await
            .expect("snapshot answer")
        {
            AuthorityResponse::Referral {
                authorities,
                additionals,
            } => {
                assert!(
                    authorities
                        .iter()
                        .all(|r| r.record_type() == RecordType::NS),
                    "{qname} {record_type}: the referral carries the child's NS"
                );
                assert!(
                    !additionals.is_empty(),
                    "{qname} {record_type}: glue for the in-zone nameserver"
                );
            }
            other => panic!("{qname} {record_type}: expected a referral, got {other:?}"),
        }
    }

    // The parent owns the DS at the cut; with DNSSEC refused it is NODATA.
    match snapshot
        .answer(
            &config,
            DEFAULT_VIEW_ID,
            &lower("sub.example.com."),
            RecordType::DS,
        )
        .await
        .expect("snapshot answer")
    {
        AuthorityResponse::Negative { response_code, .. } => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("sub.example.com. DS: expected NODATA, got {other:?}"),
    }
}

/// The handler turns the snapshot's referral into the chain's `Break`, the same
/// contract the lazy handler fulfils for an authoritative zone.
#[tokio::test]
async fn a_snapshot_handler_breaks_on_a_referral() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let handler = SnapshotZoneHandler::new(snapshot, SqlSourceConfig::default());
    match handler
        .lookup(
            &lower("host.sub.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { authorities, .. })) => {
            assert!(
                authorities
                    .iter()
                    .all(|r| r.record_type() == RecordType::NS),
                "the referral carries the child's NS"
            );
        }
        _ => panic!("expected a referral break"),
    }
}

#[tokio::test]
async fn snapshot_synthesizes_wildcards_like_lazy() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 3).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "*.example.com.",
        Ipv4Addr::new(192, 0, 2, 9),
    )
    .await;
    insert_cname(
        &mut conn,
        zone_id,
        "*.alias.example.com.",
        "target.example.com.",
    )
    .await;
    insert_name(&mut conn, zone_id, "*.alias.example.com.", false).await;
    insert_a_record(
        &mut conn,
        zone_id,
        "target.example.com.",
        Ipv4Addr::new(192, 0, 2, 10),
    )
    .await;
    conn.close().await.expect("close");

    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot")
        .expect("zone");
    for (qname, record_type) in [
        ("foo.example.com.", RecordType::A),
        ("foo.example.com.", RecordType::AAAA),
        ("a.b.example.com.", RecordType::A),
        ("foo.alias.example.com.", RecordType::A),
        ("foo.alias.example.com.", RecordType::CNAME),
    ] {
        let lazy = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(qname), record_type)
            .await
            .expect("lazy lookup")
            .response;
        let fast = snapshot
            .answer(
                &SqlSourceConfig::default(),
                DEFAULT_VIEW_ID,
                &lower(qname),
                record_type,
            )
            .await
            .expect("snapshot answer");
        assert_eq!(
            format!("{lazy:?}"),
            format!("{fast:?}"),
            "{qname} {record_type}"
        );
    }
}

#[tokio::test]
async fn a_corrupt_record_fails_the_snapshot_load() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "bad.example.com.", false).await;
    sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
         VALUES (?1, 'bad.example.com.', 1, 60)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert rrset");
    sqlx::query(
        "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (last_insert_rowid(), 0, x'00')",
    )
    .execute(&mut conn)
    .await
    .expect("insert record");
    conn.close().await.expect("close");

    let error = match source(&db.url(), SqlSourceConfig::default())
        .snapshot(&lower("example.com."))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a corrupt A record cannot be decoded"),
    };
    assert!(is_invalid_zone(&error), "{error:#}");
}

/// A `record_type` outside `u16` is bad data, not a transient read failure: it
/// must classify as an invalid zone so a build is not retried forever.
#[tokio::test]
async fn an_out_of_range_record_type_is_an_invalid_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "bad.example.com.", false).await;
    sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
         VALUES (?1, 'bad.example.com.', 70000, 60)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert rrset");
    sqlx::query(
        "INSERT INTO records (rrset_id, ordinal, rdata) \
         VALUES (last_insert_rowid(), 0, x'C0000201')",
    )
    .execute(&mut conn)
    .await
    .expect("insert record");
    conn.close().await.expect("close");

    let error = match source(&db.url(), SqlSourceConfig::default())
        .snapshot(&lower("example.com."))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("a record_type above u16 must be refused"),
    };
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn a_signed_zone_is_refused_at_snapshot_load() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
         VALUES (?1, 'example.com.', 48, 60)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert DNSKEY rrset");
    sqlx::query(
        "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (last_insert_rowid(), 0, x'00')",
    )
    .execute(&mut conn)
    .await
    .expect("insert record");
    conn.close().await.expect("close");

    let error = match source(&db.url(), SqlSourceConfig::default())
        .snapshot(&lower("example.com."))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("DNSSEC RRsets are refused"),
    };
    assert!(is_signed_zone(&error), "{error:#}");
}

/// A snapshot is immutable zone data, not a response cache: both purge calls
/// must leave the data, the generation and the counters exactly as they were.
#[tokio::test]
async fn a_snapshot_ignores_cache_purges() {
    use doggy_dns_plugin::cache_purge::CachePurge;

    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let handler = SnapshotZoneHandler::new(snapshot, SqlSourceConfig::default());
    match handler
        .lookup(
            &lower("www.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        _ => panic!("a snapshot answers before a purge too"),
    }
    let before = handler.stats_with_age().0;

    CachePurge::clear_all(&handler);
    CachePurge::clear_name(
        &handler,
        &Name::from_str("www.example.com.").expect("name"),
        &[RecordType::A],
    );

    let after = handler.stats_with_age().0;
    assert_eq!(
        (after.records, after.bytes, after.epoch, after.lookups),
        (before.records, before.bytes, before.epoch, before.lookups),
        "a purge touches neither the zone data nor its counters"
    );
    match handler
        .lookup(
            &lower("www.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        _ => panic!("a snapshot answers after a purge"),
    }
    assert_eq!(handler.stats_with_age().0.lookups, before.lookups + 1);
}

#[tokio::test]
async fn a_snapshot_clamps_a_negative_ttl() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let config = SqlSourceConfig {
        negative_ttl_cap: Some(5),
        ..SqlSourceConfig::default()
    };
    match snapshot
        .answer(
            &config,
            DEFAULT_VIEW_ID,
            &lower("missing.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer")
    {
        AuthorityResponse::Negative {
            response_code, soa, ..
        } => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.ttl, 5);
        }
        other => panic!("expected a capped negative, got {other:?}"),
    }
}

#[tokio::test]
async fn metadata_defaults_to_lazy_and_reads_the_column() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    assert_eq!(
        source
            .metadata(&origin)
            .await
            .expect("metadata")
            .expect("zone")
            .load_mode,
        LoadMode::Lazy
    );

    set_load_mode(&mut conn, zone_id, "snapshot").await;
    assert_eq!(
        source
            .metadata(&origin)
            .await
            .expect("metadata")
            .expect("zone")
            .load_mode,
        LoadMode::Snapshot
    );
}

/// A name outside the configured origin is not this handler's to answer: it
/// skips so the chain can try the next plugin, even on the `pub` answer path
/// (a walk up the name must never reach the root fixed point).
#[tokio::test]
async fn a_snapshot_handler_skips_a_name_outside_the_zone() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let handler = SnapshotZoneHandler::new(snapshot, SqlSourceConfig::default());
    assert!(matches!(
        handler
            .lookup(
                &lower("other.test."),
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn cname_targets_preserve_soa_and_negative_results_in_both_modes() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 7).await;
    for (alias, target) in [
        ("apex-alias.example.com.", "example.com."),
        ("missing-alias.example.com.", "missing.example.com."),
    ] {
        insert_name(&mut conn, zone, alias, false).await;
        insert_cname(&mut conn, zone, alias, target).await;
    }
    set_load_mode(&mut conn, zone, "snapshot").await;
    conn.close().await.expect("close writer");
    let source = source(&db.url(), SqlSourceConfig::default());
    let origin = lower("example.com.");
    let snapshot = source
        .snapshot(&origin)
        .await
        .expect("snapshot")
        .expect("zone");
    for (alias, qtype) in [
        ("apex-alias.example.com.", RecordType::SOA),
        ("missing-alias.example.com.", RecordType::A),
    ] {
        let lazy = source
            .lookup(&origin, DEFAULT_VIEW_ID, &lower(alias), qtype)
            .await
            .expect("lookup")
            .response;
        let fast = snapshot
            .answer(
                &SqlSourceConfig::default(),
                DEFAULT_VIEW_ID,
                &lower(alias),
                qtype,
            )
            .await
            .expect("snapshot answer");
        assert_eq!(format!("{lazy:?}"), format!("{fast:?}"));
        match lazy {
            AuthorityResponse::Answer { answers, .. } if qtype == RecordType::SOA => {
                assert_eq!(answers.len(), 2);
                assert_eq!(answers[0].record_type(), RecordType::CNAME);
                assert_eq!(answers[1].name, Name::from(origin.clone()));
                assert!(matches!(&answers[1].data, RData::SOA(soa) if soa.serial == 7));
            }
            AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                soa,
            } => {
                assert_eq!(qtype, RecordType::A);
                assert_eq!(response_code, ResponseCode::NXDomain);
                assert_eq!(answers[0].record_type(), RecordType::CNAME);
                assert_eq!(soa.record_type(), RecordType::SOA);
            }
            other => panic!("unexpected response {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_snapshot_handler_clamps_negative_ttl_and_recomputes_on_replace() {
    let db = TempDb::new().await;
    rich_zone(&db, 7).await;
    let source = source(&db.url(), SqlSourceConfig::default());
    let config = SqlSourceConfig {
        negative_ttl_cap: Some(5),
        ..SqlSourceConfig::default()
    };
    let snapshot = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    let handler = SnapshotZoneHandler::new(snapshot, config);
    let soa_ttl = |response: LookupControlFlow<AuthorityResponse, _>| match response {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => soa.ttl,
        _ => panic!("expected an authoritative negative"),
    };
    assert_eq!(
        soa_ttl(
            handler
                .lookup(
                    &lower("missing.example.com."),
                    RecordType::A,
                    None,
                    LookupOptions::default(),
                    DEFAULT_VIEW_ID,
                )
                .await
        ),
        5
    );

    let mut conn = writer(&db.url()).await;
    sqlx::query("UPDATE zones SET soa_minimum = 3, soa_serial = 8 WHERE name = 'example.com.'")
        .execute(&mut conn)
        .await
        .expect("lower minimum and bump serial");
    conn.close().await.expect("close writer");
    let next = source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone");
    handler.replace(next);
    assert_eq!(
        soa_ttl(
            handler
                .lookup(
                    &lower("missing.example.com."),
                    RecordType::A,
                    None,
                    LookupOptions::default(),
                    DEFAULT_VIEW_ID,
                )
                .await
        ),
        3
    );
}
