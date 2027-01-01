# 通用权威 DNS 平台设计

日期：2026-12-03
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）

## 1. 目标

将 doggy-dns 从以 Nacos 为中心的服务发现 DNS，演进为支持内部服务发现区和公共委派区的通用权威 DNS 平台。

本设计确定以下方向：

- 保留现有 `AuthorityChain` 的插件顺序匹配语义，不新增全局 `AuthoritativeZoneRouter`。
- 一个插件只向 chain 注册一个 handler；插件 handler 内部可以拥有多个 zone。
- 新增 SQLx 数据源，首先支持集中式、只读 SQLite；后续扩展 PostgreSQL、MySQL。
- SQL zone 启动时只加载 SOA/serial 等元数据，不一次性加载全部 RRset。
- RR 数据按查询 lazy 加载，由有界内存缓存承接重复请求。
- 缓存接近 TTL 时后台刷新；刷新失败或数据库故障时继续 serve-stale。
- 数据源具备主动刷新能力时，通过变更信号立即失效缓存，而不只依赖 TTL。
- 通用权威核心支持完整 RRset、NXDOMAIN/NODATA 和 delegation referral。
- AXFR/IXFR 不支持，统一返回 `REFUSED`。
- 内部服务发现区与公共委派区使用同一套 DNS 权威语义，但部署策略可以不同。

## 2. 非目标

本期不实现以下能力：

- AXFR、IXFR：统一返回 `REFUSED`，不进入普通 lookup，也不返回 NODATA。
- DNS UPDATE、NOTIFY 主从协议、Secondary 区传送拉取。
- 在线 DNSSEC 签名、NSEC/NSEC3 负证明生成、DNSSEC 私钥管理。
- 加载签名区；SQL zone 中出现 DNSSEC RRset 时拒绝加载该 zone，避免不完整签名区造成 white lie。
- 在 SQL 数据库中通过 DNS 协议写数据；SQL 插件只读。
- 通用 Web 管理面或新的 zone 编辑 API。
- 启动时全量加载 SQL zone 的 RR 数据。
- 公共递归解析。公共权威部署不得配置 `native` 或 `forward` 作为外部域名兜底。
- 在 XDP cache key 和 zone 失效语义修正前，将启用 XDP 的 SQL 权威配置直接暴露为公共服务。

## 3. 现状与约束

### 3.1 已有能力

- UDP、TCP、DoT、DoH 传输已经具备。
- `DoggyDnsHandler` 直接实现 Hickory `RequestHandler`，中间件和权威链解耦。
- `AuthorityChain` 已实现 `Skip`、`Continue`、`Break`：
  - 第一个 `Break` 立即获胜；
  - 第一个 `Continue` 仅作为后备；
  - 全部 `Skip` 时返回 `REFUSED`。
- `NacosAuthority` 已遵守 zone 所有权边界：zone 外 `Skip`，zone 内正向、NXDOMAIN、NODATA、SERVFAIL 都是 `Break`。
- 权威响应设置 `AA`、清除 `RA`；递归响应清除 `AA`、设置 `RA`。
- EDNS OPT 回显和 `BADVERS` 已实现。
- 非 `QUERY` opcode 在进入权威链前返回 `NOTIMP`。

### 3.2 需要补足的权威能力

| 缺口 | 当前行为 | 本设计处理 |
|------|----------|------------|
| 通用 RRset | Nacos 仅生成 A/AAAA | 新增 lazy SQL handler，承载 Hickory 可解码的 RRset |
| 多 zone SQL 插件 | 当前每个 Nacos 插件一个 zone | 一个 SQL 插件对应一个 chain handler，内部包含多个 `LazyZoneHandler` |
| 全量加载 | 无 SQL 数据源 | 启动只读 SOA/serial，RR 按查询加载 |
| 负答案 SOA 更新 | `NamedHandler` 用 `OnceLock` 永久缓存 apex SOA | 负结果自带应答时的 SOA，chain 不再二次查询 |
| additional 段 | 普通响应构造时丢弃 `AuthLookup` 的 additionals | 内部响应模型显式保留 additionals |
| referral | 没有表达方式，且 `RA = !authoritative` 会把 referral 标成递归 | 新增显式 referral 响应与三态标志 |
| DO 位 | chain 固定 `LookupOptions::default()` | 随 signed-zone 一起实现；本期 SQL 拒绝加载含 DNSSEC RRset 的 zone |
| AXFR/IXFR | 没有显式 transfer 路径，可能落入普通 lookup | 进入权威链前统一 `REFUSED` |
| SQL 数据源 | 无 | 新增只读 SQLx crate 和 lazy loader |
| 故障可用性 | 无 SQL 缓存 | 正负缓存均 serve-stale，错误不写成负缓存 |

### 3.3 AuthLookup 的真实边界

Hickory 0.26.4 的 `AuthLookup::Records` 只有 `answers` 和 `additionals`；`authorities()` 只对 `AuthLookup::Response` 有意义。因此本设计不把 `AuthLookup` 当作通用四段响应容器。

doggy-dns 在 plugin 层定义自己的 `AuthorityResponse`，用于表达：

- 权威正向答案；
- 权威负答案；
- delegation referral；
- 外部递归 handler 的原有 `AuthLookup`。

`LookupOptions` 当前只有 `dnssec_ok` 一个字段，且 `from_edns()` 在未启用 `__dnssec` feature 时不会设置它。本 workspace 未启用该 feature，所以 DO 传递不作为独立交付项；SQL 本期拒绝加载含 DNSSEC RRset 的 zone，后续启用 signed-zone 时再手动构造 `dnssec_ok` 并把 DO 纳入缓存 key。

### 3.4 不直接使用 InMemoryZoneHandler 作为部分 zone 权威器

Hickory `InMemoryZoneHandler` 不管理 TTL 过期，也不会缓存负答案。更关键的是，它根据已加载记录判断 NXDOMAIN；当 zone 只加载了部分 RRset 时，尚未加载的名字可能被误判为不存在。

因此本期由 `LazyZoneHandler` 自己管理有界正负缓存，缓存完整的内部响应。重复请求由内存缓存承接，但不让 `InMemoryZoneHandler` 对部分 zone 作权威否定判断。

## 4. 总体架构

```text
                         DNS query (UDP / TCP / DoT / DoH)
                                      |
                                      v
                       DoggyDnsHandler / middleware
                                      |
                                      v
                AuthorityChain (插件配置顺序，first Break wins)
                                      |
          +-------------------------------+------------------------+
          |                               |                        |
          v                               v                        v
   NacosAuthority                     SqlAuthority          Native / Forward
  动态服务发现区                  多 zone 插件 handler      递归或上游代理
                                      |
                                      v
                         LazyZoneHandler(zone) × N
                                      |
                                      v
                         SOA metadata + 有界 RR 缓存
                                      |
                                      v
                          SQLx source (仅 miss/refresh 时)
```

关键规则：

1. 不增加全局 zone router，不改变插件顺序。
2. 一个插件只向 `AuthorityChain` 注册一个 handler；该 handler 内部可以包含多个 zone handler。
3. chain 只按插件配置顺序匹配；插件内部用后缀 map 查找 zone。
4. zone 外返回 `Skip`；zone 内任何结果都必须 `Break`，包括 `SERVFAIL`。
5. 在 zone-owning 插件先于 resolver-only 插件的前提下，权威 zone 内的名字不会漏给后面的 `native` 或 `forward`。
6. SQL zone 不预加载全部 RR；只有 SOA/serial 和 cut 名单常驻，RR 在 miss、TTL 刷新或主动失效时按需获取。
7. 同插件内父子 zone 重叠时，最长后缀 zone 获胜；跨插件仍由 chain 顺序决定。

## 5. 核心组件

### 5.1 插件级 AuthorityHandler

`AuthorityChain` 的每一项对应一个插件，而不是一个 zone。chain 存储 `Arc<dyn AuthorityHandler>`。

改为插件级 trait 是刻意选择：多 zone 插件没有单一 `origin()`，继续依赖 Hickory `ZoneHandler::origin()` 会迫使实现返回一个语义不正确的 zone。新 trait 只保留 chain 真正需要的能力：

```rust
#[async_trait]
pub trait AuthorityHandler: Send + Sync {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError>;

    /// 只有错误路径需要它：成功响应的 AA/RA 由变体决定，而 `Err` 没有变体。
    fn is_authoritative(&self) -> bool;

    /// 该名字所属 zone 的 AA 类别，`Err` 通道用。默认取插件级值；持有多个
    /// 不同模式 zone 的 handler（`SqlAuthority`）按 zone 覆写。
    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        self.is_authoritative()
    }
}
```

`LookupControlFlow` 的 `Err` 通道保留：权威 zone 内的失败是 `Break(Err(..))`，外部 handler 的可恢复失败仍是 `Continue(Err(..))`（现有 forward 的 SERVFAIL 语义）。`AuthorityResponse` 只表达“拿到了一个响应”，不承担错误。成功响应的 AA/RA 由变体决定；错误响应仍需 `is_authoritative_for(name)` 才能设置 AA，因此 trait 用这一方法取代 `zone_type()`。

Nacos、native、forward 通过适配器实现该契约；chain 的排序与 `Break` 语义不变。相关 test、bench 和构造点会随 trait 一起调整。

### 5.2 AuthorityResponse

内部响应模型显式区分五类结果：

```rust
pub enum AuthorityResponse {
    Answer {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    Negative {
        response_code: ResponseCode,
        soa: Arc<Record>,
        negative_ttl: u32,
    },
    Referral {
        authorities: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    Overlay {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    External(AuthLookup),
}
```

规则：

- `Answer` 是权威正向答案，AA=1、RA=0。
- `Negative` 是权威 NXDOMAIN/NODATA，AA=1、RA=0。
- `Referral` 是 delegation，AA=0、RA=0。
- `Overlay` 是非权威 zone owner 的正向答案，AA=0、RA=1。
- `External` 保留 native/forward 的现有行为，AA=0、RA=1。
- `Negative` 自带构造时的 SOA 和 `negative_ttl`，chain 不再调用 `current_soa()` 或二次查找 zone。
- SOA record 在适配器构造 `ZoneAuthority` 时已 clamp 到 `negative_ttl`（record TTL 与 SOA MINIMUM 同时取小），发射时无需修改 TTL。
- `External` 的错误仍走 `Err` 通道：`Continue(Err)` 是后备，`Break(Err)` 是最终错误码。
- LazyZoneHandler 把数据源错误映射为 `Break(Err(ServFail))`（权威 zone）或 `Continue(Err(ServFail))`（overlay zone），绝不转换成 `Negative`。

### 5.3 SqlAuthority 的 zone 索引

`SqlAuthority` 是 SQL 插件的 chain handler，内部使用 `HashMap<LowerName, ZoneEntry>` 索引多个 `LazyZoneHandler`：

```text
SqlAuthority (一个 chain entry)
  ├─ ZoneEntry(example.com)
  ├─ ZoneEntry(corp.internal.)
  └─ ...
```

lookup 从完整 qname 开始逐级去掉左侧标签，对每个后缀查 map；第一个命中即返回，即最长后缀 zone。复杂度为 O(名字标签数)，与 zone 总数无关。

这是插件内部索引，不是全局 zone router。常见短名字的 `LowerName` 使用内联存储；若后续基准发现长名字的后缀构造产生分配，再改为从右向左的 label trie，接口不变。

### 5.4 LazyZoneHandler

`LazyZoneHandler` 是 `SqlAuthority` 内部的单 zone 实现，职责：

- 固定持有一个 `origin`。
- 常驻当前 SOA（serial 从中读取）、本地 zone epoch 和 cut 名单（元数据规模，量级为委派数）。
- 管理有界正缓存、负缓存和 referral 缓存。
- 对重复查询直接返回内存结果。
- 缓存 miss 或刷新时调用 `ZoneSource`。
- zone 外返回 `Skip`。
- zone 内正向、NXDOMAIN、NODATA、SERVFAIL 都是 `Break`。
- 数据库不可用时，已有缓存继续 serve-stale。

概念结构：

```rust
pub struct ZoneMetadata {
    /// 启动时由 zones 的 soa_* 列合成的 apex SOA。
    pub soa: Record,
}

impl ZoneMetadata {
    /// serial 只从 SOA RDATA 读取，同一版本号不存两份。
    pub fn serial(&self) -> u32 {
        match self.soa.data() {
            RData::SOA(soa) => soa.serial,
            _ => unreachable!("zone metadata always holds an SOA record"),
        }
    }
}

pub struct LookupResult {
    /// 同一读事务中读到的 serial，用于写回校验。
    pub serial: u32,
    pub response: AuthorityResponse,
}

pub trait ZoneSource: Send + Sync {
    async fn metadata(&self, origin: &LowerName) -> Result<ZoneMetadata>;
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
        options: LookupOptions,
    ) -> Result<LookupResult>;
    fn refresh_mode(&self) -> RefreshMode;
}

pub enum RefreshMode {
    SqliteDataVersion,
    PostgresListenNotify,
}
```

`ZoneSource` 只会构造 `Answer`、`Negative`、`Referral` 三种变体；overlay zone 的 `LazyZoneHandler` 把正向 `Answer` 转成 `Overlay`，`External` 只由 native/forward 适配器产生。

### 5.5 正缓存与 TTL

缓存 key：

```text
(zone_epoch, qname, qtype)
```

实现上 epoch 记在条目里而不是拼进 key：epoch 变化时整表清空，条目携带写入时的 epoch，`peek` 只返回当前 epoch 的条目。

本服务只允许 IN class 进入 chain，因此 key 不包含 qclass。

缓存值：

```rust
struct CachedAnswer {
    answers: Arc<[Record]>,
    additionals: Arc<[Record]>,
    expires_at: Instant,
}

struct CachedReferral {
    authorities: Arc<[Record]>,
    additionals: Arc<[Record]>,
    expires_at: Instant,
}
```

`Instant` 使用 `tokio::time::Instant`。referral 与 qtype、也与查询名无关，缓存 key 是 `(zone_epoch, cut_name)`，不是 qname：同一 cut 下的所有名字共用一条 referral，随机子域扫描不会为每个新名字各建一条缓存。cut 名单随 metadata 常驻（数量级是委派数），最近 cut 的定位不需要回库；只有 NS/glue RRset 需要读取。cut 点的 `DS` 例外在查 referral 之前处理（见 §7.3）。

规则：

- 命中缓存时原样发射存储的 `Record.ttl`，不按剩余时间递减。
- `expires_at` 只是内部刷新策略，不修改线上 TTL。
- serve-stale 期间同样原样发射旧 TTL；不采用 resolver 的 stale TTL 缩减语义。
- 正缓存过期时间取 answer 和 additional 中所有记录的最小 TTL；XDP 的 `min_answer_ttl` 也使用该存储值。
- referral 缓存过期时间取 authority 和 additional 中所有记录的最小 TTL。
- TTL 为 0 的记录会立即到期，每次查询都回源。缓存过期时间取 `max(数据最小 TTL, min_cache_ttl_secs)`；`min_cache_ttl_secs` 默认 0，表示完全按数据 TTL。
- 剩余 TTL 小于刷新阈值时，返回当前值并触发后台 singleflight 刷新。
- 已过期时先尝试同步刷新；失败则返回旧值并安排退避重试。
- 刷新成功后原子替换旧值。
- 数据库错误、超时和解码错误不进入缓存。
- 发射路径借用缓存记录（`&[Record]`），不复制；适配器构造 `Answer` 时已把非空段物化为 `Arc<[Record]>`。
- `flush_cache` 全量清空时递增 epoch，在途 leader 的结果因 epoch 失效不会写回；按名字清空保持按名字语义，在途 leader 可以写回它刚从数据源读到的最新值。

### 5.6 负缓存

负缓存区分两类：

| 类型 | key | 含义 |
|------|-----|------|
| NXDOMAIN | `(zone_epoch, qname)` | 名字不存在，对所有类型有效 |
| NODATA | `(zone_epoch, qname, qtype)` | 名字存在，但该类型不存在 |

缓存值：

```rust
struct CachedNegative {
    response_code: ResponseCode,
    soa: Arc<Record>,
    negative_ttl: u32,
    expires_at: Instant,
}
```

规则：

- `negative_ttl = min(配置上限, SOA TTL, SOA MINIMUM)`；SOA TTL 取自随 metadata 常驻的 `zones.soa_ttl`，负答案不需要回库。
- 负结果自带的 SOA record 已使用该 TTL。
- NXDOMAIN 与 NODATA 使用同一套 serve-stale 语义。
- 数据库故障时，已过期的旧负缓存继续返回，避免整个区不可用。
- zone epoch 变化时，全部正负缓存和 referral 缓存失效。
- 不把数据库故障或超时转换成 NXDOMAIN/NODATA。

### 5.7 singleflight、并发上限与淘汰

同一个 `(zone_epoch, qname, qtype)` 只允许一个刷新任务：

- 并发请求复用正在进行的刷新结果。
- referral 刷新按 `(zone_epoch, cut_name)` 合并，不按 qname。
- 后台刷新失败不影响当前请求。
- 同步刷新失败时返回 stale 值，并指数退避。
- zone epoch 变化后，旧刷新结果不得写回新 epoch。

资源上限：

- `cache_size` 是插件级总条目上限，不是每 zone 上限。
- `max_cache_bytes` 是插件级总字节上限。
- 正、负、referral 缓存共用上述预算，按 LRU 淘汰。
- `max_inflight_lookups` 限制插件内同时进行的 SQL lookup/refresh 数量。
- 超过在途上限时，有 stale 值则返回 stale；没有则 `SERVFAIL`。返回 stale 仍受 `max_stale_secs` 约束，两者冲突时以 `max_stale_secs` 为准。
- 后台刷新使用同一信号量，不能绕过并发上限。

### 5.8 serve-stale 语义

| 缓存状态 | 数据源行为 | 应答 |
|----------|------------|------|
| 未过期 | 不访问数据源 | 返回缓存 |
| 接近过期 | 后台刷新 | 返回当前缓存 |
| 已过期，刷新成功 | 更新缓存 | 返回新值 |
| 已过期，刷新失败 | 退避重试 | 返回旧值 |
| 无缓存，数据源失败 | 记录错误 | `SERVFAIL` |
| 超过 `max_stale_secs` | 停止 serve-stale | `SERVFAIL` |

`max_stale_secs` 默认 3600 秒；可用配置覆盖。公共权威部署必须监控 stale age，并按业务风险调整上限。

### 5.9 SOA epoch 与主动刷新

管理 runtime 维护每个 zone 的 metadata：

1. 用一条专用 metadata 连接执行 `PRAGMA data_version`，避免 pool 中不同连接的计数状态互相干扰。
2. 变化后，在一个读事务中批量读取所有配置 zone 的 SOA/serial 和 cut 名单（`names.is_cut=1`）。
3. serial 用 RFC 1982 序列号运算比较（见 §6.7）：`Equal` 不动作，`Greater` 递增该 zone 的本地 epoch，`Less` 或不可比较（相差 2^31）视为回退，拒绝新 metadata 并告警。
4. epoch 变化时直接替换该 zone 的缓存容器（旧容器随引用释放），key 中的 epoch 只用于阻止在途结果写回新代次。
5. 可选地后台刷新当前热 key，避免冷启动突发。

数据库不存储第二个 generation 计数器；SOA serial 是唯一区版本号，本地 epoch 只是缓存失效代次。

主动刷新能力由数据源决定：

| 数据源 | 首版方式 | 说明 |
|--------|----------|------|
| SQLite | `PRAGMA data_version` + 批量 metadata | 廉价轮询，不是推送；不等待 RR TTL |
| PostgreSQL | `LISTEN/NOTIFY` | 表触发器通知 zone 变更 |
| MySQL | serial 轮询 | 后续可接 outbox/binlog |
| Nacos | 现有 SDK push/refresh | 继续使用现有动态模型 |

主动刷新只负责通知和失效，不要求数据源推送全部 RR 数据。

### 5.10 响应发射

普通响应必须完整保留：

- answer：查询答案和 CNAME 链。
- authority：负答案 SOA，或 referral 的 NS。
- additional：MX、SRV、NS 的 in-bailiwick glue。

answer rotation 只作用于 answer 尾部 A/AAAA，不改变 authority 和 additional。

`response_metadata` 改为显式三态：

```text
Authoritative: AA=1, RA=0
Recursive:    AA=0, RA=1   （含 Overlay 正向答案）
Referral:     AA=0, RA=0
```

### 5.11 AXFR/IXFR

不支持 AXFR 和 IXFR。

`DoggyDnsHandler` 在进入权威链前识别 `QTYPE=AXFR` 或 `QTYPE=IXFR`，统一返回 `REFUSED`。这样不会进入普通 lookup，也不会被某个插件误答为 NODATA。

### 5.12 Overlay 模式

zone-owning 插件默认权威；`nacos` 用插件级 `authoritative = false`，`sql` 用每个 zone 的 `zones.authoritative = 0` 切到 overlay。插件级 flag 对 `sql` 只是“metadata 尚未加载”时的默认值；zone 的列随 metadata 读取，下一次 serial 变更生效。

overlay 只回答它认识的名字，其余交给后面的插件：

- 正向答案（以及 referral）仍 `Break`，AA=0、RA=1（正向）/ AA=0、RA=0（referral）。
- `NXDOMAIN`/`NODATA`/空答案 `Skip`，后面的 resolver 决定。
- 后端失败 `Continue(SERVFAIL)`（provisional），没有后续答案时 chain 仍回 SERVFAIL。
- 负答案只在内部缓存为 fall-through marker，并发/后续查询共享它但绝不把它当答案发射；Nacos overlay 没有响应缓存，每个未知名字重新进 chain。
- overlay 之后应配置 resolver（`native`/`forward`）；没有时未知名字以 `REFUSED` 结束。
- `Err` 通道的 AA 由 `is_authoritative_for(name)` 按 zone 模式决定；`native`/`forward` 在 validation 中拒绝 `authoritative = false`。

## 6. SQL 数据源

### 6.1 Crate 与依赖

新增 `doggy-dns-sql` crate：

```text
doggy-dns (binary)
  └─ doggy-dns-sql
       └─ doggy-dns-plugin
```

依赖 SQLx。首个 feature 仅启用 SQLite；PostgreSQL、MySQL 在后续阶段增加。

实现约束：

- 使用 SQLx runtime query API，不使用 `query!`/`query_as!` 宏，避免构建时连接数据库。
- SQL 插件打开只读连接，不执行迁移。
- schema 由运维或独立管理工具预置。
- SQLite 使用 `SqliteConnectOptions::read_only(true)`。
- PostgreSQL/MySQL 使用只读账号。

### 6.2 配置

沿用当前扁平 `PluginConfig` 结构：

```toml
[[plugins]]
kind = "sql"
enabled = true
database_url = "sqlite:///var/lib/doggy-dns/zones.db?mode=ro"
zones = ["example.com.", "corp.internal."]
metadata_refresh_interval_secs = 5
query_timeout_secs = 3
max_connections = 4
max_inflight_lookups = 256
cache_size = 65536
max_cache_bytes = 268435456
max_stale_secs = 3600
# min_cache_ttl_secs = 0
```

约束：

- `zones` 必须非空，每项是合法、唯一的 FQDN。
- 同一个 SQL 插件内不允许重复 zone；允许父子 zone，最长后缀获胜。
- 不同插件拥有相同 zone 时允许存在，由 chain 配置顺序决定。
- `PluginKind::Sql` 的 `owns_zone()` 返回 true；`validate.rs` 为其校验 `zones`，并拒绝 `nameservers`、`dns_zone` 等 Nacos 字段。
- SQL 的 apex SOA/NS 来自数据库，不接受 Nacos 的 `nameservers` 或 `dns_zone` 字段。
- `cache_size` 和 `max_cache_bytes` 都是插件级总预算，按 zone 均分（每 zone 至少 1）；`cache_size` 默认 4096，多 zone 插件应显式调大。
- `query_timeout_secs` 覆盖一次 lookup 的连接获取、SQL 执行和结果解码；metadata 轮询的每一轮也受同一上限约束。
- `max_inflight_lookups` 限制排队的 lookup 数，真正的数据库并发由连接池（`max_connections`）决定。
- `min_cache_ttl_secs` 只对正向和 referral 条目生效，默认 0（完全按数据 TTL）。
- `database_url` 支持现有 `${ENV_VAR}` 展开规则；必须是 `sqlite:`/`sqlite://` URL 或纯文件路径，其他 `scheme://` 在 validation 阶段拒绝（sqlx 会把任意字符串当文件名，错误会静默降级为 zone 未加载）。

### 6.3 插件 handler 装配

一个 SQL 插件构建时执行：

```text
SqlZoneSource (共享连接池与 metadata 任务)
  └─ SqlAuthority (一个 chain entry)
       ├─ LazyZoneHandler(example.com)
       ├─ LazyZoneHandler(corp.internal.)
       └─ ...
```

只有 `SqlAuthority` 按当前 `[[plugins]]` 位置加入 `AuthorityChain`。chain entry 的日志和指标标签是 `sql`；控制面在该插件下报告多个 child zone 的 serial、epoch、缓存和 stale 状态。

### 6.4 SQLite schema

区数据采用规范化 RRset 模型，RDATA 使用 Hickory 标准 wire 格式存储。

```sql
CREATE TABLE zones (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL UNIQUE
                    CHECK (name = lower(name) AND substr(name, -1) = '.'),
    -- 1 = 权威 zone owner，0 = overlay（见 §5.12）。
    authoritative   INTEGER NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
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
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    is_cut      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, name)
);

-- cut 名单随 metadata 读取，partial index 让它不必扫描整个 zone 的名字。
CREATE INDEX names_cuts
    ON names(zone_id) WHERE is_cut = 1;

CREATE TABLE rrsets (
    id          INTEGER PRIMARY KEY,
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    record_type INTEGER NOT NULL,
    ttl         INTEGER NOT NULL,
    UNIQUE (zone_id, name, record_type)
);

-- UNIQUE 已经提供 (zone_id, name, record_type) 索引；这一个服务启动时和
-- 每次 DNSSEC/ANY 查询的签名材料检查，避免扫描整个 zone。
CREATE INDEX rrsets_type_check
    ON rrsets(zone_id, record_type);

CREATE TABLE records (
    rrset_id     INTEGER NOT NULL REFERENCES rrsets(id),
    ordinal      INTEGER NOT NULL,
    rdata        BLOB NOT NULL,
    PRIMARY KEY (rrset_id, ordinal)
);
```

设计要点：

- `name` 使用小写、带根点的规范 FQDN。
- `zones` 的 `soa_*` 列（含 `soa_ttl`）是 apex SOA 的唯一来源；lookup 收到 `QTYPE=SOA` 或 `ANY` 时由这些列合成记录。`rrsets` 不存 SOA，若出现 SOA RRset，loader 忽略并告警。
- `names` 由写入方物化维护，包含所有显式名字、empty non-terminal、wildcard owner 和 delegation owner；`is_cut=1` 标记 delegation owner，cut 之下只允许 glue。
- `is_cut=1` 的行同时构成随 metadata 常驻的 cut 名单：启动与 metadata 刷新时读取，量级是委派数；它不是 RR 数据。
- `record_type` 使用 Hickory `RecordType` 的数值表示。
- `rdata` 不解析为数据库专有文本格式，可覆盖 TXT、MX、SRV、CAA、SSHFP 等类型。
- `rdata` 必须是无压缩的 RDATA wire 格式：每个值用独立 encoder 编码，不能复用消息级压缩上下文，否则会写出依赖别处 name 指针、无法单独解码的数据。
- SOA serial 是唯一区版本号，不增加 generation 列；存储与比较规则见 §6.7。
- 所有行在同一个写事务中更新，并同时递增 SOA serial。
- 单次 lookup 在一个读事务中读取 serial 和所需 RR 数据。

### 6.5 外部写事务契约

zone 管理方修改数据时必须：

1. 开启事务。
2. 更新 `zones` 行的 `soa_*` 列（含 serial 与 `soa_ttl`）；serial 按 RFC 1982 递增，单次增量必须小于 2^31。
3. 维护 `names`（显式名字、empty non-terminal、wildcard owner、`is_cut`）、RRset 和 records。
4. 不写 SOA RRset；不写 §8.4 列出的 DNSSEC RRset。
5. 提交事务。

SQL source 在 lookup 结果中携带读取时的 serial。写缓存前确认该 serial 不落后于当前 metadata serial：更新的读直接回答（写者已先提交），回退或相差 2^31 时重试一次后按新 epoch 处理。

### 6.6 SQLite 部署约束

- 推荐 WAL journal mode，避免读事务长时间阻塞外部写者。
- 只读进程需要读取数据库、`-wal` 和 `-shm`；某些 SQLite 版本在只读 WAL 下还需要写 `-shm` 的权限。部署测试必须覆盖实际文件权限和目录权限。
- 不使用 `immutable=1`，因为外部写者会持续提交。
- checkpoint 由外部写者负责；服务器保持读事务简短，不跨越网络发送或缓存刷新。
- pool 默认 `max_connections=4`；连接获取与 SQL 执行共用 `query_timeout_secs`。
- 不在日志中输出数据库连接串。

### 6.7 SOA serial 的存储与比较

SQLite 的 `INTEGER` 与 PostgreSQL/MySQL 的 `BIGINT` 都是 64 位，足以容纳 u32；不要用 PostgreSQL 的 `INTEGER`（有符号 32 位，装不下大于等于 2^31 的 serial）。

- schema 用 `CHECK (soa_serial BETWEEN 0 AND 4294967295)`；读取时先取 `i64` 再 `u32::try_from`。越界是 metadata 错误：启动期 fail-fast，运行期保留旧值并告警，不能当成回退。
- 比较必须用 RFC 1982 序列号运算，而不是普通整数比较。hickory-proto 已导出 `hickory_proto::rr::SerialNumber`，其 `PartialOrd` 就是 RFC 1982 §3.2；`SOA.serial` 本身是 u32，其文档也要求按 sequence space arithmetic 比较。直接使用，不要另写取模逻辑。
- 判定结果：
  - `Equal`：serial 未变，不递增 epoch。
  - `Greater`：正常更新，递增 epoch 并失效缓存。回环（`0xFFFF_FFFF -> 0`）属于这一类，不需要特判。
  - `Less`：回退，拒绝新 metadata 并告警。
  - `None`：新旧恰好相差 2^31，RFC 1982 未定义，按回退处理并给出专门告警。
- 写契约因此要求单次变更的 serial 增量小于 2^31；否则读者必然会把它判成回退。
- 不要用 hickory 的 `SOA::increment_serial`：它在 `0xFFFF_FFFF` 上会溢出，debug 构建直接 panic。生产写者在数据库侧，不需要它。

## 7. 查询加载与一致性

### 7.1 启动流程

1. 读取配置的 zone 列表。
2. 在有限重试内读取每个 zone 的 SOA/serial，以及 cut 名单（`names.is_cut=1`，元数据规模）。
3. 构建一个 `SqlAuthority`，内部包含每个 zone 的 `LazyZoneHandler`，并将 `SqlAuthority` 作为一个 chain entry 加入插件当前位置。
4. 不读取该 zone 的 RRset。
5. 启动 metadata refresh 和可选主动刷新任务。

启动判定：

- 连接成功且配置 zone 不存在：启动失败，属于 provisioning 错误。
- 连接失败或单个 zone 的 metadata 读取超过 `query_timeout_secs`：安装 unavailable handler，记录 warning，DNS 继续监听；查询返回 `SERVFAIL`，恢复后自动加载 metadata。
- 连接失败时无法判断 zone 是否存在，因此不能把“查不到”直接当作缺失 zone。

### 7.2 单次 lookup

1. 定位所属 zone（后缀 map）与最近 cut（常驻 cut 名单）。
2. qname 在 cut 之下时，`DS` 以外的类型直接走 referral 缓存；cut 本身的 `DS` 走权威 NODATA。
3. 其余情况检查正缓存、负缓存。
4. 命中且未过期时直接返回。
5. miss 或刷新时调用 SQL source。
6. SQL source 在只读事务中读取当前 serial。
7. 解析查询并返回 `LookupResult`。
8. `LazyZoneHandler` 比较读到的 serial 与当前 metadata serial：**更新**（writer 已提交但轮询未到）直接接受并回答，下次轮询推进 epoch 时清除；相等正常写入；**回退或相差 2^31** 重试一次后 `SERVFAIL`。
9. 确认后写入缓存；否则丢弃结果并按新 epoch 重试。

### 7.3 SQL lookup 语义

SQL source 必须实现完整的权威查询语义：

- 精确 RRset 查询。
- apex 的 SOA 由 `zones` 列合成，NS 来自 rrsets；库里不存 DS。
- 通过 `names` 点查区分 NXDOMAIN 与 NODATA，不做 `LIKE 'x.%'` 后代扫描。
- wildcard 合成和祖先 wildcard 检查；wildcard owner 与 empty non-terminal 都必须在 `names` 中物化。
- ANY 返回该名字的全部 RRset。
- CNAME 链追逐；遇到 zone 边界即停止，检测循环并限制最大链长。
- MX、SRV、NS 的 in-bailiwick additional/glue；out-of-bailiwick 目标不加入 additional。
- delegation：cut 名单随 metadata 常驻，沿 qname 向上做本地查表定位最近 cut，不访问数据库；qname 位于 cut 之下（不含 cut 本身）时返回 referral。cut 本身的 `DS` 查询由父区权威回答（本期无 DS，故为 NODATA + SOA，AA=1），其余类型以及 ANY 返回 referral。
- referral 按 `(zone_epoch, cut_name)` 缓存，与 qname 和 qtype 无关；`DS` 特例在查 referral 缓存之前处理。只有 NS/glue RRset 需要回库。
- 所有结果携带读取时的 serial。

### 7.4 故障语义

| 情况 | 行为 |
|------|------|
| 有有效缓存，数据库不可用 | 返回缓存 |
| 缓存接近过期，数据库不可用 | 返回旧值，后台退避重试 |
| 缓存已过期，数据库不可用 | 继续 serve-stale |
| 无缓存，数据库不可用 | `SERVFAIL` |
| 查询超时 | 有旧值则 serve-stale，否则 `SERVFAIL` |
| RDATA 解码失败 | 不写缓存，有旧值则 serve-stale，否则 `SERVFAIL` |
| serial 越界（不在 0..=4294967295） | metadata 错误：启动失败，运行期保留旧值并告警 |
| serial 按 RFC 1982 判定为回退或相差 2^31 | 拒绝新 metadata/lookup，告警；回退期间未缓存的名字 `SERVFAIL` |
| 写库提交后、下一次轮询前 | 新读到的 serial 更新，直接回答（不写回滚数据）；已缓存条目按 TTL 服务 |
| zone 行从数据库删除 | 卸载该 zone 的 handler，查询 `SERVFAIL`，行恢复后重新加载 |
| 运行期出现 DNSSEC RRset | DNSSEC 类型和 `ANY` 查询 `SERVFAIL`，下一次轮询卸载该 zone |
| 超过 `max_stale_secs` | `SERVFAIL` |

## 8. DNS 语义

### 8.1 普通查询与 referral

- 仅服务 IN class；其他 class 继续在进入 chain 前返回 `REFUSED`。
- zone 内未找到名字：NXDOMAIN，并附当前 serial 对应的 SOA。
- 名字存在但请求类型不存在：NODATA，并附当前 serial 对应的 SOA。
- CNAME 链、wildcard、ANY、additional 和 in-bailiwick glue 由 SQL source 解析。
- apex SOA 由 `zones` 的 `soa_*` 列合成，apex NS 来自 SQL RRset。
- delegation 返回 referral：authority 段为子区 NS，additional 仅为 in-bailiwick glue，AA=0、RA=0；`QTYPE=DS` 在 cut 点例外，由父区权威回答 NODATA + SOA（AA=1）。
- cut 之下的数据只作 glue 使用，不参与该区的权威回答：qname 在 cut 之下由 lazy 层直接走 referral，CNAME 链追到 cut 及其后代时也在此终止。
- CNAME 链最多 8 条 link；链目标存在但缺少查询类型时只返回链本身、不附 SOA（已知偏差，受响应模型限制）。
- 单次 lookup 的工作量有界：每名字最多 128 个 RRset、每 RRset 最多 1024 条记录、`ANY` 最多 4096 条；additional 最多 32 个目标，超出部分丢弃。
- 公共委派区必须在父区配置 NS/glue；doggy-dns 不替父区生成 glue。

### 8.2 SOA serial 与负缓存

- SQL zone 的 serial 由数据源管理，不使用固定值。
- serial 按 RFC 1982 序列号运算判定新旧：回环是合法递增，回退或相差 2^31 视为错误（§6.7）。
- 负答案使用当前 serial 对应的 SOA。
- 负缓存 TTL 取配置上限、SOA TTL、SOA MINIMUM 三者最小值。
- 负结果自带的 SOA record 已 clamp 到该 TTL。
- zone epoch 变化时，全部正负缓存和 referral 缓存失效。

### 8.3 AXFR/IXFR

不支持。`QTYPE=AXFR` 和 `QTYPE=IXFR` 在进入权威链前统一返回 `REFUSED`。

### 8.4 DNSSEC

本期不实现在线签名和负证明生成，也不加载签名区。SQL source 把以下类型视为签名材料：

- RRSIG
- DNSKEY
- NSEC
- NSEC3
- NSEC3PARAM
- DS

启动时每个 zone 用一次存在性检查（走 `rrsets_type_check` 索引判断有无，不加载数据）；发现上述类型即拒绝加载该 zone：启动期这是配置错误，进程不启动；运行期刷新则卸载该 zone 并告警。运行期新出现的同类 RRset 在 DNSSEC 类型和 `ANY` 查询上按 lookup 错误处理（`SERVFAIL`）并告警，不进入缓存；普通类型不受影响，直到下一次轮询卸载 zone。

名字必须是小写、带尾点的规范形式：schema 的 `CHECK` 拒绝其他写法，`is_cut` 名单在加载时也做同样校验——lookup 绑定 `LowerName`，非规范行永远匹配不上。

`QTYPE=DS` 在 delegation 点由父区权威回答；因为本期不存 DS，结果是 NODATA + SOA（AA=1），而不是 referral。

因此 SQL 缓存 key 不需要 DO 位。后续支持 signed-zone 时，必须同时完成：

- 手动构造 `LookupOptions { dnssec_ok }`。
- 缓存 key 加入 DO。
- NSEC/NSEC3 负证明。
- 签名区加载验收。

在线 DNSSEC 签名需要全 zone 数据，与 lazy 模型冲突。后续优先支持外部签名区加载；如需在线签名，应增加独立的 snapshot 模式。

### 8.5 ANY

本期 ANY 返回该名字的全部 RRset，存在放大风险。公共部署必须在边缘限制 ANY 速率；后续可按 RFC 8482 提供最小 ANY 响应。

## 9. XDP 边界

当前 XDP cache key 使用 64 位名字哈希，存在理论上的跨名字误答风险；cache value 也不携带 zone epoch，主动刷新无法及时失效内核条目。

因此：

- 公共权威部署默认要求 `[xdp].enabled = false`。
- SQL 权威区首版要求关闭 XDP；这一条目前是运维约束，validation 不拒绝 `xdp.enabled` 与 `sql` 插件并存（Nacos 内部场景可继续使用现有 XDP）。
- 内核路径在命中前套用与用户态相同的门槛：QR=0、QDCOUNT=1、ARCOUNT=0、opcode=QUERY、class=IN；正向命中原样重放存储的响应。负向命中只重写 header+question，不重放存储的 authority SOA（verifier 约束，见 `docs/xdp.md`），与“命中/未命中一致”的差距作为已知限制记录。
- XDP 缓存 payload 必须保留完整 answer、authority、additional，并与用户态响应共用同一条构造/序列化路径，不单独拼装，避免命中与未命中响应不一致。
- SERVFAIL、REFUSED 不写 XDP。
- 后续 SQL + XDP 支持前，key 必须改为完整 `(qname, qtype, qclass)`，并增加 zone epoch 或按 zone purge 能力。

## 10. 安全与部署

### 10.1 权威-only 部署

公共权威配置只启用 zone-owning 插件，不启用 `native` 或 `forward`。当前“未配置插件时默认 forward”的行为保持不变，但公共权威部署模板必须显式配置 SQL 插件，不能依赖默认值。

混合部署若要求“权威 zone 永不穿透”，必须把 zone-owning 插件排在 resolver-only 插件之前；否则前面的 forward 仍可能用自己的 NXDOMAIN/NODATA 阻断后面的权威插件。

### 10.2 数据访问

- SQL 服务器使用只读账号。
- 连接串中的密码通过 `${ENV_VAR}` 注入。
- 控制面 `get_config` 继续返回未展开的原始配置，不泄露 secret。
- 不在日志中输出数据库连接串。

### 10.3 stale 风险

serve-stale 用可用性换取了短期旧数据风险。部署必须：

- 监控 stale hit 数（`staleHits`）、被 `max_stale_secs` 拒绝的次数（`rejectedStale`）、在途 lookup 数（`inFlight`）和并发拒绝次数（`rejectedInflight`）。本期没有单独的 stale-age gauge；旧数据的时长上限由 `max_stale_secs` 保证。
- 公共区使用合理的 `max_stale_secs`，默认 3600 秒。
- 告警 SOA serial 长时间不变化、metadata refresh 失败和数据库不可用。
- 在变更流程中确认管理端同步更新 SOA serial 和区数据。

### 10.4 公共暴露检查清单

- 仅配置权威 zone 插件，或确保权威插件先于递归插件。
- XDP 关闭。
- 每个公共区具备正确 apex SOA/NS，父区 NS/glue 已配置。
- SOA serial 由管理端按 RFC 1982 递增（单次增量小于 2^31）。
- 已设置 stale 监控和告警。
- 边缘具备速率限制和 DDoS 防护。
- DoT/DoH 证书和监听地址正确。

## 11. 可观测性与控制面

SQL 插件和每个 lazy handler 暴露以下状态：

- plugin 名称与 zone origin。
- 当前 SOA serial、本地 zone epoch 和该 zone 的模式（`authoritative`）。
- 缓存条目数、字节数。
- cache hit、miss、refresh、stale hit、`rejectedStale` 计数。
- 在途 lookup 数和被并发上限拒绝的次数（`inFlight`/`rejectedInflight`）。
- 源码调用失败次数（`failures`）。

以下状态本期**不**暴露，故不列入告警要求：当前最大 stale age、最近成功/失败时间、主动刷新模式和最近信号时间。`miss` 包含 singleflight follower，`failures` 只计数据源调用。

这些状态进入现有 `/readyz` 报告和结构化日志。`/readyz` 仍保持“始终 200 的报告”语义，不在本期改成 readiness verdict；读数路径对锁中毒做恢复，避免探针 panic。

### 11.1 flush_cache

`SqlAuthority` 实现现有 `CachePurge` 契约：

- `clear_all()`：失效该插件所有 child zone 的正负缓存和 referral 缓存。
- `clear_name(name, record_types)`：按后缀 map 找到 child zone，失效对应名字和类型的缓存；名字位于某个 cut 之下时，同时失效该 cut 的 referral 条目。
- `refresh` 策略通过现有 handler 重解析路径重新填充缓存。
- 控制面把 SQL 插件作为独立 cache layer 报告，不再只识别 XDP 和 forward/native。

### 11.2 日志事件

新增 warning：

- SQL metadata 或 lookup 失败。
- SOA serial 回退、相差 2^31 或越界。
- SQL zone 中出现受禁止的 DNSSEC RRset（启动拒绝加载、运行期按错误处理）。
- 配置 zone 在数据库中缺失。
- serve-stale 超过告警阈值。
- 在途 lookup 超过上限。

新增 info：

- SQL zone metadata 首次加载成功。
- zone epoch 变化，包含旧/新 serial。

## 12. 实施阶段

### 阶段 1：通用权威核心

- 将 chain entry 从 Hickory `ZoneHandler` 抽象为插件级 `AuthorityHandler`。
- 新增 `AuthorityResponse` 和 Answer/Negative/Referral/External 发射路径。
- 完整保留 answer、authority、additional。
- 负结果自带 SOA，删除 `NamedHandler` 的一次性 SOA 缓存。
- `response_metadata` 改为 Authoritative/Recursive/Referral 三态。
- AXFR/IXFR 在进入 chain 前统一 `REFUSED`。
- 保持现有 Nacos、native、forward 行为不回退。

### 阶段 2：LazyZoneHandler

- 实现有界正负缓存、referral 缓存、LRU 和字节预算。
- 实现 singleflight、在途上限、TTL 刷新和 serve-stale。
- 实现 SOA serial/epoch 和缓存失效。
- 实现 zone 外 Skip、zone 内 Break。
- 建立 CNAME、wildcard、NXDOMAIN、NODATA、referral、additional 测试。

### 阶段 3：SQLx SQLite 只读源

- 新增 `doggy-dns-sql` crate。
- 增加 `PluginKind::Sql` 和配置校验。
- 提供 schema、示例数据和百万级 fixture 生成脚本。
- 使用 runtime query API 实现只读连接、读事务、RDATA 编解码和完整 lookup 语义。
- 实现多 zone `SqlAuthority`，但只向 chain 注册一个插件 handler。
- 实现 metadata refresh、cut 名单加载和 `PRAGMA data_version` 变更检测。
- 实现启动缺失 zone fail-fast、连接失败重试与运行期 serve-stale。
- 实现 `CachePurge`。

### 阶段 4：运维与部署收口

- 补齐 SQL 缓存指标、`/readyz` 报告和日志。
- 增加权威-only 部署示例。
- 明确 SQL + XDP 首版不支持。
- 更新 architecture、configuration、deployment、xdp 文档。

### 阶段 5：后续数据源与协议

- PostgreSQL、MySQL SQLx 后端及各自主动刷新能力。
- Nacos 与其他动态数据源继续复用 chain 契约。
- 如需 Zone Transfer，单独设计 AXFR/IXFR，不进入本期。
- DNSSEC 已签名区加载；在线签名使用独立 snapshot 模式。

## 13. 测试与验收

### 13.1 单元与集成测试

- chain 顺序、first Break、Continue fallback、all Skip。
- 权威 zone 内 SERVFAIL 不 fallback 到 forward。
- 一个 SQL 插件只产生一个 chain entry；`SqlAuthority` 用后缀 map 分派。
- 同插件父子 zone 重叠时最长后缀获胜。
- 多 zone 插件对不同 zone 的负答案返回各自 SOA。
- 启动只读取 SOA/serial 与 cut 名单，不读取 RRset。
- 正缓存命中、接近 TTL 后台刷新、同步刷新和 singleflight。
- 刷新失败后 serve-stale。
- `max_stale_secs` 到期后 SERVFAIL。
- NXDOMAIN 与 NODATA 分别缓存，并使用 SOA TTL/MINIMUM。
- empty non-terminal 返回 NODATA 而不是 NXDOMAIN。
- CNAME 链在 zone 边界停止，循环被检测。
- wildcard、ANY、MX/SRV/NS additional。
- referral 的 AA=0、RA=0，authority/additional 正确；同一 cut 下不同 qname/qtype 复用同一 referral 缓存，cut 下的随机名字定位不回库。
- cut 点的 `DS` 查询返回 NODATA + SOA（AA=1），不返回 referral。
- serial 回环（`0xFFFF_FFFE -> 0x0000_0001`）被接受并递增 epoch；小幅回退被拒绝；相差 2^31 被拒绝且日志可区分；库中 serial 越界时启动失败。
- apex SOA 只来自 `zones` 列；`rrsets` 中出现的 SOA 行被忽略并告警。
- TTL 为 0 的记录按 `min_cache_ttl_secs` 决定回源频率。
- epoch 变化后旧刷新结果不能写回。
- 数据库故障、超时、损坏 RDATA 不生成负缓存。
- 真实 SQLite 文件上的读事务、并发写事务和 `data_version` 检测。
- `flush_cache` 对 SQL child zone 的 clear/refresh 行为。

### 13.2 DNS 线格式测试

- 缓存命中与未命中的响应逐字节一致，TTL 按存储值原样发射；测试关闭 answer rotation 或固定 cursor，避免顺序游标造成差异。
- AA/RA 三态：权威、递归、referral。
- NXDOMAIN/NODATA SOA 与数据来自同一 serial。
- CNAME 链。
- wildcard。
- MX/SRV/NS additional。
- referral authority/additional。
- EDNS OPT；SQL 拒绝加载含 DNSSEC RRset 的 zone，DO 不进入本期缓存 key。
- AXFR/IXFR 统一 REFUSED，且不进入任何插件。
- 响应三个段与未来 XDP payload 一致。

### 13.3 百万级 SQLite fixture

新增 `scripts/generate_sql_zone_fixture.py`，直接使用 Python `sqlite3` 批量生成测试数据库，不引入额外 ORM。配套 `scripts/test_generate_sql_zone_fixture.py` 验证生成器。

默认规模：

- 100 个 zone。
- 合计 1,000,000 个域名。
- zone 大小覆盖几个名字、数百、数千、数万，最大约 200,000 个名字。
- 每个名字可产生多条 RR，总 RR 数高于域名数。
- `--seed` 固定时数据可复现。

数据分布：

- 少量 tiny zone：验证几个名字的边界。
- 小、中、大 zone 混合：验证缓存容量和分片效果。
- 至少一个约 200,000 名字的大 zone：验证 lazy 启动和查询性能。
- 记录类型覆盖 A、AAAA、CNAME、MX、TXT、SRV、NS、CAA（SOA 由 `zones` 列提供，不进 rrsets）。
- 显式构造 NXDOMAIN、NODATA、empty non-terminal、wildcard、CNAME 链、in-bailiwick glue 和 delegation。

生成器输出：

- SQLite 数据库。
- manifest JSON：zone 列表、每 zone 名字/RR 数量、SOA serial 和数据校验和。
- 构建过程使用批量事务；生成产物放入 gitignore 的本地目录，不提交大文件。

测试用法：

- 日常单元测试使用小规模 fixture。
- 百万级 fixture 用于 nightly、基准和手动规模测试。
- `scripts/sql_e2e_load.py` 启动 release 二进制做固定时长的持续压测，报告客户端 QPS/延迟/rcode 与服务端缓存/失败计数。
- 测试通过 `DOGGY_SQL_FIXTURE` 指向生成数据库。
- 规模测试断言启动阶段 RR 查询数为 0，只加载 SOA/serial 和 cut 名单。
- 随机查询覆盖全部 zone，验证缓存有界、冷热命中和大 zone 延迟。
- 100 zone 下对比后缀 map 与线性扫描：未单独建 bench；`owner()` 从 qname 逐级截断查 `BTreeSet`，成本是标签数而不是 zone 数。
- 更新部分 zone 后验证 `data_version`、epoch 失效和 serve-stale。

### 13.4 故障、压力与性能测试

- SQLite 启动不可用、运行中不可用、锁等待、损坏 RDATA。
- `mode=ro` + WAL + 并发写事务 + `data_version` 的权限和失败模式。
- zone 中出现受禁止的 DNSSEC RRset 时，启动拒绝加载该 zone；运行期出现时返回 `SERVFAIL` 且不写缓存。
- 数据库故障期间有效缓存和 stale 缓存持续可用。
- zone 变更后主动刷新及时失效缓存。
- 大 zone 启动不读取 RRset，内存不随 zone 总记录数线性增长。
- 冷缓存 DB QPS、缓存命中率和 singleflight 效果：由 `scripts/sql_e2e_load.py` 对 release 二进制 + 生成 fixture 做持续 e2e 压测（客户端 QPS/延迟/rcode + `/readyz` 的每 zone 计数），支持 `--xdp` 在容器内做纯用户态 vs XDP 的 A/B，作为手动验证。
- 随机子域洪水下 DB 查询数、在途 lookup 数和缓存字节数都有界。
- 公网扫描式随机查询下缓存容量有界。
- 公共权威配置在无 forward/native 时，对未托管域名返回 REFUSED。

### 13.5 语义对照测试

原计划以 Hickory `InMemoryZoneHandler` 作 oracle，本期未采用：它会引入第二个权威实现作为参照，而两者在 ENT、wildcard 和 referral 上的边界并不等价。替代方案是直接对真实 SQLite 文件断言每种语义（`sql_source_test.rs` / `sql_authority_test.rs` / `lazy_zone_test.rs`）：NXDOMAIN、NODATA、empty non-terminal、wildcard、CNAME 链、MX/SRV/NS additional、delegation referral 的 section 与 AA/RA、apex 无 `names` 行、CNAME 追入委派区、运行期 DNSSEC 行。

### 13.6 验收标准

- SQL 插件可同时服务多个 zone，但只向 `AuthorityChain` 注册一个插件 handler。
- Hickory 0.26 可解码且 SQL source 支持的 RRset 可经 SQLite 提供。
- zone 内查询在权威插件先于递归插件时永不穿透。
- SOA serial 变化后 epoch 更新，负答案使用同一 serial 的 SOA；回环按 RFC 1982 接受，回退被拒绝。
- apex SOA 只来自 `zones` 列，`rrsets` 不参与。
- cut 名单常驻，cut 之下的随机名字定位不访问数据库。
- 数据库 outage 不清空已有缓存，过期缓存继续 serve-stale。
- 主动刷新不依赖 RR TTL 即可失效缓存。
- referral 正确设置 AA=0、RA=0。
- AXFR/IXFR 明确返回 `REFUSED`。
- SQL 权威区首版不启用 XDP。
- 现有核心、Nacos、chain 相关测试及全 workspace 测试保持通过。
