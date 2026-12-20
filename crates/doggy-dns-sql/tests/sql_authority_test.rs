#![allow(clippy::disallowed_methods)]

//! `SqlAuthority` over a real SQLite file: suffix dispatch, cache purge,
//! metadata refresh and the `data_version` task's lifetime.

use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::explain::ExplainDetail;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use doggy_dns_sql::{LazyZoneStats, LoadMode, SnapshotZoneStats, SourceHealth, ZoneStats};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, NS};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

mod common;
use common::*;

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// A path no database file exists at, under the same temp directory.
fn absent_path() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "doggy-sql-absent-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn missing_db_url() -> String {
    url_of(&absent_path())
}

/// Insert one `A` record at `name`, the shape most tests serve.
async fn insert_a(conn: &mut SqliteConnection, zone_id: i64, name: &str, ip: Ipv4Addr) {
    insert_name(conn, zone_id, name, false).await;
    insert_a_record(conn, zone_id, name, ip).await;
}

/// Rewrite the single `A` record at `name` in place, as a zone writer would.
async fn set_a(conn: &mut SqliteConnection, name: &str, ip: Ipv4Addr) {
    let rdata = rdata::encode(&RData::A(A(ip))).expect("encode a");
    sqlx::query(
        "UPDATE records SET rdata = ?1 \
         WHERE rrset_id IN (SELECT id FROM rrsets WHERE name = ?2 AND record_type = ?3)",
    )
    .bind(rdata)
    .bind(name)
    .bind(i64::from(u16::from(RecordType::A)))
    .execute(&mut *conn)
    .await
    .expect("update a record");
}

async fn set_serial(conn: &mut SqliteConnection, zone: &str, serial: i64) {
    sqlx::query("UPDATE zones SET soa_serial = ?1 WHERE name = ?2")
        .bind(serial)
        .bind(zone)
        .execute(&mut *conn)
        .await
        .expect("update serial");
}

/// A REAL in the INTEGER serial column passes the schema CHECK and fails the
/// row decode at read time: one zone's metadata error, not the source's.
async fn corrupt_serial(conn: &mut SqliteConnection, zone: &str) {
    sqlx::query("UPDATE zones SET soa_serial = 1.5 WHERE name = ?1")
        .bind(zone)
        .execute(&mut *conn)
        .await
        .expect("corrupt the serial");
}

/// A temp database holding one `example.com.` zone with a single `A` record at
/// `www.example.com.`, the shape most snapshot tests serve, and its writer.
async fn single_a_zone(db: &TempDb) -> (SqliteConnection, i64) {
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    (conn, zone)
}

fn source(url: &str) -> Arc<SqlZoneSource> {
    Arc::new(
        SqlZoneSource::connect(
            url,
            2,
            SqlSourceConfig::default(),
            Arc::new(ViewCatalog::empty()),
        )
        .expect("connect source"),
    )
}

async fn try_build(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    default_authoritative: bool,
) -> anyhow::Result<Arc<SqlAuthority>> {
    try_build_with_health(
        url,
        zones,
        config,
        Arc::new(SourceHealth::default()),
        default_authoritative,
    )
    .await
}

async fn try_build_with_health(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    health: Arc<SourceHealth>,
    default_authoritative: bool,
) -> anyhow::Result<Arc<SqlAuthority>> {
    let origins = zones.iter().map(|zone| lower(zone)).collect();
    Ok(Arc::new(
        SqlAuthority::build(
            source(url),
            origins,
            config,
            Arc::new(ViewCatalog::empty()),
            health,
            default_authoritative,
        )
        .await?,
    ))
}

async fn build(url: &str, zones: &[&str], config: LazyZoneConfig) -> Arc<SqlAuthority> {
    build_with_default(url, zones, config, true).await
}

/// A plugin whose `[[plugins]].authoritative` default is `default_authoritative`,
/// which only matters for a configured zone whose metadata has not loaded.
async fn build_with_default(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    default_authoritative: bool,
) -> Arc<SqlAuthority> {
    try_build(url, zones, config, default_authoritative)
        .await
        .expect("build authority")
}

async fn build_with_health(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    health: Arc<SourceHealth>,
) -> Arc<SqlAuthority> {
    try_build_with_health(url, zones, config, health, true)
        .await
        .expect("build authority")
}

#[tokio::test]
async fn snapshot_reports_the_shared_source_health() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let _zone = insert_zone(&mut conn, "example.com.", 1).await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    assert!(!authority.snapshot().source_down);
    health.mark_down();
    assert!(authority.snapshot().source_down);
    health.mark_up();
    assert!(!authority.snapshot().source_down);
}

async fn query(
    authority: &SqlAuthority,
    name: &str,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse, LookupError> {
    authority
        .lookup(
            &lower(name),
            record_type,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
}

fn a_address(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Ipv4Addr {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            match answers.first().map(|record| &record.data) {
                Some(RData::A(address)) => address.0,
                _ => panic!("expected one A record in the answer"),
            }
        }
        LookupControlFlow::Break(Err(_)) => panic!("query failed with an error"),
        other => panic!("expected an answer, got {other}"),
    }
}

fn response_code(control: LookupControlFlow<AuthorityResponse, LookupError>) -> ResponseCode {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            response_code
        }
        LookupControlFlow::Break(Err(_)) => panic!("query failed with an error"),
        other => panic!("expected a negative answer, got {other}"),
    }
}

fn zone_stats(authority: &SqlAuthority, zone: &str) -> ZoneStats {
    let zone = lower(zone);
    authority
        .snapshot()
        .zones
        .into_iter()
        .find(|loaded| loaded.origin == zone)
        .expect("zone has stats")
        .stats
}

fn stats_of(authority: &SqlAuthority, zone: &str) -> LazyZoneStats {
    match zone_stats(authority, zone) {
        ZoneStats::Lazy(stats) => stats,
        ZoneStats::Snapshot(_) => panic!("zone is lazy"),
    }
}

fn snapshot_stats_of(authority: &SqlAuthority, zone: &str) -> SnapshotZoneStats {
    match zone_stats(authority, zone) {
        ZoneStats::Snapshot(stats) => stats,
        ZoneStats::Lazy(_) => panic!("zone is snapshot"),
    }
}

fn epoch(authority: &SqlAuthority, zone: &str) -> u64 {
    zone_stats(authority, zone).epoch()
}

/// Wait (in real time) for `condition`, up to two seconds.
async fn wait_for(mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within two seconds");
}

#[tokio::test]
async fn the_longest_configured_zone_answers_the_query() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let parent = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        parent,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    // The parent holds the delegation, so a handler chosen by the shorter
    // suffix would answer a referral instead of the child's record.
    insert_name(&mut conn, parent, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        parent,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.sub.example.com.").expect("ns target")
        ))],
    )
    .await;
    let child = insert_zone(&mut conn, "sub.example.com.", 1).await;
    insert_a(
        &mut conn,
        child,
        "a.sub.example.com.",
        Ipv4Addr::new(2, 2, 2, 2),
    )
    .await;

    let authority = build(
        &db.url(),
        &["example.com.", "sub.example.com."],
        LazyZoneConfig::default(),
    )
    .await;

    assert_eq!(
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2),
        "the child zone answers its own name"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the parent answers outside the child zone"
    );
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    assert_eq!(authority.snapshot().zones.len(), 2);
}

#[tokio::test]
async fn a_filter_entry_missing_from_the_database_is_ignored() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;

    let authority = try_build(
        &db.url(),
        &["example.com.", "missing.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    .expect("a filter entry without a zone row is ignored, not fatal");

    assert!(matches!(
        query(&authority, "example.com.", RecordType::A).await,
        LookupControlFlow::Break(_)
    ));
    assert!(
        matches!(
            query(&authority, "missing.com.", RecordType::A).await,
            LookupControlFlow::Skip
        ),
        "a filter entry the database does not hold is not claimed"
    );
    assert_eq!(authority.snapshot().zones.len(), 1);
}

#[tokio::test]
async fn a_filter_entry_added_later_is_served_after_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let first = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, first, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(
        &db.url(),
        &["one.test.", "late.test."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(matches!(
        query(&authority, "www.late.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));

    let late = insert_zone(&mut conn, "late.test.", 1).await;
    insert_a(&mut conn, late, "www.late.test.", Ipv4Addr::new(4, 4, 4, 4)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh installs the filtered zone");

    assert_eq!(
        a_address(query(&authority, "www.late.test.", RecordType::A).await),
        Ipv4Addr::new(4, 4, 4, 4),
        "a filter entry that appears in the database is served"
    );
}

#[tokio::test]
async fn batch_additions_split_the_final_lazy_set_without_deleted_origins() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "keep.test.", 1).await;
    insert_zone(&mut conn, "zzz.test.", 1).await;
    let flip = insert_zone(&mut conn, "flip.test.", 1).await;
    set_load_mode(&mut conn, flip, "snapshot").await;
    let authority = build(
        &db.url(),
        &[],
        LazyZoneConfig {
            cache_size: 16,
            ..Default::default()
        },
    )
    .await;

    let mut active = vec![String::from("keep.test."), String::from("flip.test.")];
    for index in 0..6 {
        let origin = format!("add{index}.test.");
        insert_zone(&mut conn, &origin, 1).await;
        active.push(origin);
    }
    set_load_mode(&mut conn, flip, "lazy").await;
    set_serial(&mut conn, "flip.test.", 2).await;
    sqlx::query("DELETE FROM zones WHERE name = 'zzz.test.'")
        .execute(&mut conn)
        .await
        .expect("delete last origin");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh batch");

    for origin in &active {
        for label in ["a", "b", "c"] {
            query(&authority, &format!("{label}.{origin}"), RecordType::A).await;
        }
        assert_eq!(stats_of(&authority, origin).entries, 2, "{origin}");
    }
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("unchanged round");
    for origin in &active {
        assert_eq!(stats_of(&authority, origin).entries, 2, "{origin}");
    }
}

#[tokio::test]
async fn a_mode_flip_reshards_the_remaining_lazy_zones() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    assert!(stats_of(&authority, "one.test.").hits > 0);

    set_load_mode(&mut conn, two, "snapshot").await;
    set_serial(&mut conn, "two.test.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        0,
        "flipping a zone out of lazy re-splits and rebuilds the remaining lazy zones"
    );
    assert_eq!(
        zone_stats(&authority, "two.test.").mode(),
        LoadMode::Snapshot
    );
}

#[tokio::test]
async fn a_deleted_zone_does_not_reshard_the_remaining_lazy_zones() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    insert_zone(&mut conn, "two.test.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    let hits = stats_of(&authority, "one.test.").hits;
    assert!(hits > 0);

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("two.test.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        hits,
        "a deletion leaves the lazy budget and handlers alone"
    );
    assert!(matches!(
        query(&authority, "www.two.test.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn a_provisional_filter_entry_is_dropped_after_the_first_enumeration() {
    // The database is unreachable at startup, so the filter is only a
    // provisional claim. Once the database answers, an entry it does not hold
    // must stop being claimed (Skip), not stay a permanent SERVFAIL tombstone.
    let path = absent_path();
    let authority = build(
        &url_of(&path),
        &["example.com.", "missing.com."],
        LazyZoneConfig::default(),
    )
    .await;
    assert_eq!(authority.snapshot().configured, 2);
    assert!(matches!(
        query(&authority, "www.missing.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    let mut conn = create_database(&path).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first enumeration succeeds");

    assert!(
        matches!(
            query(&authority, "www.missing.com.", RecordType::A).await,
            LookupControlFlow::Skip
        ),
        "a filter entry with no row is ignored, not claimed forever"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert_eq!(authority.snapshot().configured, 1);

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_filterless_unknown_set_answers_servfail_and_never_skips() {
    let path = absent_path();
    let authority = build(&url_of(&path), &[], LazyZoneConfig::default()).await;

    for name in ["www.example.com.", "other.test."] {
        assert!(
            matches!(
                query(&authority, name, RecordType::A).await,
                LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            ),
            "{name} must not leak to a later plugin while the set is unknown"
        );
        assert!(
            authority.is_authoritative_for(&lower(name)),
            "the plugin default classifies the unknown-set SERVFAIL"
        );
    }

    // Once the set is known, out-of-set names skip normally.
    let mut conn = create_database(&path).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first enumeration succeeds");
    assert!(matches!(
        query(&authority, "other.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_unreadable_zone_set_marks_the_source_down() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    assert!(!authority.snapshot().source_down);

    // The per-connection `data_version` probe still answers with the table
    // gone, so nothing else would flag the source; the enumeration must.
    sqlx::query("DROP TABLE zones")
        .execute(&mut conn)
        .await
        .expect("drop zones");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the zone set cannot be read");
    assert!(
        authority.snapshot().source_down,
        "a failed set enumeration is an outage, not a zone-local error"
    );
}

#[tokio::test]
async fn a_snapshot_zone_added_at_runtime_is_built_on_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    sqlx::query("UPDATE zones SET load_mode = 'snapshot' WHERE name = 'two.test.'")
        .execute(&mut conn)
        .await
        .expect("set snapshot mode");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh builds the new snapshot zone");

    assert_eq!(
        a_address(query(&authority, "www.two.test.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2)
    );
    let snapshot = authority.snapshot();
    let zone = snapshot
        .zones
        .iter()
        .find(|zone| zone.origin == lower("two.test."))
        .expect("the discovered zone is loaded");
    assert!(
        matches!(zone.stats, ZoneStats::Snapshot(_)),
        "the runtime-added row is served in snapshot mode"
    );
}

#[tokio::test]
async fn a_zone_with_dnssec_rrsets_fails_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    // The guard reads the `rrsets` table alone and refuses the zone before any
    // record is decoded, so no RRSIG RDATA has to be encoded here.
    insert_rrset(
        &mut conn,
        zone_id,
        "www.example.com.",
        RecordType::RRSIG,
        60,
        &[],
    )
    .await;

    let error = match try_build(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    {
        Ok(_) => panic!("a zone containing DNSSEC RRsets must not start"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("DNSSEC"),
        "the error names the cause: {error}"
    );
    assert!(
        error.to_string().contains("example.com."),
        "the error names the zone: {error}"
    );
}

#[tokio::test]
async fn an_unreachable_database_starts_empty_and_answers_servfail() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;

    assert!(
        authority.snapshot().zones.is_empty(),
        "no zone could be loaded"
    );
    assert!(
        authority.snapshot().source_down,
        "an unreachable database is already down at startup"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn clear_all_drops_every_cached_answer() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the answer is served from the cache"
    );

    CachePurge::clear_all(authority.as_ref());

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9),
        "the next query reads the database again"
    );
}

#[tokio::test]
async fn clear_name_purges_only_the_named_records() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    insert_a(
        &mut conn,
        zone,
        "api.example.com.",
        Ipv4Addr::new(3, 3, 3, 3),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    a_address(query(&authority, "www.example.com.", RecordType::A).await);
    a_address(query(&authority, "api.example.com.", RecordType::A).await);
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    set_a(&mut conn, "api.example.com.", Ipv4Addr::new(8, 8, 8, 8)).await;

    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("www.example.com.").expect("name"),
        &[RecordType::A],
    );

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9)
    );
    assert_eq!(
        a_address(query(&authority, "api.example.com.", RecordType::A).await),
        Ipv4Addr::new(3, 3, 3, 3),
        "the other name keeps its entry"
    );
}

#[tokio::test]
async fn a_late_database_is_installed_by_the_refresh_round() {
    // No database file yet: the lazy pool lets the authority start with its
    // zones configured but unloaded, which is the state a start-up outage
    // leaves behind.
    let path = absent_path();
    let authority = build(&url_of(&path), &["example.com."], LazyZoneConfig::default()).await;
    assert!(
        authority.snapshot().zones.is_empty(),
        "no zone could be loaded"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    // The database appears, schema and all, on another connection.
    let mut conn = create_database(&path).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh installs the zone");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the refresh round loads a zone the database did not have at startup"
    );
    assert!(
        !authority.snapshot().source_down,
        "a successful metadata read brings the source back up"
    );

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn is_authoritative_is_true() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(authority.is_authoritative());
}

#[tokio::test]
async fn an_overlay_default_authority_is_not_authoritative() {
    let authority = build_with_default(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    assert!(!authority.is_authoritative());
}

#[tokio::test]
async fn an_overlay_default_with_no_loaded_handler_is_provisional() {
    let authority = build_with_default(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;

    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

/// Both configured zones have no metadata, so both answer from the plugin-level
/// default: authoritative breaks on the failure, overlay keeps it provisional.
#[tokio::test]
async fn missing_metadata_follows_the_default_authoritative() {
    let authoritative = build(
        &missing_db_url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
    )
    .await;
    for name in ["www.example.com.", "www.example.org."] {
        assert!(matches!(
            query(&authoritative, name, RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }

    let overlay = build_with_default(
        &missing_db_url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    for name in ["www.example.com.", "www.example.org."] {
        assert!(matches!(
            query(&overlay, name, RecordType::A).await,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
}

/// One plugin, two zones, two modes: the DB column decides per zone, so the
/// authoritative zone answers an unknown name with a negative and the overlay
/// zone leaves it to the next handler.
#[tokio::test]
async fn a_mixed_plugin_applies_each_zone_mode_from_the_database() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let owner = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        owner,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let overlay = insert_zone(&mut conn, "example.org.", 1).await;
    set_authoritative(&mut conn, overlay, false).await;
    insert_a(
        &mut conn,
        overlay,
        "www.example.org.",
        Ipv4Addr::new(2, 2, 2, 2),
    )
    .await;
    // The plugin default is authoritative; only the DB column can make the
    // second zone an overlay.
    let authority = build(
        &db.url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(
        authority.is_authoritative(),
        "the plugin default is authoritative"
    );

    let modes: Vec<bool> = authority
        .snapshot()
        .zones
        .iter()
        .map(|zone| zone.stats.authoritative())
        .collect();
    assert_eq!(modes, vec![true, false], "stats carry each zone's DB mode");
    // The AA bit of a *failed* lookup is the owning zone's, not the plugin
    // default: a mixed plugin must not report the overlay zone as authoritative.
    assert!(
        authority.is_authoritative_for(&LowerName::from(
            Name::from_str("www.example.com.").expect("owner name")
        )),
        "the authoritative zone's error carries AA"
    );
    assert!(
        !authority.is_authoritative_for(&LowerName::from(
            Name::from_str("www.example.org.").expect("overlay name")
        )),
        "the overlay zone's error does not carry AA"
    );

    // Positive answers are answers in both modes.
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert!(matches!(
        query(&authority, "www.example.org.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));

    // The unknown names split by mode: the authoritative zone owns its
    // negative, the overlay leaves it for the next plugin.
    assert_eq!(
        response_code(query(&authority, "absent.example.com.", RecordType::A).await),
        ResponseCode::NXDomain
    );
    assert!(matches!(
        query(&authority, "absent.example.org.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn a_zone_added_to_the_database_is_served_after_the_next_refresh() {
    // Without a pre-filter, the database's `zones` table is the whole served
    // set: a row added while the daemon runs joins it on the next round.
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    assert_eq!(authority.snapshot().zones.len(), 1);
    assert!(matches!(
        query(&authority, "www.two.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    // Warm the first zone's cache so the reshard rebuild is observable.
    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    assert!(stats_of(&authority, "one.test.").hits > 0);

    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh installs the new zone");
    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        0,
        "a new lazy zone re-splits the budgets and rebuilds every lazy handler"
    );

    assert_eq!(
        a_address(query(&authority, "www.two.test.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2),
        "the new row is served after one metadata round"
    );
    assert_eq!(
        a_address(query(&authority, "www.one.test.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the existing zone keeps answering"
    );
    assert_eq!(authority.snapshot().zones.len(), 2);
}

/// A configured zone whose `zones` row disappears stops answering as soon as a
/// refresh round sees it, instead of serving a decommissioned zone.
#[tokio::test]
async fn a_decommissioned_zone_is_dropped_on_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(authority.snapshot().zones.len(), 1);

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round commits");

    assert!(
        authority.snapshot().zones.is_empty(),
        "the handler is removed"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    // The tombstone is not permanent: recreating the row re-installs a handler.
    // The serial does not need to move: no handler exists to compare against.
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(3, 3, 3, 3),
    )
    .await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round installs the recreated zone");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(3, 3, 3, 3),
        "a recreated row ends the tombstone"
    );
}

/// The collector's view: a loaded zone carries its age, and a zone whose row
/// vanished stays counted as configured while leaving the loaded list.
#[tokio::test]
async fn the_snapshot_reports_configured_loaded_and_metadata_age() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    let snapshot = authority.snapshot();
    assert_eq!(snapshot.configured, 1);
    assert_eq!(snapshot.refresh_failures, 0);
    assert!(
        snapshot.poll_age.is_none(),
        "no poll task has run in this test"
    );
    assert_eq!(snapshot.zones.len(), 1);
    assert_eq!(snapshot.zones[0].origin, lower("example.com."));
    assert_eq!(snapshot.zones[0].stats.serial(), 1);
    assert!(snapshot.zones[0].metadata_age < Duration::from_secs(5));

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round commits");

    let snapshot = authority.snapshot();
    assert_eq!(snapshot.configured, 1, "the zone is still configured");
    assert!(snapshot.zones.is_empty());
}

/// An overlay still breaks on a referral: it owns the delegations it hands
/// out, even though its own negatives fall through to a later resolver.
#[tokio::test]
async fn an_overlay_zone_still_breaks_on_a_referral() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_authoritative(&mut conn, zone, false).await;
    insert_name(&mut conn, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns.child.example.com.").expect("ns")
        ))],
    )
    .await;
    conn.close().await.expect("close");
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    match query(&authority, "host.child.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { authorities, .. })) => {
            assert!(
                authorities
                    .iter()
                    .any(|record| record.record_type() == RecordType::NS)
            );
        }
        other => panic!("an overlay must still hand out its delegation, got {other}"),
    }
}

/// The database mode wins over the plugin default once the metadata loads.
#[tokio::test]
async fn a_loaded_zone_ignores_the_plugin_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_authoritative(&mut conn, zone, false).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build_with_default(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await;

    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(matches!(
        query(&authority, "absent.example.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

/// The control plane reports the serial the zone is answering under, so a
/// lookup's stats carry the metadata serial alongside the counters.
#[tokio::test]
async fn stats_include_the_serial() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert_eq!(authority.snapshot().zones[0].stats.serial(), 1);
}

#[tokio::test]
async fn clear_name_routes_to_the_owning_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let parent = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        parent,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    // The parent holds the delegation, so the child must own the purge scope.
    insert_name(&mut conn, parent, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        parent,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.sub.example.com.").expect("ns target")
        ))],
    )
    .await;
    let child = insert_zone(&mut conn, "sub.example.com.", 1).await;
    insert_a(
        &mut conn,
        child,
        "a.sub.example.com.",
        Ipv4Addr::new(2, 2, 2, 2),
    )
    .await;
    let authority = build(
        &db.url(),
        &["example.com.", "sub.example.com."],
        LazyZoneConfig::default(),
    )
    .await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert_eq!(
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2)
    );
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    set_a(&mut conn, "a.sub.example.com.", Ipv4Addr::new(8, 8, 8, 8)).await;
    let parent_misses = stats_of(&authority, "example.com.").misses;

    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("a.sub.example.com.").expect("name"),
        &[RecordType::A],
    );

    assert_eq!(
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(8, 8, 8, 8),
        "the owning zone re-fetches the purged name"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the other zone keeps its cached answer"
    );
    let parent_stats = stats_of(&authority, "example.com.");
    assert_eq!(
        parent_stats.misses, parent_misses,
        "the parent cache was not purged"
    );
    assert_eq!(
        parent_stats.entries, 1,
        "the parent entry survived the purge"
    );
}

#[tokio::test]
async fn refresh_metadata_advances_the_epoch_and_reads_the_new_data() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    a_address(query(&authority, "www.example.com.", RecordType::A).await);
    assert_eq!(epoch(&authority, "example.com."), 0);

    set_serial(&mut conn, "example.com.", 2).await;
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");

    assert_eq!(epoch(&authority, "example.com."), 1, "the epoch advanced");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9),
        "the advanced epoch hides the old entry"
    );

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("second refresh");
    assert_eq!(
        epoch(&authority, "example.com."),
        1,
        "an unchanged serial does not advance the epoch"
    );
}

#[tokio::test]
async fn the_refresh_task_follows_data_version_and_stops_with_the_authority() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    a_address(query(&authority, "www.example.com.", RecordType::A).await);

    let task = authority.spawn_refresh(Duration::from_millis(10));
    set_serial(&mut conn, "example.com.", 2).await;
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;

    wait_for(|| epoch(&authority, "example.com.") == 1).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9)
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}

/// A successful poll stamps its age, and a metadata round that fails is
/// counted instead of vanishing into a log line.
#[tokio::test]
async fn the_refresh_task_stamps_the_poll_and_counts_failed_rounds() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let task = authority.spawn_refresh(Duration::from_millis(10));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while authority.snapshot().poll_age.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first poll never answered"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Break the metadata read: the next round fails and must be counted.
    sqlx::query("DROP TABLE names")
        .execute(&mut conn)
        .await
        .expect("drop names");
    while authority.snapshot().refresh_failures == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a failed round was never counted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !authority.snapshot().source_down,
        "a zone-local metadata error must not take the whole plugin down"
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}

/// A build held back by its backoff must not consume `data_version`: the poll
/// keeps retrying and the build lands once the backoff expires, without
/// another write to move the version.
#[tokio::test]
async fn a_backoff_deferred_build_is_retried_without_a_new_write() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    // A flip whose first build meets an unreadable table fails the round.
    sqlx::query("ALTER TABLE records RENAME TO records_offline")
        .execute(&mut conn)
        .await
        .expect("take records offline");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;

    let task = authority.spawn_refresh(Duration::from_millis(10));
    wait_for(|| authority.snapshot().refresh_failures >= 1).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed flip leaves the lazy handler answering"
    );

    sqlx::query("ALTER TABLE records_offline RENAME TO records")
        .execute(&mut conn)
        .await
        .expect("restore records");

    // Jump past the 30-second build backoff with the clock paused, so the
    // poll's next round retries the build without any further write.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();

    wait_for(|| zone_stats(&authority, "example.com.").mode() == LoadMode::Snapshot).await;
    assert_eq!(
        snapshot_stats_of(&authority, "example.com.").serial,
        2,
        "the retried flip built the new serial"
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}

/// The handler inherits the source's `ANY` policy: the default minimal HINFO
/// comes back through `AuthorityHandler::lookup`, not just the raw source.
#[tokio::test]
async fn the_authority_answers_any_with_the_minimal_hinfo() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close");
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    match query(&authority, "www.example.com.", RecordType::ANY).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::HINFO);
        }
        other => panic!("expected the minimal ANY answer, got {other}"),
    }
}

#[tokio::test]
async fn the_negative_ttl_cap_bounds_a_cached_negative() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    // The source keeps its own cap unset, so only the handler's clamp can
    // shorten the 60-second negative TTL this zone carries. A cap of zero makes
    // the entry unusable without waiting out a real TTL.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(0),
        max_stale: Duration::ZERO,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["example.com."], config).await;

    assert_eq!(
        response_code(query(&authority, "absent.example.com.", RecordType::A).await),
        ResponseCode::NXDomain
    );

    // Without the clamp the entry would still be fresh and answer NXDOMAIN.
    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    assert!(matches!(
        query(&authority, "absent.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn the_negative_ttl_cap_reaches_the_ds_at_a_cut() {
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
            Name::from_str("ns1.sub.example.com.").expect("ns target")
        ))],
    )
    .await;
    // The zone's own negative TTL is 60 (SOA MINIMUM and SOA TTL both 60), so
    // only the cap can shorten the clipped SOA the cut's DS NODATA carries.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(5),
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["example.com."], config).await;

    match query(&authority, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => {
            assert_eq!(soa.ttl, 5, "the wire SOA TTL matches the cached entry");
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[test]
fn split_divides_the_plugin_budgets_across_zones() {
    let config = LazyZoneConfig {
        cache_size: 100,
        max_cache_bytes: 1_000,
        max_inflight_lookups: 10,
        negative_ttl_cap: Some(7),
        query_timeout: Duration::from_secs(2),
        ..LazyZoneConfig::default()
    };

    let split = config.split(4);
    assert_eq!(split.cache_size, 25);
    assert_eq!(split.max_cache_bytes, 250);
    assert_eq!(split.max_inflight_lookups, 2);
    assert_eq!(
        split.negative_ttl_cap,
        Some(7),
        "the TTL cap is not a total"
    );
    assert_eq!(split.query_timeout, config.query_timeout);

    let clamped = config.split(64);
    assert_eq!(clamped.cache_size, 1, "a zone keeps at least one unit");
    assert_eq!(clamped.max_cache_bytes, 15);

    let single = config.split(0);
    assert_eq!(single.cache_size, 100, "no zones divides nothing");
    assert_eq!(single.max_inflight_lookups, 10);
}

/// Sum of every zone's cache hits: the fixture test only needs "a repeated
/// query was answered from a cache somewhere", and the name's owner is not
/// known without repeating the suffix dispatch the authority already did.
fn total_hits(authority: &SqlAuthority) -> u64 {
    authority
        .snapshot()
        .zones
        .into_iter()
        .map(|zone| match zone.stats {
            ZoneStats::Lazy(stats) => stats.hits,
            ZoneStats::Snapshot(_) => 0,
        })
        .sum()
}

fn total_entries(authority: &SqlAuthority) -> usize {
    authority
        .snapshot()
        .zones
        .into_iter()
        .map(|zone| match zone.stats {
            ZoneStats::Lazy(stats) => stats.entries,
            ZoneStats::Snapshot(_) => 0,
        })
        .sum()
}

/// The multi-zone scale fixture, which is generated rather than committed:
///
/// ```text
/// python3 scripts/generate_sql_zone_fixture.py            # target/sql-fixture/zones.db
/// DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
///     cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
/// ```
///
/// Ignored by default: the default fixture is ~1M names, far past what a normal
/// test run should build. What it adds over the small tests is breadth — 100
/// zones with the real schema, a suffix dispatch that has to pick one of them,
/// and per-zone caches that are read under whatever the random names hit.
#[tokio::test]
#[ignore = "needs DOGGY_SQL_FIXTURE (python3 scripts/generate_sql_zone_fixture.py)"]
async fn the_scale_fixture_answers_random_names_from_every_zone() {
    let path = std::env::var("DOGGY_SQL_FIXTURE").expect(
        "set DOGGY_SQL_FIXTURE to the fixture database \
         (python3 scripts/generate_sql_zone_fixture.py)",
    );
    // sqlx reads a `sqlite:` URL as absolute, and this test binary runs with
    // the crate directory as its working directory, so a path is resolved here
    // rather than left to the URL parser.
    let url = if path.starts_with("sqlite:") {
        path
    } else {
        let absolute = std::fs::canonicalize(&path)
            .unwrap_or_else(|error| panic!("DOGGY_SQL_FIXTURE={path}: {error}"));
        format!("sqlite://{}", absolute.display())
    };
    let mut conn = SqliteConnection::connect(&url)
        .await
        .expect("open the fixture");

    // The zones come from the fixture itself, so the test does not depend on
    // the generator's naming scheme. The mode is a column too: a sampled name
    // in an overlay zone legitimately falls through instead of breaking.
    let zones: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, authoritative FROM zones ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .expect("read zones");
    let origins: Vec<String> = zones.iter().map(|(origin, _)| origin.clone()).collect();
    let modes: std::collections::HashMap<String, bool> = zones
        .iter()
        .map(|(origin, mode)| (origin.clone(), *mode != 0))
        .collect();
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM names ORDER BY RANDOM() LIMIT 50")
            .fetch_all(&mut conn)
            .await
            .expect("sample names");
    assert_eq!(origins.len(), 100, "the default fixture has 100 zones");
    assert_eq!(names.len(), 50, "the fixture must hold at least 50 names");
    assert!(
        modes.values().any(|authoritative| !authoritative),
        "the fixture holds an overlay zone"
    );

    let configured: Vec<&str> = origins.iter().map(String::as_str).collect();
    let authority = build(&url, &configured, LazyZoneConfig::default()).await;
    assert_eq!(
        authority.snapshot().zones.len(),
        origins.len(),
        "every configured zone loaded its metadata at startup"
    );

    // Every sampled name is inside a configured zone, so the authority must
    // decide it (Break) or, in an overlay zone, leave it to the next plugin.
    let mut cacheable: Option<&String> = None;
    for name in &names {
        let owner = origins
            .iter()
            .filter(|origin| name.ends_with(origin.as_str()))
            .max_by_key(|origin| origin.len())
            .expect("a sampled name is inside a configured zone");
        let authoritative = modes[owner];
        match query(&authority, name, RecordType::A).await {
            LookupControlFlow::Break(Ok(_)) => {
                cacheable.get_or_insert(name);
            }
            LookupControlFlow::Break(Err(_)) if authoritative => {}
            LookupControlFlow::Skip | LookupControlFlow::Continue(_) if !authoritative => {}
            other => panic!("{name} was not decided by the authority: {other}"),
        }
    }
    assert!(
        total_entries(&authority) > 0,
        "the lookups filled at least one zone cache"
    );

    // The loop above just cached this positive answer, so a second query is a
    // cache hit: the cache is what keeps a 100-zone fixture answering without a
    // read per query.
    let name = cacheable.expect("a sampled name was answered with a cached form");
    let hits = total_hits(&authority);
    query(&authority, name, RecordType::A).await;
    assert!(
        total_hits(&authority) > hits,
        "a repeated query is served from a zone cache"
    );

    conn.close().await.expect("close the fixture");
}

#[tokio::test]
async fn a_snapshot_zone_answers_after_its_rows_are_deleted() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert!(stats.records >= 1);
    assert!(stats.bytes > 0);
    assert_eq!(stats.builds, 1);

    // The query path holds no connection: dropping the data behind the snapshot
    // must not change an answer that is already in memory.
    sqlx::query("DELETE FROM records")
        .execute(&mut conn)
        .await
        .expect("delete records");
    sqlx::query("DELETE FROM rrsets")
        .execute(&mut conn)
        .await
        .expect("delete rrsets");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1),
        "the snapshot still answers without the database rows"
    );
    conn.close().await.expect("close writer");
}

/// The plugin-level cache budget belongs to the lazy zones: a snapshot zone
/// holds its whole zone in memory and must not take a share of it.
#[tokio::test]
async fn snapshot_zones_do_not_take_a_share_of_the_lazy_cache_budget() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy = insert_zone(&mut conn, "lazy.test.", 1).await;
    insert_a(&mut conn, lazy, "a.lazy.test.", Ipv4Addr::new(192, 0, 2, 1)).await;
    insert_a(&mut conn, lazy, "b.lazy.test.", Ipv4Addr::new(192, 0, 2, 2)).await;
    let snapshot = insert_zone(&mut conn, "snap.test.", 1).await;
    insert_a(
        &mut conn,
        snapshot,
        "a.snap.test.",
        Ipv4Addr::new(192, 0, 2, 3),
    )
    .await;
    set_load_mode(&mut conn, snapshot, "snapshot").await;

    // Two entries fit only when the lazy zone gets the whole plugin budget;
    // a split across both zones would leave room for one.
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["lazy.test.", "snap.test."], config).await;
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        2,
        "the lazy zone keeps both entries"
    );
    conn.close().await.expect("close writer");
}

/// A configured zone that startup could not load is counted as lazy in the
/// initial split. When it later first loads as a snapshot it must hand that
/// diluted share back to the lazy zones, even though it installs with no lazy
/// predecessor to flip from.
#[tokio::test]
async fn a_startup_unloaded_snapshot_hands_its_lazy_share_back() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy = insert_zone(&mut conn, "lazy.test.", 1).await;
    insert_a(&mut conn, lazy, "a.lazy.test.", Ipv4Addr::new(192, 0, 2, 1)).await;
    insert_a(&mut conn, lazy, "b.lazy.test.", Ipv4Addr::new(192, 0, 2, 2)).await;
    let late = insert_zone(&mut conn, "zzz.test.", 1).await;
    insert_a(&mut conn, late, "a.zzz.test.", Ipv4Addr::new(192, 0, 2, 3)).await;
    set_load_mode(&mut conn, late, "snapshot").await;
    // The corrupt serial makes only this zone's startup load fail; the lazy
    // zone before it in sorted order already loaded. Startup still counts the
    // unloaded zone as lazy, so the loaded lazy zone gets half the budget.
    corrupt_serial(&mut conn, "zzz.test.").await;

    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &[], config).await;
    // A zone-local metadata error keeps the round retryable, but the committed
    // round still proves the source answered and lifts the startup outage flag.
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the corrupt zone fails its metadata read");
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        1,
        "the unloaded zone dilutes the lazy zone's startup share"
    );

    set_serial(&mut conn, "zzz.test.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    assert_eq!(
        zone_stats(&authority, "zzz.test.").mode(),
        LoadMode::Snapshot,
        "the zone now loads as a snapshot"
    );
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        0,
        "the lazy zone was rebuilt with its restored share"
    );
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        2,
        "the lazy zone takes the full budget once the snapshot loads"
    );
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_serial_bump_rebuilds_the_snapshot() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 2)).await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 2),
        "the rebuilt snapshot serves the committed answer"
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(stats.serial, 2);
    assert_eq!(stats.epoch, 1, "one snapshot generation replaced the first");
    assert_eq!(stats.builds, 2);
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_failed_snapshot_rebuild_keeps_the_old_snapshot() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    sqlx::query("UPDATE records SET rdata = x'00'")
        .execute(&mut conn)
        .await
        .expect("corrupt the record");
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a permanent build error is not a failed round");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1),
        "the previous snapshot keeps answering"
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        stats.serial, 1,
        "the old snapshot's serial is still current"
    );
    assert_eq!(stats.build_failures, 1);

    // The permanent error backs off by serial too: another round does not
    // re-read and re-fail the zone.
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the retry is held by its backoff");
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(stats.build_failures, 1, "the backoff held the retry");
    conn.close().await.expect("close writer");
}

/// A flip whose snapshot cannot be built stays lazy, but the lazy handler
/// takes the flip's metadata: the zone must not answer under the old serial
/// (and old cuts) until someone bumps again.
#[tokio::test]
async fn a_failed_flip_to_snapshot_keeps_lazy_with_the_new_metadata() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    sqlx::query("UPDATE records SET rdata = x'00'")
        .execute(&mut conn)
        .await
        .expect("corrupt the record");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a permanent build error is not a failed round");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed build leaves the lazy handler answering"
    );
    let stats = stats_of(&authority, "example.com.");
    assert_eq!(
        stats.serial, 2,
        "the flip's metadata reached the surviving lazy handler"
    );
    conn.close().await.expect("close writer");
}

/// A flip whose build fails transiently is retried after the backoff. The
/// surviving lazy handler already carries the flip's serial, so the retry
/// looks like a mode change without a move unless the pending build re-queues it.
#[tokio::test]
async fn a_transiently_failed_flip_is_retried_after_the_backoff() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    // An unreadable table is a transient build error, unlike a corrupt row:
    // the round fails and must be retried, not treated as zone data.
    sqlx::query("ALTER TABLE records RENAME TO records_offline")
        .execute(&mut conn)
        .await
        .expect("take records offline");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("a transient build error fails the round");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed flip leaves the lazy handler answering"
    );

    sqlx::query("ALTER TABLE records_offline RENAME TO records")
        .execute(&mut conn)
        .await
        .expect("restore records");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a build inside its backoff is skipped, not failed");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the backoff still holds the build"
    );

    // Jump past the 30-second build backoff with the clock paused, so the
    // SQLite I/O around it still runs on real time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the pending flip builds after its backoff");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot,
        "the retried flip replaces the lazy handler"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

/// One zone's transient metadata error must not drop another zone's queued
/// snapshot build: the round fails, but the build still runs.
#[tokio::test]
async fn a_zone_metadata_error_does_not_drop_another_zones_build() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let broken = insert_zone(&mut conn, "broken.test.", 1).await;
    insert_a(
        &mut conn,
        broken,
        "a.broken.test.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let flipped = insert_zone(&mut conn, "flipped.test.", 1).await;
    insert_a(
        &mut conn,
        flipped,
        "a.flipped.test.",
        Ipv4Addr::new(192, 0, 2, 2),
    )
    .await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["broken.test.", "flipped.test."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    corrupt_serial(&mut conn, "broken.test.").await;
    set_load_mode(&mut conn, flipped, "snapshot").await;
    set_serial(&mut conn, "flipped.test.", 2).await;
    health.mark_down();
    assert!(authority.snapshot().source_down);

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the metadata error fails the round");
    assert!(
        !authority.snapshot().source_down,
        "the committed round lifts the flag even with a zone-local error"
    );
    assert_eq!(
        zone_stats(&authority, "flipped.test.").mode(),
        LoadMode::Snapshot,
        "the sibling build still ran"
    );
    assert_eq!(
        a_address(query(&authority, "a.flipped.test.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 2)
    );
    conn.close().await.expect("close writer");
}

/// A zone-local data error is not an outage: even when every zone's metadata
/// errors, the committed round proves the connection worked, so an earlier
/// outage flag lifts.
#[tokio::test]
async fn every_zone_failing_still_proves_the_source_answered() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "broken.test.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "a.broken.test.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["broken.test."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    corrupt_serial(&mut conn, "broken.test.").await;
    health.mark_down();
    assert!(authority.snapshot().source_down);

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the zone-local error fails the round");
    assert!(
        !authority.snapshot().source_down,
        "the committed round proves the source answered"
    );
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_load_mode_flip_on_a_serial_bump_replaces_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy
    );

    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert!(stats.records >= 1);
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    set_load_mode(&mut conn, zone, "lazy").await;
    set_serial(&mut conn, "example.com.", 3).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    let stats = stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy
    );
    assert_eq!(
        stats.entries, 0,
        "a fresh lazy handler starts with no cache"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_snapshot_overlay_skips_negatives_and_marks_positives_overlay() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_authoritative(&mut conn, zone, false).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert!(matches!(
        query(&authority, "missing.example.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(!authority.is_authoritative_for(&lower("www.example.com.")));
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_late_database_installs_a_snapshot_zone() {
    let path = absent_path();
    let authority = build(&url_of(&path), &["example.com."], LazyZoneConfig::default()).await;
    assert!(
        authority.snapshot().zones.is_empty(),
        "no zone could be loaded"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    let mut conn = create_database(&path).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first round installs the zone");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
    let _ = std::fs::remove_file(&path);
}

/// A zone whose row no longer decodes (an SOA mname that is not a name) is a
/// data condition, not a round failure: the previous metadata keeps serving,
/// the source stays up, and a writer's fix on the next poll is picked up.
#[tokio::test]
async fn an_invalid_metadata_row_keeps_the_previous_metadata() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    // Warm the cache: the kept metadata answers from it, while a miss would
    // read the zone row that is about to stop decoding.
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    sqlx::query("UPDATE zones SET soa_mname = 'bad name' WHERE id = ?1")
        .bind(zone)
        .execute(&mut conn)
        .await
        .expect("corrupt the mname");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("an invalid zone row is a data condition, not a round failure");
    assert!(
        !authority.snapshot().source_down,
        "a zone-local data error is not an outage"
    );
    assert_eq!(
        zone_stats(&authority, "example.com.").serial(),
        1,
        "the previous metadata keeps answering"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    sqlx::query("UPDATE zones SET soa_mname = 'ns1.example.com.', soa_serial = 2 WHERE id = ?1")
        .bind(zone)
        .execute(&mut conn)
        .await
        .expect("fix the mname");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the fixed row refreshes");
    assert_eq!(
        zone_stats(&authority, "example.com.").serial(),
        2,
        "a writer's fix lands without a new handler"
    );
    conn.close().await.expect("close writer");
}

/// A `load_mode` flip without a serial bump is not a zone change: the current
/// handler keeps serving and the column is only read again after the serial
/// moves (the test above covers the flip that does arrive with one).
#[tokio::test]
async fn a_mode_flip_without_a_serial_bump_keeps_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    set_load_mode(&mut conn, zone, "snapshot").await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a mode change without a serial move is not a failed round");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the handler only changes with the serial"
    );
    assert_eq!(zone_stats(&authority, "example.com.").serial(), 1);
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

/// One RRset over the record cap is a data error with different blast radii:
/// a snapshot refuses the whole zone at build time, while a lazy zone starts
/// and fails only the lookup that reads the oversized RRset.
#[tokio::test]
async fn an_oversized_rrset_fails_the_snapshot_build_and_the_lazy_lookup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "big.example.com.", false).await;
    let rdatas: Vec<RData> = (0..1025u32)
        .map(|i| RData::A(A(Ipv4Addr::new(10, 0, (i / 256) as u8, (i % 256) as u8))))
        .collect();
    insert_rrset(
        &mut conn,
        zone,
        "big.example.com.",
        RecordType::A,
        60,
        &rdatas,
    )
    .await;

    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert!(
        matches!(
            query(&authority, "big.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "the lazy lookup refuses the oversized RRset"
    );

    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    let error = match try_build(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    {
        Ok(_) => panic!("the snapshot build must refuse the whole zone"),
        Err(error) => error,
    };
    assert!(is_invalid_zone(&error), "{error:#}");
    conn.close().await.expect("close writer");
}

/// A signature committed after the snapshot loaded is caught by the next
/// round's metadata read: the handler is dropped, so the zone answers SERVFAIL
/// instead of keeping an answer the source can no longer vouch for.
#[tokio::test]
async fn a_dnssec_row_after_the_snapshot_load_drops_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );

    // The DNSSEC check reads `rrsets`, so the row alone is enough. The serial
    // stays put: only the metadata phase can notice, no build is queued.
    sqlx::query("INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?1, ?2, 46, 60)")
        .bind(zone)
        .bind("www.example.com.")
        .execute(&mut conn)
        .await
        .expect("insert the signature rrset");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a signed zone is skipped, not a failed round");

    assert!(
        authority
            .snapshot()
            .zones
            .iter()
            .all(|loaded| loaded.origin != lower("example.com.")),
        "the signed zone's handler is dropped"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn deleted_owner_overlay_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build_with_default(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    assert!(authority.is_authoritative_for(&lower("www.example.com.")));
    sqlx::query("DELETE FROM zones")
        .execute(&mut conn)
        .await
        .expect("delete");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");
    let flow = query(&authority, "www.example.com.", RecordType::A).await;
    assert!(matches!(
        flow,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn new_delegation_before_poll() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let mut tx = conn.begin().await.expect("tx");
    insert_name(&mut tx, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut tx,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns.child.example.com.").expect("ns")
        ))],
    )
    .await;
    insert_a(
        &mut tx,
        zone,
        "ns.child.example.com.",
        Ipv4Addr::new(192, 0, 2, 4),
    )
    .await;
    set_serial(&mut tx, "example.com.", 2).await;
    tx.commit().await.expect("commit");
    let before = query(&authority, "ns.child.example.com.", RecordType::A).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");
    let after = query(&authority, "ns.child.example.com.", RecordType::A).await;
    assert!(matches!(
        after,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert!(matches!(
        before,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}

async fn idn_record(mode: &str) {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_load_mode(&mut conn, zone, mode).await;
    let label = "xn--fsqu00a.example.com.";
    let ip = Ipv4Addr::new(192, 0, 2, 9);
    insert_a(&mut conn, zone, label, ip).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let actual = query(&authority, label, RecordType::A).await;
    if let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) = &actual
    {
        panic!(
            "{label} was looked up as {} and answered {response_code:?}",
            lower(label)
        );
    }
    assert_eq!(a_address(actual), ip);
}

#[tokio::test]
async fn idn_lazy() {
    idn_record("lazy").await;
}

#[tokio::test]
async fn idn_snapshot() {
    idn_record("snapshot").await;
}

#[tokio::test]
async fn idn_filter() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let origin = "xn--fsqu00a.com.";
    insert_zone(&mut conn, origin, 1).await;
    let authority = build(&db.url(), &[origin], LazyZoneConfig::default()).await;
    let actual = query(&authority, origin, RecordType::SOA).await;
    assert_eq!(authority.snapshot().configured, 1);
    assert!(matches!(
        actual,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
}

#[tokio::test]
async fn failed_startup_enumeration_marks_a_filterless_source_down() {
    let authority = build(&missing_db_url(), &[], LazyZoneConfig::default()).await;
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(
        authority.snapshot().source_down,
        "startup enumeration failed"
    );
}

#[tokio::test]
async fn a_zone_missing_after_enumeration_blocks_even_an_overlay_at_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    // An escaped label enumerates as example.com. but the canonical equality
    // lookup misses, deterministically simulating a deletion between reads.
    insert_zone(&mut conn, r"\145xample.com.", 1).await;
    let authority = build_with_default(&db.url(), &[], LazyZoneConfig::default(), false).await;
    assert_eq!(authority.snapshot().configured, 1);
    assert!(authority.snapshot().zones.is_empty());
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn refresh_race_cancelled_metadata_round_keeps_snapshot_flip_retryable() {
    use std::task::Poll;

    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    insert_zone(&mut conn, "zzz.test.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    {
        // Model the metadata deadline by dropping the future at its first
        // suspension after the lazy handler has accepted the flip serial.
        let mut reader = writer(&db.url()).await;
        let mut round = std::pin::pin!(authority.refresh_metadata_sqlite(&mut reader));
        std::future::poll_fn(|cx| {
            let step = round.as_mut().poll(cx);
            let current = zone_stats(&authority, "example.com.");
            if let Poll::Ready(result) = step {
                result.expect("complete metadata round");
                return Poll::Ready(());
            }
            if current.serial() == 2 && current.mode() == LoadMode::Lazy {
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
    }
    // Give a normal build retry its full backoff without delaying SQLite.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("retry metadata");
    let restored = zone_stats(&authority, "example.com.");
    assert_eq!(
        (restored.mode(), restored.serial()),
        (LoadMode::Snapshot, 2)
    );
}

async fn refresh_new_delegation(db: &TempDb, health: Arc<SourceHealth>) -> Arc<SqlAuthority> {
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let host = "ns.child.example.com.";
    insert_a(&mut conn, zone, host, Ipv4Addr::new(192, 0, 2, 4)).await;
    let authority = build_with_health(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        health,
    )
    .await;
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let mut tx = conn.begin().await.expect("tx");
    insert_name(&mut tx, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut tx,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(Name::from_str(host).expect("ns")))],
    )
    .await;
    set_serial(&mut tx, "example.com.", 2).await;
    tx.commit().await.expect("commit");
    let fresh = doggy_dns_sql::refresh_lookup(query(&authority, host, RecordType::A)).await;
    assert!(matches!(
        fresh,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    authority
}

#[tokio::test]
async fn refresh_replaces_parent_data_before_the_delegation_poll() {
    let db = TempDb::new().await;
    let authority = refresh_new_delegation(&db, Arc::new(SourceHealth::default())).await;
    let host = "ns.child.example.com.";
    let hits = stats_of(&authority, "example.com.").hits;
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert_eq!(stats_of(&authority, "example.com.").hits, hits + 1);
    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("child.example.com.").expect("cut"),
        &[RecordType::NS],
    );
    assert_eq!(stats_of(&authority, "example.com.").entries, 0);
}

#[tokio::test]
async fn retired_cut_survives_the_metadata_poll() {
    let db = TempDb::new().await;
    let health = Arc::new(SourceHealth::default());
    let authority = refresh_new_delegation(&db, Arc::clone(&health)).await;
    let mut conn = writer(&db.url()).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("metadata");
    assert_eq!(stats_of(&authority, "example.com.").retired_entries, 1);
    health.mark_down();
    for host in ["ns.child.example.com.", "other.child.example.com."] {
        assert!(matches!(
            query(&authority, host, RecordType::A).await,
            LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
        ));
    }
    assert_eq!(stats_of(&authority, "example.com.").retired_hits, 2);
    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("child.example.com.").expect("cut"),
        &[RecordType::NS],
    );
    assert_eq!(stats_of(&authority, "example.com.").entries, 0);
    assert!(matches!(
        query(&authority, "ns.child.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn later_lookup_cannot_serve_a_known_rollback() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 7).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let host = "www.example.com.";
    let mut tx = conn.begin().await.expect("begin");
    insert_a(&mut tx, zone, host, Ipv4Addr::new(192, 0, 2, 4)).await;
    set_serial(&mut tx, "example.com.", 9).await;
    tx.commit().await.expect("commit");
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    // Simulate reading a lagging replica before the metadata poll.
    let mut tx = conn.begin().await.expect("begin rollback");
    for table in ["records", "rrsets", "names"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(&mut *tx)
            .await
            .expect("empty fixture");
    }
    set_serial(&mut tx, "example.com.", 8).await;
    tx.commit().await.expect("commit rollback");
    for later in [
        query(&authority, host, RecordType::AAAA).await,
        doggy_dns_sql::refresh_lookup(query(&authority, host, RecordType::A)).await,
    ] {
        assert!(matches!(
            later,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));

    set_serial(&mut conn, "example.com.", 10).await;
    for ty in [RecordType::AAAA, RecordType::A] {
        assert_eq!(
            response_code(query(&authority, host, ty).await),
            ResponseCode::NXDomain
        );
    }
}

#[tokio::test]
async fn explain_lazy_zone_reports_miss_then_hit_without_counters() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 41).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert!(
        authority
            .explain(&lower("other.test."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );

    let miss = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert_eq!(miss.reason, Some("cache_miss"));
    match miss.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(41));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(stats) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(stats.misses, 0);
    assert_eq!(stats.hits, 0);

    let _ = query(&authority, "www.example.com.", RecordType::A).await;
    let ZoneStats::Lazy(before) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    let hit = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(hit.reason.is_none());
    match hit.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(after) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
}

#[tokio::test]
async fn explain_snapshot_zone_does_not_count_lookups() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 42).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 2),
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    let ZoneStats::Snapshot(before) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("snapshot"));
            assert!(sql.cache.is_none());
            assert_eq!(sql.soa_serial, Some(42));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Snapshot(after) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    assert_eq!(before.lookups, after.lookups);
    assert_eq!(before.lookup_failures, after.lookup_failures);
}

#[tokio::test]
async fn explain_tombstoned_zone_reports_reason() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    sqlx::query("DELETE FROM zones WHERE name = 'example.com.'")
        .execute(&mut conn)
        .await
        .expect("delete zone row");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh metadata");

    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("tombstone retains the origin");
    assert_eq!(explain.reason, Some("zone_tombstoned"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

async fn build_with_views(url: &str, zones: &[&str], views: Arc<ViewCatalog>) -> Arc<SqlAuthority> {
    let origins = zones.iter().map(|zone| lower(zone)).collect();
    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, SqlSourceConfig::default(), Arc::clone(&views))
                    .expect("connect source"),
            ),
            origins,
            LazyZoneConfig::default(),
            views,
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    )
}

#[tokio::test]
async fn explain_lazy_zone_isolates_views() {
    const CITY: &str = "city";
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
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: CITY.into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("compile views"),
    );
    let city = views.id(CITY).expect("city view");
    let authority = build_with_views(&db.url(), &["example.com."], Arc::clone(&views)).await;

    // Only the default view is warmed; the city view must still explain as a
    // miss because the cache key carries the view.
    let _ = query(&authority, "www.example.com.", RecordType::A).await;
    let default_hit = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("claimed by zone");
    assert!(default_hit.reason.is_none());
    match default_hit.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "hit"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let city_miss = authority
        .explain(&lower("www.example.com."), RecordType::A, city)
        .await
        .expect("claimed by zone");
    assert_eq!(city_miss.reason, Some("cache_miss"));
    match city_miss.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "miss"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    // A live city query reads the view's own row, independent of default's hit.
    let city_answer = authority
        .lookup(
            &lower("www.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            city,
        )
        .await;
    assert_eq!(
        a_address(city_answer),
        Ipv4Addr::new(10, 0, 0, 1),
        "the city view must not serve the default entry"
    );
    let city_hit = authority
        .explain(&lower("www.example.com."), RecordType::A, city)
        .await
        .expect("claimed by zone");
    assert!(city_hit.reason.is_none());
    match city_hit.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "hit"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_unloaded_zone_reports_zone_not_loaded() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("configured origin is claimed");
    assert_eq!(explain.reason, Some("zone_not_loaded"));
    assert_eq!(explain.matched_zone, Some(lower("example.com.")));
    assert_eq!(explain.authoritative, Some(true));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.soa_serial.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_unknown_zone_set_reports_zone_set_unknown() {
    let authority = build(&missing_db_url(), &[], LazyZoneConfig::default()).await;
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("filterless unknown-set plugin claims every name");
    assert_eq!(explain.reason, Some("zone_set_unknown"));
    assert_eq!(explain.matched_zone, None);
    assert_eq!(explain.authoritative, Some(true));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.soa_serial.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let overlay =
        build_with_default(&missing_db_url(), &[], LazyZoneConfig::default(), false).await;
    let explain = overlay
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("unknown set still claims the name");
    assert_eq!(explain.reason, Some("zone_set_unknown"));
    assert_eq!(explain.authoritative, Some(false));
}
