# SQLite Zone Source（阶段 3）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 `doggy-dns-sql` 中实现只读 SQLite `SqlZoneSource` 与多 zone `SqlAuthority`，接入 `[[plugins]] kind = "sql"`，并让 `LazyZoneHandler` 通过 `PRAGMA data_version` 刷新 metadata。

**Architecture:** `SqlZoneSource` 实现阶段 2 的 `ZoneSource`：启动只读 metadata，查询时在一个读事务里读 serial + RRset，RDATA 以 hickory wire 格式存 BLOB。`SqlAuthority` 是插件级 `AuthorityHandler`，内部用后缀表选 `LazyZoneHandler`；后台任务轮询 `data_version` 并调用 `apply_metadata`。本阶段不接 DNSSEC、不做 AXFR/IXFR、不启用 XDP。

**Tech Stack:** Rust 2024、sqlx 0.8（runtime-tokio + sqlite，无宏）、Tokio、hickory 0.26.4。

**Spec:** `docs/superpowers/specs/2026-12-03-general-authoritative-dns-platform-design.md`（§6–§8、§11.1、§12 阶段 3、§13）

## 范围与前置

- 阶段 2 已交付 `doggy-dns-sql::lazy::{ZoneSource, LazyZoneHandler, ZoneMetadata, LookupResult, apply_metadata, CachePurge, LazyZoneStats}`；本计划只新增 source/authority/config/wiring。
- 阶段 2 的 carry-over 在本计划与后续 overlay / 评审修正提交中关闭：插件级缓存预算、负 TTL 配置上限、源侧负答案 SOA clamp、stats 暴露（含 `inFlight`/`rejectedInflight`）、purge 与在途写入的取舍（全量 purge 递增 epoch，按名字 purge 保留按名字语义）。
- 不实现：PostgreSQL/MySQL、DNSSEC、AXFR/IXFR、XDP + SQL。控制面接线已在后续提交补齐（`SqlDetails` 与 `sql[...]` signal）。
- overlay 模式（`zones.authoritative` 列、`AuthorityResponse::Overlay`）在阶段 3 之后加入，见设计稿 §5.12。

## Global Constraints

- Rust edition 2024，stable；`rustfmt` max_width 100。
- `.clippy.toml` 禁用 `.unwrap()`、`std::time::Instant`、`std::thread::sleep`、`std::env::set_var/remove_var`；测试 crate 根部允许 `clippy::disallowed_methods`。
- 时间用 `tokio::time::Instant`；SQL 超时用 `tokio::time::timeout`。
- 提交前：`cargo fmt --all -- --check`、`cargo clippy --all-features --all-targets -- -D warnings`、`cargo test --workspace`、`cargo bench --no-run --workspace`。
- SQLx 用 runtime query API，不用 `query!` 宏；构建不得连数据库。
- 数据库只读（`SqliteConnectOptions::read_only(true)`）；测试写入用独立连接，服务连接不再写。
- RDATA 以无压缩 wire 格式存 BLOB；name 为小写带根点 FQDN；serial 用 64 位列 + CHECK。
- 源不得返回 `AuthorityResponse::External`；错误不写成负缓存；命中缓存原样发射存储 TTL。

## 文件结构

- Modify `crates/doggy-dns-basic/src/plugin.rs` — `PluginKind::Sql`、扁平 SQL 字段与默认值。
- Modify `crates/doggy-dns-basic/src/validate.rs` — SQL 插件校验。
- Create `crates/doggy-dns-sql/schema.sql` — 表与索引。
- Create `crates/doggy-dns-sql/src/rdata.rs` — BLOB 编解码。
- Create `crates/doggy-dns-sql/src/source.rs` — `SqlZoneSource`、metadata、lookup、负答案。
- Create `crates/doggy-dns-sql/src/authority.rs` — `SqlAuthority`、`CachePurge`、metadata refresh。
- Modify `crates/doggy-dns-sql/src/lazy/mod.rs` — `ZoneSource::metadata` 改为 `Result<Option<..>>`；`LazyZoneConfig` 加负 TTL 上限。
- Modify `crates/doggy-dns-sql/src/lib.rs` — 导出新模块。
- Modify `crates/doggy-dns-sql/Cargo.toml`、`Cargo.toml`（root）、`Cargo.lock` — sqlx、binary 依赖。
- Modify `src/plugins.rs`、`src/main.rs` — 装配、后台任务、shutdown。
- Test `crates/doggy-dns-sql/tests/{sql_source_test.rs, sql_authority_test.rs, sqlite_contract_test.rs}`。
- Create `scripts/generate_sql_zone_fixture.py`、`scripts/test_generate_sql_zone_fixture.py`。
- Docs `docs/architecture.md`、`docs/configuration.md`、`AGENTS.md`、`config/doggy-dns.toml`（示例）。

## 任务总览

1. 配置、`PluginKind::Sql` 与校验。
2. schema、RDATA codec、只读连接、metadata、精确/NXDOMAIN/NODATA/ENT。
3. wildcard、ANY、CNAME 链。
4. additional glue、referral、负答案 clamp 与上限。
5. `SqlAuthority`、binary 接线、`data_version` 刷新、启动语义、`CachePurge`。
6. 测试、百万级 fixture、文档与门禁。

---

### Task 1: 配置、`PluginKind::Sql` 与校验

**Files:**
- Modify: `crates/doggy-dns-basic/src/plugin.rs`
- Modify: `crates/doggy-dns-basic/src/validate.rs`
- Test: `crates/doggy-dns-basic/tests/config_test.rs`

**Interfaces:**
- Consumes: 现有扁平 `PluginConfig`。
- Produces: `PluginKind::Sql`（`as_str() == "sql"`、`owns_zone() == true`）；SQL 配置字段与默认常量；`validate_config` 的 SQL 分支。

- [x] **Step 1: 写失败测试**

在 `config_test.rs` 末尾追加：

```rust
#[test]
fn a_valid_sql_plugin_passes_validation() {
    let toml_str = r#"
[server]
listen_addr = "0.0.0.0"
port = 53

[[plugins]]
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com.", "corp.internal."]
"#;
    let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
    assert_eq!(config.plugins[0].kind, PluginKind::Sql);
    validate_config(&config).unwrap();
}

#[test]
fn sql_requires_a_database_url_and_zones() {
    for toml_str in [
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
kind = "sql"
zones = ["example.com."]
"#,
        r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
"#,
    ] {
        let config: DoggyDnsConfig = toml::from_str(toml_str).unwrap();
        assert!(validate_config(&config).is_err());
    }
}

#[test]
fn sql_rejects_duplicate_zones_and_nacos_fields() {
    let duplicate = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com.", "Example.com"]
"#;
    let config: DoggyDnsConfig = toml::from_str(duplicate).unwrap();
    assert!(validate_config(&config).is_err());

    let nacos_field = r#"
[server]
listen_addr = "0.0.0.0"
port = 53
[[plugins]]
kind = "sql"
database_url = "sqlite:///tmp/zones.db"
zones = ["example.com."]
dns_zone = "nacos.local"
"#;
    let config: DoggyDnsConfig = toml::from_str(nacos_field).unwrap();
    assert!(validate_config(&config).is_err());
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-basic --test config_test`
Expected: `PluginKind::Sql` / 字段不存在，编译失败。

- [x] **Step 3: 扩展 `plugin.rs`**

```rust
pub const SQL_DEFAULT_METADATA_REFRESH_SECS: u64 = 5;
pub const SQL_DEFAULT_QUERY_TIMEOUT_SECS: u64 = 3;
pub const SQL_DEFAULT_MAX_CONNECTIONS: u32 = 4;
pub const SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS: usize = 256;
pub const SQL_DEFAULT_MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
pub const SQL_DEFAULT_MAX_STALE_SECS: u64 = 3_600;
pub const SQL_DEFAULT_MIN_CACHE_TTL_SECS: u64 = 0;
```

`PluginKind` 增加 `Sql`，`as_str` 返回 `"sql"`，`owns_zone` 改为：

```rust
    pub fn owns_zone(&self) -> bool {
        matches!(self, Self::Nacos | Self::Sql)
    }
```

`PluginConfig` 增加（`#[serde(default)]` 的 Vec 必须显式）：

```rust
    // SQL-specific
    pub database_url: Option<String>,
    #[serde(default)]
    pub zones: Vec<String>,
    pub metadata_refresh_interval_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    pub max_connections: Option<u32>,
    pub max_inflight_lookups: Option<usize>,
    pub max_cache_bytes: Option<u64>,
    pub max_stale_secs: Option<u64>,
    pub min_cache_ttl_secs: Option<u64>,
    pub negative_cache_ttl_secs: Option<u32>,
```

- [x] **Step 4: 扩展 `validate.rs`**

在 `match plugin.kind` 增加：

```rust
            PluginKind::Sql => {
                anyhow::ensure!(
                    plugin.nameservers.is_empty(),
                    "{label}.nameservers is only valid for plugins that publish apex NS from config; SQL takes them from the database"
                );
                for (field, present) in [
                    ("dns_zone", plugin.dns_zone.is_some()),
                    ("server_addr", plugin.server_addr.is_some()),
                    ("namespace", plugin.namespace.is_some()),
                    ("group", plugin.group.is_some()),
                    ("service_pattern", plugin.service_pattern.is_some()),
                ] {
                    anyhow::ensure!(
                        !present,
                        "{label}.{field} is only valid for a nacos plugin"
                    );
                }
                let url = plugin.database_url.as_deref().unwrap_or_default();
                anyhow::ensure!(
                    !url.trim().is_empty(),
                    "{label}.database_url is required for an enabled sql plugin"
                );
                anyhow::ensure!(
                    !plugin.zones.is_empty(),
                    "{label}.zones must not be empty"
                );
                let mut seen = HashSet::new();
                for (index, zone) in plugin.zones.iter().enumerate() {
                    let field = format!("{label}.zones[{index}]");
                    let trimmed = zone.strip_suffix('.').unwrap_or(zone);
                    validate_dns_name(&field, trimmed)?;
                    anyhow::ensure!(
                        seen.insert(trimmed.to_ascii_lowercase()),
                        "{field} duplicates an earlier zone in this plugin"
                    );
                }
                for (field, value) in [
                    ("metadata_refresh_interval_secs", plugin.metadata_refresh_interval_secs),
                    ("query_timeout_secs", plugin.query_timeout_secs),
                    ("max_stale_secs", plugin.max_stale_secs),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                for (field, value) in [
                    ("max_connections", plugin.max_connections.map(u64::from)),
                    ("max_inflight_lookups", plugin.max_inflight_lookups.map(|v| v as u64)),
                    ("max_cache_bytes", plugin.max_cache_bytes),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                anyhow::ensure!(
                    plugin.negative_cache_ttl_secs.is_none_or(|value| value > 0),
                    "{label}.negative_cache_ttl_secs must be greater than 0"
                );
            }
```

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-basic --test config_test
cargo clippy -p doggy-dns-basic --all-targets -- -D warnings
```
Expected: PASS。

- [x] **Step 6: 提交**

```bash
git add crates/doggy-dns-basic/src/plugin.rs crates/doggy-dns-basic/src/validate.rs \
        crates/doggy-dns-basic/tests/config_test.rs
git commit -m "feat(config): add the sql plugin kind and validation"
```

---

### Task 2: schema、RDATA codec、只读连接与精确/NXDOMAIN/NODATA

**Files:**
- Create: `crates/doggy-dns-sql/schema.sql`
- Create: `crates/doggy-dns-sql/src/rdata.rs`
- Create: `crates/doggy-dns-sql/src/source.rs`
- Modify: `crates/doggy-dns-sql/src/lib.rs`
- Modify: `crates/doggy-dns-sql/Cargo.toml`
- Modify: `crates/doggy-dns-sql/src/lazy/mod.rs`（`ZoneSource::metadata` 改为 `Option`）
- Test: `crates/doggy-dns-sql/tests/sql_source_test.rs`

**Interfaces:**
- Consumes: `lazy::{ZoneSource, ZoneMetadata, LookupResult, RefreshMode}`、`AuthorityResponse`。
- Produces:
  - `SqlSourceConfig { pub negative_ttl_cap: Option<u32> }`（`Default` 为 `None`）。
  - `SqlZoneSource::connect(url: &str, max_connections: u32, config: SqlSourceConfig) -> anyhow::Result<Self>`、`options(&self) -> &SqliteConnectOptions`、`metadata_on(&self, conn: &mut SqliteConnection, origin: &LowerName) -> anyhow::Result<Option<ZoneMetadata>>`。
  - `ZoneSource::metadata` 新签名 `async fn metadata(&self, origin: &LowerName) -> anyhow::Result<Option<ZoneMetadata>>`（`None` 表示 zone 行不存在）。

- [x] **Step 1: 写 schema**

`crates/doggy-dns-sql/schema.sql`：

```sql
CREATE TABLE zones (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE,
    soa_mname       TEXT NOT NULL,
    soa_rname       TEXT NOT NULL,
    soa_serial      INTEGER NOT NULL
                    CHECK (soa_serial BETWEEN 0 AND 4294967295),
    soa_refresh     INTEGER NOT NULL,
    soa_retry       INTEGER NOT NULL,
    soa_expire      INTEGER NOT NULL,
    soa_minimum     INTEGER NOT NULL,
    soa_ttl         INTEGER NOT NULL
);

CREATE TABLE names (
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    name        TEXT NOT NULL,
    is_cut      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, name)
);

-- The cut list is read with the metadata; a partial index keeps that cheap.
CREATE INDEX names_cuts
    ON names(zone_id) WHERE is_cut = 1;

CREATE TABLE rrsets (
    id          INTEGER PRIMARY KEY,
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    name        TEXT NOT NULL,
    record_type INTEGER NOT NULL,
    ttl         INTEGER NOT NULL,
    UNIQUE (zone_id, name, record_type)
);

-- UNIQUE already indexes (zone_id, name, record_type); this one serves the
-- startup DNSSEC-RRset existence check and per-zone type scans.
CREATE INDEX rrsets_type_check
    ON rrsets(zone_id, record_type);

CREATE TABLE records (
    rrset_id     INTEGER NOT NULL REFERENCES rrsets(id),
    ordinal      INTEGER NOT NULL,
    rdata        BLOB NOT NULL,
    PRIMARY KEY (rrset_id, ordinal)
);
```

- [x] **Step 2: 写 RDATA codec 与失败测试**

`src/rdata.rs`：

```rust
//! Hickory wire-format RDATA in a BLOB.

use hickory_proto::rr::{RData, RecordData, RecordType};
use hickory_proto::serialize::binary::{BinDecoder, BinEncoder, Restrict};

pub fn encode(rdata: &RData) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = BinEncoder::new(&mut bytes);
    rdata.emit(&mut encoder)?;
    Ok(bytes)
}

pub fn decode(record_type: RecordType, bytes: &[u8]) -> anyhow::Result<RData> {
    let mut decoder = BinDecoder::new(bytes);
    let length = u16::try_from(bytes.len()).map_err(|_| anyhow::anyhow!("RDATA exceeds 65535 bytes"))?;
    Ok(RData::read(&mut decoder, record_type, Restrict::new(length))?)
}
```

`Cargo.toml` 增加：

```toml
sqlx = { version = "0.8", default-features = false, features = ["runtime-tokio", "sqlite"] }
```

`lib.rs` 增加：

```rust
pub mod rdata;
pub mod source;
```

`lazy/mod.rs` 的 trait 改为：

```rust
    async fn metadata(&self, origin: &LowerName) -> anyhow::Result<Option<ZoneMetadata>>;
```

`tests/lazy_zone_test.rs` 的 `FakeSource::metadata` 返回 `Ok(Some(self.metadata.clone()))`。

`tests/sql_source_test.rs`（先放 helpers 与 5 个用例）：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::lazy::{ZoneSource, ZoneSource as _};
use doggy_dns_sql::rdata;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, TXT};
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use hickory_server::zone_handler::LookupOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, Row, SqliteConnection};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

struct TempDb {
    path: PathBuf,
}

impl TempDb {
    async fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "doggy-sql-{}-{}.db",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        ));
        let url = format!("sqlite://{}", path.display());
        let mut conn = SqliteConnection::connect(&url).await.expect("open temp db");
        let schema: String = include_str!("../schema.sql")
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        for statement in schema.split(';') {
            let statement = statement.trim();
            if !statement.is_empty() {
                sqlx::query(statement).execute(&mut conn).await.expect("schema");
            }
        }
        conn.close().await.expect("close temp db");
        Self { path }
    }

    fn url(&self) -> String {
        format!("sqlite://{}", self.path.display())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn writer(url: &str) -> SqliteConnection {
    SqliteConnection::connect(url).await.expect("writer")
}

async fn insert_zone(conn: &mut SqliteConnection, zone: &str, serial: i64) -> i64 {
    sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, soa_refresh, soa_retry, \
         soa_expire, soa_minimum, soa_ttl) \
         VALUES (?1, ?2, ?3, ?4, 3600, 600, 86400, 60, 60)",
    )
    .bind(zone)
    .bind(format!("ns1.{zone}"))
    .bind(format!("admin.{zone}"))
    .bind(serial)
    .execute(conn)
    .await
    .expect("insert zone")
    .last_insert_rowid()
}

async fn insert_name(conn: &mut SqliteConnection, zone_id: i64, name: &str, cut: bool) {
    sqlx::query("INSERT INTO names (zone_id, name, is_cut) VALUES (?1, ?2, ?3)")
        .bind(zone_id)
        .bind(name)
        .bind(i64::from(cut))
        .execute(conn)
        .await
        .expect("insert name");
}

async fn insert_rrset(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &str,
    record_type: RecordType,
    ttl: i64,
    rdatas: &[RData],
) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(zone_id)
    .bind(name)
    .bind(i64::from(u16::from(record_type)))
    .bind(ttl)
    .execute(conn)
    .await
    .expect("insert rrset")
    .last_insert_rowid();
    for (ordinal, rdata) in rdatas.iter().enumerate() {
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, ?2, ?3)")
            .bind(rrset_id)
            .bind(ordinal as i64)
            .bind(rdata::encode(rdata).expect("encode rdata"))
            .execute(conn)
            .await
            .expect("insert record");
    }
}

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

async fn lookup(
    source: &SqlZoneSource,
    qname: &str,
    rtype: RecordType,
) -> doggy_dns_sql::lazy::LookupResult {
    source
        .lookup(
            &lower("example.com."),
            &lower(qname),
            rtype,
            LookupOptions::default(),
        )
        .await
        .expect("lookup")
}

#[test]
fn rdata_blob_round_trips_txt_and_mx() {
    let txt = RData::TXT(TXT::new(vec!["hello".to_string()]));
    assert_eq!(rdata::decode(RecordType::TXT, &rdata::encode(&txt).unwrap()).unwrap(), txt);

    let a = RData::A(A(Ipv4Addr::new(192, 0, 2, 1)));
    assert_eq!(rdata::decode(RecordType::A, &rdata::encode(&a).unwrap()).unwrap(), a);
}

#[tokio::test]
async fn an_exact_answer_uses_the_rrset_ttl() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    insert_rrset(&mut conn, zone_id, "www.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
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

    let config = SqlSourceConfig { negative_ttl_cap: Some(30) };
    let source = SqlZoneSource::connect(&db.url(), 4, config).expect("connect");
    let result = lookup(&source, "missing.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Negative { response_code, soa, negative_ttl } => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(negative_ttl, 30);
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

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = lookup(&source, "www.example.com.", RecordType::AAAA).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative { response_code: ResponseCode::NoError, .. }
    ));
}

#[tokio::test]
async fn an_empty_non_terminal_is_nodata_not_nxdomain() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "ent.example.com.", false).await;
    insert_name(&mut conn, zone_id, "child.ent.example.com.", false).await;
    insert_rrset(&mut conn, zone_id, "child.ent.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 9)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = lookup(&source, "ent.example.com.", RecordType::A).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative { response_code: ResponseCode::NoError, .. }
    ));
}
```

- [x] **Step 3: 运行，确认失败**

Run: `cargo test -p doggy-dns-sql --test sql_source_test`
Expected: 编译失败（`source` 模块不存在）。

- [x] **Step 4: 实现 `source.rs`**

```rust
//! Read-only SQLite zone source.

use crate::lazy::{LookupResult, RefreshMode, ZoneMetadata, ZoneSource};
use crate::rdata;
use anyhow::{Context, Result};
use async_trait::async_trait;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::LookupOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

#[derive(Clone, Copy, Default)]
pub struct SqlSourceConfig {
    pub negative_ttl_cap: Option<u32>,
}

pub struct SqlZoneSource {
    pool: SqlitePool,
    options: SqliteConnectOptions,
    config: SqlSourceConfig,
}

struct ZoneRow {
    id: i64,
    origin: Name,
    soa: SOA,
    soa_ttl: u32,
    serial: u32,
    minimum: u32,
}

impl SqlZoneSource {
    pub fn connect(
        url: &str,
        max_connections: u32,
        config: SqlSourceConfig,
    ) -> Result<Self> {
        let options = SqliteConnectOptions::from_str(url)?.read_only(true);
        // Lazy pool: a temporarily unreachable database must not abort startup;
        // the first metadata/lookup call reports the error and the refresh task
        // installs the zones once the database returns.
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_lazy_with(options.clone());
        Ok(Self {
            pool,
            options,
            config,
        })
    }

    pub fn options(&self) -> &SqliteConnectOptions {
        &self.options
    }

    pub async fn metadata_on(
        &self,
        conn: &mut SqliteConnection,
        origin: &LowerName,
    ) -> Result<Option<ZoneMetadata>> {
        let Some(zone) = load_zone(conn, origin).await? else {
            return Ok(None);
        };
        let cuts = load_cuts(conn, zone.id).await?;
        let soa = Record::from_rdata(zone.origin.clone(), zone.soa_ttl, RData::SOA(zone.soa));
        Ok(Some(ZoneMetadata {
            soa,
            cuts: Arc::new(cuts),
        }))
    }
}

#[async_trait]
impl ZoneSource for SqlZoneSource {
    async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
        let mut conn = self.pool.acquire().await?;
        self.metadata_on(&mut conn, origin).await
    }

    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
        _options: LookupOptions,
    ) -> Result<LookupResult> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let Some(zone) = load_zone(&mut tx, origin).await? else {
            anyhow::bail!("zone {origin} not found");
        };
        let serial = zone.serial;
        let response = answer(&self.config, &zone, &mut tx, name, record_type).await?;
        tx.commit().await?;
        Ok(LookupResult { serial, response })
    }

    fn refresh_mode(&self) -> RefreshMode {
        RefreshMode::SqliteDataVersion
    }
}

async fn load_zone(conn: &mut SqliteConnection, origin: &LowerName) -> Result<Option<ZoneRow>> {
    let row = sqlx::query(
        "SELECT id, soa_mname, soa_rname, soa_serial, soa_refresh, soa_retry, \
         soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ?1",
    )
    .bind(origin.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let serial = u32::try_from(row.try_get::<i64, _>("soa_serial")?).context("serial out of range")?;
    let minimum = u32::try_from(row.try_get::<i64, _>("soa_minimum")?).context("minimum out of range")?;
    let soa_ttl = u32::try_from(row.try_get::<i64, _>("soa_ttl")?).context("soa ttl out of range")?;
    let soa = SOA::new(
        Name::from_ascii(row.try_get::<String, _>("soa_mname")?)?,
        Name::from_ascii(row.try_get::<String, _>("soa_rname")?)?,
        serial,
        u32::try_from(row.try_get::<i64, _>("soa_refresh")?)?,
        u32::try_from(row.try_get::<i64, _>("soa_retry")?)?,
        u32::try_from(row.try_get::<i64, _>("soa_expire")?)?,
        minimum,
    );
    Ok(Some(ZoneRow {
        id: row.try_get("id")?,
        origin: Name::from(origin.clone()),
        soa,
        soa_ttl,
        serial,
        minimum,
    }))
}

async fn load_cuts(conn: &mut SqliteConnection, zone_id: i64) -> Result<HashSet<LowerName>> {
    let rows = sqlx::query("SELECT name FROM names WHERE zone_id = ?1 AND is_cut = 1")
        .bind(zone_id)
        .fetch_all(&mut *conn)
        .await?;
    let mut cuts = HashSet::with_capacity(rows.len());
    for row in rows {
        cuts.insert(LowerName::from(Name::from_ascii(row.try_get::<String, _>("name")?)?));
    }
    Ok(cuts)
}

async fn answer(
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    conn: &mut SqliteConnection,
    name: &LowerName,
    record_type: RecordType,
) -> Result<AuthorityResponse> {
    if !names_has(conn, zone.id, name).await? {
        return Ok(negative(config, zone, ResponseCode::NXDomain));
    }
    if let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, name, record_type).await? {
        let answers = load_records(conn, rrset_id, name, ttl, record_type).await?;
        return Ok(AuthorityResponse::Answer {
            answers: answers.into(),
            additionals: Vec::new().into(),
        });
    }
    Ok(negative(config, zone, ResponseCode::NoError))
}

async fn names_has(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 LIMIT 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

async fn load_rrset(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &LowerName,
    record_type: RecordType,
) -> Result<Option<(i64, u32)>> {
    let row = sqlx::query(
        "SELECT id, ttl FROM rrsets WHERE zone_id = ?1 AND name = ?2 AND record_type = ?3",
    )
    .bind(zone_id)
    .bind(name.to_string())
    .bind(i64::from(u16::from(record_type)))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some((
        row.try_get("id")?,
        u32::try_from(row.try_get::<i64, _>("ttl")?)?,
    )))
}

async fn load_records(
    conn: &mut SqliteConnection,
    rrset_id: i64,
    name: &LowerName,
    ttl: u32,
    record_type: RecordType,
) -> Result<Vec<Record>> {
    let owner = Name::from(name.clone());
    let rows = sqlx::query("SELECT rdata FROM records WHERE rrset_id = ?1 ORDER BY ordinal")
        .bind(rrset_id)
        .fetch_all(&mut *conn)
        .await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let blob: Vec<u8> = row.try_get("rdata")?;
        let data = rdata::decode(record_type, &blob)?;
        records.push(Record::from_rdata(owner.clone(), ttl, data));
    }
    Ok(records)
}

fn negative(config: &SqlSourceConfig, zone: &ZoneRow, response_code: ResponseCode) -> AuthorityResponse {
    let mut negative_ttl = zone.minimum.min(zone.soa_ttl);
    if let Some(cap) = config.negative_ttl_cap {
        negative_ttl = negative_ttl.min(cap);
    }
    let soa = Record::from_rdata(zone.origin.clone(), negative_ttl, RData::SOA(zone.soa.clone()));
    AuthorityResponse::Negative {
        response_code,
        soa: Arc::new(soa),
        negative_ttl,
    }
}
```

注意：所有 helper 接收 `&mut SqliteConnection`；`lookup` 里用 `&mut tx` 或 `&mut *tx` 传入同一读事务。`metadata_on` 直接使用 pool 连接。

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-sql --test sql_source_test
cargo test -p doggy-dns-sql --test lazy_zone_test
cargo clippy -p doggy-dns-sql --all-targets -- -D warnings
```
Expected: sql_source 5/5；lazy 38/38；clippy 干净。

- [x] **Step 6: 提交**

```bash
git add Cargo.toml Cargo.lock crates/doggy-dns-sql/Cargo.toml \
        crates/doggy-dns-sql/schema.sql crates/doggy-dns-sql/src \
        crates/doggy-dns-sql/tests/sql_source_test.rs \
        crates/doggy-dns-sql/tests/lazy_zone_test.rs
git commit -m "feat(sql): read zones and exact answers from SQLite"
```

---

### Task 3: wildcard、ANY 与 CNAME 链

**Files:**
- Modify: `crates/doggy-dns-sql/src/source.rs`
- Test: `crates/doggy-dns-sql/tests/sql_source_test.rs`

**Interfaces:**
- Consumes: Task 2 的 `load_zone`/`names_has`/`load_rrset`/`load_records`/`negative`。
- Produces: `answer` 的完整判定顺序；`load_all_rrsets`、`closest_encloser`、`chase_cname`。

- [x] **Step 1: 追加测试**

在 `sql_source_test.rs` 末尾追加（fixture helper 复用 Task 2）：

```rust
#[tokio::test]
async fn a_wildcard_synthesizes_at_the_qname() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    insert_rrset(&mut conn, zone_id, "*.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 7)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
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
    insert_rrset(&mut conn, zone_id, "*.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 7)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = lookup(&source, "foo.example.com.", RecordType::AAAA).await;
    assert!(matches!(
        result.response,
        AuthorityResponse::Negative { response_code: ResponseCode::NoError, .. }
    ));
}

#[tokio::test]
async fn a_cname_chain_stays_inside_the_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    for name in ["alias.example.com.", "target.example.com."] {
        insert_name(&mut conn, zone_id, name, false).await;
    }
    insert_rrset(&mut conn, zone_id, "alias.example.com.", RecordType::CNAME, 60,
        &[RData::CNAME(hickory_proto::rr::rdata::CNAME(
            Name::from_str("target.example.com.").unwrap(),
        ))]).await;
    insert_rrset(&mut conn, zone_id, "target.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 8)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = lookup(&source, "alias.example.com.", RecordType::A).await;
    match result.response {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers[0].record_type(), RecordType::CNAME);
            assert_eq!(answers[1].record_type(), RecordType::A);
        }
        other => panic!("expected a CNAME chain, got {other:?}"),
    }
}
```

- [x] **Step 2: 实现判定顺序**

`answer` 改为：

```rust
    let exists = names_has(conn, zone.id, name).await?;
    if record_type == RecordType::ANY {
        if exists {
            return all_rrsets_at(conn, config, zone, name, name).await;
        }
        return wildcard_or_negative(conn, config, zone, name, record_type).await;
    }
    if exists {
        if record_type != RecordType::CNAME {
            if let Some(response) = chase_cname(conn, zone, name, record_type).await? {
                return Ok(response);
            }
        }
        if let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, name, record_type).await? {
            let answers = load_records(conn, rrset_id, name, ttl, record_type).await?;
            return Ok(AuthorityResponse::Answer {
                answers: answers.into(),
                additionals: Vec::new().into(),
            });
        }
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    wildcard_or_negative(conn, config, zone, name, record_type).await
```

辅助函数：

```rust
async fn is_cut(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 AND is_cut = 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

async fn load_all_rrsets(
    conn: &mut SqliteConnection,
    zone_id: i64,
    name: &LowerName,
) -> Result<Vec<(RecordType, u32, i64)>> {
    let rows = sqlx::query("SELECT id, record_type, ttl FROM rrsets WHERE zone_id = ?1 AND name = ?2")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let code = u16::try_from(row.try_get::<i64, _>("record_type")?)?;
        out.push((
            RecordType::from(code),
            u32::try_from(row.try_get::<i64, _>("ttl")?)?,
            row.try_get("id")?,
        ));
    }
    Ok(out)
}
```

`all_records` 对 `load_all_rrsets` 的每项调用 `load_records` 并拼接；空结果返回 NODATA。

`wildcard_or_negative`：

```rust
async fn wildcard_or_negative(
    conn: &mut SqliteConnection,
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    name: &LowerName,
    record_type: RecordType,
) -> Result<AuthorityResponse> {
    let origin = LowerName::from(zone.origin.clone());
    let mut encloser = name.clone();
    loop {
        if encloser == origin || encloser.num_labels() == 0 {
            return Ok(negative(config, zone, ResponseCode::NXDomain));
        }
        encloser = encloser.base_name();
        if names_has(conn, zone.id, &encloser).await? {
            break;
        }
    }
    let wildcard = wildcard_name(&encloser);
    if !names_has(conn, zone.id, &wildcard).await? {
        return Ok(negative(config, zone, ResponseCode::NXDomain));
    }
    if record_type == RecordType::ANY {
        return all_rrsets_at(conn, config, zone, &wildcard, name).await;
    }
    if let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, &wildcard, record_type).await? {
        let mut answers = load_records(conn, rrset_id, name, ttl, record_type).await?;
        for record in &mut answers {
            record.name = Name::from(name.clone());
        }
        return Ok(AuthorityResponse::Answer {
            answers: answers.into(),
            additionals: Vec::new().into(),
        });
    }
    Ok(negative(config, zone, ResponseCode::NoError))
}

async fn all_rrsets_at(
    conn: &mut SqliteConnection,
    config: &SqlSourceConfig,
    zone: &ZoneRow,
    lookup_name: &LowerName,
    owner: &LowerName,
) -> Result<AuthorityResponse> {
    let rrsets = load_all_rrsets(conn, zone.id, lookup_name).await?;
    if rrsets.is_empty() {
        return Ok(negative(config, zone, ResponseCode::NoError));
    }
    let mut answers = Vec::new();
    for (record_type, ttl, rrset_id) in rrsets {
        answers.extend(load_records(conn, rrset_id, owner, ttl, record_type).await?);
    }
    Ok(AuthorityResponse::Answer {
        answers: answers.into(),
        additionals: Vec::new().into(),
    })
}
```

```rust
fn wildcard_name(encloser: &LowerName) -> LowerName {
    LowerName::from(Name::from_str(&format!("*.{encloser}")).expect("valid wildcard name"))
}
```

`chase_cname`：

```rust
async fn chase_cname(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    start: &LowerName,
    qtype: RecordType,
) -> Result<Option<AuthorityResponse>> {
    let mut answers = Vec::new();
    let mut current = start.clone();
    let mut seen = HashSet::new();
    for _ in 0..8 {
        if !seen.insert(current.clone()) {
            anyhow::bail!("CNAME loop at {current}");
        }
        let Some((rrset_id, ttl)) =
            load_rrset(conn, zone.id, &current, RecordType::CNAME).await?
        else {
            return Ok(if answers.is_empty() { None } else { Some(positive_answer(answers)) });
        };
        let chain = load_records(conn, rrset_id, &current, ttl, RecordType::CNAME).await?;
        let target = chain
            .iter()
            .find_map(|record| match &record.data {
                RData::CNAME(cname) => Some(cname.0.clone()),
                _ => None,
            })
            .context("CNAME record without CNAME rdata")?;
        answers.extend(chain);
        if !zone.origin.zone_of(&target) {
            return Ok(Some(positive_answer(answers)));
        }
        let target = LowerName::from(target);
        if let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, &target, qtype).await? {
            answers.extend(load_records(conn, rrset_id, &target, ttl, qtype).await?);
            return Ok(Some(positive_answer(answers)));
        }
        if !names_has(conn, zone.id, &target).await? {
            return Ok(Some(positive_answer(answers)));
        }
        current = target;
    }
    anyhow::bail!("CNAME chain exceeds 8 links")
}

fn positive_answer(answers: Vec<Record>) -> AuthorityResponse {
    AuthorityResponse::Answer {
        answers: answers.into(),
        additionals: Vec::new().into(),
    }
}
```

`chase_cname`：若 qtype 不是 CNAME/ANY 且 CNAME rrset 存在，循环最多 8 次：
- 取 CNAME records，追加；目标名从 `RData::CNAME(inner)` 取。
- 目标不在 `zone.origin` 内 → 返回链（停止）。
- 目标有 qtype → 追加并返回。
- 目标不存在于 `names` → 返回链。
- 重复目标 → `warn` + `Err(anyhow!("CNAME loop"))`；链长超过 8 次同样返回 `Err`。
- 无 CNAME → `None`。

- [x] **Step 3: 运行**

Run: `cargo test -p doggy-dns-sql --test sql_source_test`
Expected: 8/8 PASS（Task 2 的 5 + 本任务 3）。

- [x] **Step 4: 提交**

```bash
git add crates/doggy-dns-sql/src/source.rs crates/doggy-dns-sql/tests/sql_source_test.rs
git commit -m "feat(sql): synthesize wildcards and follow in-zone CNAME chains"
```

---

### Task 4: additional glue、referral 与负答案上限

**Files:**
- Modify: `crates/doggy-dns-sql/src/source.rs`
- Test: `crates/doggy-dns-sql/tests/sql_source_test.rs`

**Interfaces:**
- Consumes: Task 3 的 `is_cut`、`load_all_rrsets`、判定顺序。
- Produces: `referral`、`additionals_for`；negative clamp 已由 Task 2 的 `negative` 完成（上限测试在此补）。

- [x] **Step 1: 追加测试**

```rust
#[tokio::test]
async fn a_cut_returns_a_referral_with_glue() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "sub.example.com.", true).await;
    insert_name(&mut conn, zone_id, "ns1.sub.example.com.", false).await;
    insert_rrset(&mut conn, zone_id, "sub.example.com.", RecordType::NS, 60,
        &[RData::NS(hickory_proto::rr::rdata::NS(
            Name::from_str("ns1.sub.example.com.").unwrap(),
        ))]).await;
    insert_rrset(&mut conn, zone_id, "ns1.sub.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 53)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = source
        .lookup(&lower("example.com."), &lower("sub.example.com."), RecordType::NS, LookupOptions::default())
        .await
        .expect("lookup");
    match result.response {
        AuthorityResponse::Referral { authorities, additionals } => {
            assert_eq!(authorities.len(), 1);
            assert_eq!(additionals.len(), 1);
            assert_eq!(additionals[0].record_type(), RecordType::A);
        }
        other => panic!("expected a referral, got {other:?}"),
    }
}

#[tokio::test]
async fn mx_targets_add_in_bailiwick_glue() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    for name in ["example.com.", "mail.example.com."] {
        insert_name(&mut conn, zone_id, name, false).await;
    }
    insert_rrset(&mut conn, zone_id, "example.com.", RecordType::MX, 60,
        &[RData::MX(hickory_proto::rr::rdata::MX::new(
            10,
            Name::from_str("mail.example.com.").unwrap(),
        ))]).await;
    insert_rrset(&mut conn, zone_id, "mail.example.com.", RecordType::A, 60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 25)))]).await;
    conn.close().await.expect("close");

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let result = lookup(&source, "example.com.", RecordType::MX).await;
    match result.response {
        AuthorityResponse::Answer { answers, additionals } => {
            assert_eq!(answers.len(), 1);
            assert_eq!(additionals.len(), 1);
        }
        other => panic!("expected MX with glue, got {other:?}"),
    }
}
```

- [x] **Step 2: 实现**

在 `answer` 顶部加 cut 分派，并新增三个 helper：

```rust
async fn is_cut(conn: &mut SqliteConnection, zone_id: i64, name: &LowerName) -> Result<bool> {
    let found = sqlx::query("SELECT 1 FROM names WHERE zone_id = ?1 AND name = ?2 AND is_cut = 1")
        .bind(zone_id)
        .bind(name.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

async fn referral(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    cut: &LowerName,
) -> Result<AuthorityResponse> {
    let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, cut, RecordType::NS).await? else {
        anyhow::bail!("cut {cut} has no NS rrset");
    };
    let authorities = load_records(conn, rrset_id, cut, ttl, RecordType::NS).await?;
    let additionals = additionals_for(conn, zone, &authorities).await?;
    Ok(AuthorityResponse::Referral {
        authorities: authorities.into(),
        additionals: additionals.into(),
    })
}

async fn additionals_for(
    conn: &mut SqliteConnection,
    zone: &ZoneRow,
    answers: &[Record],
) -> Result<Vec<Record>> {
    let mut additionals = Vec::new();
    for record in answers {
        for target in targets_of(&record.data) {
            if !zone.origin.zone_of(&target) {
                continue;
            }
            let target = LowerName::from(target);
            for record_type in [RecordType::A, RecordType::AAAA] {
                if let Some((rrset_id, ttl)) = load_rrset(conn, zone.id, &target, record_type).await? {
                    additionals.extend(
                        load_records(conn, rrset_id, &target, ttl, record_type).await?,
                    );
                }
            }
        }
    }
    Ok(additionals)
}

fn targets_of(data: &RData) -> Vec<Name> {
    match data {
        RData::MX(mx) => vec![mx.exchange.clone()],
        RData::SRV(srv) => vec![srv.target.clone()],
        RData::NS(ns) => vec![ns.0.clone()],
        _ => Vec::new(),
    }
}
```

`answer` 第一行改为：

```rust
    if is_cut(conn, zone.id, name).await? && record_type == RecordType::NS {
        return referral(conn, zone, name).await;
    }
```

把每个 `AuthorityResponse::Answer { answers, .. }` 的 `additionals` 从 `Vec::new()` 改为 `additionals_for(conn, zone, &answers).await?.into()`（exact、wildcard、all_rrsets_at 三处）。

负答案上限：Task 2 的 NXDOMAIN 测试已覆盖 cap；再补一个 `negative_ttl_cap: Some(120)`、SOA minimum 60 的用例，断言取 60。

- [x] **Step 3: 运行 + 提交**

```bash
cargo test -p doggy-dns-sql --test sql_source_test
cargo clippy -p doggy-dns-sql --all-targets -- -D warnings
git add crates/doggy-dns-sql/src/source.rs crates/doggy-dns-sql/tests/sql_source_test.rs
git commit -m "feat(sql): add referral glue and in-bailiwick additionals"
```

---

### Task 5: `SqlAuthority`、binary 接线与 `data_version` 刷新

**Files:**
- Create: `crates/doggy-dns-sql/src/authority.rs`
- Modify: `crates/doggy-dns-sql/src/lazy/mod.rs`（`LazyZoneConfig` 加 `negative_ttl_cap`）
- Modify: `crates/doggy-dns-sql/src/source.rs`（metadata 读事务）
- Modify: `crates/doggy-dns-sql/src/lib.rs`
- Modify `Cargo.toml`（root binary 依赖）、`src/plugins.rs`、`src/main.rs`
- Test: `crates/doggy-dns-sql/tests/sql_authority_test.rs`

**Interfaces:**
- Consumes: `SqlZoneSource`、`LazyZoneHandler::{new, apply_metadata, stats, CachePurge}`、`LazyZoneConfig`。
- Produces:
  - `SqlAuthority::build(source: Arc<SqlZoneSource>, origins: Vec<LowerName>, config: LazyZoneConfig) -> anyhow::Result<Self>`。
  - `refresh_metadata(&self, conn: &mut SqliteConnection) -> anyhow::Result<()>`。
  - `spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()>`。
  - `impl AuthorityHandler`（zone 外 `Skip`，配置内但无 handler → `Break(ServFail)`）、`impl CachePurge`、`stats()`。

- [x] **Step 0: `LazyZoneConfig` 增加负 TTL 上限**

`lazy/mod.rs`：给 `LazyZoneConfig` 加 `#[derive(Clone)]` 和字段：

```rust
    pub negative_ttl_cap: Option<u32>,
```

`Default` 补 `negative_ttl_cap: None`。

插件级总量按 zone 均分：

```rust
impl LazyZoneConfig {
    /// Divide the plugin-level totals across zones (at least one unit each).
    pub fn split(&self, zones: usize) -> Self {
        let zones = zones.max(1);
        Self {
            cache_size: (self.cache_size / zones).max(1),
            max_cache_bytes: (self.max_cache_bytes / zones).max(1),
            max_inflight_lookups: (self.max_inflight_lookups / zones).max(1),
            ..self.clone()
        }
    }
}
```

`store_response` 中负答案的 TTL 再夹一次：

```rust
        if matches!(&value, CachedValue::Negative { .. }) {
            if let Some(cap) = self.inner.config.negative_ttl_cap {
                ttl = ttl.min(Duration::from_secs(u64::from(cap)));
            }
        }
```

`lazy_zone_test.rs` 里所有显式 `LazyZoneConfig { .. }` 构造使用 `..LazyZoneConfig::default()` 的无需改动；全字段构造补 `negative_ttl_cap: None`。

- [x] **Step 1: 实现 `authority.rs`**

```rust
//! Plugin-level handler over one or more lazy SQLite zones.

use crate::lazy::{LazyZoneConfig, LazyZoneHandler, LazyZoneStats};
use crate::source::SqlZoneSource;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::cache_purge::CachePurge;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use sqlx::{Connection, SqliteConnection};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub struct SqlAuthority {
    source: Arc<SqlZoneSource>,
    configured: HashSet<LowerName>,
    zones: RwLock<HashMap<LowerName, Arc<LazyZoneHandler>>>,
    zone_config: LazyZoneConfig,
}

impl SqlAuthority {
    pub async fn build(
        source: Arc<SqlZoneSource>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
    ) -> anyhow::Result<Self> {
        let configured: HashSet<LowerName> = origins.iter().cloned().collect();
        let zone_config = config.split(origins.len());
        let mut zones = HashMap::with_capacity(origins.len());
        let mut unavailable = false;
        for origin in &origins {
            match source.metadata(origin).await {
                Ok(Some(metadata)) => {
                    zones.insert(
                        origin.clone(),
                        Arc::new(LazyZoneHandler::new(
                            origin.clone(),
                            source.clone(),
                            metadata,
                            zone_config.clone(),
                        )),
                    );
                }
                Ok(None) => {
                    anyhow::bail!("configured zone {origin} is missing from the database")
                }
                Err(error) => {
                    warn!(zone = %origin, error = %error, "zone metadata unavailable at startup");
                    unavailable = true;
                    break;
                }
            }
        }
        if unavailable {
            info!("configured SQL zones answer SERVFAIL until the database returns");
        }
        Ok(Self {
            source,
            configured,
            zones: RwLock::new(zones),
            zone_config,
        })
    }

    fn owner(&self, name: &LowerName) -> Option<LowerName> {
        let mut probe = name.clone();
        loop {
            if self.configured.contains(&probe) {
                return Some(probe);
            }
            if probe.num_labels() == 0 {
                return None;
            }
            probe = probe.base_name();
        }
    }

    pub async fn refresh_metadata(&self, conn: &mut SqliteConnection) -> anyhow::Result<()> {
        for origin in self.configured.iter() {
            match self.source.metadata_on(conn, origin).await {
                Ok(Some(metadata)) => {
                    let existing = self
                        .zones
                        .read()
                        .expect("zones lock poisoned")
                        .get(origin)
                        .cloned();
                    match existing {
                        Some(handler) => {
                            if handler.apply_metadata(metadata) {
                                info!(zone = %origin, "zone epoch advanced");
                            }
                        }
                        None => {
                            let handler = Arc::new(LazyZoneHandler::new(
                                origin.clone(),
                                self.source.clone(),
                                metadata,
                                self.zone_config.clone(),
                            ));
                            self.zones
                                .write()
                                .expect("zones lock poisoned")
                                .insert(origin.clone(), handler);
                            info!(zone = %origin, "zone metadata loaded");
                        }
                    }
                }
                Ok(None) => {
                    warn!(zone = %origin, "configured zone disappeared from the database");
                }
                Err(error) => {
                    warn!(zone = %origin, error = %error, "metadata refresh failed");
                }
            }
        }
        Ok(())
    }

    pub fn stats(&self) -> Vec<(LowerName, LazyZoneStats)> {
        self.zones
            .read()
            .expect("zones lock poisoned")
            .iter()
            .map(|(origin, handler)| (origin.clone(), handler.stats()))
            .collect()
    }

    /// Poll `PRAGMA data_version` on one dedicated connection and refresh every
    /// configured zone when it moves. The task holds only a `Weak`, so dropping
    /// the authority ends it.
    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let options = {
                let Some(authority) = weak.upgrade() else {
                    return;
                };
                authority.source.options().clone()
            };
            let mut data_version: Option<i64> = None;
            loop {
                match SqliteConnection::connect_with(&options).await {
                    Ok(mut conn) => loop {
                        let version = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                            .fetch_one(&mut conn)
                            .await;
                        match version {
                            Ok(version) if Some(version) != data_version => {
                                data_version = Some(version);
                                if let Some(authority) = weak.upgrade() {
                                    if let Err(error) = authority.refresh_metadata(&mut conn).await {
                                        warn!(error = %error, "metadata refresh failed");
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                warn!(error = %error, "data_version poll failed");
                                break;
                            }
                        }
                        tokio::time::sleep(interval).await;
                        if weak.upgrade().is_none() {
                            return;
                        }
                    },
                    Err(error) => {
                        warn!(error = %error, "metadata connection failed");
                        tokio::time::sleep(interval).await;
                        if weak.upgrade().is_none() {
                            return;
                        }
                    }
                }
            }
        })
    }
}

#[async_trait::async_trait]
impl AuthorityHandler for SqlAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        let Some(origin) = self.owner(name) else {
            return LookupControlFlow::Skip;
        };
        let handler = self
            .zones
            .read()
            .expect("zones lock poisoned")
            .get(&origin)
            .cloned();
        match handler {
            Some(handler) => {
                handler
                    .lookup(name, record_type, request_info, options)
                    .await
            }
            None => LookupControlFlow::Break(Err(LookupError::ResponseCode(
                ResponseCode::ServFail,
            ))),
        }
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

impl CachePurge for SqlAuthority {
    fn clear_all(&self) {
        for handler in self.zones.read().expect("zones lock poisoned").values() {
            CachePurge::clear_all(handler.as_ref());
        }
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        let name = LowerName::from(name.clone());
        let Some(origin) = self.owner(&name) else {
            return;
        };
        let handler = self
            .zones
            .read()
            .expect("zones lock poisoned")
            .get(&origin)
            .cloned();
        if let Some(handler) = handler {
            CachePurge::clear_name(handler.as_ref(), &Name::from(name), record_types);
        }
    }
}
```

`lib.rs` 加 `pub mod authority;`。

- [x] **Step 2: binary 接线**

1. root `Cargo.toml` `[dependencies]` 加 `doggy-dns-sql = { path = "crates/doggy-dns-sql" }`。
0. `source.rs` 的 `ZoneSource::metadata` 在一个读事务里读 zone 行和 cut 名单；`SqlAuthority::refresh_metadata` 在专用连接上开**一个**读事务，循环所有 zone 的 `metadata_on(&mut *tx, ..)`，最后 commit，保证同一轮刷新看到同一快照。

2. `src/plugins.rs`：补 `use doggy_dns_core::config::{SQL_DEFAULT_MAX_CACHE_BYTES, SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS, SQL_DEFAULT_MAX_STALE_SECS, SQL_DEFAULT_METADATA_REFRESH_SECS, SQL_DEFAULT_MIN_CACHE_TTL_SECS, SQL_DEFAULT_QUERY_TIMEOUT_SECS};` 与 `use hickory_server::proto::rr::LowerName;`。
2. `src/plugins.rs`：
   - `AuthorityBuild` 增加 `pub(crate) tasks: Vec<tokio::task::JoinHandle<()>>`；两个返回点都加 `tasks` 变量（无插件默认分支 `Vec::new()`）。
   - 增加 SQL 分支：

```rust
            PluginKind::Sql => {
                let url = plugin.database_url.as_deref().unwrap_or_default();
                let source = Arc::new(doggy_dns_sql::source::SqlZoneSource::connect(
                    url,
                    plugin.max_connections.unwrap_or(SQL_DEFAULT_MAX_CONNECTIONS),
                    doggy_dns_sql::source::SqlSourceConfig {
                        negative_ttl_cap: plugin.negative_cache_ttl_secs,
                    },
                )?);
                let origins = plugin
                    .zones
                    .iter()
                    .map(|zone| {
                        let fqdn = if zone.ends_with('.') {
                            zone.clone()
                        } else {
                            format!("{zone}.")
                        };
                        Name::from_ascii(&fqdn)
                            .map(LowerName::from)
                            .with_context(|| format!("plugins[{i}].zones '{zone}'"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let config = doggy_dns_sql::lazy::LazyZoneConfig {
                    cache_size: plugin.cache_size as usize,
                    max_cache_bytes: plugin
                        .max_cache_bytes
                        .unwrap_or(SQL_DEFAULT_MAX_CACHE_BYTES) as usize,
                    max_inflight_lookups: plugin
                        .max_inflight_lookups
                        .unwrap_or(SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS),
                    query_timeout: Duration::from_secs(
                        plugin.query_timeout_secs.unwrap_or(SQL_DEFAULT_QUERY_TIMEOUT_SECS),
                    ),
                    max_stale: Duration::from_secs(
                        plugin.max_stale_secs.unwrap_or(SQL_DEFAULT_MAX_STALE_SECS),
                    ),
                    min_cache_ttl: Duration::from_secs(
                        plugin.min_cache_ttl_secs.unwrap_or(SQL_DEFAULT_MIN_CACHE_TTL_SECS),
                    ),
                    negative_ttl_cap: plugin.negative_cache_ttl_secs,
                };
                let authority = Arc::new(
                    doggy_dns_sql::authority::SqlAuthority::build(
                        source,
                        origins.clone(),
                        config,
                    )
                    .await?,
                );
                tasks.push(authority.spawn_refresh(Duration::from_secs(
                    plugin
                        .metadata_refresh_interval_secs
                        .unwrap_or(SQL_DEFAULT_METADATA_REFRESH_SECS),
                )));
                let name = format!("sql[{}]", origins.iter().map(ToString::to_string).collect::<Vec<_>>().join(","));
                handlers.push((name.clone(), authority.clone()));
                caches.push((name, authority));
            }
```

需要 `use doggy_dns_plugin::authority::AuthorityHandler;`（coercion）与 basic 常量导入；`tasks` 变量在函数开头初始化。

3. `src/main.rs`：

```rust
struct TaskGuard(Vec<tokio::task::JoinHandle<()>>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}
```

把 `let build = ...` 改为解构：

```rust
    let plugins::AuthorityBuild { watchers, chain, caches, tasks } =
        plugins::build_authority_chain(&config).await?;
    let _tasks = TaskGuard(tasks);
```

后续 `build.watchers` / `build.chain` / `build.caches` 改用 `watchers` / `chain` / `caches`。

- [x] **Step 3: 写测试**

`tests/sql_authority_test.rs`（复用 `sql_source_test` 的 TempDb/insert helpers，复制为本地 helper）：

1. 两个 zone（`example.com.`、`sub.example.com.`）各有 A 记录：`a.sub.example.com.` 命中 child，`www.example.com.` 命中 parent，`other.com.` → `Skip`。
2. 配置 zone 在库中缺失 → `SqlAuthority::build` 返回 Err。
3. 数据库文件不存在（lazy pool）→ build Ok；对配置内名字 `Break(Err(ServFail))`。
4. `CachePurge::clear_name` 后同一查询重新回源（用 source 的 `lookups` 不可见，改为删除数据库行后 clear 再查，断言响应变化；或直接断言 stats 变化）。最简：缓存一次后 `clear_all`，改库中 TTL/值，再查看到新值。
5. `refresh_metadata`：写连接 bump serial 并改 A 记录，调用 `refresh_metadata`，断言 `stats()[0].1.epoch == 1` 且新查询返回新值。

- [x] **Step 4: 运行**

```bash
cargo test -p doggy-dns-sql
cargo test -p doggy-dns-plugin
cargo check -p doggy-dns --all-features --all-targets
cargo clippy --all-features --all-targets -- -D warnings
```
Expected: 全绿；binary 编译通过。

- [x] **Step 5: 提交**

```bash
git add Cargo.toml Cargo.lock crates/doggy-dns-sql/src \
        crates/doggy-dns-sql/tests/sql_authority_test.rs src/plugins.rs src/main.rs
git commit -m "feat(sql): wire multi-zone SqlAuthority and metadata refresh"
```

---

### Task 6: 契约/规模测试、fixture、文档与门禁

**Files:**
- Create: `crates/doggy-dns-sql/tests/sqlite_contract_test.rs`
- Create: `scripts/generate_sql_zone_fixture.py`
- Create: `scripts/test_generate_sql_zone_fixture.py`
- Modify: `docs/architecture.md`、`docs/configuration.md`、`AGENTS.md`、`config/doggy-dns.toml`
- Modify: `crates/doggy-dns-sql/tests/sql_authority_test.rs`（规模用例）

**Interfaces:**
- Consumes: 前五个任务的 schema/source/authority。
- Produces: 只读与 serial 约束、data_version、fixture manifest、文档与全量门禁。

- [x] **Step 1: SQLite 契约测试**

`tests/sqlite_contract_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

// 复用 sql_source_test 的 TempDb helper（复制到本文件，保持测试自包含）。

#[tokio::test]
async fn the_service_connection_is_read_only() {
    let db = TempDb::new().await;
    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let options = source.options().clone();
    let mut conn = sqlx::SqliteConnection::connect_with(&options).await.expect("connect");
    let result = sqlx::query("INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
        soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
        VALUES ('x.', 'x.', 'x.', 1, 1, 1, 1, 1, 1)")
        .execute(&mut conn)
        .await;
    assert!(result.is_err(), "a read-only connection must reject writes");
}

#[tokio::test]
async fn the_serial_check_rejects_out_of_range_values() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let result = sqlx::query("INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
        soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
        VALUES ('x.', 'x.', 'x.', 4294967296, 1, 1, 1, 1, 1)")
        .execute(&mut conn)
        .await;
    assert!(result.is_err(), "serial must fit in u32");
}

#[tokio::test]
async fn data_version_moves_when_a_writer_commits() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let before: i64 = sqlx::query_scalar("PRAGMA data_version").fetch_one(&mut conn).await.unwrap();

    let mut other = writer(&db.url()).await;
    let zone_id = insert_zone(&mut other, "example.com.", 1).await;
    insert_name(&mut other, zone_id, "www.example.com.", false).await;
    other.close().await.unwrap();

    let after: i64 = sqlx::query_scalar("PRAGMA data_version").fetch_one(&mut conn).await.unwrap();
    assert_ne!(before, after);
}

#[tokio::test]
async fn startup_never_reads_rrsets() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    // A corrupt record must not stop metadata from loading.
    sqlx::query("INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?1, 'bad.example.com.', 1, 60)")
        .bind(zone_id).execute(&mut conn).await.unwrap();
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (last_insert_rowid(), 0, x'00')")
        .execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();

    let source = SqlZoneSource::connect(&db.url(), 4, SqlSourceConfig::default()).expect("connect");
    let authority = SqlAuthority::build(
        std::sync::Arc::new(source.clone()),
        vec![lower("example.com.")],
        doggy_dns_sql::lazy::LazyZoneConfig::default(),
    ).await.expect("metadata must load");
    let result = authority.lookup(&lower("bad.example.com."), RecordType::A, None, LookupOptions::default()).await;
    assert!(matches!(
        result,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}
```

- [x] **Step 2: fixture 生成器**

`scripts/generate_sql_zone_fixture.py`：

- 参数：`--out`、`--seed`、`--zones 100`、`--names 1000000`、`--max-zone-names 200000`。
- 用 Python `sqlite3` 直接建 schema（把 `schema.sql` 内容内嵌或读文件），`executemany` 批量事务。
- 每个 zone：`zones` 行 + apex `names` + SOA serial（1..N）；分布覆盖 tiny/小/中/大 zone；记录类型 A/AAAA/CNAME/MX/TXT/SRV/NS/CAA；显式构造 NXDOMAIN 候选、NODATA、ENT、wildcard、CNAME 链、in-bailiwick glue、delegation（`is_cut=1` + NS + glue）。
- 输出 manifest JSON：zone 列表、每 zone 名字/RR 数量、serial、sha256 校验和。
- 输出目录必须在 gitignore（`target/sql-fixture/`）。

`scripts/test_generate_sql_zone_fixture.py`：用 `--zones 2 --names 50` 生成后校验 manifest 计数与 SQLite 行数一致；校验可复现（同 seed 两次 sha256 相同）。

- [x] **Step 3: 规模测试**

`tests/sql_authority_test.rs` 增加一个 `#[ignore]` 用例：读取 `DOGGY_SQL_FIXTURE`，`SqlAuthority::build` 100 zones；断言启动后 `stats().len() == 100`，随机对 50 个名字 lookup 不 panic；重复查询命中缓存（source 调用计数不可见，用响应时间或 stats hits 断言）。nightly 手动跑：

```bash
DOGGY_SQL_FIXTURE=target/sql-fixture/zones.db cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
```

- [x] **Step 4: 文档**

- `docs/configuration.md`：新增 `kind = "sql"` 字段表（database_url、zones、metadata_refresh_interval_secs、query_timeout_secs、max_connections、max_inflight_lookups、cache_size、max_cache_bytes、max_stale_secs、min_cache_ttl_secs、negative_cache_ttl_secs），只读账号、`mode=ro`、WAL/`-shm` 权限、`serial` 写契约（单次增量 < 2^31）、公共区关闭 XDP。
- `config/doggy-dns.toml`：加注释示例（不默认启用）。
- `docs/architecture.md`：SQL 查询流（metadata → lazy cache → source → wire），`SqlAuthority` 后缀分派、`data_version` 刷新、启动缺失/不可用语义。
- `AGENTS.md`：crate graph 把 sql 标为已接入；Request Pipeline 增加 SQL source 的只读/惰性说明；测试约定加 `DOGGY_SQL_FIXTURE` 与 nightly 命令。

- [x] **Step 5: 门禁**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50
```
Expected: 全绿；fixture 校验通过。

- [x] **Step 6: 提交**

```bash
git add crates/doggy-dns-sql/tests/sqlite_contract_test.rs \
        crates/doggy-dns-sql/tests/sql_authority_test.rs \
        scripts/generate_sql_zone_fixture.py scripts/test_generate_sql_zone_fixture.py \
        docs/architecture.md docs/configuration.md AGENTS.md config/doggy-dns.toml
git commit -m "test(sql): cover the SQLite contract and add the zone fixture"
```

---

## 验收

- `kind = "sql"` 通过配置校验；`zones` 非空唯一、拒绝 Nacos 字段；启动只读 metadata，缺失 zone 启动失败，数据库不可用时配置内查询 `SERVFAIL` 并在恢复后自动加载。
- 精确 RRset、NXDOMAIN/NODATA/ENT、wildcard、ANY、CNAME 链（zone 内停止/防环）、MX/SRV/NS in-bailiwick glue、delegation referral 均由真实 SQLite 数据驱动。
- 负答案 SOA 按 `min(cap, SOA TTL, MINIMUM)` clamp；serial 回退/2^31 拒绝并告警。
- `data_version` 变化触发 metadata 刷新；serial 变化递增 epoch，缓存失效。
- `flush_cache` 能清理 SQL 层缓存；`SqlAuthority` 向控制面暴露 stats。
- 全 workspace 测试、clippy、fmt、bench 编译通过；fixture 校验脚本通过。

## Self-Review

- Spec 覆盖：§6 schema/写契约、§7 加载与一致性、§8 DNS 语义、§11.1 控制面、§12 阶段 3、§13 测试均有任务。
- 预算：`SqlAuthority` 把 `cache_size`/`max_cache_bytes`/`max_inflight_lookups` 视为插件总量，用 `LazyZoneConfig::split` 均分到各 zone；单 zone 仍独立缓存，但插件总量有界。
- 已知取舍：`cache_size` 复用 resolver 字段（默认 4096，SQL 示例显式设 65536）；CNAME 目标是 zone 内 NODATA 时只返回 CNAME 链，不附 SOA（`AuthorityResponse` 暂无“带 answer 的负答案”形状，Phase 4 若需要再扩展）。
- 不做：DNSSEC、AXFR/IXFR、XDP + SQL、PostgreSQL/MySQL。