#![allow(clippy::disallowed_methods)]

//! The SQLite contract the runtime depends on but cannot enforce itself: the
//! service connections are read-only, the schema's `serial` CHECK keeps a value
//! that fits in `u32`, `PRAGMA data_version` moves when another connection
//! commits, and a lazy zone's startup loads metadata without reading any RRset
//! — so a corrupt record costs one lookup, not the whole zone. A snapshot zone
//! is the opposite by design: it reads the whole zone at startup.
//!
//! These read the database directly rather than through `SqlZoneSource`.

use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::SourceHealth;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::lazy::LazyZoneConfig;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::RecordType;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, Row, SqliteConnection};
use std::sync::Arc;

mod common;
use common::*;

#[tokio::test]
async fn the_service_connection_is_read_only() {
    let db = TempDb::new().await;
    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    // The source's own answer first: `PRAGMA query_only` is the guard every
    // pooled and dedicated connection carries, and this is where a dropped
    // pragma or setup shows up.
    assert!(
        source
            .session_read_only()
            .await
            .expect("session read-only probe"),
        "the source reports a pooled or dedicated session as writable"
    );
    // The options the pool hands out are the contract: a second connection built
    // from them is the same shape every runtime read runs on.
    let options = source.sqlite_options().expect("sqlite source").clone();
    let mut conn = SqliteConnection::connect_with(&options)
        .await
        .expect("connect");

    let insert_zone_row = sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
         VALUES ('x.', 'x.', 'x.', 1, 1, 1, 1, 1, 1)",
    )
    .execute(&mut conn)
    .await;
    assert!(
        insert_zone_row.is_err(),
        "a read-only connection must reject writes"
    );

    // A read must still work on the same connection: the rejection has to come
    // from the missing write permission, not from an unusable connection.
    let zones: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM zones")
        .fetch_one(&mut conn)
        .await
        .expect("a read-only connection still reads");
    assert_eq!(zones, 0);
}

#[tokio::test]
async fn the_load_mode_check_rejects_unknown_values() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    let invalid = sqlx::query("UPDATE zones SET load_mode = 'eager' WHERE id = ?1")
        .bind(zone_id)
        .execute(&mut conn)
        .await;
    assert!(invalid.is_err(), "load_mode is lazy or snapshot");

    // The CHECK bounds the column, it does not refuse it: the legal value the
    // runtime reads is still stored.
    set_load_mode(&mut conn, zone_id, "snapshot").await;
    let stored: String = sqlx::query_scalar("SELECT load_mode FROM zones WHERE id = ?1")
        .bind(zone_id)
        .fetch_one(&mut conn)
        .await
        .expect("read load_mode");
    assert_eq!(stored, "snapshot");
}

#[tokio::test]
async fn a_snapshot_zone_reads_rrsets_at_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "bad.example.com.", false).await;
    set_load_mode(&mut conn, zone_id, "snapshot").await;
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
    conn.close().await.expect("close writer");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = SqlAuthority::build(
        Arc::new(source),
        vec![lower("example.com.")],
        LazyZoneConfig::default(),
        Arc::new(ViewCatalog::empty()),
        Arc::new(SourceHealth::default()),
        true,
    )
    .await;
    let error = match result {
        Ok(_) => panic!("the snapshot read must reach the corrupt record"),
        Err(error) => error,
    };
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn the_serial_check_rejects_out_of_range_values() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;

    // 2^32 is the first value a u32 cannot hold; the schema rejects it so a
    // writer cannot store a serial the loader would have to refuse at runtime.
    let out_of_range = sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
         VALUES ('x.', 'x.', 'x.', 4294967296, 1, 1, 1, 1, 1)",
    )
    .execute(&mut conn)
    .await;
    assert!(out_of_range.is_err(), "serial must fit in u32");

    // The largest representable serial is still accepted, so the CHECK bounds
    // the value instead of refusing the column.
    insert_zone(&mut conn, "example.com.", 4_294_967_295).await;
}

#[tokio::test]
async fn data_version_moves_when_a_writer_commits() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let before: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut conn)
        .await
        .expect("read data_version");

    let mut other = writer(&db.url()).await;
    let zone_id = insert_zone(&mut other, "example.com.", 1).await;
    insert_name(&mut other, zone_id, "www.example.com.", false).await;
    other.close().await.expect("close writer");

    let after: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut conn)
        .await
        .expect("read data_version");
    assert_ne!(
        before, after,
        "a commit on another connection must move this connection's data_version"
    );
}

#[tokio::test]
async fn startup_never_reads_rrsets() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "bad.example.com.", false).await;
    // A record whose RDATA is not even a valid A record: metadata loading must
    // not touch it, so the zone still starts.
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
    conn.close().await.expect("close writer");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let authority = SqlAuthority::build(
        Arc::new(source),
        vec![lower("example.com.")],
        LazyZoneConfig::default(),
        Arc::new(ViewCatalog::empty()),
        Arc::new(SourceHealth::default()),
        true,
    )
    .await
    .expect("metadata must load despite the corrupt record");

    // The zone is loaded (it answers for another name), and only the lookup
    // that reads the corrupt RRset fails.
    match authority
        .lookup(
            &lower("other.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(
                response_code,
                ResponseCode::NXDomain,
                "the zone itself started, without reading the corrupt RRset"
            );
        }
        other => panic!("expected NXDOMAIN from a loaded zone, got {other}"),
    }
    let result = authority
        .lookup(
            &lower("bad.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await;
    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "the lookup that reads the corrupt RRset fails with SERVFAIL, got {result}"
    );
}

/// `docs/configuration.md` recommends WAL for deployment; the `data_version`
/// poll must still move there, on the same read-only connection shape the
/// refresh task opens.
#[tokio::test]
async fn data_version_moves_under_wal() {
    let db = TempDb::new().await;
    let mut writer_conn = writer(&db.url()).await;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode=WAL")
        .fetch_one(&mut writer_conn)
        .await
        .expect("enable WAL");
    assert_eq!(mode.to_ascii_lowercase(), "wal");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let mut reader =
        SqliteConnection::connect_with(source.sqlite_options().expect("sqlite source"))
            .await
            .expect("read-only reader");
    let before: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut reader)
        .await
        .expect("read data_version");

    insert_zone(&mut writer_conn, "example.com.", 1).await;

    let after: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut reader)
        .await
        .expect("read data_version");
    assert_ne!(before, after, "a WAL commit still moves data_version");
}

/// Canonical form is the writer contract: lookups bind `LowerName`, so any
/// other spelling could never match and would fail silently.
#[tokio::test]
async fn the_schema_rejects_non_canonical_names() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    for bad in ["WWW.example.com.", "www.example.com"] {
        let result = sqlx::query("INSERT INTO names (zone_id, name, is_cut) VALUES (?1, ?2, 0)")
            .bind(zone_id)
            .bind(bad)
            .execute(&mut conn)
            .await;
        assert!(result.is_err(), "{bad} must be rejected by the schema");
    }
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
}

/// A view name is compared byte-for-byte against the selected view, which is
/// always lowercase; an undeclarable spelling must fail at write time instead
/// of vanishing from every read.
#[tokio::test]
async fn the_schema_rejects_a_non_canonical_view() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    let result = sqlx::query(
        "INSERT INTO names (zone_id, view, name, is_cut) \
         VALUES (?1, 'City', 'www.example.com.', 0)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await;
    assert!(
        result.is_err(),
        "an uppercase view must be rejected by the schema"
    );
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
}

async fn plan(conn: &mut SqliteConnection, sql: &str) -> String {
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(&mut *conn)
        .await
        .expect("explain query plan")
        .into_iter()
        .map(|row| row.try_get::<String, _>("detail").expect("plan detail"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The composite keys lead with `zone_id`, so `name = ?` alone cannot use them;
/// the schema gives those lookups their own index instead of a table scan.
#[tokio::test]
async fn a_name_only_lookup_uses_a_dedicated_index() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;

    let names = plan(
        &mut conn,
        "EXPLAIN QUERY PLAN SELECT zone_id FROM names WHERE name = 'x.'",
    )
    .await;
    assert!(
        names.contains("names_name"),
        "a name-only names lookup searches its index: {names}"
    );

    let rrsets = plan(
        &mut conn,
        "EXPLAIN QUERY PLAN SELECT id FROM rrsets WHERE name = 'x.'",
    )
    .await;
    assert!(
        rrsets.contains("rrsets_name"),
        "a name-only rrsets lookup searches its index: {rrsets}"
    );
}

/// An invalid metadata row is a configuration error, not an availability one:
/// startup refuses it instead of leaving the zone unloaded to retry forever.
#[tokio::test]
async fn startup_refuses_invalid_metadata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    sqlx::query("UPDATE zones SET soa_mname = 'bad name' WHERE id = ?1")
        .bind(zone_id)
        .execute(&mut conn)
        .await
        .expect("corrupt the mname");
    conn.close().await.expect("close writer");

    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect");
    let result = SqlAuthority::build(
        Arc::new(source),
        vec![lower("example.com.")],
        LazyZoneConfig::default(),
        Arc::new(ViewCatalog::empty()),
        Arc::new(SourceHealth::default()),
        true,
    )
    .await;
    let error = match result {
        Ok(_) => panic!("a zone whose serial cannot be read must not load"),
        Err(error) => error,
    };
    assert!(is_invalid_zone(&error), "{error:#}");
}

#[tokio::test]
async fn the_schema_defaults_and_bounds_weight_columns() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    let bad_switch = sqlx::query(
        "INSERT INTO names (zone_id, name, is_cut, weighted) \
         VALUES (?1, 'bad.example.com.', 0, 2)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await;
    assert!(bad_switch.is_err(), "weighted must be 0 or 1");

    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    let switch: i64 = sqlx::query_scalar(
        "SELECT weighted FROM names WHERE zone_id = ?1 AND name = 'www.example.com.'",
    )
    .bind(zone_id)
    .fetch_one(&mut conn)
    .await
    .expect("read name switch");
    assert_eq!(switch, 0);

    sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
         VALUES (?1, 'www.example.com.', 1, 60)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert rrset");
    let rrset_id: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
        .fetch_one(&mut conn)
        .await
        .expect("rrset id");
    for (ordinal, weight) in [(0i64, -1i64), (1, 101)] {
        let result = sqlx::query(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) \
             VALUES (?1, ?2, x'00000000', ?3)",
        )
        .bind(rrset_id)
        .bind(ordinal)
        .bind(weight)
        .execute(&mut conn)
        .await;
        assert!(result.is_err(), "weight {weight} must be rejected");
    }
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, 0, x'00000000')")
        .bind(rrset_id)
        .execute(&mut conn)
        .await
        .expect("default weight record");
    let weight: i64 =
        sqlx::query_scalar("SELECT weight FROM records WHERE rrset_id = ?1 AND ordinal = 0")
            .bind(rrset_id)
            .fetch_one(&mut conn)
            .await
            .expect("read weight");
    assert_eq!(weight, 1);
    for (ordinal, weight) in [(1i64, 100i64), (2, 0)] {
        sqlx::query(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) \
             VALUES (?1, ?2, x'00000000', ?3)",
        )
        .bind(rrset_id)
        .bind(ordinal)
        .bind(weight)
        .execute(&mut conn)
        .await
        .expect("boundary weight must be accepted");
    }
}
