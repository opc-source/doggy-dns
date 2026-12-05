# SQL 多后端（SQLite / PostgreSQL / MySQL）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让一份 `doggy-dns` 二进制按每个 SQL 插件的 `database_url` 运行在 SQLite、PostgreSQL 15+ 或 MySQL 8.4 上，语义与现有 SQLite 完全一致。

**Architecture:** 公开 `SqlZoneSource`/`SqlAuthority` 保持不透明 struct，内部持有私有 enum 分派到按 `DB: sqlx::Database` 泛型化的读层（`GenericSource<DB>`、`Inner<DB>`）；11 条 SQL 改用 `QueryBuilder` 生成方言占位符；SQLite 继续 `PRAGMA data_version`，PG/MySQL 用 manifest 轮询；三份同名同列的 schema 文件。

**Tech Stack:** Rust 2024、sqlx 0.8（runtime-tokio + sqlite + postgres + mysql，无宏、无 TLS）、Tokio、hickory。

**Spec:** `docs/superpowers/specs/2026-12-05-multi-backend-sql-design.md`

## 执行修正（实现期间对本文的偏离，以已交付代码为准）

- **占位符渲染改用 `render_sql` + `SqlBackend::push_placeholder`**，不再用 `QueryBuilder`：`QueryBuilder::<DB>::build().fetch_*()` 对泛型 `DB` 触发 E0597（临时值的借用活不过 `fetch`），而 `into_sql()` 只给 SQL 不给绑定，会生成第二份绑定列表。现在每处 SQL 是一份字面段列表（长度 = 绑定值个数 + 1）加同一顺序的 `.bind(…)`。
- **服务端语句超时全部去掉**：PG 的 `statement_timeout` 与 MySQL 的 `max_execution_time` 会同时约束刷新专用连接和池连接上的快照构建（预算 300 s），3 s 上限会把它们打断。单次查询的边界改为客户端 `query_timeout_secs` + 丢弃连接，与 SQLite 一致。
- **只读会话改由 `SqlBackend::configure_connection` 下发**：MySQL 的 `SET SESSION TRANSACTION READ ONLY` 在池 `after_connect` 与刷新专用连接上各执行一次；探针/构建连接因此也覆盖。SQLite 另加 `PRAGMA query_only`，使 `PRAGMA query_only` 可读出 1。`SqlZoneSource::session_read_only()` 真读服务器状态，多后端套件用它钉住这条声明。
- **MySQL 名字/模式列用 `utf8mb4_0900_as_cs`**（不是 `_bin`）：`_bin` 列会让 sqlx 把列报成 VARBINARY 而拒绝解码；`_as_cs` 保留大小写与重音敏感、仍是可解码的 VARCHAR。
- **多后端实测用例 20 条（每后端 10 条）**：原计划 8 条，另加“serial 超上界被具名 CHECK 拒绝”和“会话确为只读”。
- **`SqlSourceConfig.query_timeout` 已删除**：它没有任何实现读取（服务端超时撤销后成死字段），配置里仍保留 `query_timeout_secs`，由 `LazyZoneConfig` 使用。

## Global Constraints

- Rust edition 2024，stable；`rustfmt` max_width 100。
- `.clippy.toml` 禁用 `.unwrap()`、`std::time::Instant`、`std::thread::sleep`、`std::env::set_var/remove_var`；测试 crate 根部允许 `clippy::disallowed_methods`。
- 时间用 `tokio::time::Instant`；超时用 `tokio::time::timeout`。
- sqlx 只用 runtime query API，不用 `query!` 宏；构建不得连接数据库。
- 源连接只读：SQLite `.read_only(true)`；PG `default_transaction_read_only=on` + `repeatable read`；MySQL 每连接 `SET SESSION TRANSACTION READ ONLY`。
- 名字小写带根点；任何变更推 serial；无 DNSSEC 行；`soa_serial` 上界 4294967295。
- 三份 schema 表名/列名一致；整数列全部 `BIGINT`。
- v1 明文：PG `ssl_mode Disable`、MySQL `ssl_mode Disabled`。
- 提交前：`cargo fmt --all -- --check`、`cargo clippy --all-features --all-targets -- -D warnings`、`cargo test --workspace`、`cargo bench --no-run --workspace`。

## 文件结构

- Create `crates/doggy-dns-sql/src/backend.rs` — `Backend`、`SqlBackend`、`Probe`、`ManifestEntry`、三套连接选项/探针。
- Modify `crates/doggy-dns-sql/src/{zone,store,snapshot}.rs` — 查询泛型化 + `QueryBuilder`。
- Modify `crates/doggy-dns-sql/src/source.rs` — `GenericSource<DB>`、`SqlZoneSource` 不透明 wrapper。
- Modify `crates/doggy-dns-sql/src/authority/{mod,refresh}.rs` — `Inner<DB>`、`SqlAuthority` wrapper、manifest 轮询。
- Modify `crates/doggy-dns-sql/src/query.rs` — 仅 `SqlSourceConfig` 加 `query_timeout`。
- Modify `crates/doggy-dns-sql/src/lib.rs` — 导出 `backend`、`Backend`。
- Modify `crates/doggy-dns-sql/Cargo.toml` — sqlx features + 无 TLS。
- Create `crates/doggy-dns-sql/schema.postgres.sql`、`schema.mysql.sql`。
- Modify `crates/doggy-dns-basic/src/validate.rs`、`plugin.rs`（字段文档）、`tests/config_test.rs`。
- Modify `src/plugins.rs` — 工厂与 `backend` 日志。
- Create `crates/doggy-dns-sql/tests/backend_test.rs`、`tests/common/backend.rs`、`tests/sql_multi_backend_test.rs`。
- Modify `crates/doggy-dns-sql/tests/{sqlite_contract_test,sql_authority_test}.rs` — 机械改名。
- Create `.github/workflows/sql-backends-ci.yml`、`scripts/sql-backends-compose.yml`。
- Docs `docs/configuration.md`、`docs/development.md`、`docs/observability.md`、`AGENTS.md`、`config/doggy-dns.toml`。

## 任务总览

| # | 交付 | PR |
|---|---|---|
| 1 | `backend.rs`：`Backend` + `SqlBackend` + SQLite 实现 | A |
| 2 | `zone/store/snapshot` 泛型化 + `QueryBuilder` | A |
| 3 | `GenericSource<DB>` + `SqlZoneSource` wrapper | A |
| 4 | `Inner<DB>` + `SqlAuthority` wrapper + 泛型刷新 | A |
| 5 | 工厂接线、文档、门禁、PR A | A |
| 6 | PG 后端（选项/探针）+ 校验 | B |
| 7 | PG schema + 契约测试 | B |
| 8 | MySQL 后端（选项/探针/只读会话）+ schema + 契约测试 | B |
| 9 | 测试 harness + 多后端套件 | B |
| 10 | CI service containers + 本地 compose | B |
| 11 | 运维文档 | B |
| 12 | 门禁、红检、评审、PR B | B |

---

### Task 1: `backend.rs` — 后端枚举、连接/探测 seam、SQLite 实现

**Files:**
- Create: `crates/doggy-dns-sql/src/backend.rs`
- Modify: `crates/doggy-dns-sql/src/lib.rs`
- Test: `crates/doggy-dns-sql/tests/backend_test.rs`

**Interfaces:**
- Produces: `pub enum Backend { Sqlite }`、`Backend::from_url(&str) -> anyhow::Result<Backend>`、`Backend::as_str() -> &'static str`。
- Produces: `pub(crate) trait SqlBackend: Database { fn connect_options(url: &str, query_timeout: Duration) -> anyhow::Result<<Self::Connection as Connection>::Options>; fn pool_options(query_timeout: Duration) -> PoolOptions<Self>; async fn probe(conn: &mut Self::Connection) -> anyhow::Result<Probe>; }`。PR B 把 `probe` 扩展为带 `configured: &[String]`（manifest 需要）。
- Produces: `pub(crate) enum Probe { SqliteVersion(i64) }`（PR B 加 `Manifest(Vec<ManifestEntry>)`）。

- [ ] **Step 1: 写失败测试**

`crates/doggy-dns-sql/tests/backend_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_sql::Backend;

#[test]
fn a_bare_path_and_a_sqlite_url_are_sqlite() {
    assert_eq!(Backend::from_url("zones.db").expect("path"), Backend::Sqlite);
    assert_eq!(
        Backend::from_url("sqlite:///tmp/zones.db").expect("url"),
        Backend::Sqlite
    );
}

#[test]
fn an_unknown_scheme_is_rejected() {
    let error = Backend::from_url("mongodb://host/db").expect_err("unknown scheme");
    assert!(
        error.to_string().contains("sqlite:"),
        "the message names the accepted forms: {error}"
    );
}
```

- [ ] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-sql --test backend_test`
Expected: 编译失败，`doggy_dns_sql::Backend` 不存在。

- [ ] **Step 3: 最小实现**

`src/backend.rs`：

```rust
//! Backend detection and the per-database connect/poll seam.

use anyhow::Result;
use sqlx::pool::PoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, Database};
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("sqlite:") {
            return Ok(Self::Sqlite);
        }
        anyhow::ensure!(
            !url.contains("://"),
            "database_url must be a sqlite: URL or a file path"
        );
        Ok(Self::Sqlite)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    SqliteVersion(i64),
}

pub(crate) trait SqlBackend: Database {

    fn connect_options(
        url: &str,
        query_timeout: Duration,
    ) -> Result<<Self::Connection as Connection>::Options>;

    fn pool_options(query_timeout: Duration) -> PoolOptions<Self>;

    async fn probe(conn: &mut Self::Connection) -> Result<Probe>;
}

impl SqlBackend for sqlx::Sqlite {

    fn connect_options(
        url: &str,
        _query_timeout: Duration,
    ) -> Result<<Self::Connection as Connection>::Options> {
        Ok(SqliteConnectOptions::from_str(url)?.read_only(true))
    }

    fn pool_options(_query_timeout: Duration) -> PoolOptions<Self> {
        SqlitePoolOptions::new()
    }

    async fn probe(conn: &mut Self::Connection) -> Result<Probe> {
        let version = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
            .fetch_one(&mut *conn)
            .await?;
        Ok(Probe::SqliteVersion(version))
    }
}
```

`src/lib.rs` 增加：

```rust
pub mod backend;
pub use backend::Backend;
```

- [ ] **Step 4: 运行，确认通过**

Run: `cargo test -p doggy-dns-sql --test backend_test`
Expected: 2 passed。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-sql/src/backend.rs crates/doggy-dns-sql/src/lib.rs crates/doggy-dns-sql/tests/backend_test.rs
git commit -m "refactor(sql): add the backend seam and SQLite implementation"
```

---

### Task 2: `zone` / `store` / `snapshot` 泛型化并改用 `QueryBuilder`

**Files:**
- Modify: `crates/doggy-dns-sql/src/zone.rs`
- Modify: `crates/doggy-dns-sql/src/store.rs`
- Modify: `crates/doggy-dns-sql/src/snapshot.rs`
- Test: 现有 SQLite 套件（无需新测试，纯重构）

**Interfaces:**
- Consumes: Task 1 的 `SqlBackend`。
- Produces: `load_zone<DB: Database>(conn: &mut DB::Connection, origin: &LowerName) -> Result<Option<ZoneRow>>` 等所有查询函数签名带 `<DB: Database>`；`SqlStore<'a, DB: Database>`。
- Produces: `build_snapshot<DB: Database>(conn: &mut DB::Connection, zone: ZoneRow) -> Result<ZoneSnapshot>`。

- [ ] **Step 1: 记录基线**

Run: `cargo test -p doggy-dns-sql`
Expected: 全绿（这是本任务的“测试”）。

- [ ] **Step 2: 改 `zone.rs`**

三个查询改为泛型 + `QueryBuilder`：

```rust
use sqlx::{Database, QueryBuilder, Row};

pub(crate) async fn load_zone<DB: Database>(
    conn: &mut DB::Connection,
    origin: &LowerName,
) -> Result<Option<ZoneRow>> {
    let mut query = QueryBuilder::<DB>::new(
        "SELECT id, authoritative, load_mode, soa_mname, soa_rname, soa_serial, \
         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE name = ",
    );
    query.push_bind(origin.to_string());
    let row = query.build().fetch_optional(&mut *conn).await?;
    // …行解码保持原样…
}
```

```rust
pub(crate) async fn load_cuts<DB: Database>(
    conn: &mut DB::Connection,
    zone_id: i64,
    origin: &LowerName,
) -> Result<HashSet<LowerName>> {
    let mut query = QueryBuilder::<DB>::new(
        "SELECT name FROM names WHERE zone_id = ",
    );
    query.push_bind(zone_id).push(" AND is_cut = 1");
    let mut rows = query.build().fetch(&mut *conn);
    // …循环保持原样…
}
```

```rust
pub(crate) async fn zone_has_dnssec<DB: Database>(
    conn: &mut DB::Connection,
    zone_id: i64,
) -> Result<bool> {
    let mut query = QueryBuilder::<DB>::new(
        "SELECT 1 FROM rrsets WHERE zone_id = ",
    );
    query
        .push_bind(zone_id)
        .push(" AND record_type IN (43, 46, 47, 48, 50, 51) LIMIT 1");
    Ok(query.build().fetch_optional(&mut *conn).await?.is_some())
}
```

- [ ] **Step 3: 改 `store.rs`**

`SqlStore<'a, DB: Database> { conn: &'a mut DB::Connection, … }`，`impl<DB: Database> ZoneStore for SqlStore<'_, DB>`。五个查询：

```rust
// is_cut
let mut q = QueryBuilder::<DB>::new("SELECT 1 FROM names WHERE zone_id = ");
q.push_bind(zone_id).push(" AND name = ").push_bind(name.to_string())
 .push(" AND is_cut = 1");

// names_has
let mut q = QueryBuilder::<DB>::new("SELECT 1 FROM names WHERE zone_id = ");
q.push_bind(zone_id).push(" AND name = ").push_bind(name.to_string())
 .push(" LIMIT 1");

// load_rrset
let mut q = QueryBuilder::<DB>::new("SELECT id, ttl FROM rrsets WHERE zone_id = ");
q.push_bind(zone_id).push(" AND name = ").push_bind(name.to_string())
 .push(" AND record_type = ").push_bind(i64::from(u16::from(record_type)));

// load_all_rrsets
let mut q = QueryBuilder::<DB>::new(
    "SELECT r.id, r.record_type, r.ttl FROM rrsets r WHERE r.zone_id = ");
q.push_bind(zone_id).push(" AND r.name = ").push_bind(name.to_string())
 .push(" AND r.record_type != ").push_bind(i64::from(u16::from(RecordType::SOA)))
 .push(" AND EXISTS (SELECT 1 FROM records c WHERE c.rrset_id = r.id)")
 .push(" ORDER BY r.record_type LIMIT ")
 .push_bind(i64::try_from(MAX_RRSETS_PER_NAME + 1).expect("rrset cap fits i64"));

// load_records
let mut q = QueryBuilder::<DB>::new("SELECT rdata FROM records WHERE rrset_id = ");
q.push_bind(rrset_id).push(" ORDER BY ordinal LIMIT ")
 .push_bind(i64::try_from(MAX_RECORDS_PER_RRSET + 1).expect("record cap fits i64"));
```

- [ ] **Step 4: 改 `snapshot.rs`**

`build_snapshot<DB: Database>`、`load_snapshot_names<DB: Database>`；两条查询：

```rust
// rrsets JOIN records
let mut query = QueryBuilder::<DB>::new(
    "SELECT r.id, r.name, r.record_type, r.ttl, c.rdata \
     FROM rrsets r JOIN records c ON c.rrset_id = r.id WHERE r.zone_id = ",
);
query.push_bind(zone.id).push(" ORDER BY r.id, c.ordinal");

// names
let mut query = QueryBuilder::<DB>::new("SELECT name, is_cut FROM names WHERE zone_id = ");
query.push_bind(zone_id);
```

- [ ] **Step 5: 运行，确认无回归**

Run: `cargo test -p doggy-dns-sql`
Expected: 全绿，行为与 Step 1 相同。

- [ ] **Step 6: 提交**

```bash
git add crates/doggy-dns-sql/src/zone.rs crates/doggy-dns-sql/src/store.rs crates/doggy-dns-sql/src/snapshot.rs
git commit -m "refactor(sql): make the read layer generic and dialect-neutral"
```

---

### Task 3: `GenericSource<DB>` 与不透明 `SqlZoneSource`

**Files:**
- Modify: `crates/doggy-dns-sql/src/query.rs`
- Modify: `crates/doggy-dns-sql/src/source.rs`
- Modify: `crates/doggy-dns-sql/src/authority/mod.rs`（`SqlSourceConfig` 字面量）
- Modify: `src/plugins.rs`（`SqlSourceConfig` 字面量）
- Test: `crates/doggy-dns-sql/tests/sqlite_contract_test.rs`（2 处 `options()` 改名）

**Interfaces:**
- Consumes: Task 1 的 `Backend`/`SqlBackend`；Task 2 的泛型读函数。
- Produces: `pub(crate) struct GenericSource<DB: SqlBackend> { pool, options, config }`，方法 `connect(url, max_connections, config)`、`options()`、`metadata_on(&mut DB::Connection, …)`、`load`、`metadata`、`snapshot`、`snapshot_on`。
- Produces: `pub struct SqlZoneSource { inner: SourceInner }`，方法 `connect`、`backend()`、`metadata`、`snapshot`、`sqlite_options()`、`pub(crate) sqlite()`；实现 `ZoneSource`。
- Produces: `SqlSourceConfig { negative_ttl_cap, query_timeout }`，`Default` 为 `None` + 3 s。

- [ ] **Step 1: 给 `SqlSourceConfig` 加 `query_timeout`**

`src/query.rs` 顶部加 `use std::time::Duration;`，结构体改为：

```rust
#[derive(Clone, Copy)]
pub struct SqlSourceConfig {
    pub negative_ttl_cap: Option<u32>,
    pub query_timeout: Duration,
}

impl Default for SqlSourceConfig {
    fn default() -> Self {
        Self {
            negative_ttl_cap: None,
            query_timeout: Duration::from_secs(3),
        }
    }
}
```

同步两个字面量：

```rust
// crates/doggy-dns-sql/src/authority/mod.rs（install_snapshot）
SqlSourceConfig {
    negative_ttl_cap: self.zone_config.negative_ttl_cap,
    query_timeout: self.zone_config.query_timeout,
}

// src/plugins.rs（PluginKind::Sql）
SqlSourceConfig {
    negative_ttl_cap: tuning.negative_cache_ttl_secs,
    query_timeout: Duration::from_secs(tuning.query_timeout_secs),
}
```

同一处把插件加载日志补上后端，且不打印凭据：

```rust
tracing::info!(
    plugin = %name,
    backend = source.backend().as_str(),
    "loaded plugin"
);
```

- [ ] **Step 2: 把 `source.rs` 改成泛型 + wrapper**

原 `SqlZoneSource` 的字段与方法整体搬进：

```rust
use crate::backend::{Backend, SqlBackend};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, Database, Pool};
use std::sync::Arc;

pub(crate) struct GenericSource<DB: SqlBackend> {
    pool: Pool<DB>,
    options: <DB::Connection as Connection>::Options,
    config: SqlSourceConfig,
}

impl<DB: SqlBackend> GenericSource<DB> {
    pub(crate) fn connect(
        url: &str,
        max_connections: u32,
        config: SqlSourceConfig,
    ) -> Result<Self> {
        let options = DB::connect_options(url, config.query_timeout)?;
        let pool = DB::pool_options(config.query_timeout)
            .max_connections(max_connections)
            .connect_lazy_with(options.clone());
        Ok(Self { pool, options, config })
    }

    pub(crate) fn options(&self) -> &<DB::Connection as Connection>::Options {
        &self.options
    }
}
```

`metadata_on`、`load`、`metadata`、`snapshot`、`snapshot_on` 的 `conn: &mut SqliteConnection` 全部换成 `conn: &mut DB::Connection`；`metadata_for_zone` 改为 `<DB: Database>`。把原来的 `impl ZoneSource for SqlZoneSource` 改为：

```rust
#[async_trait]
impl<DB: SqlBackend> ZoneSource for GenericSource<DB> {
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        let mut conn = self.pool.acquire().await?;
        let mut tx = conn.begin().await?;
        let Some(zone) = load_zone(&mut tx, origin).await? else {
            anyhow::bail!("zone {origin} not found");
        };
        let serial = zone.serial;
        let response = {
            let mut store = SqlStore::new(&mut tx, zone.id, &zone.origin);
            answer(&self.config, &zone, &mut store, name, record_type).await?
        };
        tx.commit().await?;
        Ok(LookupResult { serial, response })
    }
}
```

文件末尾加公开 wrapper：

```rust
pub struct SqlZoneSource {
    inner: SourceInner,
}

enum SourceInner {
    Sqlite(Arc<GenericSource<sqlx::Sqlite>>),
}

impl SqlZoneSource {
    pub fn connect(
        url: &str,
        max_connections: u32,
        config: SqlSourceConfig,
    ) -> Result<Self> {
        match Backend::from_url(url)? {
            Backend::Sqlite => Ok(Self {
                inner: SourceInner::Sqlite(Arc::new(GenericSource::<sqlx::Sqlite>::connect(
                    url,
                    max_connections,
                    config,
                )?)),
            }),
        }
    }

    pub fn backend(&self) -> Backend {
        match &self.inner {
            SourceInner::Sqlite(_) => Backend::Sqlite,
        }
    }

    pub async fn metadata(&self, origin: &LowerName) -> Result<Option<ZoneMetadata>> {
        match &self.inner {
            SourceInner::Sqlite(inner) => inner.metadata(origin).await,
        }
    }

    pub async fn snapshot(&self, origin: &LowerName) -> Result<Option<ZoneSnapshot>> {
        match &self.inner {
            SourceInner::Sqlite(inner) => inner.snapshot(origin).await,
        }
    }

    /// The SQLite connect options, for the SQLite-only contract tests.
    pub fn sqlite_options(&self) -> Option<&SqliteConnectOptions> {
        match &self.inner {
            SourceInner::Sqlite(inner) => Some(inner.options()),
        }
    }

    pub(crate) fn sqlite(&self) -> Option<&Arc<GenericSource<sqlx::Sqlite>>> {
        match &self.inner {
            SourceInner::Sqlite(inner) => Some(inner),
        }
    }
}

#[async_trait]
impl ZoneSource for SqlZoneSource {
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> Result<LookupResult> {
        match &self.inner {
            SourceInner::Sqlite(inner) => {
                ZoneSource::lookup(inner.as_ref(), origin, name, record_type).await
            }
        }
    }
}
```

- [ ] **Step 3: 改名 contract test 的 2 处调用**

`tests/sqlite_contract_test.rs`：

```rust
let options = source.sqlite_options().expect("sqlite source").clone();
```

```rust
let mut reader = SqliteConnection::connect_with(
    source.sqlite_options().expect("sqlite source"),
)
```

- [ ] **Step 4: 运行**

Run: `cargo test -p doggy-dns-sql`
Expected: 全绿；`SqlZoneSource::connect` 的调用方（含 `src/plugins.rs`、`tests/sql_authority_test.rs` 的 `source(url)`）无需改签名。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-sql/src/query.rs crates/doggy-dns-sql/src/source.rs \
  crates/doggy-dns-sql/src/authority/mod.rs src/plugins.rs \
  crates/doggy-dns-sql/tests/sqlite_contract_test.rs
git commit -m "refactor(sql): wrap the generic source behind the public API"
```

---

### Task 4: `Inner<DB>`、不透明 `SqlAuthority` 与泛型刷新

**Files:**
- Modify: `crates/doggy-dns-sql/src/authority/mod.rs`
- Modify: `crates/doggy-dns-sql/src/authority/refresh.rs`
- Test: `crates/doggy-dns-sql/tests/sql_authority_test.rs`（22 处改名）

**Interfaces:**
- Consumes: Task 3 的 `GenericSource<DB>`、`SqlZoneSource::sqlite()`。
- Produces: `pub struct SqlAuthority { inner: AuthorityInner }`，`build(Arc<SqlZoneSource>, …)`、`snapshot()`、`spawn_refresh(interval)`、`refresh_metadata_sqlite(&mut SqliteConnection)`；实现 `AuthorityHandler` 与 `CachePurge`。
- Produces: `pub(crate) struct Inner<DB: SqlBackend>`，`build(Arc<GenericSource<DB>>, …)`、`refresh_metadata(&mut DB::Connection)`、`spawn_refresh(&Arc<Self>, interval)`。

- [ ] **Step 1: 把原 `SqlAuthority` 结构体改名为 `Inner<DB>`**

`authority/mod.rs`：

```rust
pub(crate) struct Inner<DB: SqlBackend> {
    source: Arc<GenericSource<DB>>,
    configured: BTreeSet<LowerName>,
    zones: RwLock<HashMap<LowerName, Arc<ZoneHandler>>>,
    zone_config: LazyZoneConfig,
    source_health: Arc<SourceHealth>,
    default_authoritative: bool,
    refresh_failures: AtomicU64,
    last_poll: RwLock<Option<Instant>>,
    build_retries: Mutex<HashMap<LowerName, BuildRetry>>,
}
```

`build` 签名改为 `pub(crate) async fn build(source: Arc<GenericSource<DB>>, origins: Vec<LowerName>, config: LazyZoneConfig, source_health: Arc<SourceHealth>, default_authoritative: bool) -> anyhow::Result<Self>`；`install_lazy` 里 `LazyZoneHandler::new(origin.clone(), self.source.clone(), …)` 由 `Arc<GenericSource<DB>>` 自动强制转换为 `Arc<dyn ZoneSource>`。

原 `impl AuthorityHandler for SqlAuthority` 与 `impl CachePurge for SqlAuthority` 一并改为 `impl<DB: SqlBackend> AuthorityHandler for Inner<DB>` / `impl<DB: SqlBackend> CachePurge for Inner<DB>`；wrapper 的对应 impl 在 Step 3 新增。

`refresh_metadata`、`refresh`、`apply_metadata_round`、`build_snapshot`、`refresh_round` 全部改为 `impl<DB: SqlBackend> Inner<DB>` 内的 `conn: &mut DB::Connection`；`source.metadata_on`/`snapshot_on` 已是泛型。

- [ ] **Step 2: `refresh.rs` 泛型化探测循环**

`refresh.rs` 顶部改为：

```rust
use crate::backend::{Probe, SqlBackend};
use sqlx::Connection;
```

（去掉 `SqliteConnection`；`POLL_TIMEOUT` 等常量保留。）`spawn_refresh` 的专用连接与探测改为：

```rust
pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
    let weak = Arc::downgrade(self);
    tokio::spawn(async move {
        let Some(options) = weak
            .upgrade()
            .map(|authority| authority.source.options().clone())
        else {
            return;
        };
        loop {
            let mut probe: Option<Probe> = None;
            match <DB::Connection as Connection>::connect_with(&options).await {
                Ok(mut conn) => loop {
                    let read = tokio::time::timeout(POLL_TIMEOUT, DB::probe(&mut conn)).await;
                    let mut redial = false;
                    match read {
                        Err(_) => {
                            if let Some(authority) = weak.upgrade() {
                                authority.mark_source_down();
                            }
                            warn!("change probe timed out");
                            redial = true;
                        }
                        Ok(Ok(value)) => {
                            let Some(authority) = weak.upgrade() else {
                                return;
                            };
                            *authority
                                .last_poll
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(Instant::now());
                            if Some(&value) != probe.as_ref() || authority.retry_due() {
                                match authority.refresh_round(&mut conn).await {
                                    Ok(()) => probe = Some(value),
                                    Err(failure) => redial = failure.connection_lost,
                                }
                            } else {
                                authority.mark_source_up();
                            }
                        }
                        Ok(Err(error)) => {
                            if let Some(authority) = weak.upgrade() {
                                authority.mark_source_down();
                            }
                            warn!(error = %error, "change probe failed");
                            redial = true;
                        }
                    }
                    if redial {
                        break;
                    }
                    tokio::time::sleep(interval).await;
                    if weak.upgrade().is_none() {
                        return;
                    }
                },
                Err(error) => {
                    if let Some(authority) = weak.upgrade() {
                        authority.mark_source_down();
                    }
                    warn!(error = %error, "metadata connection failed");
                }
            }
            tokio::time::sleep(interval).await;
            if weak.upgrade().is_none() {
                return;
            }
        }
    })
}
```

注释里的 `PRAGMA data_version` 改为“变更探测”，不改变行为。

- [ ] **Step 3: 加公开 wrapper 并代理**

```rust
pub struct SqlAuthority {
    inner: AuthorityInner,
}

enum AuthorityInner {
    Sqlite(Arc<Inner<sqlx::Sqlite>>),
}

macro_rules! inner {
    ($self:expr) => {
        match &$self.inner {
            AuthorityInner::Sqlite(inner) => inner,
        }
    };
}

impl SqlAuthority {
    pub async fn build(
        source: Arc<SqlZoneSource>,
        origins: Vec<LowerName>,
        config: LazyZoneConfig,
        source_health: Arc<SourceHealth>,
        default_authoritative: bool,
    ) -> anyhow::Result<Self> {
        let inner = source.sqlite().expect("the source was built for SQLite");
        Ok(Self {
            inner: AuthorityInner::Sqlite(Arc::new(
                Inner::<sqlx::Sqlite>::build(
                    Arc::clone(inner),
                    origins,
                    config,
                    source_health,
                    default_authoritative,
                )
                .await?,
            )),
        })
    }

    pub fn snapshot(&self) -> SqlSnapshot {
        inner!(self).snapshot()
    }

    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        inner!(self).spawn_refresh(interval)
    }

    /// The SQLite-only refresh helper used by the SQLite suites.
    pub async fn refresh_metadata_sqlite(
        &self,
        conn: &mut SqliteConnection,
    ) -> anyhow::Result<()> {
        match &self.inner {
            AuthorityInner::Sqlite(inner) => inner.refresh_metadata(conn).await,
        }
    }
}

#[async_trait]
impl AuthorityHandler for SqlAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        inner!(self)
            .lookup(name, record_type, request_info, options)
            .await
    }

    fn is_authoritative(&self) -> bool {
        inner!(self).is_authoritative()
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        inner!(self).is_authoritative_for(name)
    }
}

impl CachePurge for SqlAuthority {
    fn clear_all(&self) {
        inner!(self).clear_all();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        inner!(self).clear_name(name, record_types);
    }
}
```

- [ ] **Step 4: 测试改名**

```bash
perl -pi -e 's/\.refresh_metadata\(/.refresh_metadata_sqlite(/g' \
  crates/doggy-dns-sql/tests/sql_authority_test.rs
```

- [ ] **Step 5: 运行**

Run: `cargo test -p doggy-dns-sql`
Expected: 全绿；`src/plugins.rs` 的 `SqlAuthority::build(source, …)` 与 `authority.spawn_refresh(…)` 签名不变。

- [ ] **Step 6: 提交**

```bash
git add crates/doggy-dns-sql/src/authority/mod.rs crates/doggy-dns-sql/src/authority/refresh.rs \
  crates/doggy-dns-sql/tests/sql_authority_test.rs
git commit -m "refactor(sql): dispatch the authority over a backend-typed inner"
```

---

### Task 5: PR A 门禁与交付

**Files:** 无新增；确认 PR A 不改变 SQLite 行为。

- [ ] **Step 1: 全量门禁**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```

Expected: 全绿。若本地 clippy 比 CI 新导致既有告警，先确认 `git stash` 后在 `main` 上同样失败（环境漂移，与本变更无关）。

- [ ] **Step 2: 确认公开行为未变**

```bash
git diff --stat main...HEAD -- crates/doggy-dns-sql/schema.sql docs/configuration.md
```

Expected: 空输出（PR A 不动 schema 与用户文档）。

- [ ] **Step 3: 提交（如有 fmt/clippy 修正）并创建 PR A**

```bash
git push -u origin <branch>
gh pr create --title "refactor(sql): backend-typed read layer for multi-DB support" \
  --body "Prerequisite for PostgreSQL/MySQL: generic read layer, QueryBuilder, opaque source/authority wrappers. SQLite behavior and schema unchanged."
```

---

### Task 6: PostgreSQL 后端选项、manifest 探测与校验

**Files:**
- Modify: `crates/doggy-dns-sql/src/backend.rs`
- Modify: `crates/doggy-dns-sql/src/authority/mod.rs`（`configured_names`）
- Modify: `crates/doggy-dns-sql/src/authority/refresh.rs`（探测调用）
- Modify: `crates/doggy-dns-sql/Cargo.toml`
- Modify: `crates/doggy-dns-basic/src/validate.rs`
- Test: `crates/doggy-dns-sql/tests/backend_test.rs`、`crates/doggy-dns-basic/tests/config_test.rs`

**Interfaces:**
- Consumes: Task 1 的 `SqlBackend`；Task 4 的 `Inner<DB>`。
- Produces: `Backend::{Sqlite, Postgres}`；`Backend::from_url` 接受 `postgres://`/`postgresql://`。
- Produces: `Probe::Manifest(Vec<ManifestEntry>)`、`ManifestEntry { name, serial, authoritative, load_mode }`、`manifest<DB: Database>(conn, configured: &[String]) -> Result<Vec<ManifestEntry>>`。
- Produces: `SqlBackend::probe(conn, configured: &[String])`（SQLite 忽略该参数）。
- Produces: `Inner<DB>.configured_names: Vec<String>`。

- [ ] **Step 1: 写失败测试**

`tests/backend_test.rs` 增加：

```rust
#[test]
fn postgres_schemes_select_the_postgres_backend() {
    assert_eq!(
        Backend::from_url("postgres://user:pw@host:5432/db").expect("postgres"),
        Backend::Postgres
    );
    assert_eq!(
        Backend::from_url("postgresql://host/db").expect("postgresql"),
        Backend::Postgres
    );
}
```

`config_test.rs` 把 `sql_database_url_must_be_sqlite_or_a_path` 的用例改为：

```rust
for good in [
    "sqlite:///tmp/zones.db",
    "sqlite:/tmp/zones.db",
    "/tmp/zones.db",
    "postgres://user:pw@host/db",
    "postgresql://host/db",
] {
    // 复用现有模板，断言 validate_config 通过
}

for bad in ["sqlite://", "sqlite:", "mongodb://host/db"] {
    // 断言 validate_config 返回 Err
}
```

- [ ] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-sql --test backend_test`；`cargo test -p doggy-dns-basic --test config_test sql_database_url`
Expected: postgres 用例失败（仍被当作裸路径/被拒绝）。

- [ ] **Step 3: 扩展 `backend.rs`**

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("sqlite:") {
            return Ok(Self::Sqlite);
        }
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            return Ok(Self::Postgres);
        }
        anyhow::ensure!(
            !url.contains("://"),
            "database_url must be a sqlite: URL, a file path, or a postgres:// URL"
        );
        Ok(Self::Sqlite)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestEntry {
    pub(crate) name: String,
    pub(crate) serial: i64,
    pub(crate) authoritative: i64,
    pub(crate) load_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    SqliteVersion(i64),
    Manifest(Vec<ManifestEntry>),
}

pub(crate) async fn manifest<DB: Database>(
    conn: &mut DB::Connection,
    configured: &[String],
) -> Result<Vec<ManifestEntry>> {
    let mut query = QueryBuilder::<DB>::new(
        "SELECT name, soa_serial, authoritative, load_mode FROM zones WHERE name IN (",
    );
    {
        let mut separated = query.separated(", ");
        for name in configured {
            separated.push_bind(name);
        }
    }
    query.push(") ORDER BY name");
    let rows = query.build().fetch_all(&mut *conn).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ManifestEntry {
            name: row.try_get("name")?,
            serial: row.try_get("soa_serial")?,
            authoritative: row.try_get("authoritative")?,
            load_mode: row.try_get("load_mode")?,
        });
    }
    Ok(out)
}
```

`SqlBackend::probe` 改为 `async fn probe(conn: &mut Self::Connection, configured: &[String]) -> Result<Probe>`；SQLite 实现签名同步（`_configured`）。

导入：在 `backend.rs` 顶部补 `use sqlx::{QueryBuilder, Row};` 与
`use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};`。

PostgreSQL 实现：

```rust
impl SqlBackend for sqlx::Postgres {

    fn connect_options(
        url: &str,
        query_timeout: Duration,
    ) -> Result<<Self::Connection as Connection>::Options> {
        let statement_timeout =
            i64::try_from(query_timeout.as_millis()).unwrap_or(i64::MAX).to_string();
        Ok(PgConnectOptions::from_str(url)?
            .ssl_mode(PgSslMode::Disable)
            .options([
                ("default_transaction_read_only", "on".to_string()),
                ("default_transaction_isolation", "repeatable read".to_string()),
                ("statement_timeout", statement_timeout),
            ]))
    }

    fn pool_options(_query_timeout: Duration) -> PoolOptions<Self> {
        PgPoolOptions::new()
    }

    async fn probe(conn: &mut Self::Connection, configured: &[String]) -> Result<Probe> {
        Ok(Probe::Manifest(manifest(conn, configured).await?))
    }
}
```

`Cargo.toml`：

```toml
sqlx = { version = "0.8", default-features = false, features = [
    "runtime-tokio",
    "sqlite",
    "postgres",
] }
```

- [ ] **Step 4: 在 source/authority wrapper 中加入 PostgreSQL 分派**

`source.rs`：

```rust
enum SourceInner {
    Sqlite(Arc<GenericSource<sqlx::Sqlite>>),
    Postgres(Arc<GenericSource<sqlx::Postgres>>),
}
```

`connect` 的 `match Backend::from_url(url)?` 增加：

```rust
Backend::Postgres => Ok(Self {
    inner: SourceInner::Postgres(Arc::new(GenericSource::<sqlx::Postgres>::connect(
        url,
        max_connections,
        config,
    )?)),
}),
```

`backend()`、`metadata()`、`snapshot()`、`ZoneSource::lookup` 各加：

```rust
SourceInner::Postgres(_) => Backend::Postgres,
SourceInner::Postgres(inner) => inner.metadata(origin).await,
SourceInner::Postgres(inner) => inner.snapshot(origin).await,
SourceInner::Postgres(inner) => {
    ZoneSource::lookup(inner.as_ref(), origin, name, record_type).await
}
```

`sqlite_options` 改为：

```rust
match &self.inner {
    SourceInner::Sqlite(inner) => Some(inner.options()),
    _ => None,
}
```

`SqlAuthority::refresh_metadata_sqlite` 的 match 也补上兜底（新增 Postgres variant 后不再穷尽）：

```rust
match &self.inner {
    AuthorityInner::Sqlite(inner) => inner.refresh_metadata(conn).await,
    _ => anyhow::bail!("not a sqlite authority"),
}
```

再加访问器：

```rust
pub(crate) fn postgres(&self) -> Option<&Arc<GenericSource<sqlx::Postgres>>> {
    match &self.inner {
        SourceInner::Postgres(inner) => Some(inner),
        _ => None,
    }
}
```

`authority/mod.rs`：

```rust
use crate::backend::Backend;

enum AuthorityInner {
    Sqlite(Arc<Inner<sqlx::Sqlite>>),
    Postgres(Arc<Inner<sqlx::Postgres>>),
}

macro_rules! inner {
    ($self:expr) => {
        match &$self.inner {
            AuthorityInner::Sqlite(inner) => inner,
            AuthorityInner::Postgres(inner) => inner,
        }
    };
}
```

`build` 改为按 backend 分派：

```rust
pub async fn build(
    source: Arc<SqlZoneSource>,
    origins: Vec<LowerName>,
    config: LazyZoneConfig,
    source_health: Arc<SourceHealth>,
    default_authoritative: bool,
) -> anyhow::Result<Self> {
    match source.backend() {
        Backend::Sqlite => {
            let inner = source.sqlite().expect("sqlite source");
            Ok(Self {
                inner: AuthorityInner::Sqlite(Arc::new(
                    Inner::<sqlx::Sqlite>::build(
                        Arc::clone(inner),
                        origins,
                        config,
                        source_health,
                        default_authoritative,
                    )
                    .await?,
                )),
            })
        }
        Backend::Postgres => {
            let inner = source.postgres().expect("postgres source");
            Ok(Self {
                inner: AuthorityInner::Postgres(Arc::new(
                    Inner::<sqlx::Postgres>::build(
                        Arc::clone(inner),
                        origins,
                        config,
                        source_health,
                        default_authoritative,
                    )
                    .await?,
                )),
            })
        }
    }
}
```

- [ ] **Step 5: 给 `Inner<DB>` 加 `configured_names` 并传入探测**

`authority/mod.rs`：

```rust
pub(crate) struct Inner<DB: SqlBackend> {
    // …
    configured_names: Vec<String>,
}

// build()
let configured_names = origins.iter().map(ToString::to_string).collect();
let mut authority = Self { /* … */ configured_names, /* … */ };
```

`refresh.rs` 的探测调用改成：

```rust
let probe_names = match weak.upgrade() {
    Some(authority) => authority.configured_names.clone(),
    None => return,
};
let read = tokio::time::timeout(POLL_TIMEOUT, DB::probe(&mut conn, &probe_names)).await;
```

先取名字再 await，避免把 `Arc` 跨探测持有 30 s；探测成功后仍按现有代码重新 `weak.upgrade()` 再标 `last_poll`。

- [ ] **Step 6: 放行 `postgres://` 校验**

`validate.rs` SQL 分支：

```rust
if let Some(rest) = url
    .strip_prefix("sqlite://")
    .or_else(|| url.strip_prefix("sqlite:"))
{
    anyhow::ensure!(
        !rest.trim().is_empty(),
        "{label}.database_url has no path after the sqlite: scheme"
    );
} else if let Some(rest) = url
    .strip_prefix("postgres://")
    .or_else(|| url.strip_prefix("postgresql://"))
{
    anyhow::ensure!(
        !rest.trim().is_empty(),
        "{label}.database_url has no connection string after the postgres scheme"
    );
} else {
    anyhow::ensure!(
        !url.contains("://"),
        "{label}.database_url must be a sqlite: URL, a file path, or a postgres:// URL"
    );
}
```

- [ ] **Step 7: 运行**

Run:
```bash
cargo test -p doggy-dns-sql --test backend_test
cargo test -p doggy-dns-basic --test config_test sql_database_url
cargo test -p doggy-dns-sql
```
Expected: 全绿。

- [ ] **Step 8: 提交**

```bash
git add crates/doggy-dns-sql/src/backend.rs crates/doggy-dns-sql/src/authority/mod.rs \
  crates/doggy-dns-sql/src/authority/refresh.rs crates/doggy-dns-sql/Cargo.toml \
  crates/doggy-dns-basic/src/validate.rs crates/doggy-dns-basic/tests/config_test.rs \
  crates/doggy-dns-sql/tests/backend_test.rs
git commit -m "feat(sql): add the PostgreSQL backend, manifest probe and DSN validation"
```

---

### Task 7: PostgreSQL schema 与后端测试 harness

**Files:**
- Create: `crates/doggy-dns-sql/schema.postgres.sql`
- Create: `crates/doggy-dns-sql/tests/common/backend.rs`
- Modify: `crates/doggy-dns-sql/tests/common/mod.rs`（`pub mod backend;`）
- Create: `crates/doggy-dns-sql/tests/sql_multi_backend_test.rs`

**Interfaces:**
- Produces: `BackendDb::postgres() -> Option<BackendDb>`（读 `DOGGY_TEST_PG_URL`；未设置返回 `None`）。
- Produces: `BackendDb::url()`、`writer() -> Writer`、`insert_zone(&mut Writer, zone, serial) -> i64`、`insert_name(&mut Writer, zone_id, name, cut)`、`insert_a(&mut Writer, zone_id, name, Ipv4Addr)`。
- Produces: `pub enum Writer { Postgres(PgConnection) }`（Task 8 加 MySQL）。

- [ ] **Step 1: 写 PostgreSQL schema**

`crates/doggy-dns-sql/schema.postgres.sql`：

```sql
CREATE TABLE zones (
    id              BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE
                    CHECK (name = lower(name) AND right(name, 1) = '.'),
    authoritative   BIGINT NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
    load_mode       TEXT NOT NULL DEFAULT 'lazy'
                    CHECK (load_mode IN ('lazy', 'snapshot')),
    soa_mname       TEXT NOT NULL,
    soa_rname       TEXT NOT NULL,
    soa_serial      BIGINT NOT NULL
                    CHECK (soa_serial BETWEEN 0 AND 4294967295),
    soa_refresh     BIGINT NOT NULL,
    soa_retry       BIGINT NOT NULL,
    soa_expire      BIGINT NOT NULL,
    soa_minimum     BIGINT NOT NULL,
    soa_ttl         BIGINT NOT NULL
);

CREATE TABLE names (
    zone_id     BIGINT NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    is_cut      BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, name)
);

CREATE INDEX names_cuts ON names(zone_id) WHERE is_cut = 1;
CREATE INDEX names_name ON names(name);

CREATE TABLE rrsets (
    id          BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    zone_id     BIGINT NOT NULL REFERENCES zones(id) ON DELETE CASCADE,
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    record_type BIGINT NOT NULL,
    ttl         BIGINT NOT NULL,
    UNIQUE (zone_id, name, record_type)
);

CREATE INDEX rrsets_type_check ON rrsets(zone_id, record_type);
CREATE INDEX rrsets_name ON rrsets(name);

CREATE TABLE records (
    rrset_id     BIGINT NOT NULL REFERENCES rrsets(id) ON DELETE CASCADE,
    ordinal      BIGINT NOT NULL,
    rdata        BYTEA NOT NULL,
    PRIMARY KEY (rrset_id, ordinal)
);
```

- [ ] **Step 2: 写 harness**

`tests/common/backend.rs`：

```rust
//! Backend-parameterized test databases. Each test gets its own PostgreSQL
//! schema; the service container is disposable, so cleanup is optional.

use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{RData, RecordType};
use sqlx::postgres::PgConnection;
use sqlx::{Connection, Executor};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

pub enum Writer {
    Postgres(PgConnection),
}

impl Writer {
    /// Run one literal statement on the writer's backend.
    pub async fn execute(&mut self, sql: &str) -> Result<u64, sqlx::Error> {
        match self {
            Writer::Postgres(conn) => sqlx::query(sql)
                .execute(&mut *conn)
                .await
                .map(|result| result.rows_affected()),
        }
    }
}

pub struct BackendDb {
    admin_url: String,
    namespace: String,
    url: String,
}

impl BackendDb {
    pub async fn postgres() -> Option<Self> {
        let admin_url = std::env::var("DOGGY_TEST_PG_URL").ok()?;
        let namespace = format!(
            "doggy_test_{}_{}",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = PgConnection::connect(&admin_url)
            .await
            .expect("postgres admin");
        sqlx::query(&format!("CREATE SCHEMA {namespace}"))
            .execute(&mut admin)
            .await
            .expect("create schema");
        sqlx::query(&format!("SET search_path TO {namespace}"))
            .execute(&mut admin)
            .await
            .expect("search_path");
        apply_schema(&mut admin, include_str!("../../schema.postgres.sql")).await;
        admin.close().await.expect("close admin");
        let url = with_search_path(&admin_url, &namespace);
        Some(Self {
            admin_url,
            namespace,
            url,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn writer(&self) -> Writer {
        Writer::Postgres(PgConnection::connect(&self.url).await.expect("writer"))
    }

    pub async fn insert_zone(&self, conn: &mut Writer, zone: &str, serial: i64) -> i64 {
        let Writer::Postgres(conn) = conn;
        sqlx::query_scalar(
            "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
             soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
             VALUES ($1, $2, $3, $4, 3600, 600, 86400, 60, 60) RETURNING id",
        )
        .bind(zone)
        .bind(format!("ns1.{zone}"))
        .bind(format!("admin.{zone}"))
        .bind(serial)
        .fetch_one(&mut *conn)
        .await
        .expect("insert zone")
    }

    pub async fn insert_name(&self, conn: &mut Writer, zone_id: i64, name: &str, cut: bool) {
        let Writer::Postgres(conn) = conn;
        sqlx::query("INSERT INTO names (zone_id, name, is_cut) VALUES ($1, $2, $3)")
            .bind(zone_id)
            .bind(name)
            .bind(i64::from(cut))
            .execute(&mut *conn)
            .await
            .expect("insert name");
    }

    pub async fn insert_a(&self, conn: &mut Writer, zone_id: i64, name: &str, ip: Ipv4Addr) {
        let Writer::Postgres(conn) = conn;
        let rrset_id: i64 = sqlx::query_scalar(
            "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
             VALUES ($1, $2, $3, 60) RETURNING id",
        )
        .bind(zone_id)
        .bind(name)
        .bind(i64::from(u16::from(RecordType::A)))
        .fetch_one(&mut *conn)
        .await
        .expect("insert rrset");
        let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode a");
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES ($1, 0, $2)")
            .bind(rrset_id)
            .bind(rdata)
            .execute(&mut *conn)
            .await
            .expect("insert record");
    }

    /// `admin_url`/`namespace` are kept so a later test can drop the schema.
    #[allow(dead_code)]
    pub async fn cleanup(&self) {
        if let Ok(mut admin) = PgConnection::connect(&self.admin_url).await {
            let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.namespace))
                .execute(&mut admin)
                .await;
        }
    }
}

fn with_search_path(url: &str, schema: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}options[search_path]={schema}")
}

async fn apply_schema(admin: &mut PgConnection, schema_sql: &str) {
    let statements = schema_sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for statement in statements.split(';') {
        let statement = statement.trim();
        if !statement.is_empty() {
            admin.execute(statement).await.expect("schema");
        }
    }
}
```

`tests/common/mod.rs` 顶部加：

```rust
pub mod backend;
```

- [ ] **Step 3: 写 schema 与应答契约测试**

`tests/sql_multi_backend_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

mod common;
use common::backend::BackendDb;
use common::*;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
use doggy_dns_sql::ZoneSource;
use hickory_proto::rr::RecordType;
use std::net::Ipv4Addr;

macro_rules! contract_tests {
    ($module:ident, $ctor:ident) => {
        mod $module {
            use super::*;

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn schema_rejects_non_canonical_names() {
                let Some(db) = BackendDb::$ctor().await else { return; };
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
                assert!(!error.to_string().is_empty());
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn a_zone_serves_an_exact_answer() {
                let Some(db) = BackendDb::$ctor().await else { return; };
                let mut conn = db.writer().await;
                let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
                db.insert_name(&mut conn, zone_id, "www.example.com.", false).await;
                db.insert_a(&mut conn, zone_id, "www.example.com.", Ipv4Addr::new(192, 0, 2, 1))
                    .await;
                drop(conn);

                let source = SqlZoneSource::connect(db.url(), 2, SqlSourceConfig::default())
                    .expect("connect");
                let result = source
                    .lookup(&lower("example.com."), &lower("www.example.com."), RecordType::A)
                    .await
                    .expect("lookup");
                assert_eq!(result.serial, 1);
                match result.response {
                    AuthorityResponse::Answer { answers, .. } => {
                        assert_eq!(answers.len(), 1);
                    }
                    other => panic!("expected an answer, got {other:?}"),
                }
            }

            #[tokio::test]
            #[ignore = "needs the backend service container"]
            async fn the_serial_upper_bound_is_accepted_and_decoded() {
                let Some(db) = BackendDb::$ctor().await else { return; };
                let mut conn = db.writer().await;
                db.insert_zone(&mut conn, "example.com.", i64::from(u32::MAX)).await;
                drop(conn);

                let source = SqlZoneSource::connect(db.url(), 2, SqlSourceConfig::default())
                    .expect("connect");
                let metadata = source
                    .metadata(&lower("example.com."))
                    .await
                    .expect("metadata")
                    .expect("zone");
                assert_eq!(metadata.serial(), u32::MAX);
            }
        }
    };
}

contract_tests!(postgres, postgres);
```

- [ ] **Step 4: 运行**

无容器时：

```bash
cargo test -p doggy-dns-sql --test sql_multi_backend_test
```
Expected: 3 ignored（默认不跑）。

有容器时（本地 Podman 或 CI）：

```bash
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
  cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored
```
Expected: 3 passed。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-sql/schema.postgres.sql \
  crates/doggy-dns-sql/tests/common/backend.rs crates/doggy-dns-sql/tests/common/mod.rs \
  crates/doggy-dns-sql/tests/sql_multi_backend_test.rs
git commit -m "test(sql): add the PostgreSQL schema and backend test harness"
```

---

### Task 8: MySQL 后端、schema 与 harness 扩展

**Files:**
- Modify: `crates/doggy-dns-sql/src/backend.rs`
- Create: `crates/doggy-dns-sql/schema.mysql.sql`
- Modify: `crates/doggy-dns-sql/tests/common/backend.rs`
- Modify: `crates/doggy-dns-sql/Cargo.toml`
- Modify: `crates/doggy-dns-basic/src/validate.rs`、`tests/config_test.rs`
- Test: `crates/doggy-dns-sql/tests/backend_test.rs`、`tests/sql_multi_backend_test.rs`

**Interfaces:**
- Produces: `Backend::{Sqlite, Postgres, MySql}`；`from_url` 接受 `mysql://`。
- Produces: `BackendDb::mysql() -> Option<BackendDb>`（读 `DOGGY_TEST_MYSQL_URL`，该 URL **不带** database 路径）。
- Produces: `Writer::MySql(MySqlConnection)`，且 `Writer::execute`/`insert_*` 按连字符后端分派。

- [ ] **Step 1: 写失败测试**

`tests/sql_multi_backend_test.rs` 末尾加：

```rust
contract_tests!(mysql, mysql);
```

`tests/backend_test.rs` 加：

```rust
#[test]
fn mysql_scheme_selects_the_mysql_backend() {
    assert_eq!(
        Backend::from_url("mysql://user:pw@host:3306/db").expect("mysql"),
        Backend::MySql
    );
}
```

`config_test.rs` 的 good 列表加 `"mysql://user:pw@host/db"`。

- [ ] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-sql --test backend_test`
Expected: 编译失败，`Backend::MySql` 不存在。

- [ ] **Step 3: 扩展 `backend.rs`**

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
    MySql,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("sqlite:") {
            return Ok(Self::Sqlite);
        }
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            return Ok(Self::Postgres);
        }
        if url.starts_with("mysql://") {
            return Ok(Self::MySql);
        }
        anyhow::ensure!(
            !url.contains("://"),
            "database_url must be a sqlite: URL, a file path, a postgres:// URL \
             or a mysql:// URL"
        );
        Ok(Self::Sqlite)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
        }
    }
}
```

MySQL 实现：

导入：`backend.rs` 顶部补
`use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlSslMode};`。

```rust
impl SqlBackend for sqlx::MySql {

    fn connect_options(
        url: &str,
        _query_timeout: Duration,
    ) -> Result<<Self::Connection as Connection>::Options> {
        Ok(MySqlConnectOptions::from_str(url)?.ssl_mode(MySqlSslMode::Disabled))
    }

    fn pool_options(query_timeout: Duration) -> PoolOptions<Self> {
        let execution_ms = query_timeout.as_millis();
        MySqlPoolOptions::new().after_connect(move |conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET SESSION TRANSACTION READ ONLY")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query(&format!("SET SESSION max_execution_time = {execution_ms}"))
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
    }

    async fn probe(conn: &mut Self::Connection, configured: &[String]) -> Result<Probe> {
        Ok(Probe::Manifest(manifest(conn, configured).await?))
    }
}
```

`Cargo.toml` features 追加 `"mysql"`：

```toml
sqlx = { version = "0.8", default-features = false, features = [
    "runtime-tokio",
    "sqlite",
    "postgres",
    "mysql",
] }
```

- [ ] **Step 4: 在 source/authority wrapper 中加入 MySQL 分派**

`source.rs`：

```rust
enum SourceInner {
    Sqlite(Arc<GenericSource<sqlx::Sqlite>>),
    Postgres(Arc<GenericSource<sqlx::Postgres>>),
    MySql(Arc<GenericSource<sqlx::MySql>>),
}
```

`connect` 增加：

```rust
Backend::MySql => Ok(Self {
    inner: SourceInner::MySql(Arc::new(GenericSource::<sqlx::MySql>::connect(
        url,
        max_connections,
        config,
    )?)),
}),
```

`backend()`、`metadata()`、`snapshot()`、`ZoneSource::lookup` 各加：

```rust
SourceInner::MySql(_) => Backend::MySql,
SourceInner::MySql(inner) => inner.metadata(origin).await,
SourceInner::MySql(inner) => inner.snapshot(origin).await,
SourceInner::MySql(inner) => {
    ZoneSource::lookup(inner.as_ref(), origin, name, record_type).await
}
```

再加访问器：

```rust
pub(crate) fn mysql(&self) -> Option<&Arc<GenericSource<sqlx::MySql>>> {
    match &self.inner {
        SourceInner::MySql(inner) => Some(inner),
        _ => None,
    }
}
```

`authority/mod.rs`：

```rust
enum AuthorityInner {
    Sqlite(Arc<Inner<sqlx::Sqlite>>),
    Postgres(Arc<Inner<sqlx::Postgres>>),
    MySql(Arc<Inner<sqlx::MySql>>),
}

macro_rules! inner {
    ($self:expr) => {
        match &$self.inner {
            AuthorityInner::Sqlite(inner) => inner,
            AuthorityInner::Postgres(inner) => inner,
            AuthorityInner::MySql(inner) => inner,
        }
    };
}
```

`build` 增加：

```rust
Backend::MySql => {
    let inner = source.mysql().expect("mysql source");
    Ok(Self {
        inner: AuthorityInner::MySql(Arc::new(
            Inner::<sqlx::MySql>::build(
                Arc::clone(inner),
                origins,
                config,
                source_health,
                default_authoritative,
            )
            .await?,
        )),
    })
}
```

- [ ] **Step 5: 写 MySQL schema**

`crates/doggy-dns-sql/schema.mysql.sql`：

```sql
CREATE TABLE zones (
    id              BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    name            VARCHAR(255) NOT NULL UNIQUE
                    CHECK (name = lower(name) AND right(name, 1) = '.'),
    authoritative   BIGINT NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
    load_mode       VARCHAR(16) NOT NULL DEFAULT 'lazy'
                    CHECK (load_mode IN ('lazy', 'snapshot')),
    soa_mname       VARCHAR(255) NOT NULL,
    soa_rname       VARCHAR(255) NOT NULL,
    soa_serial      BIGINT NOT NULL
                    CHECK (soa_serial BETWEEN 0 AND 4294967295),
    soa_refresh     BIGINT NOT NULL,
    soa_retry       BIGINT NOT NULL,
    soa_expire      BIGINT NOT NULL,
    soa_minimum     BIGINT NOT NULL,
    soa_ttl         BIGINT NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE names (
    zone_id     BIGINT NOT NULL,
    name        VARCHAR(255) NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    is_cut      BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, name),
    CONSTRAINT names_zone_fk FOREIGN KEY (zone_id) REFERENCES zones(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE INDEX names_cuts ON names(zone_id, is_cut);
CREATE INDEX names_name ON names(name);

CREATE TABLE rrsets (
    id          BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    zone_id     BIGINT NOT NULL,
    name        VARCHAR(255) NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    record_type BIGINT NOT NULL,
    ttl         BIGINT NOT NULL,
    UNIQUE (zone_id, name, record_type),
    CONSTRAINT rrsets_zone_fk FOREIGN KEY (zone_id) REFERENCES zones(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE INDEX rrsets_type_check ON rrsets(zone_id, record_type);
CREATE INDEX rrsets_name ON rrsets(name);

CREATE TABLE records (
    rrset_id     BIGINT NOT NULL,
    ordinal      BIGINT NOT NULL,
    rdata        MEDIUMBLOB NOT NULL,
    PRIMARY KEY (rrset_id, ordinal),
    CONSTRAINT records_rrset_fk FOREIGN KEY (rrset_id) REFERENCES rrsets(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
```

- [ ] **Step 6: 扩展 harness**

`tests/common/backend.rs` 顶部：

```rust
use sqlx::mysql::MySqlConnection;
```

新增类型与构造器：

```rust
#[derive(Clone, Copy)]
pub enum TestKind {
    Postgres,
    MySql,
}

pub struct BackendDb {
    kind: TestKind,
    admin_url: String,
    namespace: String,
    url: String,
}

impl BackendDb {
    pub async fn mysql() -> Option<Self> {
        let admin_url = std::env::var("DOGGY_TEST_MYSQL_URL").ok()?;
        let namespace = format!(
            "doggy_test_{}_{}",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = MySqlConnection::connect(&admin_url)
            .await
            .expect("mysql admin");
        sqlx::query(&format!("CREATE DATABASE `{namespace}`"))
            .execute(&mut admin)
            .await
            .expect("create database");
        let url = format!("{}/{}", admin_url.trim_end_matches('/'), namespace);
        let mut conn = MySqlConnection::connect(&url)
            .await
            .expect("mysql schema connection");
        apply_schema_mysql(&mut conn, include_str!("../../schema.mysql.sql")).await;
        conn.close().await.expect("close");
        admin.close().await.expect("close admin");
        Some(Self {
            kind: TestKind::MySql,
            admin_url,
            namespace,
            url,
        })
    }
}
```

`postgres()` 构造体加 `kind: TestKind::Postgres,`；`writer()` 改为按 kind 分派：

```rust
pub async fn writer(&self) -> Writer {
    match self.kind {
        TestKind::Postgres => {
            Writer::Postgres(PgConnection::connect(&self.url).await.expect("writer"))
        }
        TestKind::MySql => {
            Writer::MySql(MySqlConnection::connect(&self.url).await.expect("writer"))
        }
    }
}
```

`Writer` 增加 variant 与分派：

```rust
pub enum Writer {
    Postgres(PgConnection),
    MySql(MySqlConnection),
}

impl Writer {
    pub async fn execute(&mut self, sql: &str) -> Result<u64, sqlx::Error> {
        match self {
            Writer::Postgres(conn) => sqlx::query(sql)
                .execute(&mut *conn)
                .await
                .map(|result| result.rows_affected()),
            Writer::MySql(conn) => sqlx::query(sql)
                .execute(&mut *conn)
                .await
                .map(|result| result.rows_affected()),
        }
    }
}
```

`insert_zone`/`insert_name`/`insert_a` 改成两臂 `match conn { … }`；PG 臂保留原 SQL，MySQL 臂：

```rust
Writer::MySql(conn) => {
    let result = sqlx::query(
        "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
         soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
         VALUES (?, ?, ?, ?, 3600, 600, 86400, 60, 60)",
    )
    .bind(zone)
    .bind(format!("ns1.{zone}"))
    .bind(format!("admin.{zone}"))
    .bind(serial)
    .execute(&mut *conn)
    .await
    .expect("insert zone");
    i64::try_from(result.last_insert_id()).expect("zone id")
}
```

```rust
Writer::MySql(conn) => {
    sqlx::query("INSERT INTO names (zone_id, name, is_cut) VALUES (?, ?, ?)")
        .bind(zone_id)
        .bind(name)
        .bind(i64::from(cut))
        .execute(&mut *conn)
        .await
        .expect("insert name");
}
```

```rust
Writer::MySql(conn) => {
    let result = sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?, ?, ?, 60)",
    )
    .bind(zone_id)
    .bind(name)
    .bind(i64::from(u16::from(RecordType::A)))
    .execute(&mut *conn)
    .await
    .expect("insert rrset");
    let rrset_id = i64::try_from(result.last_insert_id()).expect("rrset id");
    let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode a");
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, 0, ?)")
        .bind(rrset_id)
        .bind(rdata)
        .execute(&mut *conn)
        .await
        .expect("insert record");
}
```

Schema 应用与清理：

```rust
async fn apply_schema_mysql(conn: &mut MySqlConnection, schema_sql: &str) {
    for statement in schema_statements(schema_sql) {
        sqlx::query(&statement).execute(&mut *conn).await.expect("schema");
    }
}

fn schema_statements(schema_sql: &str) -> Vec<String> {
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
```

`cleanup` 改为：

```rust
pub async fn cleanup(&self) {
    match self.kind {
        TestKind::Postgres => {
            if let Ok(mut admin) = PgConnection::connect(&self.admin_url).await {
                let _ = sqlx::query(&format!(
                    "DROP SCHEMA IF EXISTS {} CASCADE",
                    self.namespace
                ))
                .execute(&mut admin)
                .await;
            }
        }
        TestKind::MySql => {
            if let Ok(mut admin) = MySqlConnection::connect(&self.admin_url).await {
                let _ = sqlx::query(&format!("DROP DATABASE `{}`", self.namespace))
                    .execute(&mut admin)
                    .await;
            }
        }
    }
}
```

- [ ] **Step 7: 放行 `mysql://` 校验**

`validate.rs` 在 postgres 分支后加：

```rust
} else if let Some(rest) = url.strip_prefix("mysql://") {
    anyhow::ensure!(
        !rest.trim().is_empty(),
        "{label}.database_url has no connection string after the mysql scheme"
    );
} else {
    anyhow::ensure!(
        !url.contains("://"),
        "{label}.database_url must be a sqlite: URL, a file path, a postgres:// URL \
         or a mysql:// URL"
    );
}
```

- [ ] **Step 8: 运行**

```bash
cargo test -p doggy-dns-sql --test backend_test
cargo test -p doggy-dns-basic --test config_test sql_database_url
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
  cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored
```
Expected: 编译通过；有容器时 PG 3 个、MySQL 3 个用例通过。

- [ ] **Step 9: 提交**

```bash
git add crates/doggy-dns-sql/src/backend.rs crates/doggy-dns-sql/schema.mysql.sql \
  crates/doggy-dns-sql/tests/common/backend.rs crates/doggy-dns-sql/tests/backend_test.rs \
  crates/doggy-dns-sql/tests/sql_multi_backend_test.rs crates/doggy-dns-sql/Cargo.toml \
  crates/doggy-dns-basic/src/validate.rs crates/doggy-dns-basic/tests/config_test.rs
git commit -m "feat(sql): add the MySQL backend and schema"
```

---

### Task 9: 多后端功能套件（快照重建、manifest 轮询、overlay、删除）

**Files:**
- Modify: `crates/doggy-dns-sql/src/authority/mod.rs`（两个测试辅助方法）
- Modify: `crates/doggy-dns-sql/tests/common/backend.rs`
- Test: `crates/doggy-dns-sql/tests/sql_multi_backend_test.rs`

**Interfaces:**
- Produces: `SqlAuthority::refresh_metadata_postgres(&mut PgConnection)`、`refresh_metadata_mysql(&mut MySqlConnection)`。
- Produces: `BackendDb::{set_serial, set_load_mode, set_authoritative, update_a, delete_zone, refresh_metadata}`。
- Consumes: Task 7/8 的 harness 与 schema。

- [ ] **Step 1: 加按后端的刷新辅助**

`authority/mod.rs`（与 `refresh_metadata_sqlite` 并列）：

```rust
pub async fn refresh_metadata_postgres(
    &self,
    conn: &mut sqlx::postgres::PgConnection,
) -> anyhow::Result<()> {
    match &self.inner {
        AuthorityInner::Postgres(inner) => inner.refresh_metadata(conn).await,
        _ => anyhow::bail!("not a postgres authority"),
    }
}

pub async fn refresh_metadata_mysql(
    &self,
    conn: &mut sqlx::mysql::MySqlConnection,
) -> anyhow::Result<()> {
    match &self.inner {
        AuthorityInner::MySql(inner) => inner.refresh_metadata(conn).await,
        _ => anyhow::bail!("not a mysql authority"),
    }
}
```

- [ ] **Step 2: 扩展 harness 写入辅助**

`tests/common/backend.rs`：

```rust
impl BackendDb {
    pub async fn set_serial(&self, conn: &mut Writer, zone: &str, serial: i64) {
        match conn {
            Writer::Postgres(conn) => {
                sqlx::query("UPDATE zones SET soa_serial = $1 WHERE name = $2")
                    .bind(serial)
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set serial");
            }
            Writer::MySql(conn) => {
                sqlx::query("UPDATE zones SET soa_serial = ? WHERE name = ?")
                    .bind(serial)
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set serial");
            }
        }
    }

    pub async fn set_load_mode(&self, conn: &mut Writer, zone: &str, mode: &str) {
        match conn {
            Writer::Postgres(conn) => {
                sqlx::query("UPDATE zones SET load_mode = $1 WHERE name = $2")
                    .bind(mode)
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set load mode");
            }
            Writer::MySql(conn) => {
                sqlx::query("UPDATE zones SET load_mode = ? WHERE name = ?")
                    .bind(mode)
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set load mode");
            }
        }
    }

    pub async fn set_authoritative(&self, conn: &mut Writer, zone: &str, authoritative: bool) {
        match conn {
            Writer::Postgres(conn) => {
                sqlx::query("UPDATE zones SET authoritative = $1 WHERE name = $2")
                    .bind(i64::from(authoritative))
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set authoritative");
            }
            Writer::MySql(conn) => {
                sqlx::query("UPDATE zones SET authoritative = ? WHERE name = ?")
                    .bind(i64::from(authoritative))
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("set authoritative");
            }
        }
    }

    pub async fn update_a(&self, conn: &mut Writer, name: &str, ip: Ipv4Addr) {
        let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode a");
        match conn {
            Writer::Postgres(conn) => {
                sqlx::query(
                    "UPDATE records SET rdata = $1 WHERE rrset_id IN \
                     (SELECT id FROM rrsets WHERE name = $2 AND record_type = $3)",
                )
                .bind(rdata)
                .bind(name)
                .bind(i64::from(u16::from(RecordType::A)))
                .execute(&mut *conn)
                .await
                .expect("update a");
            }
            Writer::MySql(conn) => {
                sqlx::query(
                    "UPDATE records SET rdata = ? WHERE rrset_id IN \
                     (SELECT id FROM rrsets WHERE name = ? AND record_type = ?)",
                )
                .bind(rdata)
                .bind(name)
                .bind(i64::from(u16::from(RecordType::A)))
                .execute(&mut *conn)
                .await
                .expect("update a");
            }
        }
    }

    pub async fn delete_zone(&self, conn: &mut Writer, zone: &str) {
        match conn {
            Writer::Postgres(conn) => {
                sqlx::query("DELETE FROM zones WHERE name = $1")
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("delete zone");
            }
            Writer::MySql(conn) => {
                sqlx::query("DELETE FROM zones WHERE name = ?")
                    .bind(zone)
                    .execute(&mut *conn)
                    .await
                    .expect("delete zone");
            }
        }
    }

    pub async fn refresh_metadata(
        &self,
        authority: &SqlAuthority,
        conn: &mut Writer,
    ) -> anyhow::Result<()> {
        match (self.kind, conn) {
            (TestKind::Postgres, Writer::Postgres(conn)) => {
                authority.refresh_metadata_postgres(conn).await
            }
            (TestKind::MySql, Writer::MySql(conn)) => {
                authority.refresh_metadata_mysql(conn).await
            }
            _ => unreachable!("the writer matches the test backend"),
        }
    }
}
```

顶部导入：

```rust
use doggy_dns_sql::authority::SqlAuthority;
```

- [ ] **Step 3: 加功能用例**

测试文件根部补两个 import（Task 7 的契约测试用不到，避免中间提交的 unused 告警）：

```rust
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_sql::authority::SqlAuthority;
```

把下面内容插到 `contract_tests!` 生成的 `mod $module` 内（每个后端各跑一遍）：

```rust
async fn build_authority(url: &str) -> std::sync::Arc<SqlAuthority> {
    use doggy_dns_sql::lazy::LazyZoneConfig;
    use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource};
    use doggy_dns_sql::SourceHealth;
    use std::sync::Arc;

    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, SqlSourceConfig::default()).expect("source"),
            ),
            vec![lower("example.com.")],
            LazyZoneConfig::default(),
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    )
}

async fn answer_ip(authority: &SqlAuthority, name: &str) -> Option<Ipv4Addr> {
    use hickory_proto::rr::RData;
    use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};

    match authority
        .lookup(&lower(name), RecordType::A, None, LookupOptions::default())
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

#[tokio::test]
#[ignore = "needs the backend service container"]
async fn a_snapshot_zone_rebuilds_on_a_serial_bump() {
    let Some(db) = BackendDb::$ctor().await else { return; };
    let mut conn = db.writer().await;
    let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
    db.set_load_mode(&mut conn, "example.com.", "snapshot").await;
    db.insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    db.insert_a(&mut conn, zone_id, "www.example.com.", Ipv4Addr::new(192, 0, 2, 1))
        .await;
    let authority = build_authority(db.url()).await;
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

    let Some(db) = BackendDb::$ctor().await else { return; };
    let mut conn = db.writer().await;
    let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
    db.set_load_mode(&mut conn, "example.com.", "snapshot").await;
    db.insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    db.insert_a(&mut conn, zone_id, "www.example.com.", Ipv4Addr::new(192, 0, 2, 1))
        .await;
    let authority = build_authority(db.url()).await;
    let _refresh_task = authority.spawn_refresh(Duration::from_millis(100));

    db.update_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 3))
        .await;
    db.set_serial(&mut conn, "example.com.", 2).await;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if answer_ip(&authority, "www.example.com.").await == Some(Ipv4Addr::new(192, 0, 2, 3)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the manifest poller did not pick up the serial bump"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The writer contract pins the other half: a data change with an unchanged
    // serial is not a change signal on PostgreSQL/MySQL.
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

    let Some(db) = BackendDb::$ctor().await else { return; };
    let mut conn = db.writer().await;
    let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
    db.insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    db.insert_a(&mut conn, zone_id, "www.example.com.", Ipv4Addr::new(192, 0, 2, 1))
        .await;
    let authority = build_authority(db.url()).await;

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
        )
        .await;
    assert!(matches!(flow, LookupControlFlow::Skip));
}

#[tokio::test]
#[ignore = "needs the backend service container"]
async fn a_deleted_zone_answers_servfail() {
    use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};

    let Some(db) = BackendDb::$ctor().await else { return; };
    let mut conn = db.writer().await;
    let zone_id = db.insert_zone(&mut conn, "example.com.", 1).await;
    db.insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    db.insert_a(&mut conn, zone_id, "www.example.com.", Ipv4Addr::new(192, 0, 2, 1))
        .await;
    let authority = build_authority(db.url()).await;

    db.delete_zone(&mut conn, "example.com.").await;
    db.refresh_metadata(&authority, &mut conn)
        .await
        .expect("refresh metadata");

    let flow = authority
        .lookup(
            &lower("www.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(flow, LookupControlFlow::Break(Err(_))));
}
```

- [ ] **Step 4: 运行**

```bash
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
  cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored --nocapture
```
Expected: 每个后端 7 passed（3 契约 + 4 功能）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-sql/src/authority/mod.rs \
  crates/doggy-dns-sql/tests/common/backend.rs \
  crates/doggy-dns-sql/tests/sql_multi_backend_test.rs
git commit -m "test(sql): cover snapshot rebuild, manifest polling, overlay and deletion"
```

---

### Task 10: CI service containers 与本地 compose

**Files:**
- Create: `.github/workflows/sql-backends-ci.yml`
- Create: `scripts/sql-backends-compose.yml`

- [ ] **Step 1: 写 workflow**

```yaml
name: SQL backends

# Live PostgreSQL/MySQL coverage. The multi-backend cases are #[ignore]d, so
# `cargo test --workspace` in rust.yml never needs a service container.

on:
  workflow_dispatch:
  push:
    branches: [main]
    paths:
      - 'crates/doggy-dns-sql/**'
      - 'crates/doggy-dns-basic/**'
      - 'Cargo.toml'
      - 'Cargo.lock'
      - '.github/workflows/sql-backends-ci.yml'
  pull_request:
    branches: [main]
    paths:
      - 'crates/doggy-dns-sql/**'
      - 'crates/doggy-dns-basic/**'
      - 'Cargo.toml'
      - 'Cargo.lock'
      - '.github/workflows/sql-backends-ci.yml'

env:
  CARGO_TERM_COLOR: always
  DOGGY_TEST_PG_URL: postgres://doggy:doggy@127.0.0.1:5432/doggy
  DOGGY_TEST_MYSQL_URL: mysql://root:doggy@127.0.0.1:3306

jobs:
  backends:
    name: PostgreSQL + MySQL
    runs-on: ubuntu-latest
    timeout-minutes: 30
    services:
      postgres:
        image: postgres:15
        env:
          POSTGRES_USER: doggy
          POSTGRES_PASSWORD: doggy
          POSTGRES_DB: doggy
        ports:
          - 5432:5432
        options: >-
          --health-cmd "pg_isready -U doggy"
          --health-interval 5s
          --health-timeout 5s
          --health-retries 10
      mysql:
        image: mysql:8.4
        env:
          MYSQL_ROOT_PASSWORD: doggy
        ports:
          - 3306:3306
        options: >-
          --health-cmd "mysqladmin ping -h 127.0.0.1 -uroot -pdoggy"
          --health-interval 5s
          --health-timeout 5s
          --health-retries 20
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - uses: Swatinem/rust-cache@v2
      - name: Run backend suites
        run: cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored --nocapture
```

- [ ] **Step 2: 写本地 compose**

`scripts/sql-backends-compose.yml`：

```yaml
services:
  postgres:
    image: docker.io/library/postgres:15
    environment:
      POSTGRES_USER: doggy
      POSTGRES_PASSWORD: doggy
      POSTGRES_DB: doggy
    ports:
      - "5432:5432"
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U doggy"]
      interval: 5s
      timeout: 5s
      retries: 10
  mysql:
    image: docker.io/library/mysql:8.4
    environment:
      MYSQL_ROOT_PASSWORD: doggy
    ports:
      - "3306:3306"
    healthcheck:
      test: ["CMD-SHELL", "mysqladmin ping -h 127.0.0.1 -uroot -pdoggy"]
      interval: 5s
      timeout: 5s
      retries: 20
```

- [ ] **Step 3: 本地验证**

```bash
podman compose -f scripts/sql-backends-compose.yml up -d
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
  cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored --nocapture
podman compose -f scripts/sql-backends-compose.yml down -v
```
Expected: 两个后端各 7 passed；`down -v` 释放容器与数据卷。

- [ ] **Step 4: 提交**

```bash
git add .github/workflows/sql-backends-ci.yml scripts/sql-backends-compose.yml
git commit -m "ci(sql): run the PostgreSQL and MySQL backend suites"
```

---

### Task 11: 运维与开发文档

**Files:**
- Modify: `docs/configuration.md`
- Modify: `docs/development.md`
- Modify: `docs/observability.md`
- Modify: `AGENTS.md`
- Modify: `config/doggy-dns.toml`

- [ ] **Step 1: `docs/configuration.md` SQL 段**

把 §SQL zones 开头（现第 226 行）改为：

```markdown
`kind = "sql"` serves zones whose data lives in a SQL database: SQLite,
PostgreSQL 15+ or MySQL 8.4, chosen per plugin by `database_url`. The `zones`
row carries the SOA and the zone's mode (`authoritative`, `0`/`1`, default `1`)
plus its load mode (`load_mode`, `lazy` by default or `snapshot`), `names` holds
each name and its delegation flag, and `rrsets`/`records` hold the RDATA as
hickory wire blobs. Schema files: `schema.sql` (SQLite),
`schema.postgres.sql`, `schema.mysql.sql`. The plugin owns the zones it lists,
and each zone carries its own mode:
```

保留后续 overlay/lazy 段落不变。

表格三行改为：

```markdown
| `database_url` | required | `sqlite:`/`sqlite://` URL or a file path; `postgres://`/`postgresql://`; `mysql://`. Any other `scheme://` is rejected when the config is parsed. Opened read-only |
| `metadata_refresh_interval_secs` | 5 | How often the change signal is polled: `PRAGMA data_version` on SQLite, a manifest `SELECT` of the configured zones' serial/mode on PostgreSQL/MySQL. A change re-reads every zone's SOA and cut list, and rebuilds a snapshot zone whose serial moved |
| `max_connections` | 4 | Read pool size. The refresh task opens one extra dedicated connection for the change probe |
```

**Read-only access** 段改为：

```markdown
**Read-only access.** SQLite: the file is opened read-only, so `?mode=ro` is
redundant and `?mode=rwc` cannot make it write. PostgreSQL: every connection
sets `default_transaction_read_only=on` and `repeatable read`; point the DSN at
a role with only `SELECT`. MySQL: every pooled connection runs
`SET SESSION TRANSACTION READ ONLY`; use an account with only `SELECT`. This
release has no TLS backend compiled in: use a private network or wait for the
TLS follow-up. For SQLite in WAL mode the reader still writes the `-shm` file,
so that file needs write permission — or checkpoint the WAL / use a rollback
journal.
```

**Provisioning** 段改为：

```markdown
**Provisioning and backup.** The service never creates or migrates the schema:
apply `schema.sql` for SQLite, `schema.postgres.sql` for PostgreSQL or
`schema.mysql.sql` for MySQL before starting it. MySQL must be 8.0.16+ for
`CHECK` enforcement (this project targets 8.4 LTS). For SQLite, back up with the
backup API or checkpoint the WAL first (`PRAGMA wal_checkpoint(TRUNCATE)`); a
copy of `zones.db` alone can miss pages still in `-wal`. PostgreSQL/MySQL backup
is the operator's normal tooling. Deleting a `zones` row decommissions the zone;
PostgreSQL/MySQL cascade the child rows, while SQLite (foreign keys off by
default) needs the children removed with it.
```

**The writer's contract** 末尾加一条：

```markdown
- *On PostgreSQL/MySQL, keep the serial as the only change signal.* The poll
  reads only the `zones` rows, so a data change with an unchanged serial is not
  detected; SQLite's `data_version` would still see the commit.
```

**Availability** 段第一句改为：

```markdown
The source is down when a change-signal poll (`PRAGMA data_version` or the
manifest query), the startup metadata read, a metadata round timeout or a
commit fails (a single zone's schema/data error is not an outage).
```

- [ ] **Step 2: `docs/development.md`**

在 SQL fixture 段后加：

```markdown
# PostgreSQL + MySQL backend suites (Podman compose)
podman compose -f scripts/sql-backends-compose.yml up -d
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
    cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored
podman compose -f scripts/sql-backends-compose.yml down -v
```

- [ ] **Step 3: `docs/observability.md`**

`sql.poll.age` 的说明改为“the change-probe heartbeat (PRAGMA on SQLite, manifest query on PostgreSQL/MySQL)”。

- [ ] **Step 4: `AGENTS.md`**

- 第 56 行 crate 描述改为 “(read-only SQL zone source over SQLite/PostgreSQL/MySQL; per-zone lazy handler …)” 。
- 第 94 行 “read-only SQLite” 改为 “read-only SQL database (SQLite, PostgreSQL, MySQL)”。
- 第 118 行 `PRAGMA data_version` 描述改为 “a change probe — `PRAGMA data_version` on SQLite, a manifest `SELECT` of the configured `zones` rows on PostgreSQL/MySQL — on one dedicated connection”。
- 第 171 行表格 “read-only SQLite database” 改为 “read-only SQL database (SQLite/PostgreSQL/MySQL)”。
- 测试约定段加一句：PG/MySQL 用例在 `sql_multi_backend_test.rs`，`#[ignore]`，由 `sql-backends-ci.yml` 起服务容器。

- [ ] **Step 5: `config/doggy-dns.toml`**

SQL 示例块：

```toml
#database_url = "sqlite:///var/lib/doggy-dns/zones.db"  # opened read-only
#database_url = "postgres://doggy:doggy@127.0.0.1:5432/doggy"
#database_url = "mysql://doggy:doggy@127.0.0.1:3306/doggy"  # MySQL 8.4 LTS
```

并把第 115 行注释改为：

```toml
#metadata_refresh_interval_secs = 5   # change-probe interval; default 5
```

- [ ] **Step 6: 运行文档相关测试**

```bash
cargo test -p doggy-dns-basic --test config_test
cargo test -p doggy-dns-sql --test backend_test
```
Expected: 全绿。

- [ ] **Step 7: 提交**

```bash
git add docs/configuration.md docs/development.md docs/observability.md AGENTS.md \
  config/doggy-dns.toml
git commit -m "docs(sql): document the PostgreSQL and MySQL backends"
```

---

### Task 12: PR B 门禁、红检与评审

**Files:** 无新增。

- [ ] **Step 1: 全量门禁**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```

- [ ] **Step 2: 红检（必须看到对应用例变红）**

1. 临时从 `backend.rs` 的 manifest SQL 中删掉 `soa_serial`，跑：
   ```bash
   DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
   DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
     cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored a_serial_bump
   ```
   Expected: 两个后端的 `a_serial_bump_is_seen_by_the_manifest_poller` 超时失败（serial 变化不再进入 manifest）。恢复。
2. 临时删掉 PG/MySQL schema 的 `ON DELETE CASCADE`，跑 `a_deleted_zone_answers_servfail`。
   Expected: `DELETE FROM zones` 因外键失败，测试 panic。恢复。
3. 临时把 MySQL `MEDIUMBLOB` 改回 `BLOB` 不需要红检（无 >64 KB 用例），不要为此加用例。

- [ ] **Step 3: 分片评审**

按仓库惯例（内存文件 `feedback-scoped-subagent-reviews`）分三次独立评审，再跑一次整分支评审：

1. 泛型读层 + wrapper（PR A 的 4 个提交）。
2. PostgreSQL 后端 + manifest + schema + 契约测试。
3. MySQL 后端 + schema + harness 分派 + 功能套件。

评审 brief 必带：Global Constraints、`docs/superpowers/specs/2026-12-05-multi-backend-sql-design.md`、本计划、以及“不得把 `sqlx::Any` 引回来”的约束。评审发现的问题按“spec 是否要求”裁定后再改。

- [ ] **Step 4: 整分支检查**

```bash
git diff --stat origin/main...HEAD
git log --oneline origin/main..HEAD
```

确认没有把 `docs/superpowers/` 的既有归档删掉；SQLite schema 文件未变；`SqlZoneSource`/`SqlAuthority` 的公开调用点（`src/plugins.rs`、测试）未出现签名破坏。

- [ ] **Step 5: 创建 PR B**

```bash
git push -u origin <branch>
gh pr create --title "feat(sql): serve zones from PostgreSQL and MySQL" \
  --body "Adds PostgreSQL 15+ and MySQL 8.4 backends behind the same DSN-driven plugin: dialect-neutral QueryBuilder reads, manifest-based change detection, read-only session defaults, dialect schemas, an ignored multi-backend suite and a service-container workflow. SQLite behavior and schema unchanged."
```

## 遗留（PR C）

- `scripts/generate_sql_zone_fixture.py` 增加 `--backend`，为非 SQLite 生成 SQL/库。
- `scripts/sql_e2e_load.py` 支持 PG/MySQL DSN 与大规模 fixture。
- 启动时只读/隔离自检（可选运维增强）。
- TLS（`tls-rustls-ring`）与 MariaDB 评估。