# 插件 zone 路由、Nacos 命名与 SQL zone 发现

- 状态：已实现（2026-12-14）
- 日期：2026-12-14
- 影响面：`[[plugins]]` 配置契约、authority 链路由、`native`/`forward` 的 hosts 行为、`nacos` 名字映射、`sql` zone 集合、配置校验、控制面快照、文档与示例

## 1. 背景

当前实现有三个互相牵连的问题：

1. `zones` 目前只有 `sql` 使用，而且被当作必须存在的拥有列表：数据库里新增 zone 必须改配置并重启。`native`/`forward` 则对所有名字生效，既不能把不同目标做 per-zone 转发，也不能把 `native` 限制在内部域。
2. `nacos` 用单值 `dns_zone`，DNS 名固定为 `<service>.<group>.<namespace>.<zone>`。`group`/`namespace` 两个标签只与配置做比较，不参与路由；一个插件本来就只服务一个 pair，这两个标签是纯装饰，却要求每个查询名都写死它们。
3. hickory-resolver 0.26 在 `use_hosts_file` 默认 `Auto` 时会载入系统 hosts。`native` 与 `forward` 都使用默认 options，因此**显式上游的 `forward` 也会被本机 `/etc/hosts` 覆盖**；hosts 记录 TTL 固定为 86400。问题是隐式且不可预期的。

另外，zone 名字校验目前允许省略尾点、大小写混写、`_` 和首尾 `-`；`validate.rs` 与 `src/plugins.rs` 各自做一次 strip/append，容易漂移。

目标：

1. 所有 kind 统一用 `zones` 表达「本 entry 参与匹配的 zone 集合」；`sql` 的 `zones` 改为**可选前置过滤**，数据库里的 `zones` 表才是集合的权威来源。
2. `native` 读 `/etc/hosts`，`forward` 不读；hosts 只在启动时读取一次，其 TTL 不做额外钳制。不新增配置项。
3. `nacos` 改为 `zones` 列表，DNS 名 `<service>.<zone>`，`group`/`namespace` 只作为客户端配置。
4. zone 名字必须符合 FQDN 规范并带结尾 `.`，校验与运行时共用同一个解析函数。

非目标见 §11。

## 2. 配置契约

### 2.1 统一 `zones`

`PluginConfig.zones: Vec<String>` 对四种 kind 都生效：

| kind | `zones` | 省略或空 | 含义 |
|------|---------|----------|------|
| `native` | 可选 | 全匹配 | 只处理落在这些 zone 下的名字；hosts 与上游查询都受此限制 |
| `forward` | 可选 | 全匹配 | 只处理落在这些 zone 下的名字 |
| `nacos` | 必填非空 | 报错 | 拥有的 zone 列表；每个 zone 有独立的 apex SOA/NS |
| `sql` | 可选 | 无过滤 | 前置过滤：只服务数据库中存在的 zone；数据库 `zones` 表是集合的权威来源 |

- 每个值都必须满足 §3 的规范。
- 对 resolver（`native`/`forward`），显式 `zones = []` 等价于省略，表示全匹配；要停用插件请用 `enabled = false`。
- 对 `sql`，`zones = []` 等价于省略，表示不过滤；实际服务集合由数据库 `zones` 表决定（见 §6）。
- 一个 resolver entry 可以列出多个 zone；查询进入 entry 前按 label 后缀匹配。
- `zones` 只决定「入口」。`forward` 内部 hickory resolver 追 CNAME 时仍可能跨越 zone 边界（见 §4）。

### 2.2 移除 `dns_zone`

- 删除 `PluginConfig::dns_zone`、`NACOS_DEFAULT_DNS_ZONE` 及其导出。
- 不提供兼容别名。旧配置出现 `dns_zone` 时由 `deny_unknown_fields` 在反序列化阶段报错。
- `nacos` 配置示例变化：

```toml
# 旧
[[plugins]]
kind = "nacos"
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
dns_zone = "nacos.local"

# 新
[[plugins]]
kind = "nacos"
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos.local."]
```

per-zone 转发的典型配置（顺序即优先级，具体在前、兜底在后）：

```toml
[[plugins]]
kind = "forward"
upstream = ["10.0.0.53:53"]
zones = ["corp.example."]

[[plugins]]
kind = "forward"
upstream = ["1.1.1.1:53"]
zones = ["."]
```

SQL 的 `zones` 是可选过滤（省略表示服务数据库中的全部 zone）：

```toml
[[plugins]]
kind = "sql"
database_url = "sqlite:///var/lib/doggy-dns/zones.db"
zones = ["example.com.", "corp.internal."]
```

### 2.3 按 kind 收紧字段

- `PluginConfig` 增加 `#[serde(deny_unknown_fields)]`（根配置、ACL、view 已经这样做）。
- 每个 kind 只接受自己真正读取的字段：

| 字段 | native | forward | nacos | sql |
|------|--------|---------|-------|-----|
| `kind`、`enabled`、`authoritative`、`zones` | ✓ | ✓ | ✓ | ✓ |
| `cache_size` | ✓ | ✓ | | ✓ |
| `min_ttl` | ✓ | ✓ | | |
| `max_ttl` | ✓ | ✓ | ✓ | |
| `upstream` | | ✓ | | |
| `server_addr`、`namespace`、`group`、`service_pattern`、`nameservers` | | | ✓ | |
| `database_url`、`any`、`metadata_refresh_interval_secs`、`query_timeout_secs`、`max_connections`、`max_inflight_lookups`、`max_cache_bytes`、`max_stale_secs`、`min_cache_ttl_secs`、`negative_cache_ttl_secs` | | | | ✓ |

- `max_ttl` 对 `native`/`forward` 是上游答案上限，对 `nacos` 即合成记录（含 apex 与 negative TTL）的 TTL，默认仍为 6 秒；`min_ttl` 只被 resolver 读取。`sql` 设置两者均被拒绝。
- `enabled = false` 的 entry 继续跳过语义校验（保持现状），但未知字段仍在反序列化阶段报错。
- 这项收紧会让少量现有测试配置报错（例如在 SQL 上写 `dns_zone`）；它们本来就期望被拒绝，测试改为断言反序列化错误即可。

## 3. zone 名字规范与共享解析

### 3.1 规则

- 绝对域名，必须以 `.` 结尾；根 zone 只有 `.`。
- 大小写不敏感；运行时统一规范化为小写。
- 去掉根点后不超过 253 字节（含根点的文本不超过 254）。
- 每个 label 1..=63 字节，只允许 `[A-Za-z0-9-]`，不得以 `-` 开头或结尾，不允许空 label。
- 不允许 `_`、`*`、空白、非 ASCII；IDN 请使用 punycode。
- `.` 只允许出现在 `native`/`forward` 的 `zones`；owner（`nacos`/`sql`）配置 `.` 报错。

### 3.2 共享 API

在 `crates/doggy-dns-basic` 新增：

```rust
/// 返回 canonical 小写 FQDN（含结尾点）。
pub fn normalize_zone_name(input: &str) -> anyhow::Result<String>
```

- `validate.rs` 用 field 路径包装错误，例如
  `plugins[1] (nacos).zones[0] 'nacos.local': zone name must end with '.'`。
- `src/plugins.rs` 构建 authority 时也调用它；禁止再手写 `strip_suffix('.')` / `format!("{zone}.")`。
- nameserver 名字继续使用现有的宽松处理（允许省略尾点、自动补点），不套用 zone 规则。

### 3.3 冲突规则

- 同一插件内重复（大小写不敏感）→ 错误。
- 已启用 owner 之间，基于**显式配置**的 zone 精确重复（`nacos↔nacos`、`nacos↔sql`、`sql↔sql`）→ 错误，包括 namespace/group 不同的情况，避免第一个插件静默赢。
- `sql` 未配置过滤时，实际集合在运行期由数据库决定，配置期无法检查；与其他 owner 的重叠按链顺序决定。需要消歧时给 `sql` 配 `zones` 过滤，或用顺序表达意图。
- resolver 与 owner 之间、resolver 与 resolver 之间重复 → 不报错；按链顺序决定。`.` 允许多个 resolver 出现，用于 fallback。
- 跨插件的父子 zone（如 `example.com.` 与 `sub.example.com.`）允许，由链顺序决定谁先匹配；文档说明。

## 4. 链路由

### 4.1 `ZoneSet`

在 `crates/doggy-dns-plugin` 新增：

```rust
pub struct ZoneSet { zones: Vec<LowerName> }

impl ZoneSet {
    pub fn new(zones: Vec<LowerName>) -> Self;
    /// 空集合匹配所有名字（resolver 的全匹配）。
    pub fn contains(&self, name: &LowerName) -> bool;
    /// 最长的匹配 zone；空集合返回 None。`nacos` 剥后缀用它。
    pub fn longest_match(&self, name: &LowerName) -> Option<&LowerName>;
}
```

匹配按 label 从右向左比较，不分配内存；`name == zone` 也算命中（apex 属于 zone）。

### 4.2 `ZoneScopedAuthority`

在同一 crate 新增包装：

```rust
pub struct ZoneScopedAuthority {
    inner: Arc<dyn AuthorityHandler>,
    zones: ZoneSet,
}
```

语义：

- `lookup`：`zones.contains(name)` 为假 → `Skip`；为真 → 原样委托 `inner`。
- `is_authoritative_for`：在范围内委托，否则 `false`。
- `is_authoritative`、`is_recursive`：直接委托。
- `zones` 为空时包装仍可省略（构建时直接注册 `inner`），行为等价。

### 4.3 构建

`src/plugins.rs` 为每个启用的 entry 应用它自己的 `zones`。`nacos` 的集合非空；`sql` 的包装集合来自配置过滤（可为空，实际服务集合由 §6 的 DB 集合决定）；resolver 可能为空。`AuthorityChain` 本身不改。

语义约定：

- 配置顺序是唯一优先级，不是「最长后缀优先」。具体 zone 放前面，catch-all 放后面。
- 所有 entry 都 Skip 时仍是现有的 `REFUSED`。
- 错误路径的 AA 由 `is_authoritative_for` 决定；范围外不会产生 `Break(Err)`，包装额外返回 `false` 只是防御。
- CNAME：`zones` 只限制入口。`forward` 内部 hickory resolver 会继续追 CNAME，可能问到入口 zone 之外的名字；文档必须写明。
- XDP：内核缓存按 qname 存取，没有 zone 维度。修改 `zones` 后不需要清内核缓存，条目按自身 TTL 收敛。本设计不改 XDP。
- `flush_cache` `refresh`：名字不在任何启用 entry 的 zone 内时，链以 `REFUSED` 结束，refresh 返回相应失败；语义不变。

## 5. Nacos

### 5.1 名字映射

- DNS 名格式改为 `<service>.<zone>`。
- 从右侧按 label 匹配配置的 zone 集合，取**最长**匹配（`ZoneSet::longest_match`）。
- service 是 zone 以上剩余的全部 label，用 `.` 连接，至少 1 个 label。
- 每个 service label 仍拒绝控制字符、点转义（label 内出现 `.`）和非 UTF-8，规则不变。
- 不再比较 `group`/`namespace` 标签，也不再要求 zone 以上恰好两个 label。
- `service_pattern` 继续以整个 service 名匹配；dotted service 只有 pattern 放宽后才能到达 Nacos。
- 应答规则不变：
  - apex：`SOA` 返回配置构建的 SOA；`NS` 返回配置的 apex NS（为空则 NODATA）；其余类型 NODATA。
  - zone 内未知 service → 权威 `NXDOMAIN`。
  - 已知 service 但无可用实例（空列表）→ `NODATA`（`CatalogAnswer` 层能力）。生产 watcher 的缓存读不区分「未知 service」与「已知但无健康实例」，两者都按 `NXDOMAIN`；该分支仅用于能区分空列表的目录实现。
  - `CatalogAnswer::Unavailable` → `SERVFAIL`，不得负缓存。
  - 非 `A`/`AAAA` → `NODATA`。

### 5.2 authority 结构

- `NacosAuthority::with_nameservers(catalog, zones: Vec<LowerName>, ttl, nameservers)`（`ttl` 取自配置 `max_ttl`，默认 6 秒）。
- 每个 zone 构建一份 `apex_soa` 与 `apex_ns`（NS 集与 TTL 共用配置；SOA MNAME 仍取第一个 nameserver，无则取 zone 自身）。
- `lookup` 先用 `ZoneSet::longest_match` 找 zone；无匹配 → `Skip`；再按 apex / 子名两条路径处理。
- 删除 `NacosAuthority` 的 `group`、`namespace` 字段（它们只属于 watcher）。
- `service_name_from_name(name, zone)` 去掉 `group`/`namespace` 参数。

### 5.3 watcher 与 live state

- 每个 `nacos` 插件仍只有一个 `NacosServiceWatcher`（namespace + group + filter），由多个 zone 共享。
- `AuthorityBuild.watchers` 的 key 从 zone 改为插件名 `nacos[{i}]`；`build_live_state` 的 signal 名称随之改变。
- `subscribed_count` 按插件统计，不再按 zone 复制。

### 5.4 常量

- 删除 `NACOS_DEFAULT_DNS_ZONE`。`server_addr`/`namespace`/`group` 的默认值保留：校验仍要求显式配置，默认值只供控制面快照使用。

## 6. SQL zone 集合

### 6.1 有效集合

- 数据库 `zones` 表是权威来源：有效服务集合 = `SELECT name FROM zones`；若配置了 `zones` 过滤，则取交集。
- `zones` 不再表示「拥有的 zone」，只是前置过滤。过滤项在 DB 中不存在时忽略，启动时每项一条 `warn`；之后该 zone 出现在 DB 中会自动开始服务。
- `zones` 省略或为空表示不过滤。
- `zones` 中的每一项仍按 §3 校验；同一插件内重复报错。

### 6.2 发现与刷新

- 启动时枚举一次；每个 metadata 刷新周期（`metadata_refresh_interval_secs`）再枚举一次。
- 新增的 zone 加入路由集合（存在过滤时还须落在过滤内）：读取 metadata，按 `load_mode` 安装 lazy 或 snapshot handler；snapshot 在该轮构建。
- 从 DB 删除的 zone 保留为 tombstone：handler 被移除，路由集合仍包含它，其下查询按插件默认类给出 `SERVFAIL`（owner 默认 `Break`，overlay 默认 `Continue`），行恢复后自动恢复。这样删除不会把内部名字泄漏给后续插件，也不会产生负缓存。
- 新增 lazy zone 或发生 lazy/snapshot 模式翻转时，按新的 lazy zone 数重新执行 `LazyZoneConfig::split`，并重建当前所有 lazy handler（缓存、epoch 与每 zone 计数重置）；snapshot handler 不参与分片。删除（tombstone）不触发重建，空出的预算留到下次重启。
- 变更探测：
  - SQLite 继续使用 `PRAGMA data_version`。
  - PostgreSQL/MySQL 的探测清单来自 `zones` 表（有过滤时 `WHERE name IN (...)`，否则全表），比较 name/serial/authoritative/load_mode；清单变化（新增或删除）触发 metadata 轮。
  - `Inner.configured_names` 由 `filter: Option<Vec<String>>` 取代，探测与枚举共用它。

### 6.3 数据库不可用

- 启动时 DB 不可用：
  - 配置了过滤：过滤项作为临时集合，查询这些名字返回 `SERVFAIL`；过滤范围外 `Skip`。
  - 未配置过滤：集合未知，用 `set_known = false` 标记，所有名字返回 `SERVFAIL`（`Continue` 或 `Break` 取决于插件默认），不会以 `Skip` 静默放行，避免内部名字落进后面的 `forward`。
- 首次成功枚举后 `set_known = true`；之后枚举失败保留上次集合，不回退到未知状态。
- 有过滤时，首次成功枚举会把「过滤中存在、DB 中不存在」的项从临时集合移除并 `warn`（仅当启动时 DB 不可用、使用过临时集合）。

### 6.4 校验与控制面

- `zones` 可选；存在时逐项按 §3 校验，plugin 内重复报错。
- 删除启动期「配置的 zone 在 DB 中缺失 → 报错」的检查，改为忽略并 `warn`。
- `SqlSnapshot.configured` 语义改为「当前有效集合大小（含 tombstone）」；live signal 的 `configured` 字段与控制面文档同步措辞。
- `SqlDetails.zones` 仍表示配置的过滤列表，空数组表示不过滤；实际服务集合只在 live signal 中报告。

## 7. native / forward 与 hosts

- `native`：`ResolverOpts.use_hosts_file = ResolveHosts::Always`。不新增配置项。
- `forward`：`use_hosts_file = ResolveHosts::Never`，本机 hosts 不再覆盖上游答案。
- hosts 记录沿用 hickory 的固定 TTL（86400）。hosts 只在构建 resolver 时读取一次、没有动态刷新，额外钳制收益很小，因此 `lookup` 直接返回 `AuthLookup::Resolved(lookup)`；普通 DNS 答案仍受 resolver 的 `positive_max_ttl` 限制。
- hosts 命中同样受 `zones` 约束（§4 包装），并按 External 处理：`AA=0`、`RA=1`。
- hickory 在构建 resolver 时一次性读取 hosts；修改 `/etc/hosts` 需要重启进程。本次不做热加载、不做自定义 hosts 路径、不加配置项。
- PTR 仍由 hickory hosts 支持。
- hosts 不进入 resolver 缓存，`flush_cache` 也不会重新加载它。

## 8. 控制面、观测与文档

- `crates/doggy-dns-control` 的 `NacosDetails`：`dns_zone: String` 改为 `zones: Vec<String>`；`NativeDetails`、`ForwardDetails` 增加 `zones: Vec<String>`（空数组表示全匹配）。快照输出 canonical 小写 FQDN（配置已通过校验，调用 `normalize_zone_name` 并以 `expect("validated zone name")` 取值）。
- chain entry 名字唯一化，避免两个 `forward` 配同一 upstream 时重名：
  - `native[{i}]`
  - `forward[{i}][<upstreams>]`
  - `nacos[{i}]`
  - `sql[{i}]`（过滤为空）或 `sql[{i}][<filter>]`（有过滤时拼上过滤列表）
  
  `handler_name`、`dns.authority` 标签值、日志与控制面 live signal 随之变化；`docs/observability.md` 中涉及 handler 名称的示例同步更新。不新增 metric label（`dns.authority` 已存在）。
- `SqlDetails.zones` 继续表示配置的过滤列表，空数组表示不过滤；实际服务集合只在 live signal（`SqlSnapshot`）中报告。
- 文档同步：`configuration.md`/`architecture.md`/`sql-zones.md`、`AGENTS.md`、`README.md`、示例配置与相关测试说明。

## 9. 测试覆盖

- 配置校验（`crates/doggy-dns-basic/tests/{zone_name_test,config_test}.rs`）：§3.1 规则逐项、按 kind 的 `zones` 必填/可选、未知与跨 kind 字段拒绝、owner 重复、SQL 缺失过滤项不致命。
- 链路由（`crates/doggy-dns-plugin/tests/zone_scope_test.rs`）：范围外 `Skip`、范围内委托、错误路径、配置顺序、空集合全匹配。
- Nacos（`crates/doggy-dns-nacos/tests/`）：`<service>.<zone>` 映射、多 zone 最长匹配与独立 apex、overlay 三种结果、`*.` 不按 apex 处理、e2e 查询名同步。
- native/forward（`crates/doggy-dns-plugin/tests/`）：hosts 命中返回地址；forward 对同一 hosts 名返回 mock 哨兵，证明不读 hosts（`localhost.` 受 RFC 6761 特例影响，不能用作探针）。
- SQL（`crates/doggy-dns-sql/tests/` 与后端 suite）：DB 集合无过滤/交集、运行期新增删除与 tombstone 恢复、临时过滤集合替换、未知集合全 SERVFAIL、lazy 分片重建、snapshot 发现、PG/MySQL 探测新增删除。
- 其他：`views_e2e` 与 `sql_e2e_load` 使用带尾点配置，语义不变。

## 10. 破坏性变更与迁移

- `[[plugins]]`：
  - `nacos` 的 `dns_zone` 删除 → `zones`（必填）；`native`/`forward`/`sql` 的 `zones` 可选。
  - `sql` 的 `zones` 从「必须非空的拥有列表」变为「可选前置过滤」；数据库 `zones` 表成为集合的权威来源。
  - `sql` 的 `zones` 若配置，现在必须带尾点；`"example.com"` 会报错，需改为 `"example.com."`。
  - 与 kind 不匹配的字段（如 `native` 上的 `upstream`）现在报错。
- SQL 运行时：
  - 无过滤时服务数据库中的全部 zone；运行期新增 zone 在下一 metadata 轮自动生效。
  - 显式过滤项在 DB 中缺失不再导致启动失败，只记 `warn`。
  - 无过滤且启动时 DB 不可用：所有名字 `SERVFAIL`，直到首次成功枚举。
- 其他运行时：
  - `forward` 不再读取本机 `/etc/hosts`，同名答案可能变化。
  - `native`/`forward` 若配置了 `zones`，范围外名字会 `Skip`，最终可能以 `REFUSED` 结束。
- Nacos：
  - DNS 名从 `<service>.<group>.<namespace>.<zone>` 变为 `<service>.<zone>`；旧查询名不再命中。
  - 控制面 `plugin.details.dnsZone` 改为 `plugin.details.zones`。
- 常量/导出：`NACOS_DEFAULT_DNS_ZONE` 删除。
- 仓库尚未上线，不提供兼容层。

## 11. 不做什么

- 不引入 `zone_names` 别名；统一使用 `zones`。
- 不为 hosts 增加开关、自定义路径或热加载。
- 不在一个插件内做「不同 zone 走不同 upstream」的映射；需要时配置多个 `[[plugins]]`。
- 不在链层实现「最长后缀优先」重排；优先级就是配置顺序。
- 不把 `_` 允许进 zone 名字（Nacos service label 仍可含 `_`）。
- 不做运行时动态增删插件；SQL zone 集合按 §6 随数据库变更，其他 kind 的 `zones` 只在启动时读取。
- 不在配置期静态展开 SQL 的 zone 列表，也不为 SQL 维护第二份 zone 清单。
