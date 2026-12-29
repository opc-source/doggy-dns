# DNS 域名级权重解析设计

日期：2026-12-29
状态：已实现，见代码与 `docs/contracts/`
关联：`docs/sql-zones.md`、`docs/views.md`、`docs/xdp.md`、`docs/configuration.md`、`docs/contracts/`

## 1. 目标

1. SQL zone 的 A/AAAA 记录支持按权重选择：通过域名（owner name）级开关
   `names.weighted` 启用权重模式；开启后每次响应在用户态按记录权重随机
   返回 1 条。
2. 未开启开关（默认）时保持原行为：返回 RRset 的全部记录，忽略 `weight`。
3. 权重模式下 `weight = 0` 表示摘除该记录；RRset 内全部记录权重为 0 时
   返回带 SOA 的 NODATA；`weight` 默认 1，开启后未配置权重的多记录 RRset
   均匀随机选 1 条。
4. SQL 查询始终读取 RRset 的全部记录与权重；选择推迟到**每次用户态响应**，
   lazy cache 与 snapshot 都保存全量候选记录，不在缓存阶段冻结选中的单条。
5. 权重回答**绕过 XDP 缓存写路径**：内核只按问题缓存整条回答，命中会冻结
   选中的单条记录直到条目过期，无法在命中时重新抽样。
6. TTL 不在服务端运行时钳制：回答沿用 `rrsets.ttl`。开启权重模式时由管控台/
   运维同时把该 RRset 的 TTL 调低，使客户端与递归缓存在短周期内重新查询，
   从而体现权重分布。

## 2. 非目标

- Nacos / native / forward / recursive 的权重支持。
- TXT、MX、NS、CNAME 等非 A/AAAA 类型的加权或排序；SRV/MX 协议字段不变。
- 按 RRset（A 与 AAAA 分开）或按整个 zone 的开关；一个域名一个开关同时
  覆盖它的 A 与 AAAA。
- `additional` 胶水记录、referral 的 NS、full `ANY` 展开的加权，也不剔除
  其中的 `weight = 0` 记录。
- 精确加权轮询（WRR）或按客户端哈希的确定性路由；不引入每 RRset 状态表。
- XDP 内核侧加权，或对带权 RRset 保留 XDP 缓存。
- 缓存后保留“每次 lazy cache 命中随机”之外的其他状态；lazy 缓存本身继续
  缓存全量带权 RRset，直到其 TTL 过期。
- 管理面 API、`flush_cache`、`explain_query` 的权重字段展示。

## 3. 已确认决策

| 决策点 | 结论 |
|---|---|
| 语义 | 记录级加权解析，A/AAAA 多值记录每次响应选 1 条 |
| 适用类型 | 仅被查询的 A/AAAA 回答 RRset（含 wildcard、CNAME 链终点） |
| 后端范围 | 仅 SQL zones（lazy + snapshot） |
| 启用方式 | 域名级开关 `names.weighted`（默认 0）：关时返回全部记录；开时按权重选 1 条 |
| 视图语义 | view 行或 default 行任一 `weighted = 1` 即开启（视图不能取消 default 的开关） |
| 权重取值 | 整数 `0..=100`，默认 1；权重模式下 0 摘除，全部为 0 返回 NODATA |
| SQL 查询 | 始终读出该 RRset 全部记录与权重，不预先选择 |
| 选择时机 | 用户态最终响应阶段（`doggy-dns-core` 构造响应前），每次响应独立抽样 |
| lazy cache | 缓存全量带权候选回答（`CachedValue::Weighted`）；命中不冻结选择 |
| snapshot | 返回全量带权候选回答；每次查询由用户态抽样 |
| XDP | 权重回答不写 XDP 缓存（admission 记为 `Rejected`） |
| TTL | 服务端不钳制，沿用 `rrsets.ttl`；开启权重模式时由管控台/运维调低 TTL |
| `rotate_answers` | 加权回答只含 1 条 A/AAAA，尾部长度不足 2，天然空转 |

## 4. 数据模型与 schema

`names` 表增加域名级开关，`records` 表增加权重：

```sql
-- names
weighted INTEGER NOT NULL DEFAULT 0 CHECK (weighted IN (0, 1))

-- records
weight INTEGER NOT NULL DEFAULT 1
    CHECK (weight BETWEEN 0 AND 100)
```

- 开关粒度是 owner name：`names` 行是 `(zone_id, view, name)` 维度，一行的
  `weighted` 同时覆盖该域名的 A 与 AAAA。
- 三份 schema 同步更新：`schema.sql`（SQLite）、`schema.postgres.sql`、
  `schema.mysql.sql`（沿用现有 `BIGINT NOT NULL DEFAULT 0 CHECK (... IN (0, 1))`
  的布尔约定）。
- 服务不执行迁移（且尚未上线）：部署前直接应用新的 schema 文件即可。
- 常量 `MAX_RECORD_WEIGHT: u32 = 100` 放在 `doggy-dns-sql/src/limits.rs`。
- `records` 主键仍为 `(rrset_id, ordinal)`；`weight` 是行属性。
- 现有显式列写入语句依赖默认值；需要权重的测试夹具显式写这两列。

### 域名与视图规则

- 开启开关需要在对应域名上存在 `names` 行：default 基线的 `names` 行管
  default，view 的 `names` 行可额外为该 view 开启。只有 `rrsets` 行、没有
  `names` 行的域名视为未开启。
- view 合并取并集：view 行或 default 行任一 `weighted = 1`，该视图下的域名
  即开启权重模式；view 不能关闭 default 已开启的开关。
- apex 默认无需 `names` 行；要让 apex 的 A/AAAA 进入权重模式，为 apex 写入
  `names` 行（`is_cut = 0`，`weighted = 1`）即可。
- 启用的名字若在 view 中以自己的 RRset 覆盖 default，使用 view 自己记录的
  `weight`；未开启的名字照常合并返回全部记录。

### 读取校验

- `names.weighted` 从 `i64` 解释为 `0/1`，其他值按坏数据处理
  （`invalid_zone(origin, "name weighted")`）。
- `records.weight` 从 `i64` 解释为 `u32`；小于 0 或大于 `MAX_RECORD_WEIGHT`
  时按坏数据处理（`invalid_zone(origin, "record weight")`），即使所在域名
  未开启权重模式也校验。
- 两者 lazy 读返回错误，snapshot 构建拒绝该 zone，与现有 corrupt record
  语义一致。数据库 CHECK 是第一道防线，Rust 校验防御绕过约束或 SQLite
  动态类型写入的脏数据。

## 5. 加权回答的表示与选择算法

### `AuthorityResponse::Weighted`

`doggy-dns-plugin/src/response.rs` 增加一个正向回答变体：

```rust
AuthorityResponse::Weighted {
    answers: Arc<[Record]>,
    additionals: Arc<[Record]>,
    /// `answers[start..]` 是带权的 A/AAAA RRset，前面是 CNAME 链等前缀。
    start: usize,
    /// 与 `answers[start..]` 一一对应的权重数组。
    weights: Arc<[u32]>,
    /// 非权威 overlay 在链处理后置为 true（AA=0/RA=1）。
    overlay: bool,
}
```

- SQL query 在权重模式下返回该变体，`answers` 保留**全部**候选记录（包括
  `weight = 0` 的记录），`weights` 是原始权重。
- `enter_chain` 对非权威 owner 把 `overlay = false` 转为 `overlay = true`，与
  现有 `Answer -> Overlay` 规则一致；权威 owner 原样保留。
- 全 0 权重不产生 `Weighted`：SQL query 已经返回 `Negative`（NODATA）或
  `ChainedNegative`（CNAME 链 + SOA）。
- full `ANY`、additional 胶水、referral 仍是普通 `Answer` / `Referral`。

### 选择算法

纯函数 `pick_index(weights: &[u32], roll: u64) -> Option<usize>`
（`doggy-dns-plugin/src/weight.rs`）：

1. `total = sum(weights as u64)`；`total == 0` 返回 `None`。
2. `r = roll % total`。
3. 按记录顺序累加正权重，返回第一个使累加和 `> r` 的下标；`weight = 0`
   永远不会被选中。
4. 只有一条正权重记录时恒返回它。

- 权重和用 `u64`：上限 1024 条 × 100 远小于 `u64`。
- 随机源：进程级原子 SplitMix64 步进，首次使用时用当前时间 + 进程号播种，
  不引入新依赖，无锁且并发安全。
- 响应解析函数 `resolve_weighted(answers, start, weights) -> Arc<[Record]>`：
  校验 `start <= len` 且 `weights.len() == len - start`，用
  `pick_index(weights, next_roll())` 选中下标，返回
  `answers[..start] + answers[start + index]` 的新 `Arc<[Record]>`。不变量
  非法或全 0 时退回返回原始 `answers`（SQL 已保证不会走到全 0）。
- 测试通过给 `pick_index` 传入确定的 `roll` 精确断言桶边界。

## 6. SQL 查询路径

### `ZoneStore` 与 `RecordSet`

`query.rs` 中 lazy 与 snapshot 共用的 `RecordSet` 携带权重侧表与开关：

```rust
pub(crate) enum RecordSet {
    Shared {
        records: Arc<[Record]>,
        weights: Arc<[u32]>,
        weighted: bool,
    },
    Owned {
        records: Vec<Record>,
        weights: Vec<u32>,
        weighted: bool,
    },
}
```

- 权重数组只对 A/AAAA 收集并与 `records` 下标一一对应；非 A/AAAA 的 RRset
  权重数组为空，但 `weight` 列仍照常校验，语义上忽略权重。
- lazy：`load_records` 在同一条 SQL 中通过
  `CROSS JOIN (SELECT COALESCE(MIN(weighted),0), COALESCE(MAX(weighted),0)
  FROM names WHERE zone_id = ? AND name = ? AND view IN (?, 'default'))`
  读取 view/default 并集开关，并在 Rust 侧校验 0/1（非法值返回
  `invalid_zone`）；不再为 A/AAAA 查询额外发一条 `names` SQL。
- snapshot：`ViewData` 增加 `weighted_names: HashSet<LowerName>`；构建 names
  时校验 `weighted` 为 0/1，把 `weighted = 1` 的行插入对应 view 的集合；
  `MergedSnapshotStore::rrset` 直接根据查找名计算 `RecordSet.weighted`。
- 开关判定使用**存储 RRset 的 owner name**：精确命中用查询名；wildcard
  合成用 `*` 通配名的 `names` 行；CNAME 链用链终点 RRset 的 owner name。

### 回答构造

- `ZoneStore::rrset` 返回携带权重与开关的 `RecordSet`；snapshot 构建查询增加
  `c.weight`，仅 A/AAAA 记录保留权重数组（并计入 bytes 估算）。
- 在 `query::answer` 的三处 A/AAAA 回答点（精确命中、wildcard 合成、CNAME
  链终点）根据 `RecordSet.weighted()` 同步决定：
  - 开关关闭或非 A/AAAA：原样返回全部记录，走现有零拷贝路径。
  - 开关开启且存在正权重记录：保留全部候选记录及其 `rrsets.ttl`，
    构造 `AuthorityResponse::Weighted`：精确/wildcard 的 `start = 0`；
    CNAME 链的 `start` 等于链前缀长度，`answers` 为前缀 + 全部候选记录。
    精确命中时 snapshot 的 `Arc<[Record]>` / `Arc<[u32]>` 直接共享，不克隆
    候选记录；wildcard/链路径直接取走 `Vec<Record>`，避免 Arc↔Vec 二次拷贝。
  - 开关开启但全部权重为 0：精确/wildcard 返回 NODATA（`Negative`），
    CNAME 链返回 `ChainedNegative`（保留链 + SOA）。
- 全 `ANY`、additional、referral 不读取权重、不改变 TTL；`all_rrsets` 丢弃
  权重数组。
- 服务端不修改记录 TTL；`records.ttl` 来自 `rrsets.ttl`，由管控台/运维在
  开启权重模式时调低。

## 7. 缓存、XDP 与回答旋转

### lazy cache

- `CachedValue` 增加：

```rust
CachedValue::Weighted {
    answers: Arc<[Record]>,
    additionals: Arc<[Record]>,
    start: usize,
    weights: Arc<[u32]>,
}
```

- `cached_form` 把 `AuthorityResponse::Weighted`（overlay 恒为 false，来自
  source）映射到该变体；字节统计包含 `weights` 数组（每项 4 字节）。
- `to_response()` 还原 `AuthorityResponse::Weighted { overlay: false, .. }`；
  缓存命中时返回完整带权候选记录，由用户态每次响应重新抽样，不冻结结果。
- 缓存 TTL 沿用现有 `min_ttl(answers/additionals)`，即 `rrsets.ttl`；管控台在
  开启权重模式时调低该 TTL，lazy cache 刷新周期随之缩短。
- `flush_cache refresh` 重新读取并重建权重元数据，`clear` 照常清空。

### core 响应与 XDP 绕过

- `handler/response.rs::send_response` 增加 `AuthorityResponse::Weighted`
  分支：
  - 调用 `resolve_weighted(&answers, start, &weights)` 得到单条 A/AAAA 回答；
  - `overlay = true` 用 `ResponseClass::Recursive`（AA=0/RA=1），否则用
    `ResponseClass::Authoritative`（AA=1/RA=0）；
  - 调用 `emit` 时传入 `bypass_xdp = true`。
- `emit` 增加 `bypass_xdp: bool` 参数；`gate_plan` 收到后：
  - `bypass_xdp = true` 时强制 `xdp_admission = Some(XdpAdmission::Rejected)`、
    `xdp_shape = None`，不生成 XDP payload，`response_bytes = None`；
  - 其余响应（`Answer`、`Overlay`、`Negative` 等）传 `false`，行为不变。
- `RequestOutcome.xdp_admission` 因此为 `Some(Rejected)`，
  `XdpCacheMiddleware::after_request` 直接返回，不向内核 map 写入权重回答。
- `response.rotate_answers`：权重回答选出单条 A/AAAA，尾部长度 1，旋转
  空转；其他来源的多记录回答照旧旋转。

## 8. 已确认语义表

| 域名开关 | 场景 | 结果 |
|---|---|---|
| 关闭（默认） | 任意 | 返回 RRset 全部记录，忽略 `weight`（含 `weight = 0`） |
| 开启 | 正权重记录 ≥ 1 | 每次响应选 1 条；沿用 `rrsets.ttl`；绕过 XDP |
| 开启 | 全部 `weight = 0` | NODATA；CNAME 链场景保留链并回 SOA |
| 开启 | 单条正权重记录 | 恒返回该记录 |
| 开启 | 非 A/AAAA | 忽略权重，返回全部记录 |

## 9. 受影响代码

| 文件 | 变更 |
|---|---|
| `crates/doggy-dns-sql/schema*.sql` | `names.weighted`、`records.weight` 列与 CHECK |
| `crates/doggy-dns-plugin/src/weight.rs`（新）、`response.rs` | `pick_index`/随机源、`Weighted` 变体、`resolve_weighted`、`enter_chain` |
| `crates/doggy-dns-core/src/handler/response.rs` | `Weighted` 分支、`emit` 的 `bypass_xdp`、admission `Rejected` |
| `crates/doggy-dns-sql/src/limits.rs` | `MAX_RECORD_WEIGHT` |
| `crates/doggy-dns-sql/src/query.rs` | `RecordSet` 权重与开关、同步权重组装、全 0 NODATA |
| `crates/doggy-dns-sql/src/store.rs` | 读取/校验 `weight`、`load_records` 内联权重开关 SQL |
| `crates/doggy-dns-sql/src/zone.rs` | snapshot 读取/校验 `weighted` 与 `weight`、bytes |
| `crates/doggy-dns-sql/src/snapshot.rs` | `ViewData.weighted_names`、`SnapshotRrset` 权重 |
| `crates/doggy-dns-sql/src/lazy/{cache.rs}`、`lazy/handler/{mod.rs,resolve.rs}` | `CachedValue::Weighted`、retired 匹配 |
| 既有测试中的 exhaustive match | 补充 `Weighted` 分支 |

## 10. 文档与契约

- `docs/contracts/sql-zones.md`：域名级开关、权重语义、全 0 NODATA、
  lazy 缓存带权记录与每次响应抽样、ANY/胶水例外。
- `docs/sql-zones.md`：新增“记录权重”小节，说明 schema 两列、开关与视图
  并集、apex 需 names 行、取值范围、坏数据 fail-closed；TTL 沿用
  `rrsets.ttl`，开启权重模式时由管控台/运维调低。
- `docs/views.md`：view/default 开关并集与权重随行归属。
- `docs/contracts/xdp-cache.md`、`docs/xdp.md`：权重回答绕过 XDP 缓存，
  kernel 不再冻结选中的单条记录。
- `docs/contracts/response-shaping.md`：加权回答只含 1 条 A/AAAA，
  `rotate_answers` 空转。

## 11. 测试计划

- schema 契约：`names.weighted`、`records.weight` 默认值与 CHECK 拒绝非法值。
- 权重纯函数：桶边界、0 权重跳过、全 0 `None`、单条正权重、取模。
- plugin `response`：`Weighted` 解析选 1 条并保留 CNAME 前缀、overlay 类、
  `enter_chain` 非权威转 `overlay = true`、非法/全 0 回退不 panic。
- SQL query（fake `ZoneStore`）：开关关闭原样返回全部；开关开启返回
  `Weighted`（全部候选 + 权重 + `start`，TTL 保持记录原值）；全 0 返回
  NODATA / `ChainedNegative`；A/AAAA 共享开关；非 A/AAAA、full `ANY`、
  additional 不受影响。
- lazy / snapshot SQLite 集成：`source.lookup` / `snapshot.answer` 返回
  `Weighted` 且 lazy 缓存重复命中仍保留全量候选（不冻结）；TTL 沿用
  `rrsets.ttl`；wildcard/CNAME 的 `start`；view 并集；坏数据 fail-closed。
- core：权重 `Weighted` 响应返回单条记录，`RequestOutcome.xdp_admission ==
  Some(Rejected)` 且 `response_bytes == None`（开启 XDP 时）；重复响应用单条
  正权重记录可断言结果。
- 全量：`cargo fmt --all`、`cargo clippy --all-features --all-targets -- -D warnings`、
  `cargo test --workspace`、`cargo bench --no-run --workspace`。

## 12. 后续可选

- Nacos 实例 weight 映射到 A/AAAA 记录。
- 按客户端哈希的确定性分流，或配置化采样粒度。
- `flush_cache` 针对加权域名的批量清理辅助。
