//! The cases both backend suites share, as macros the two test files expand:
//! `contract_tests!` covers the schema and answer contract, `lifecycle_tests!`
//! covers what a writer's change does to a running authority. The helpers
//! every case calls live here too, so each expands once per test binary
//! instead of once per backend module. Every SQL suite compiles this module,
//! and each uses only one or none of the macros, so the definitions and their
//! re-exports carry the unused allowances the crate root gives the rest of the
//! shared helpers.
//!
//! The macros resolve helper and import names at the expansion site, not here,
//! so each test file must import what its cases use (`BackendDb`, `lower`,
//! `ZoneSource`, `RData`/`A`, `Ipv4Addr`, …).

use crate::common::lower;
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::SourceHealth;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_proto::rr::RecordType;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

/// One backend for the case, or the same skip line and an early return when
/// the backend's URL is unset. On CI an unset URL fails instead: a skipped
/// case is reported as `ok`, so a run that lost its URL would otherwise look
/// like a pass without opening a database.
#[allow(unused_macros)]
macro_rules! backend_db {
    ($ctor:ident) => {
        match BackendDb::$ctor().await {
            Some(db) => db,
            None => {
                let ci = std::env::var("CI")
                    .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
                assert!(
                    !ci,
                    "the {} backend URL is unset on CI; the case would silently skip",
                    stringify!($ctor)
                );
                eprintln!("skipping {}: backend URL is unset", stringify!($ctor));
                return;
            }
        }
    };
}
#[allow(unused_imports)]
pub(crate) use backend_db;

/// The plugin handler over one zone of the test backend, built the way the
/// binary builds it: metadata read at startup, plugin-level default
/// authoritative, and the view catalog the case hands in.
pub async fn build_authority_with_views(url: &str, views: Arc<ViewCatalog>) -> Arc<SqlAuthority> {
    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, SqlSourceConfig::default(), Arc::clone(&views))
                    .expect("source"),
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

/// The same authority for a case that does not exercise views: every source
/// selects `default`.
pub async fn build_authority(url: &str) -> Arc<SqlAuthority> {
    build_authority_with_views(url, Arc::new(ViewCatalog::empty())).await
}

/// An authority with no `zones` pre-filter: the database's `zones` table alone
/// decides what is served, so a row added later is discovered by a round.
pub async fn build_unfiltered_authority(url: &str) -> Arc<SqlAuthority> {
    let views = Arc::new(ViewCatalog::empty());
    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, SqlSourceConfig::default(), Arc::clone(&views))
                    .expect("source"),
            ),
            Vec::new(),
            LazyZoneConfig::default(),
            views,
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    )
}

/// The first `A` record in a positive answer, if the authority broke with one;
/// `None` for anything else (skip, continue or an error).
pub async fn answer_ip(authority: &SqlAuthority, name: &str) -> Option<Ipv4Addr> {
    answer_ip_in(authority, DEFAULT_VIEW_ID, name).await
}

/// The same answer for one view, so a case can compare what each view serves.
pub async fn answer_ip_in(authority: &SqlAuthority, view: u32, name: &str) -> Option<Ipv4Addr> {
    use hickory_proto::rr::RData;
    use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};

    match authority
        .lookup(
            &lower(name),
            RecordType::A,
            None,
            LookupOptions::default(),
            view,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            answers.iter().find_map(|record| match &record.data {
                RData::A(a) => Some(a.0),
                _ => None,
            })
        }
        _ => None,
    }
}

/// The first `AAAA` record in a positive answer for one view, if the authority
/// broke with one; `None` for anything else. A type the view never wrote must
/// still come from `default`, which is what a fallback assertion compares.
pub async fn answer_aaaa_in(authority: &SqlAuthority, view: u32, name: &str) -> Option<Ipv6Addr> {
    use hickory_proto::rr::RData;
    use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};

    match authority
        .lookup(
            &lower(name),
            RecordType::AAAA,
            None,
            LookupOptions::default(),
            view,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            answers.iter().find_map(|record| match &record.data {
                RData::AAAA(aaaa) => Some(aaaa.0),
                _ => None,
            })
        }
        _ => None,
    }
}

#[allow(unused_macros)]
macro_rules! contract_tests {
    ($module:ident, $ctor:ident) => {
        mod $module {
            use super::*;

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn schema_rejects_non_canonical_names() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let error = conn
                    .execute(
                        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
                         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
                         VALUES ('Example.com.', 'ns1.example.com.', 'admin.example.com.', \
                         1, 3600, 600, 86400, 60, 60)",
                    )
                    .await
                    .expect_err("mixed-case name must be rejected");
                db.assert_check_violation(&error, "zones_name_check");
            }

            /// One past the serial bound must be refused by the named check, not
            /// by the decoder: a stored 2^32 would fail every read of that zone.
            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn the_serial_above_the_bound_is_rejected() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let error = conn
                    .execute(
                        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
                         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
                         VALUES ('example.com.', 'ns1.example.com.', 'admin.example.com.', \
                         4294967296, 3600, 600, 86400, 60, 60)",
                    )
                    .await
                    .expect_err("a serial above 2^32 - 1 must be rejected");
                db.assert_check_violation(&error, "zones_soa_serial_check");
            }

            /// The read-only claim is measured on the sessions the source hands
            /// out, not on the options that ask for it: the pooled one and a
            /// dedicated connection opened through `connect_dedicated`. On MySQL
            /// this is what fails if the pool's `after_connect` or
            /// `connect_dedicated` stops applying the setup.
            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn the_source_session_is_read_only() {
                let db = backend_db!($ctor);
                let source = SqlZoneSource::connect(
                    db.url(),
                    2,
                    SqlSourceConfig::default(),
                    Arc::new(ViewCatalog::empty()),
                )
                .expect("connect");
                assert!(
                    source
                        .session_read_only()
                        .await
                        .expect("session read-only probe"),
                    "a pooled or dedicated session is not read-only"
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_zone_serves_an_exact_answer() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                drop(conn);

                let source = SqlZoneSource::connect(
                    db.url(),
                    2,
                    SqlSourceConfig::default(),
                    Arc::new(ViewCatalog::empty()),
                )
                .expect("connect");
                let result = source
                    .lookup(
                        &lower("example.com."),
                        DEFAULT_VIEW_ID,
                        &lower("www.example.com."),
                        RecordType::A,
                    )
                    .await
                    .expect("lookup");
                assert_eq!(result.serial, 1);
                match result.response {
                    AuthorityResponse::Answer { answers, .. } => {
                        assert_eq!(answers.len(), 1);
                        let answer = &answers[0];
                        assert_eq!(answer.name, lower("www.example.com.").into());
                        assert_eq!(answer.ttl, 60);
                        assert_eq!(answer.data, RData::A(A(Ipv4Addr::new(192, 0, 2, 1))));
                    }
                    other => panic!("expected an answer, got {other:?}"),
                }
            }

            /// A view row over the same name and type takes precedence for a
            /// client in the view's range, while a `default` lookup keeps the
            /// default row (spec §7.1). The catalog is the one the plugin
            /// compiles, so the id is what a real request would carry.
            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn batched_view_additional_glue_reads_the_selected_view() {
                use crate::common::suite::build_authority_with_views;
                use doggy_dns_basic::view::ViewConfig;
                use doggy_dns_plugin::authority::AuthorityHandler;
                use doggy_dns_plugin::response::AuthorityResponse;
                use hickory_server::zone_handler::LookupControlFlow;
                use hickory_server::zone_handler::LookupOptions;

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let zone_id = db
                    .seed_a_zone(
                        &mut conn,
                        "example.com.",
                        "mail.example.com.",
                        Ipv4Addr::new(192, 0, 2, 10),
                    )
                    .await;
                db.insert_name(&mut conn, zone_id, "www.example.com.", false)
                    .await;
                db.insert_mx(&mut conn, zone_id, "www.example.com.", "mail.example.com.")
                    .await;
                db.insert_a_in(
                    &mut conn,
                    zone_id,
                    "city",
                    "mail.example.com.",
                    Ipv4Addr::new(10, 1, 0, 10),
                )
                .await;
                drop(conn);

                let views = std::sync::Arc::new(
                    ViewCatalog::compile(&[ViewConfig {
                        name: "city".into(),
                        match_clients: vec!["10.1.0.0/16".into()],
                    }])
                    .expect("compile catalog"),
                );
                let city = views.id("city").expect("the catalog declares city");
                let authority = build_authority_with_views(db.url(), Arc::clone(&views)).await;
                let default_answer = authority
                    .lookup(
                        &lower("www.example.com."),
                        RecordType::MX,
                        None,
                        LookupOptions::default(),
                        doggy_dns_basic::view::DEFAULT_VIEW_ID,
                    )
                    .await;
                let default_additionals = match default_answer {
                    LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
                        additionals, ..
                    }))
                    | LookupControlFlow::Continue(Ok(AuthorityResponse::Answer {
                        additionals, ..
                    })) => additionals,
                    _ => panic!("expected a default-view MX answer"),
                };
                assert!(
                    default_additionals.iter().any(|record| {
                        matches!(
                            &record.data,
                            RData::A(A(ip)) if *ip == Ipv4Addr::new(192, 0, 2, 10)
                        )
                    }),
                    "batched default-view additional glue: {default_additionals:?}"
                );
                let response = authority
                    .lookup(
                        &lower("www.example.com."),
                        RecordType::MX,
                        None,
                        LookupOptions::default(),
                        city,
                    )
                    .await;
                let answer = match response {
                    LookupControlFlow::Break(Ok(answer))
                    | LookupControlFlow::Continue(Ok(answer)) => answer,
                    _ => panic!("expected an MX answer"),
                };
                let AuthorityResponse::Answer { additionals, .. } = answer else {
                    panic!("expected an authoritative MX answer");
                };
                assert!(
                    additionals.iter().any(|record| {
                        matches!(
                            &record.data,
                            RData::A(A(ip)) if *ip == Ipv4Addr::new(10, 1, 0, 10)
                        )
                    }),
                    "batched additional glue must merge the selected view: {additionals:?}"
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_view_answers_over_the_default_rows() {
                use crate::common::suite::{
                    answer_aaaa_in, answer_ip_in, build_authority_with_views,
                };
                use doggy_dns_basic::view::ViewConfig;

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let default_aaaa = "2001:db8::1"
                    .parse::<std::net::Ipv6Addr>()
                    .expect("literal");
                let zone_id = db
                    .seed_a_zone(
                        &mut conn,
                        "example.com.",
                        "www.example.com.",
                        Ipv4Addr::new(192, 0, 2, 1),
                    )
                    .await;
                // The schema's UNIQUE includes `view`, so this is a second
                // RRset beside default's, not a conflict with it.
                db.insert_a_in(
                    &mut conn,
                    zone_id,
                    "city",
                    "www.example.com.",
                    Ipv4Addr::new(10, 0, 0, 1),
                )
                .await;
                // A default-only `AAAA`: the view wrote no row of that type, so
                // the merge has to fall back per type rather than per name.
                db.insert_aaaa_in(
                    &mut conn,
                    zone_id,
                    "default",
                    "www.example.com.",
                    default_aaaa,
                )
                .await;
                drop(conn);

                let views = std::sync::Arc::new(
                    ViewCatalog::compile(&[ViewConfig {
                        name: "city".into(),
                        match_clients: vec!["10.1.0.0/16".into()],
                    }])
                    .expect("compile catalog"),
                );
                let city = views.id("city").expect("the catalog declares city");
                let authority = build_authority_with_views(db.url(), Arc::clone(&views)).await;

                assert_eq!(
                    answer_ip_in(&authority, city, "www.example.com.").await,
                    Some(Ipv4Addr::new(10, 0, 0, 1)),
                    "the view's A overrides default's for a client in its range"
                );
                assert_eq!(
                    answer_ip_in(&authority, DEFAULT_VIEW_ID, "www.example.com.").await,
                    Some(Ipv4Addr::new(192, 0, 2, 1)),
                    "the default view keeps its own A"
                );
                assert_eq!(
                    answer_aaaa_in(&authority, city, "www.example.com.").await,
                    Some(default_aaaa),
                    "a type the view never wrote falls back to default's AAAA"
                );
                assert_eq!(
                    answer_aaaa_in(&authority, DEFAULT_VIEW_ID, "www.example.com.").await,
                    Some(default_aaaa),
                    "default serves its own AAAA unchanged"
                );

                let config = SqlSourceConfig {
                    any: doggy_dns_basic::AnyPolicy::Full,
                    ..SqlSourceConfig::default()
                };
                let source = SqlZoneSource::connect(db.url(), 2, config, views).expect("source");
                let origin = lower("example.com.");
                let name = lower("www.example.com.");
                let snapshot = source.snapshot(&origin).await.expect("build").expect("zone");
                for (view, ip) in [(city, Ipv4Addr::new(10,0,0,1)), (DEFAULT_VIEW_ID, Ipv4Addr::new(192,0,2,1))] {
                    let lazy = source.lookup(&origin, view, &name, RecordType::ANY).await.expect("lazy ANY");
                    let fast = snapshot.answer(&config, view, &name, RecordType::ANY).await.expect("snapshot ANY");
                    for response in [lazy.response, fast] {
                        let AuthorityResponse::Answer { answers, .. } = response else { panic!("expected full ANY") };
                        assert_eq!(answers.len(), 2);
                        assert_eq!(answers[0].data, RData::A(A(ip)));
                        assert!(matches!(answers[1].data, RData::AAAA(addr) if addr.0 == default_aaaa));
                    }
                }
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn schema_keeps_accented_names_distinct() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let umlaut = db.insert_zone(&mut conn, "münchen.example.", 1).await;
                let plain = db.insert_zone(&mut conn, "munchen.example.", 2).await;
                assert_ne!(
                    umlaut, plain,
                    "the UNIQUE index folded münchen onto munchen"
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn the_serial_upper_bound_is_accepted_and_decoded() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.insert_zone(&mut conn, "example.com.", i64::from(u32::MAX))
                    .await;
                drop(conn);

                let source = SqlZoneSource::connect(
                    db.url(),
                    2,
                    SqlSourceConfig::default(),
                    Arc::new(ViewCatalog::empty()),
                )
                .expect("connect");
                let metadata = source
                    .metadata(&lower("example.com."))
                    .await
                    .expect("metadata")
                    .expect("zone");
                assert_eq!(metadata.serial(), u32::MAX);
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn the_schema_bounds_weight_columns() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let zone_id = db
                    .seed_a_zone(
                        &mut conn,
                        "example.com.",
                        "www.example.com.",
                        Ipv4Addr::new(192, 0, 2, 1),
                    )
                    .await;

                let bad_switch = conn
                    .execute(&format!(
                        "UPDATE names SET weighted = 2 \
                         WHERE zone_id = {zone_id} AND name = 'www.example.com.'"
                    ))
                    .await
                    .expect_err("weighted must be 0 or 1");
                db.assert_check_rejected(&bad_switch);

                for weight in [-1i64, 101] {
                    let bad_weight = conn
                        .execute(&format!(
                            "UPDATE records SET weight = {weight} WHERE rrset_id IN (\
                             SELECT id FROM rrsets WHERE zone_id = {zone_id} \
                             AND name = 'www.example.com.' AND record_type = 1)"
                        ))
                        .await
                        .expect_err("record weight must stay in 0..=100");
                    db.assert_check_rejected(&bad_weight);
                }
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn weighted_a_records_keep_all_candidates_and_weights() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
                db.insert_name(&mut conn, zone_id, "www.example.com.", false)
                    .await;
                db.set_name_weighted(&mut conn, zone_id, "www.example.com.", true)
                    .await;
                let first = Ipv4Addr::new(192, 0, 2, 1);
                let second = Ipv4Addr::new(192, 0, 2, 2);
                db.insert_weighted_a(
                    &mut conn,
                    zone_id,
                    "www.example.com.",
                    &[(0, first), (5, second)],
                )
                .await;
                drop(conn);

                let source = SqlZoneSource::connect(
                    db.url(),
                    2,
                    SqlSourceConfig::default(),
                    Arc::new(ViewCatalog::empty()),
                )
                .expect("connect");
                let origin = lower("example.com.");
                let name = lower("www.example.com.");
                let lazy = source
                    .lookup(&origin, DEFAULT_VIEW_ID, &name, RecordType::A)
                    .await
                    .expect("lookup");
                let snapshot = source.snapshot(&origin).await.expect("build").expect("zone");
                let fast = snapshot
                    .answer(
                        &SqlSourceConfig::default(),
                        DEFAULT_VIEW_ID,
                        &name,
                        RecordType::A,
                    )
                    .await
                    .expect("snapshot answer");
                for (label, response) in [("lazy", lazy.response), ("snapshot", fast)] {
                    let AuthorityResponse::Weighted {
                        answers,
                        start,
                        weights,
                        ..
                    } = response
                    else {
                        panic!("{label}: expected a weighted answer, got {response:?}");
                    };
                    assert_eq!(start, 0, "{label}");
                    assert_eq!(answers.len(), 2, "{label}: all candidates survive");
                    assert_eq!(weights.as_ref(), &[0, 5], "{label}");
                    assert!(
                        answers.iter().all(|record| record.ttl == 60),
                        "{label}: the stored TTL survives"
                    );
                    assert_eq!(answers[0].data, RData::A(A(first)), "{label}");
                    assert_eq!(answers[1].data, RData::A(A(second)), "{label}");
                }
            }
        }
    };
}
#[allow(unused_imports)]
pub(crate) use contract_tests;

#[allow(unused_macros)]
macro_rules! lifecycle_tests {
    ($module:ident, $ctor:ident) => {
        mod $module {
            use super::*;

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_snapshot_zone_rebuilds_on_a_serial_bump() {
                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                db.set_load_mode(&mut conn, "example.com.", "snapshot")
                    .await;
                let authority = build_authority(db.url()).await;
                // A lazy handler would serve this transition too, reading the
                // record from the source on each cache miss, so pin the mode
                // the startup build actually installed.
                let snapshot = authority.snapshot();
                assert_eq!(snapshot.zones.len(), 1, "the configured zone did not load");
                assert_eq!(
                    snapshot.zones[0].stats.mode(),
                    LoadMode::Snapshot,
                    "the zone is serving lazily, so nothing below tests a rebuild"
                );
                assert_eq!(
                    answer_ip(&authority, "www.example.com.").await,
                    Some(Ipv4Addr::new(192, 0, 2, 1))
                );

                db.update_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 2))
                    .await;
                db.set_serial(&mut conn, "example.com.", 2).await;
                db.refresh_metadata(&authority, &mut conn)
                    .await
                    .expect("refresh metadata");
                assert_eq!(
                    answer_ip(&authority, "www.example.com.").await,
                    Some(Ipv4Addr::new(192, 0, 2, 2))
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_serial_bump_is_seen_by_the_manifest_poller() {
                use std::time::Duration;
                use tokio::time::Instant;

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                db.set_load_mode(&mut conn, "example.com.", "snapshot")
                    .await;
                let authority = build_authority(db.url()).await;
                // The negative half below only holds for a snapshot zone: a
                // lazy handler re-reads the source on every cache miss and
                // would answer `.4` with the same unchanged serial.
                let snapshot = authority.snapshot();
                assert_eq!(snapshot.zones.len(), 1, "the configured zone did not load");
                assert_eq!(
                    snapshot.zones[0].stats.mode(),
                    LoadMode::Snapshot,
                    "the zone is serving lazily, so the poller is not what is pinned"
                );
                let _refresh_task = authority.spawn_refresh(Duration::from_millis(100));

                db.update_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 3))
                    .await;
                db.set_serial(&mut conn, "example.com.", 2).await;

                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if answer_ip(&authority, "www.example.com.").await
                        == Some(Ipv4Addr::new(192, 0, 2, 3))
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "the manifest poller did not pick up the serial bump"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                // The poller stores its new baseline (`probe = Some(value)`)
                // just after the rebuilt snapshot becomes visible, so a poll
                // landing in that window would still compare against the stale
                // baseline and run an unconditional round. Give any such round
                // two and a half intervals to consume it before writing the
                // value the negative half expects to stay invisible.
                tokio::time::sleep(Duration::from_millis(250)).await;

                // The writer contract pins the other half: a data change with an
                // unchanged serial is not a change signal on PostgreSQL/MySQL.
                db.update_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 4))
                    .await;
                tokio::time::sleep(Duration::from_millis(350)).await;
                assert_eq!(
                    answer_ip(&authority, "www.example.com.").await,
                    Some(Ipv4Addr::new(192, 0, 2, 3))
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn an_authoritative_flip_moves_the_zone_to_overlay() {
                use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                let authority = build_authority(db.url()).await;

                // Pin the state the flip moves away from: while the zone is
                // authoritative it owns the name and answers its own negative
                // rather than falling through to the plugins behind it.
                let flow = authority
                    .lookup(
                        &lower("missing.example.com."),
                        RecordType::A,
                        None,
                        LookupOptions::default(),
                        DEFAULT_VIEW_ID,
                    )
                    .await;
                assert!(
                    matches!(
                        flow,
                        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
                    ),
                    "an authoritative zone must answer its own NXDOMAIN, got {flow}"
                );

                db.set_authoritative(&mut conn, "example.com.", false).await;
                db.set_serial(&mut conn, "example.com.", 2).await;
                db.refresh_metadata(&authority, &mut conn)
                    .await
                    .expect("refresh metadata");

                let flow = authority
                    .lookup(
                        &lower("missing.example.com."),
                        RecordType::A,
                        None,
                        LookupOptions::default(),
                        DEFAULT_VIEW_ID,
                    )
                    .await;
                assert!(
                    matches!(flow, LookupControlFlow::Skip),
                    "the overlay must leave the name to the plugins behind it, got {flow}"
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_deleted_zone_answers_servfail() {
                use hickory_proto::op::ResponseCode;
                use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                let authority = build_authority(db.url()).await;

                db.delete_zone(&mut conn, "example.com.").await;
                db.refresh_metadata(&authority, &mut conn)
                    .await
                    .expect("refresh metadata");

                // The handler has to be gone, not merely failing: a handler kept
                // installed would also fail its source read and answer the same
                // SERVFAIL, so pin the removal before the error variant.
                assert!(
                    authority.snapshot().zones.is_empty(),
                    "the deleted zone's handler is still installed"
                );
                let flow = authority
                    .lookup(
                        &lower("www.example.com."),
                        RecordType::A,
                        None,
                        LookupOptions::default(),
                        DEFAULT_VIEW_ID,
                    )
                    .await;
                assert!(
                    matches!(
                        flow,
                        LookupControlFlow::Break(Err(LookupError::ResponseCode(
                            ResponseCode::ServFail
                        )))
                    ),
                    "an unloaded authoritative zone must break with SERVFAIL, got {flow}"
                );
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_zone_added_after_startup_is_discovered_by_the_poller() {
                use std::time::Duration;
                use tokio::time::Instant;

                let db = backend_db!($ctor);
                let mut conn = db.writer().await;
                db.seed_a_zone(
                    &mut conn,
                    "example.com.",
                    "www.example.com.",
                    Ipv4Addr::new(192, 0, 2, 1),
                )
                .await;
                let authority = build_unfiltered_authority(db.url()).await;
                assert_eq!(
                    authority.snapshot().zones.len(),
                    1,
                    "the startup enumeration did not load the seeded zone"
                );
                let _refresh_task = authority.spawn_refresh(Duration::from_millis(100));

                // The manifest moves (a row appeared), so the next round must
                // enumerate the set again instead of only refreshing the zones
                // it knew at startup.
                let zone = db.insert_zone(&mut conn, "late.test.", 1).await;
                db.insert_a(
                    &mut conn,
                    zone,
                    "www.late.test.",
                    Ipv4Addr::new(192, 0, 2, 4),
                )
                .await;

                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if answer_ip(&authority, "www.late.test.").await
                        == Some(Ipv4Addr::new(192, 0, 2, 4))
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "the manifest poller did not discover the new zone"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }

                // A deletion is another manifest change: the poller must drop
                // the handler and leave the origin answering SERVFAIL.
                use hickory_proto::op::ResponseCode;
                use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};

                db.delete_zone(&mut conn, "late.test.").await;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let flow = authority
                        .lookup(
                            &lower("www.late.test."),
                            RecordType::A,
                            None,
                            LookupOptions::default(),
                            DEFAULT_VIEW_ID,
                        )
                        .await;
                    if matches!(
                        flow,
                        LookupControlFlow::Break(Err(LookupError::ResponseCode(
                            ResponseCode::ServFail
                        )))
                    ) {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "the manifest poller did not drop the deleted zone: {flow}"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
    };
}
#[allow(unused_imports)]
pub(crate) use lifecycle_tests;
