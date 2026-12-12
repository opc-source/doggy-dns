# DNS View（就近视图）设计

日期：2026-12-11
状态：设计已确认，待实现
关联：`docs/configuration.md`、`docs/sql-zones.md`、`docs/xdp.md`、`AGENTS.md`

## 1. 目标

1. 引入 BIND 风格的 view：同一组 zone 按客户端来源返回不同的记录。视图只覆盖
   记录，不复制 zone 元数据。
2. 视图选择按客户端地址做 **CIDR 最长前缀匹配**，未命中任何规则用 `default`。
3. `default` 是公共基线；其他视图只写覆盖记录，查不到时叠加回 `default`。
4. SQL zone 的 `names` / `rrsets` 增加 `view` 维度，lazy 与 snapshot 两种模式语义一致。
5. XDP 缓存按视图区分：内核用 LPM trie 选视图并把它放进 `CacheKey`，不牺牲快路径。
6. `flush_cache` 的 `refresh` 支持可选 `view` 参数；不传时刷新 `default`。

## 2. 非目标

- GeoIP 地理距离匹配。视图只按 CIDR 最长前缀选择。
- 数据库声明视图或网段。视图规则只在 TOML 配置中声明，变更需要重启。
- 视图级 zone 元数据：每个视图不拥有独立的 SOA、serial、`authoritative`、
  `load_mode`。这些字段全视图共享。
- 记录删除（tombstone）：视图不能删除 `default` 中存在的名字或类型。
- nacos / forward / native 的视图行为（按区域选 upstream、选 Nacos namespace 等）。
- `X-Forwarded-For`。DoT/DoH/TCP 一律使用传输层对端地址。
- 运行时视图变更。`[[views]]` 是启动配置，`set_acl` / `reset` 不影响它。

## 3. 已确认决策

| 决策点 | 结论 |
|---|---|
| 匹配语义 | CIDR 最长前缀；未命中用 `default` |
| 叠加语义 | 命中视图先查，未命中叠加 `default`（记录级） |
| 视图定义 | TOML `[[views]]`；`default` 隐式存在且不可声明 |
| 存储模型 | `names` / `rrsets` 加 `view` 列；`zones` 保持一行一 zone |
| XDP | 内核按视图缓存，view id 进 `CacheKey` |
| 管理刷新 | `flush_cache` 增加可选 `view`，仅 `strategy = refresh` 有效 |

## 4. 总体架构

```text
请求
  │  src address
  ▼
ViewCatalog::select(src) ──► view id (0 = default)
  │
  ▼
AuthorityChain::resolve(..., view)
  │
  ├── nacos / forward / native：忽略 view
  └── sql: Inner::lookup(..., view)
        ├── 路由到最长后缀的 zone
        └── ZoneStore 按 (view, default) 合并读取

XDP:
  dns_xdp_acl ── allowed ──► dns_xdp / dns_xdp_v6
                                   │
                                   ├── VIEW_V4 / VIEW_V6 LPM 查 view id
                                   └── CacheKey { ..., view_id }
```

用户态是唯一策略源：`ViewCatalog` 同时供用户态选择和内核 map 写入，view id
由视图名哈希得到，因此内核与用户态对同一客户端得到同一个 id。

## 5. 配置模型

### 5.1 `[[views]]`

```toml
[[views]]
name = "beijing"
match_clients = ["10.1.0.0/16", "10.2.0.0/16"]

[[views]]
name = "shanghai"
match_clients = ["10.3.0.0/16"]
```

- `default` 保留：不可声明，未命中任何规则时使用。
- 每条 `match_clients` 复用 `doggy_dns_basic::acl::Cidr::parse` 的语法。
- 规则之间允许前缀重叠；同一客户端只取前缀最长的一条。相同 `(network, prefix)`
  指向两个视图属于歧义，启动校验拒绝。
- 源码位置：`crates/doggy-dns-basic/src/view.rs`（新文件），
  `DoggyDnsConfig.views: Vec<ViewConfig>`。

### 5.2 启动校验

`validate_config()` 调用 `ViewCatalog::compile(&config.views)`，并把错误转成带
字段名的配置错误：

- `name` 非空、非 `default`、在全部视图中唯一；限定为 `[a-z0-9_-]{1,63}`，
  避免数据库排序规则（MySQL 使用 `utf8mb4_0900_as_cs`）带来的大小写歧义。
- `match_clients` 至少一条；每条必须是合法 CIDR。
- IPv4-mapped IPv6 网段（`::ffff:a.b.c.d`）拒绝，理由与 ACL 相同：查询源会被
  归一化成 IPv4，这种规则永远匹配不到。
- 视图名的 FNV-1a 32 位哈希不得为 0，且任意两个视图的哈希不得相同。
  哈希为 0 或冲突时让运维改名即可，不做自动重映射。
- 配置了非空 `views` 但没有启用的 `sql` 插件：拒绝，避免规则静默失效。

### 5.3 ViewCatalog

```rust
pub const DEFAULT_VIEW_NAME: &str = "default";
pub const DEFAULT_VIEW_ID: u32 = 0;

pub struct ViewConfig {
    pub name: String,
    pub match_clients: Vec<String>,
}

pub struct ViewCatalog {
    /* 规则按前缀长度降序预排序 */
}

impl ViewCatalog {
    pub fn compile(views: &[ViewConfig]) -> anyhow::Result<Self>;
    pub fn empty() -> Self;
    /// 命中规则返回其哈希 id，否则 0。
    pub fn select(&self, ip: IpAddr) -> u32;
    /// 未知 id 与 0 都返回 "default"。
    pub fn name(&self, id: u32) -> &str;
    pub fn names(&self) -> impl Iterator<Item = &str>;
    pub fn is_empty(&self) -> bool;
}

fn view_id(name: &str) -> u32; // FNV-1a 32，对 UTF-8 字节
```

- `select` 使用 `Cidr::contains`，因此与 ACL、用户态 RRL 一样把
  `::ffff:a.b.c.d` 归一成 IPv4；内核用 `protocol::mapped_v4` 做同样的归一化。
- 规则编译时按 `prefix` 降序排序，`select` 顺序扫描，第一个命中即返回。
- id 用名字哈希而不是配置序号：pinned XDP map 跨重启复用，增删或重排视图时
  序号会漂移，哈希不会。哈希冲突在启动校验拒绝。
- 进程内只编译一份 catalog：`main` 在启动时 `Arc<ViewCatalog>`，同时交给
  `DoggyDnsHandler`、SQL 插件构建和 XDP 初始化，保证三处选择完全一致。
  测试可以自行 `compile`，结果确定。

## 6. 数据模型

### 6.1 Schema 变更

`zones` 表不动。`names` 与 `rrsets` 增加 `view`：

```sql
CREATE TABLE names (
    zone_id  INTEGER NOT NULL REFERENCES zones(id),
    view     TEXT NOT NULL DEFAULT 'default' CHECK (view <> ''),
    name     TEXT NOT NULL
             CHECK (name = lower(name) AND substr(name, -1) = '.'),
    is_cut   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, view, name)
);

CREATE INDEX names_cuts
    ON names(zone_id, view) WHERE is_cut = 1;

CREATE TABLE rrsets (
    id          INTEGER PRIMARY KEY,
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    view        TEXT NOT NULL DEFAULT 'default' CHECK (view <> ''),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    record_type INTEGER NOT NULL,
    ttl         INTEGER NOT NULL,
    UNIQUE (zone_id, view, name, record_type)
);

CREATE INDEX rrsets_type_check
    ON rrsets(zone_id, record_type, view);
```

- `crates/doggy-dns-sql/schema.sql`、`schema.postgres.sql`、`schema.mysql.sql`
  同步修改；PostgreSQL 沿用 `BIGINT`/`TEXT`，MySQL 的 `view` 用
  `VARCHAR(255) COLLATE utf8mb4_0900_as_cs`，`names_cuts` 改成
  `names(zone_id, is_cut, view)` 的普通复合索引（MySQL 无部分索引；读端只
  按 `zone_id` + `is_cut = 1` 过滤，所以 `is_cut` 必须排在 `view` 前面才能
  范围定位）。
- `records` 继续按 `rrset_id` 关联，不加 `view`。
- `zones` 仍是每个 zone 一行：SOA、serial、`authoritative`、`load_mode`
  全视图共享。

### 6.2 Writer contract

- `default` 是基线视图。写 `default` 行时 `view` 可省略（列默认值）。
- 视图行只写覆盖记录。查询时先查视图、再查 `default`。
- 视图无法删除 `default` 的名字或类型：没有 tombstone。需要“这里不要这条记录”
  时，第一阶段只能改用隔离视图，或调整 `default` 的公共记录；后续再加删除标记。
- 任何名字在某个视图里首次出现且需要 wildcard/ANY 语义时，必须写入该视图的
  `names` 行；只写 `rrsets` 行时精确类型仍可回答，但视图中该名字的“存在性”
  来自 `default` 的并集。
- 每次变更仍要向前递增 `zones.soa_serial`；serial 一次覆盖所有视图。
  rollback 与 2^31 差值继续被拒绝。

### 6.3 未知视图与脏数据

- lazy：查询只绑定配置中的视图名和 `'default'`，未知视图行永远读不到。
- snapshot：构建时只保留 `default` 与 `ViewCatalog::names()` 中的视图；遇到未知
  视图名 `warn!` 一次并跳过该行。不能让一条脏数据让整个 zone 构建失败。
- DNSSEC 检查仍是 zone 级：任何视图出现 DNSSEC/`ANY` 禁止的 RRset，整个 zone
  在 lazy 读或 snapshot 构建时拒绝。

## 7. 查询语义

### 7.1 合并读取

对一次 `(view = V, name, qtype)` 查询，`ZoneStore` 的行为统一为：

| 方法 | 规则 |
|---|---|
| `rrset(lookup, owner, type)` | V 的 RRset 优先；不存在时用 `default` 的 |
| `all_rrsets(lookup, owner)` | 按 `record_type` 合并；同类型 V 覆盖 `default` |
| `names_has(name)` | V 存在 **或** `default` 存在 |
| `is_cut(name)` | V 的 cut 存在 **或** `default` 的 cut 存在 |
| `has_dnssec()` | zone 级，与视图无关 |

`V == default` 时只查一份，避免无意义的第二次探测。

### 7.2 wildcard / CNAME / ANY / cut

- wildcard：qname 是否存在用 `names_has` 的并集。`default` 有精确名字时，V 的
  wildcard 不抢答；V 的精确记录仍然优先。
- CNAME：链在合并后的 store 上追。V 的 CNAME 可以追到 `default` 的目标，
  additional glue 同样按合并规则取。
- `ANY`：`any = "full"` 按类型合并；`any = "minimal"` 在并集存在时返回合成
  `HINFO`，若合并后的 CNAME 存在则返回 CNAME。
- cut：并集语义。`default` 的 delegation 对所有视图生效；V 可以覆盖同一个 cut
  的 NS RRset，但不能取消这个 cut。

### 7.3 负向与 SOA

- `NXDOMAIN`：名字在 V 与 `default` 都不存在。
- `NODATA`：名字在任一视图存在，但没有请求类型。
- SOA 与 negative TTL 始终来自唯一的 `zones` 行，因此所有视图的负向响应
  使用同一个 SOA/serial。

### 7.4 限制

- 视图不能删除 `default` 的记录（见 6.2）。
- 视图不能取消 `default` 的 delegation cut。
- 负向判定是“并集后不存在”，不是“视图里不存在”：V 里没有、`default` 里有的
  名字对 V 客户端是可解析的。这正是叠加语义。

## 8. 读取实现

### 8.1 视图参数贯穿

- `doggy-dns-plugin` 新增 `pub const DEFAULT_VIEW_ID: u32 = 0;`。
- `AuthorityHandler::lookup` 增加 `view: u32`；`AuthorityChain::resolve` 同样增加。
  `is_authoritative` / `is_authoritative_for` 不变：zone 模式全视图共享。
- `nacos` / `forward` / `native` / `ZoneAuthority` 忽略该参数（写 `_view`）。
- `doggy-dns-core` 的 `DoggyDnsHandler` 持有 `Arc<ViewCatalog>`，在拿到
  `request_info` 后计算一次 `view`，同时传给链与 `RequestOutcome.xdp_view_id`。
- `resolve_in_process(handler, name, rtype, view: Option<&str>)` 增加视图覆盖：
  `handle_request_internal` 接收一个内部 `ViewOverride`（`FromSource` 或
  `Fixed(u32)`）。管理刷新使用 `Fixed`，因此不会因为 loopback 命中某条规则
  而选错视图。

### 8.2 lazy

- `SqlZoneSource::connect` 与 `SqlAuthority::build` 增加 `views: Arc<ViewCatalog>`
  参数；`src/plugins.rs` 使用 `main` 编译好的同一份 catalog。
- `ZoneSource::lookup(origin, view: u32, name, record_type)`；`GenericSource` 持有
  catalog，把 id 映射成视图名后绑定 SQL，未知 id 用 `"default"`。
- `SqlStore` 增加 `view: &str`；每条读取绑定 `view IN (?, 'default')`：
  - `load_is_cut` / `load_names_has`：一条 `LIMIT 1` 即可，并集判定。
  - `load_rrset`：最多两行，V 优先；用 `SELECT view, id, ttl` 后按 `view` 选择。
  - `load_all_rrsets`：最多两行/类型，按 `record_type` 分组，V 覆盖 default；
    `LIMIT` 取 `2 * (MAX_RRSETS_PER_NAME + 1)`，合并后再卡上限。
  - `load_records` / `has_dnssec` 不变。
- `ZoneMetadata.cuts` 从单个集合改为按视图分组
  （`Arc<HashMap<String, HashSet<LowerName>>>`）。`Reads::load_cuts` 读取
  `SELECT view, name FROM names WHERE zone_id = ? AND is_cut = 1`。
  `LazyZoneHandler::nearest_cut(name, view_name)` 同时检查该视图和 `default`
  两个集合。
- `ZoneMetadata` 其余字段（SOA、serial、authoritative、load_mode）不变。

### 8.3 snapshot

- `ZoneSnapshot` 改为按视图存数据：

```rust
struct ViewData {
    names: HashSet<LowerName>,
    cuts: HashSet<LowerName>,
    rrsets: HashMap<LowerName, Vec<SnapshotRrset>>,
}

pub struct ZoneSnapshot {
    zone: ZoneRow,
    views: HashMap<u32, ViewData>, // 至少含 DEFAULT_VIEW_ID
    records: usize,
    bytes: usize,
}
```

`assemble` 必须保证 `DEFAULT_VIEW_ID` 存在（没有 `default` 行时插入一个空
`ViewData`），这样未命中规则和空视图都能走同一条读取路径。

- `Reads::build_snapshot` 增加 catalog 过滤：只保留 `default` 与配置中的视图，
  未知视图 `warn!` 后跳过；按 `ViewCatalog` 把视图名映射成 id。
- `ZoneSnapshot::answer(config, view, name, type)` 构造 `MergedSnapshotStore`：
  它借用 `ViewData(V)` 与 `ViewData(default)`，按 7.1 合并；`nearest_cut`
  同时走两个 cut 集合。未知 id 退回只用 `default`。
- 内存只增加视图覆盖行，不复制 `default` 的全量数据。
- `records()` / `bytes()` 统计所有视图。

### 8.4 缓存 key 与 singleflight

- `CacheKey` 的四个变体全部增加 `view: u32`；`FlightKey::Query` 与
  `FlightKey::Referral` 同样增加。否则两个视图会共享缓存条目或单飞结果。
- `query_keys(name, qtype, view)` 生成带视图的 key。
- serial 变更仍按 zone 递增 epoch，一次清掉该 zone 所有视图的条目。
- `CachePurge::clear_name` 保持“按名字清所有视图”的语义：它没有视图维度，
  `flush_cache clear` 一次清掉同名记录的全部视图。
- 统计仍按 zone 聚合，不新增 `view` metric label。

## 9. XDP

### 9.1 CacheKey 复用 padding

`xdp/doggy-dns-xdp-abi/src/lib.rs` 的 `_pad: u32` 直接改名为 `view_id: u32`：

- 结构仍是 24 字节，内核与用户态布局同时变化。
- `view_id = 0` 表示 `default`。旧 pinned 条目的该字段由旧代码显式写 0，
  语义正好是 `default`，因此 **不升 `CACHE_FORMAT_VERSION`、不做冷启动**。
- 非 `default` 客户端用新 key，自然 miss 后由用户态回填。
- 已在 `CacheKey` 注释里写明这一约定；`make_cache_key` 增加 `view_id` 参数，
  当前调用点全部更新。

### 9.2 内核 view 选择

新增两张 LPM trie，value 为视图哈希：

```rust
#[map]
static VIEW_V4: LpmTrie<[u8; 4], u32> =
    LpmTrie::with_max_entries(VIEW_TRIE_MAX_ENTRIES, 0);
#[map]
static VIEW_V6: LpmTrie<[u8; 16], u32> =
    LpmTrie::with_max_entries(VIEW_TRIE_MAX_ENTRIES, 0);
```

`VIEW_TRIE_MAX_ENTRIES = 65536`，与 ACL trie 同量级。配置校验同时把
`[[views]]` 的 `match_clients` 规则总数限制为 4096（`ViewCatalog::compile`
拒绝超限），既限制每请求的排序扫描，也避免一个配置把 map 撑满后静默失去
XDP 快路径。

`cache/lookup.rs::lookup` 在构造 `CacheKey` 前、通过 DNS gate 之后用已解析的
`src` 与 `family` 选视图（被用户态接管的包不做 LPM 查询）：

1. IPv4：`VIEW_V4.get(&Key::new(32, addr))`。
2. IPv6：若 `mapped_v4(&src6)` 命中，按 IPv4 查；否则
   `VIEW_V6.get(&Key::new(128, addr))`。
3. 未命中返回 0；per-CPU scratch 表读取失败时返回 `None`，包交给用户态选视图，
   不猜测 `default`。

这与 ACL 的 `decide` 使用同一套归一化逻辑。LPM 本身提供最长前缀匹配，
与用户态 `ViewCatalog::select` 的排序扫描结果一致。

### 9.3 用户态写入与生命周期

- 新增 `crates/doggy-dns-xdp/src/views.rs::XdpViews`，持有两张 trie；`apply(&ViewCatalog)`
  先清空再写每条 `(Cidr, id)`。与 `XdpAcl` 类似，但视图是静态配置，没有
  启用/禁用头，也不参与 `set_acl` 重建。
- `XdpManager::new` 与 `xdp::init` 增加 `&ViewCatalog` 参数，并在 attach 之前写入
  视图 map；写入失败返回错误，由现有的 `init` 路径降级为“不启用 XDP 快路径”
  并记录日志。
- `set_acl` / `reset` 只重建 ACL/RRL map，不动视图 map；ACL `bypass_cache`
  期间流量走用户态，视图选择照常。
- 全量重载程序（新进程启动）会按当前 `[[views]]` 重新写入。

### 9.4 回填与 stale refresh

- `RequestOutcome` 新增 `xdp_view_id: u32`（错误/未计算时为 0）。core 在请求开始时
  选好视图，链返回后统一写入一次；`XdpCacheMiddleware` 不再自己选视图，直接使用
  该字段。
- `compute_cache_entry` / `make_cache_key` 增加 `view_id`；中间件把它写进 key。
- stale 模式的过期条目 key 含视图，因此每个视图各自选举刷新 leader；
  回填请求带着客户端真实源地址进入用户态，命中同一个视图。
- `purge_names` 不看 `view_id`：按名字清理时清掉该名字的所有视图条目；
  `purge_all` 清整张 map。

## 10. 控制面

### 10.1 `flush_cache` 参数

`FlushCacheArgs` 增加：

```rust
/// 仅 `strategy = refresh` 有效；刷新哪一个视图，默认 default。
pub view: Option<String>,
```

- 与 `all = true` 或 `strategy = clear` 同时使用 → `invalid_params`。
- 未传 → `default`。
- 未知视图名 → `invalid_params`（由 handler 的 catalog 判定）。
- `CacheAdmin::flush_names` 增加 `view: Option<&str>`；
  `CacheFlushOutcome` 回显实际使用的视图名。
- `refresh` 通过 `resolve_in_process(..., view)` 走 `ViewOverride::Fixed`，
  并把 XDP 条目写在该视图的 key 下。

### 10.2 `clear` 语义

`clear` 没有视图维度：按名字清理会清掉该名字在所有视图的 SQL lazy 缓存和
XDP 条目；`all` 清空全部视图。文档中写明这一点。

## 11. 观测

- 查询完成日志增加 `view` 字段；`dns.resolve` span 增加 `dns.view`（先声明
  `Empty`，拿到 `request_info` 后 `record`）。
- 不新增 `sql.*` / `dns.xdp.*` 的 metric label：视图流量仍计入所属 zone。
- `/healthz` / `/readyz` 结构不变；`get_config` 能看到 `[[views]]`。

## 12. 错误处理与降级

| 场景 | 行为 |
|---|---|
| 配置错误（名称/CIDR/重复/哈希冲突/无 SQL 插件） | 启动失败，指出字段 |
| 请求未命中任何规则 | 用 `default` |
| 请求解析失败，走不到链 | 视图已在解析前选好（日志/span 已带）；错误响应按现有路径 |
| 数据库中未知视图行 | lazy 读不到；snapshot 跳过并 `warn` |
| 视图 map 写入失败 | XDP 初始化失败 → 不启用快路径，用户态照常 |
| 某视图在 DB 中没有任何行 | 等价于 `default`（全部叠加） |
| `flush_cache` 未知视图 | `invalid_params` |
| `flush_cache view` + `clear` | `invalid_params` |

## 13. 测试计划

### 13.1 单元

- `ViewCatalog`：最长前缀、IPv4-mapped 归一化、`default`、重复 CIDR 拒绝、
  哈希为 0/冲突拒绝、空视图列表。
- `ViewCatalog::select` 与内核 LPM 语义一致：同一组规则、同一组地址（纯单元
  测试覆盖用户态；内核一致性放到 XDP 集成）。

### 13.2 SQLite 集成

在 `crates/doggy-dns-sql/tests/` 增加 view 用例，lazy 与 snapshot 跑同一套：

- V 覆盖 A，查询 A 返回 V；查询 AAAA 回退 `default`。
- V 无该名字、`default` 有 → 返回 `default` 的记录。
- 两边都没有 → `NXDOMAIN`；任一边有名字但无类型 → `NODATA`。
- V 的 CNAME 追到 `default` 的目标；additional glue 跨视图。
- wildcard + `default` 精确名字的优先关系。
- `ANY` full 合并、minimal 合成。
- `default` 的 cut 对 V 生效；V 覆盖 cut NS。
- negative SOA / negative TTL 来自 `zones` 行。
- serial bump 后 lazy 与 snapshot 都看到新视图数据。
- 未知视图行被忽略（snapshot `warn`，lazy 不可见）。

### 13.3 PostgreSQL / MySQL

- 三套 schema 都更新；共享 suite（`tests/common/suite.rs`）增加一个 view case，
  每个后端跑同一组断言。
- 本地无 `DOGGY_TEST_PG_URL` / `DOGGY_TEST_MYSQL_URL` 时按现有规则跳过。

### 13.4 core / 控制面

- 捕获型 handler 记录收到的 `view`；不同源地址得到不同 id。
- `resolve_in_process` 的 `Fixed` 覆盖：即使源地址命中别的视图，也使用指定视图。
- `flush_cache refresh` 不传 view 刷 default；传 view 刷指定视图；`clear` + view
  被拒绝。

### 13.5 XDP

- 纯函数：`make_cache_key` 的 view 字段、`PurgeFilter` 忽略视图。
- root 集成（`--ignored`）：两个源网段命中不同视图，得到不同记录；同一问题在
  两个视图各有一条缓存。
- ACL 重建后视图 map 仍在；旧 pinned 条目（view=0）仍可命中。
- stale refresh 按视图各自选举 leader。

## 14. 实施顺序

1. `doggy-dns-basic`：`ViewConfig` / `ViewCatalog` / 校验 + 单元测试。
2. `doggy-dns-plugin` + `doggy-dns-core`：trait 加 `view`，catalog 选择，
   `RequestOutcome.xdp_view_id`，`resolve_in_process` 覆盖。
3. `doggy-dns-sql` lazy：schema、`ZoneSource`/`SqlStore`、cuts、cache/flight key。
4. `doggy-dns-sql` snapshot：按视图存储与合并 store。
5. `doggy-dns-xdp`：ABI 字段、eBPF view 选择、用户态 map、中间件回填。
6. 控制面 `view` 参数、测试、文档（`configuration.md`、`sql-zones.md`、
   `xdp.md`、`architecture.md`、`observability.md`、`AGENTS.md`）。

## 15. 风险与权衡

- **语义漂移**：lazy 与 snapshot 必须共用 7.1 的合并规则。用同一套集成用例
  覆盖两种模式；`ZoneStore` 仍是唯一读取接口。
- **内核/用户态选择不一致**：两边都做 IPv4-mapped 归一化，规则编译结果确定；
  root 集成测试兜底。
- **pinned map 复用**：`view_id = 0 = default` 让旧条目继续有效；视图名哈希
  避免重排漂移。新增/删除视图后旧条目最长存活一个 TTL，可接受。
- **lazy 双读**：`view != default` 时一次查询最多返回两行，而不是两次往返；
  命中率高的默认路径不受影响。
- **内存**：snapshot 只保存视图覆盖行，不复制 `default`；名字并集在查询时
  做两次集合判断，不预展开。
- **无 tombstone**：第一阶段接受；需要删除能力时再设计隔离视图或显式删除标记。

## 16. 文档更新

- `docs/configuration.md`：新增 `[[views]]` 章节、字段与限制。
- `docs/sql-zones.md`：schema、writer contract（view/无 tombstone/未知视图）。
- `docs/xdp.md`：view LPM map、`CacheKey.view_id`、pinned 复用语义。
- `docs/architecture.md`：请求到 SQL 的视图选择、叠加读取。
- `docs/observability.md`：`dns.view` 日志/span 字段，指标 label 不变。
- `AGENTS.md`：行为契约新增 Views 小节（选择、叠加、负向、XDP、刷新），
  并同步 SQL zones、XDP、`flush_cache` 相关条目。