//! Helpers shared by the SQL suites: a temp database built from `schema.sql`
//! and the row inserts a zone writer would run. Each suite compiles its own
//! copy (an integration test is its own crate), so the helpers a given suite
//! does not call are dead there by design.
#![allow(dead_code)]

pub mod backend;
pub mod suite;

use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_sql::authority::SqlAuthority;
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_proto::rr::rdata::{A, CNAME};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// A temp database file that applies the shipped schema on creation and removes
/// itself on drop.
pub struct TempDb {
    path: PathBuf,
}

impl TempDb {
    pub async fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "doggy-sql-test-{}-{}.db",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        ));
        create_database(&path).await.close().await.expect("close");
        Self { path }
    }

    pub fn url(&self) -> String {
        url_of(&self.path)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn url_of(path: &Path) -> String {
    format!("sqlite://{}", path.display())
}

/// The statements of a schema file: `--` comment lines dropped, split on `;`,
/// trimmed and with the empty pieces gone.
pub fn schema_statements(schema_sql: &str) -> Vec<String> {
    schema_sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Create the database file at `path` and apply the schema, returning the
/// connection that did it.
pub async fn create_database(path: &Path) -> SqliteConnection {
    let options = SqliteConnectOptions::from_str(&url_of(path))
        .expect("sqlite url")
        .create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&options)
        .await
        .expect("open temp db");
    for statement in schema_statements(include_str!("../../schema.sql")) {
        sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
            .execute(&mut conn)
            .await
            .expect("schema");
    }
    conn
}

/// A read-write connection, the one a zone writer holds.
pub async fn writer(url: &str) -> SqliteConnection {
    SqliteConnection::connect(url).await.expect("writer")
}

pub async fn insert_zone(conn: &mut SqliteConnection, zone: &str, serial: i64) -> i64 {
    sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, soa_refresh, soa_retry, \
         soa_expire, soa_minimum, soa_ttl) \
         VALUES (?1, ?2, ?3, ?4, 3600, 600, 86400, 60, 60)",
    )
    .bind(zone)
    .bind(format!("ns1.{zone}"))
    .bind(format!("admin.{zone}"))
    .bind(serial)
    .execute(&mut *conn)
    .await
    .expect("insert zone")
    .last_insert_rowid()
}

/// Turn a zone into an overlay (`false`) or an authoritative owner (`true`).
/// Inserting a zone defaults the column to 1, so most calls do not need this.
pub async fn set_authoritative(conn: &mut SqliteConnection, zone_id: i64, authoritative: bool) {
    sqlx::query("UPDATE zones SET authoritative = ?1 WHERE id = ?2")
        .bind(i64::from(authoritative))
        .bind(zone_id)
        .execute(&mut *conn)
        .await
        .expect("set authoritative");
}

/// Switch a zone between `lazy` and `snapshot`; the writer must bump the serial
/// with it, exactly like a mode flip of `authoritative`.
pub async fn set_load_mode(conn: &mut SqliteConnection, zone_id: i64, mode: &str) {
    sqlx::query("UPDATE zones SET load_mode = ?1 WHERE id = ?2")
        .bind(mode)
        .bind(zone_id)
        .execute(&mut *conn)
        .await
        .expect("set load mode");
}

pub async fn insert_name(conn: &mut SqliteConnection, zone_id: i64, name: &str, cut: bool) {
    insert_name_in(conn, zone_id, "default", name, cut).await;
}

/// The same row in one view: a view's `names` row is what makes the name exist
/// for that view, and `default`'s is what every view falls back to.
pub async fn insert_name_in(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    cut: bool,
) {
    sqlx::query("INSERT INTO names (zone_id, view, name, is_cut) VALUES (?1, ?2, ?3, ?4)")
        .bind(zone_id)
        .bind(view)
        .bind(name)
        .bind(i64::from(cut))
        .execute(&mut *conn)
        .await
        .expect("insert name");
}

/// Insert a plain (non-cut) `names` row for each name.
pub async fn insert_names(conn: &mut SqliteConnection, zone_id: i64, names: &[&str]) {
    for name in names {
        insert_name(conn, zone_id, name, false).await;
    }
}

pub async fn insert_rrset(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    record_type: RecordType,
    ttl: i64,
    rdatas: &[RData],
) {
    insert_rrset_in(conn, zone_id, "default", name, record_type, ttl, rdatas).await;
}

/// The same RRset in one view. The schema's `UNIQUE` includes `view`, so a view
/// row beside `default`'s is a second RRset, not a conflict.
pub async fn insert_rrset_in(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    record_type: RecordType,
    ttl: i64,
    rdatas: &[RData],
) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(zone_id)
    .bind(view)
    .bind(name)
    .bind(i64::from(u16::from(record_type)))
    .bind(ttl)
    .execute(&mut *conn)
    .await
    .expect("insert rrset")
    .last_insert_rowid();
    for (ordinal, rdata) in rdatas.iter().enumerate() {
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, ?2, ?3)")
            .bind(rrset_id)
            .bind(ordinal as i64)
            .bind(rdata::encode(rdata).expect("encode rdata"))
            .execute(&mut *conn)
            .await
            .expect("insert record");
    }
}

pub fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

/// Insert one `CNAME` RRset at `name`; the caller still writes its `names` row.
pub async fn insert_cname(conn: &mut SqliteConnection, zone_id: i64, name: &str, target: &str) {
    insert_rrset(
        conn,
        zone_id,
        name,
        RecordType::CNAME,
        60,
        &[RData::CNAME(CNAME(
            Name::from_str(target).expect("cname target"),
        ))],
    )
    .await;
}

/// Insert one `A` RRset at `name`; the caller still writes its `names` row.
pub async fn insert_a_record(conn: &mut SqliteConnection, zone_id: i64, name: &str, ip: Ipv4Addr) {
    insert_rrset(conn, zone_id, name, RecordType::A, 60, &[RData::A(A(ip))]).await;
}

/// Toggle the weight-mode switch for one `(zone, view, name)`; the names row
/// must already exist.
pub async fn set_name_weighted(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    weighted: bool,
) {
    let updated = sqlx::query(
        "UPDATE names SET weighted = ?1 WHERE zone_id = ?2 AND view = ?3 AND name = ?4",
    )
    .bind(i64::from(weighted))
    .bind(zone_id)
    .bind(view)
    .bind(name)
    .execute(&mut *conn)
    .await
    .expect("set name weighted");
    assert_eq!(updated.rows_affected(), 1, "names row must exist");
}

/// Insert an RRset with explicit `(weight, rdata)` rows, writing ordinals in
/// slice order.
pub async fn insert_rrset_weighted(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    record_type: RecordType,
    ttl: i64,
    entries: &[(i64, RData)],
) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(zone_id)
    .bind(view)
    .bind(name)
    .bind(i64::from(u16::from(record_type)))
    .bind(ttl)
    .execute(&mut *conn)
    .await
    .expect("insert weighted rrset")
    .last_insert_rowid();
    for (ordinal, (weight, rdata)) in entries.iter().enumerate() {
        sqlx::query(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(rrset_id)
        .bind(ordinal as i64)
        .bind(rdata::encode(rdata).expect("encode rdata"))
        .bind(weight)
        .execute(&mut *conn)
        .await
        .expect("insert weighted record");
    }
}

/// A SQL source over the empty view catalog with one suite's connection count.
pub fn source_with_connections(
    url: &str,
    max_connections: u32,
    config: SqlSourceConfig,
) -> SqlZoneSource {
    SqlZoneSource::connect(url, max_connections, config, Arc::new(ViewCatalog::empty()))
        .expect("connect source")
}

/// A SQL source over the empty view catalog with the four-connection pool the
/// direct source tests use.
pub fn source(url: &str, config: SqlSourceConfig) -> SqlZoneSource {
    source_with_connections(url, 4, config)
}

/// The authority tests share one source behind an `Arc`.
pub fn shared_source(url: &str) -> Arc<SqlZoneSource> {
    Arc::new(source_with_connections(url, 2, SqlSourceConfig::default()))
}

/// Insert one `A` record at `name` with the `names` row it requires.
pub async fn insert_a(conn: &mut SqliteConnection, zone_id: i64, name: &str, ip: Ipv4Addr) {
    insert_name(conn, zone_id, name, false).await;
    insert_a_record(conn, zone_id, name, ip).await;
}

/// Rewrite the single `A` record at `name` in place, as a zone writer would.
pub async fn set_a(conn: &mut SqliteConnection, name: &str, ip: Ipv4Addr) {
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

pub async fn set_serial(conn: &mut SqliteConnection, zone: &str, serial: i64) {
    sqlx::query("UPDATE zones SET soa_serial = ?1 WHERE name = ?2")
        .bind(serial)
        .bind(zone)
        .execute(&mut *conn)
        .await
        .expect("update serial");
}

/// The current metadata epoch of one loaded zone.
pub fn epoch(authority: &SqlAuthority, zone: &str) -> u64 {
    authority
        .snapshot()
        .zones
        .into_iter()
        .find(|loaded| loaded.origin == lower(zone))
        .expect("zone has stats")
        .stats
        .epoch()
}
