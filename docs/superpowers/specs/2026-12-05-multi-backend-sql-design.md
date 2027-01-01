# SQL 多后端（SQLite / PostgreSQL / MySQL）设计

日期：2026-12-05
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）
后续变更：PR #145 已支持 PostgreSQL/MySQL DSN 配置 TLS，当前规则见 `docs/contracts/sql-zones.md` 与 `docs/sql-zones.md`；本文下方 TLS 段落保留为 v1 历史决策。
前置：`docs/superpowers/specs/2026-12-03-general-authoritative-dns-platform-design.md`、PR #81（快照模式）

## 1. 目标

让**一份 `doggy-dns` 二进制**按每个 `[[plugins]] kind = "sql"` 的 `database_url` 选择后端，同时支持 SQLite、PostgreSQL、MySQL：

- SQLite 的现有语义、schema、DSN 与测试完全不变。
- PostgreSQL 与 MySQL 在同一期实现，共用一套读层与刷新层，确保抽象同时被两处方言验证。
- 表名、列名、写方契约三后端一致，只有类型与索引方言不同。
- 启动、lazy、snapshot、overlay、metrics、`/readyz`、`flush_cache` 的语义不变。

## 2. 非目标

- TLS：v1 只用明文连接；托管数据库需走内网或等待后续 PR。
- MariaDB：不支持；MySQL 只承诺 8.4 LTS。
- DNSSEC、AXFR/IXFR、XDP + SQL：维持现状。
- 运行期建表/迁移：schema 仍由写方安装。
- 按后端裁剪二进制：三种驱动总是编入同一二进制。
- 非 SQLite 的大规模 fixture 与 dnsperf e2e：后续独立 PR。

## 3. 决策

| 决策 | 选择 | 理由 |
|---|---|---|
| 后端选择 | 运行期，按 `database_url` scheme 每插件一次 | 用户目标是一份二进制吃三种 DSN |
| 抽象方式 | 顶层不透明 struct 包裹私有 enum；内部按 `DB: sqlx::Database` 泛型 | `sqlx::Any` 不解决方言（见下），enum 分派保持公开 API 不变 |
| 变更检测 | SQLite 继续 `PRAGMA data_version`；PG/MySQL 用 manifest 轮询 | 写方契约已要求任何变更推 serial，manifest 只看 `zones` 行即可 |
| TLS | v1 明文（`ssl_mode Disable/Disabled`）；请求 TLS 的 DSN 在校验期被拒，不静默降级 | 减少依赖；行为确定，运维不会被无声的明文连接骗到 |
| 版本面 | PostgreSQL 15+，MySQL 8.4 LTS | CHECK 约束生效，CI 只需两组服务容器 |
| CI | 每 PR 起 `postgres:15` + `mysql:8.4` service container | 两种方言每次改动都被执行 |

**不采用 `sqlx::Any`。** 已核对 sqlx 0.8.6 源码：`AnyArguments` 未覆写 `format_placeholder`，沿用 core 默认的 `?`（`sqlx-core/src/any/arguments.rs`、`sqlx-core/src/arguments.rs`），PostgreSQL 拒绝 `?`；Any 连接层也不改写占位符，且 `AnyConnectOptions` 无法设置只读。它省不掉方言层，只会增加限制。

## 4. 架构

### 4.1 公开类型保持不变

测试与二进制当前使用 `SqlZoneSource`、`SqlAuthority` 的非泛型 API。两者改为**不透明 struct + 私有 enum**：

```rust
pub struct SqlZoneSource { inner: SourceInner }
enum SourceInner {
    Sqlite(Arc<GenericSource<Sqlite>>),
    Postgres(Arc<GenericSource<Postgres>>),
    MySql(Arc<GenericSource<MySql>>),
}

pub struct SqlAuthority { inner: AuthorityInner }
enum AuthorityInner {
    Sqlite(Arc<Inner<Sqlite>>),
    Postgres(Arc<Inner<Postgres>>),
    MySql(Arc<Inner<MySql>>),
}
```

因此 `SqlZoneSource::connect(url, max_connections, config)`、`SqlAuthority::build(source: Arc<SqlZoneSource>, …)`、`Arc<SqlZoneSource>` 传给 `LazyZoneHandler`、`&SqlZoneSource` 的测试签名全部不变；只有 5 个测试文件里 22 处 `refresh_metadata(&mut SqliteConnection)` 与 2 处 `source.options()` 需要机械改名。

### 4.2 内部泛型读层

```rust
pub(crate) struct GenericSource<DB: SqlBackend> {
    pool: Pool<DB>,
    options: <DB::Connection as Connection>::Options,
    config: SqlSourceConfig,
}

pub(crate) trait SqlBackend: Database {
    fn push_placeholder(index: usize, out: &mut String);
    fn connect_options(url: &str) -> anyhow::Result<<Self::Connection as Connection>::Options>;
    fn pool_options() -> PoolOptions<Self>;
    fn configure_connection(conn: &mut Self::Connection)
        -> impl Future<Output = Result<(), sqlx::Error>> + Send;   // 默认空实现
    async fn session_read_only(conn: &mut Self::Connection) -> anyhow::Result<bool>;
    fn probe(conn: &mut Self::Connection, configured: &[String])
        -> impl Future<Output = anyhow::Result<Probe>> + Send;
}
```

- `zone.rs`、`store.rs`、`snapshot.rs` 的查询函数改为 `<DB: Database>` 泛型。占位符**不用** `QueryBuilder`，而是 `render_sql::<DB>(&segments)`：调用方写一份字面 SQL 段列表，`SqlBackend::push_placeholder` 在每两段之间写一个占位符（SQLite/MySQL 写 `?`，PostgreSQL 写 `$n`），随后按同一顺序 `.bind(…)`。段列表长度恒为“绑定值个数 + 1”，SQL 文本与绑定列表写在一起，无法各自漂移。理由：`QueryBuilder::<DB>::build().fetch_*()` 对泛型 `DB` 会触发 E0597（`BuildQuery` 的临时借用活不过 `fetch`），实测无法使用；`into_sql()` 又只给出 SQL 而不绑定，必然产生第二份绑定列表。
- 专用刷新连接用 `DB::Connection::connect_with(&options)`，事务用 `Transaction<'_, DB>`；`&mut tx` 仍解引用到 `&mut DB::Connection`。`configure_connection` 由池的 `after_connect` 和这条专用连接各调用一次，使只读会话设置不依赖池。
- `query.rs`（应答算法）、`lazy/*`（缓存/单飞）、`rdata.rs`、`limits.rs`、`stats.rs`、`health.rs`、`error.rs` 不改。

### 4.3 顶层 enum 分派

`SqlZoneSource` 与 `SqlAuthority` 各用一个小宏展开三路 match：

```rust
macro_rules! inner {
    ($self:expr) => {
        match &$self.inner {
            SourceInner::Sqlite(inner) => inner,
            SourceInner::Postgres(inner) => inner,
            SourceInner::MySql(inner) => inner,
        }
    };
}
```

- `SqlZoneSource` 代理 `metadata`、`snapshot`、`backend`、`lookup`；`sqlite_options()` 只在 SQLite variant 返回 `Some`（`sqlite_contract_test` 用）。
- `SqlAuthority` 代理 `lookup`、`is_authoritative`、`is_authoritative_for`、`snapshot`、`spawn_refresh`、`clear_all`、`clear_name`。
- 测试辅助方法按后端暴露：`refresh_metadata_sqlite`、`refresh_metadata_postgres`、`refresh_metadata_mysql`；非匹配 variant 返回错误。只有测试调用它们（与原 `refresh_metadata` 一样），文档注明。

### 4.4 启动与刷新数据流

启动（每插件）：

1. `Backend::from_url` 选后端；`SqlZoneSource::connect` 建 lazy pool（数据库暂时不可达不阻止启动）。
2. `SqlAuthority::build` 匹配 variant，`Inner<DB>::build` 逐 zone 读 metadata（lazy）或整区快照（snapshot），失败语义与今天一致。
3. `spawn_refresh(interval)` 在 `Inner<DB>` 上启动专用连接。

查询：`AuthorityHandler::lookup` → 后缀路由 → lazy/snapshot handler → `GenericSource<DB>::lookup`（读事务）。

刷新：探测（见 §5）→ 变化或退避到期才跑 metadata round → snapshot 重建。

## 5. 变更检测与语义边界

| 后端 | 探测 | 触发条件 | 能发现 |
|---|---|---|---|
| SQLite | 专用连接上 `PRAGMA data_version` | 计数器变化 | 任何 commit（包括未推 serial 的改动） |
| PostgreSQL / MySQL | 专用连接上一条 manifest 查询 | 结果集与上次不同 | `zones` 行的增删、serial/authoritative/load_mode 变化 |

manifest SQL（`configured` 为插件配置的 zone 名）：

```sql
SELECT name, soa_serial, authoritative, load_mode
FROM zones
WHERE name IN (<configured names>)
ORDER BY name
```

- 每次探测返回 `Probe::Manifest(Vec<ManifestEntry>)`，与上次比较；首次探测、`retry_due()` 为真、或结果变化时跑完整 round。
- 写方契约（`docs/configuration.md`）本来就要求**任何变更推 serial**，包括 `authoritative`/`load_mode` 翻转；因此只读 `zones` 行足以覆盖全部合法变更。非 SQLite 上“改了记录但不推 serial”不会被发现，这是相对 SQLite 的检测面差异，必须写进文档与测试。
- 探测失败/超时（30 s）：标记 source down、重拨专用连接、不推进基线；成功且无 round 时标记 up。`last_poll` 语义从“PRAGMA 何时答过”扩展为“变更探测何时答过”，指标名 `sql.poll.age` 不变。
- metadata round、snapshot 构建预算、串行退避、健康标记全部复用现有逻辑，只替换探测函数。

## 6. 后端差异矩阵

| 维度 | SQLite | PostgreSQL | MySQL 8.4 |
|---|---|---|---|
| 占位符 | `?1..?N`（现）→ `?` | `$1..$N` | `?` |
| 整数绑定 | `i64` | 必须全部 `BIGINT`（`i64` 只兼容 INT8） | `BIGINT`（小整数也兼容，但统一） |
| 二进制 | `BLOB` | `BYTEA` | `MEDIUMBLOB`（`BLOB` 恰好 65535） |
| 主键 / id | `INTEGER PRIMARY KEY` | `BIGINT GENERATED BY DEFAULT AS IDENTITY` | `BIGINT AUTO_INCREMENT` |
| 名字列 | `TEXT` | `TEXT` | `VARCHAR(255)`（TEXT 不能进主键/唯一索引） |
| 尾字符 CHECK | `substr(name,-1)='.'` | `right(name,1)='.'`（PG 负起点不是从尾部数） | `right(name,1)='.'` |
| 部分索引 | `names(zone_id) WHERE is_cut=1` | 同 | 无部分索引 → `names(zone_id, is_cut)` |
| 事务快照 | 读事务一致 | 显式 `default_transaction_isolation=repeatable read` | 默认 REPEATABLE READ |
| 只读 | `.read_only(true)` + `PRAGMA query_only` | `default_transaction_read_only=on` | 每连接 `SET SESSION TRANSACTION READ ONLY` |
| 超时 | 客户端 `query_timeout_secs` + 丢弃连接 | 同左（无 `statement_timeout`） | 同左（无 `max_execution_time`） |
| 认证 | 无 | SCRAM（sqlx 内置） | `caching_sha2_password` 明文下走 RSA（sqlx 内置，已核实非可选依赖） |
| TLS | 无 | v1 关闭（`ssl_mode Disable`） | v1 关闭（`ssl_mode Disabled`） |

代码位置：

- `Backend::from_url`：`sqlite:`/裸路径、`postgres://`/`postgresql://`、`mysql://`；其他 scheme 报错。
- PostgreSQL 选项：`PgConnectOptions::from_str(url)?.ssl_mode(Disable).options([("default_transaction_read_only","on"),("default_transaction_isolation","repeatable\\ read")])`。空格必须转义成 `repeatable\ read`：sqlx 不转义该值，而 PostgreSQL 按空白切分启动 `options` 字符串。
- MySQL 选项：`MySqlConnectOptions::from_str(url)?.ssl_mode(Disabled)`；池级 `after_connect` 与刷新专用连接都执行 `SET SESSION TRANSACTION READ ONLY`（`SqlBackend::configure_connection`）。
- 不做服务端超时：PG 的 `statement_timeout`、MySQL 的 `max_execution_time` 都曾考虑，最终放弃——同一批连接选项/池连接还要跑预算 300 s 的快照构建，3 s 的服务端上限会把它们打断；单次查询的边界仍由客户端 `query_timeout_secs` 加连接丢弃给出，与 SQLite 一致。
- `SqlSourceConfig` 只有 `negative_ttl_cap`，`#[derive(Default)]` 即可用于测试；它是应答算法的入参，不放连接参数。

## 7. Schema 与写方契约

新增 `crates/doggy-dns-sql/schema.postgres.sql` 与 `schema.mysql.sql`，`schema.sql`（SQLite）不动。三份文件表名、列名、约束含义一致：

- 全部整数列 `BIGINT`：`id`、`zone_id`、`record_type`、`ttl`、`ordinal`、`authoritative`、`is_cut`、`soa_*`。
- `soa_serial BIGINT NOT NULL CHECK (soa_serial BETWEEN 0 AND 4294967295)`，保持 4.29e9 上界。
- 名字列保持 `CHECK (name = lower(name) AND right(name, 1) = '.')`。
- `load_mode CHECK (load_mode IN ('lazy','snapshot'))`，`authoritative CHECK (authoritative IN (0,1))`。
- 索引：`names(zone_id,name)` 主键 / `rrsets(zone_id,name,record_type)` 唯一；`names_cuts`、`names_name`、`rrsets_type_check`、`rrsets_name` 保留（MySQL 的 `names_cuts` 改为 `(zone_id, is_cut)`）。
- 外键：`names.zone_id → zones.id`、`rrsets.zone_id → zones.id`、`records.rrset_id → rrsets.id`；MySQL 使用 InnoDB。
- 写方契约不变：小写点结尾名、任何变更推 serial、无 DNSSEC 行、读取账号只读。
- 删除 `zones` 行即下线该 zone：PG/MySQL 的子表外键带 `ON DELETE CASCADE`；SQLite 默认不启用外键，需与子行一起删除（现有行为）。

MySQL 名字列用 `VARCHAR(255)`（utf8mb4，1020 字节），满足主键/唯一索引前缀限制；`soa_mname`/`soa_rname` 同样 255。

## 8. 配置与运维

- `validate.rs` 按同一组 scheme 放行；`sqlite:` 之后必须非空，裸路径不含 `://`。`postgres://`/`mysql://` 除 scheme 之后非空外，还要求 authority 之后有非空的 database 路径段（否则所有 zone 静默不加载），并拒绝 `sslmode=`/`ssl-mode=` 取 `disable`/`disabled` 之外任何值的 DSN（本构建没有 TLS 后端，强关 TLS 等于静默降级）。
- `database_url` 的日志与快照脱敏不变；登录信息只在连接字符串里。
- 运维要求：PG/MySQL 使用只读账号；代码层再用只读会话兜底。PostgreSQL 还需要 `repeatable read`，否则“一轮一快照”的注释不成立。
- 连接池：`max_connections` 仍是每插件并发读上限；非 SQLite 是真实服务器连接，文档提示数据库侧 `max_connections`。
- 文档更新：`docs/configuration.md`（DSN、schema 文件、只读账号、明文限制、manifest 与 serial 契约）、`docs/development.md`（本地起库与 `--ignored` 测试）、`AGENTS.md`（架构与刷新语义）、`docs/observability.md`（`sql.poll.age` 描述）、`config/doggy-dns.toml` 示例注释。

## 9. 错误与可观测性

- 插件加载日志增加 `backend = sqlite|postgres|mysql`，不含凭据。
- 错误上下文保留 `plugins[i].database_url` 与 zone 名；schema 错误、只读拒绝、连接失败都经现有 anyhow 链路。
- 指标、`/readyz` 字段不变；`SqlSnapshot.poll_age` 文档改为“变更探测心跳”。

## 10. 测试策略

- **SQLite 套件不变**：`lazy_zone_test`、`snapshot_test`、`sql_source_test`、`sql_authority_test`、`sqlite_contract_test` 继续在默认 `cargo test --workspace` 跑；只做 §4.1 的机械改名。
- **新增 `tests/sql_multi_backend_test.rs`**（PG/MySQL 用例 `#[ignore]`，避免主 CI 依赖服务）：
  - 每后端独立隔离：PG 每测试一个 schema + `options[search_path]`；MySQL 每测试一个 database。
  - 用对应 `schema.*.sql` 建表；写方辅助按方言取 id（`RETURNING` / `LAST_INSERT_ID()`）。
  - 覆盖：schema CHECK（非规范名、serial 上界、超上界 4294967296 被具名 `zones_soa_serial_check` 拒绝）、精确 A 应答、源连接会话确为只读（`SqlZoneSource::session_read_only`，真读服务器状态而不是连接选项）、snapshot 构建与重建、`authoritative` 翻转、zone 行删除、manifest 轮询在 serial 推进后被观察到、不推 serial 不被观察到（契约钉死）。完整 DNS 应答矩阵仍由 SQLite 套件覆盖（同一 `ZoneStore` 算法）。
  - 每个用例都被两个后端共用，实测 **20 条（每后端 10 条）**；URL 未设置的用例报告跳过。
- **CI**：新增 `.github/workflows/sql-backends-ci.yml`，`postgres:15` + `mysql:8.4` service container，设 `DOGGY_TEST_PG_URL`、`DOGGY_TEST_MYSQL_URL`，跑 `cargo test -p doggy-dns-sql --test sql_multi_backend_test -- --ignored`。本地用 `podman compose` 同款。
- **红检**：至少一次故意（a）把 manifest 查询里的 `soa_serial` 列去掉、（b）删掉 PG schema 的 `ON DELETE CASCADE`、（c）删掉 MySQL 池的只读 `after_connect`，确认对应测试（manifest 轮询两条、删除 zone、只读会话）变红，再恢复。

## 11. 风险与后续

- 非 SQLite 的变更检测依赖写方“任何变更推 serial”；文档、示例与测试都要显式说明。
- PG 只读/隔离依赖连接选项；若用户自带 `options` 参数，会被追加而不是覆盖（sqlx 行为）。
- 服务端没有语句超时（见 §6）：一个卡住的语句由客户端超时放弃并丢弃整条连接来收尾，语句本身在服务器侧可能继续运行到连接关闭。
- 两套驱动增加编译时间与二进制体积；换取一份二进制三种 DSN。
- 后续：TLS（`tls-rustls-ring`）、MariaDB、非 SQLite 大规模 fixture / dnsperf e2e、启动时只读自检。

## 12. 分期

- **PR A（纯重构，SQLite 全绿）**：`backend.rs`（`Backend` + `SqlBackend`，仅 SQLite 实现）、读层泛型化与 `render_sql`、`SqlZoneSource`/`SqlAuthority` 不透明 struct + 私有 enum、二进制工厂接线、文档与 AGENTS 同步。
- **PR B（PG + MySQL 同期）**：`Backend` 扩展、两套 `SqlBackend` 实现（选项/只读会话/探针）、manifest 轮询、两份 schema、校验放行、测试 harness 与多后端套件、CI workflow、运维文档。
- **PR C（可选）**：非 SQLite fixture 生成器与 dnsperf e2e。