#![allow(clippy::disallowed_methods)]

//! `SqlAuthority` over a real SQLite file: suffix dispatch, cache purge,
//! metadata refresh and the `data_version` task's lifetime.

use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::{LazyZoneConfig, LazyZoneStats, SourceHealth};
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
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

fn source(url: &str) -> Arc<SqlZoneSource> {
    Arc::new(SqlZoneSource::connect(url, 2, SqlSourceConfig::default()).expect("connect source"))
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
        SqlAuthority::build(source(url), origins, config, health, default_authoritative).await?,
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
        .lookup(&lower(name), record_type, None, LookupOptions::default())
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

fn stats_of(authority: &SqlAuthority, zone: &str) -> LazyZoneStats {
    let zone = lower(zone);
    authority
        .stats()
        .into_iter()
        .find(|(origin, _)| *origin == zone)
        .expect("zone has stats")
        .1
}

fn epoch(authority: &SqlAuthority, zone: &str) -> u64 {
    stats_of(authority, zone).epoch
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
    assert_eq!(authority.stats().len(), 2);
}

#[tokio::test]
async fn a_configured_zone_missing_from_the_database_fails_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;

    let error = match try_build(
        &db.url(),
        &["example.com.", "missing.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    {
        Ok(_) => panic!("a configured zone without a zone row must not start"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("missing.com."),
        "the error names the zone: {error}"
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

    assert!(authority.stats().is_empty(), "no zone could be loaded");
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
    assert!(authority.stats().is_empty(), "no zone could be loaded");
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
        .refresh_metadata(&mut conn)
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

    let modes: Vec<bool> = {
        let mut stats = authority.stats();
        stats.sort_by_key(|(origin, _)| origin.to_string());
        stats
            .into_iter()
            .map(|(_, stats)| stats.authoritative)
            .collect()
    };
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

/// A configured zone whose `zones` row disappears stops answering as soon as a
/// refresh round sees it, instead of serving a decommissioned zone.
#[tokio::test]
async fn a_decommissioned_zone_is_dropped_on_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(authority.stats().len(), 1);

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata(&mut conn)
        .await
        .expect("the round commits");

    assert!(authority.stats().is_empty(), "the handler is removed");
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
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
    assert_eq!(snapshot.zones[0].stats.serial, 1);
    assert!(snapshot.zones[0].metadata_age < Duration::from_secs(5));

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata(&mut conn)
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
    assert_eq!(authority.stats()[0].1.serial, 1);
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
        .refresh_metadata(&mut conn)
        .await
        .expect("refresh");

    assert_eq!(epoch(&authority, "example.com."), 1, "the epoch advanced");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9),
        "the advanced epoch hides the old entry"
    );

    authority
        .refresh_metadata(&mut conn)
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
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            negative_ttl, soa, ..
        })) => {
            assert_eq!(negative_ttl, 5);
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
        .stats()
        .into_iter()
        .map(|(_, stats)| stats.hits)
        .sum()
}

fn total_entries(authority: &SqlAuthority) -> usize {
    authority
        .stats()
        .into_iter()
        .map(|(_, stats)| stats.entries)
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
        authority.stats().len(),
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
