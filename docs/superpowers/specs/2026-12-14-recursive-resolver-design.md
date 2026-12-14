# 内置递归解析（`recursive` kind）设计

日期：2026-12-14
状态：待评审（已按 hickory 0.26.4 源码与 #102 之后的 main 逐条核对）
前置：`docs/resolvers.md`（使用文档，已按本设计编写）、`config/doggy-dns.toml` 注释块

## 1. 目标

给 doggy-dns 增加**可选的**内置递归解析能力，让"内网权威 + 外部域名解析"可以只由一个进程承担：

- 新增插件 kind `recursive`，基于 hickory 0.26 的 `Recursor` 从根服务器做迭代解析。
- 由 cargo feature `recursor` 控制是否编入二进制：**cargo 默认不编入、配置默认不启用**，但**官方 Docker 镜像与 release 构建编入该 feature**，部署方无需自编译即可开启。
- 复用现有链路、ACL、XDP、观测和控制面，链语义与 `native`/`forward` 对齐。
- 默认在 DNS worker runtime 上执行；配置 `worker_threads` 后为递归启用独立多线程池；两种模式都经 handle spawn，且都用每实例的在途并发上限压住递归风暴。
- 启动后异步探测根（`. NS`），失败按退避重试且不阻塞启动；状态进入 `/readyz`。
- 面向两类部署：没有可信上游（气隙/隔离网），或明确要求 DNS 进程只有一个的场景。
- 已有可信上游（企业 AD DNS、云 resolver、宿主机 recursor）时仍推荐 `forward`/`native`，本 kind 不改变这一默认。

## 2. 非目标

- **DNSSEC 验证**：recursor 以 security-unaware 构建；链上 DO 仍不端到端转发，AD/RRSIG 不实现。验证型 recursor 单独立项。
- **按名清递归缓存**：hickory `Recursor` 未暴露 purge API；本期 name-scoped `clear`/`refresh` 不作用于递归缓存（见 6.4）。
- **视图感知**：与 `native`/`forward` 一致，忽略选中视图。
- **RRL 计费**：递归应答不计费（userspace 与 kernel 都是），维持现有契约。
- **递归池的 CPU 亲和性**：`cpu_affinity` 仍只作用于 DNS worker；独立递归线程池不参与绑核（后续按需扩展）。
- **机会加密（opportunistic encryption）**：固定关闭，不拉 TLS/QUIC 依赖。
- **root hints 自动更新**：按发行版 `dns-root-data` 包/挂载维护，不内置自动拉取。
- **内网名泄漏防护**：未被 zone 插件拥有的内网后缀会按公网名去根解析；本期不做名字黑名单或后缀 cut，靠 zone 插件或 ACL 治理。
- **`allow_server` 白名单**：不开放，保持 hickory 推荐 denylist；公网域的 NS 落在私网地址时交给 zone 插件或 `forward`。

## 3. 背景与取舍

### 3.1 为什么做成可选内置

- 有可信上游时，`forward`/`native` 是零新增运维的选择（上游本来就在）。
- 没有可信上游时，"再运维一套 Unbound/Knot Resolver" 与"doggy-dns 内置"相比，后者能复用 ACL、指标、tracing、控制面和 XDP，运维面更小。
- 因此结论不是"只有一种对"，而是把选择权放进配置：默认 forward，需要时启用 recursive。

### 3.2 为什么不直接复用 hickory 的现成实现

已核对 hickory 0.26.4 源码：

- `hickory_server::store::recursor::RecursiveZoneHandler` 对**成功响应也返回 `Continue`**，与本项目链里"成功 `Break`、仅 SERVFAIL `Continue`"的语义不一致；直接接入会让递归答案成为"备选"。
- 它要求 `RecursiveConfig`（`serde` feature）与 roots 文件路径，会把 hickory 的完整 option surface 与版本耦合带进 doggy 的配置契约。
- 因此选择：**自己实现 `ZoneHandler`，内部包 `hickory_resolver::recursor::Recursor`**，控制流与 `ForwardAuthority` 保持一致（`forward.rs` 的结构可直接复用）；roots 文件用 `hickory_proto::serialize::txt::Parser` 解析（`std` 默认可用，无需额外 feature）。

## 4. 决策

| 决策 | 选择 | 理由 |
|---|---|---|
| 插件 kind | `recursive` | 与 `native`/`forward` 同属"解析方式"轴；`recursor` 是实现词，留在代码/文档里 |
| `zones` | 与 `native`/`forward` 一致，可选 | 复用 #102 的 resolver 作用域；空集=全部名字，`.` 合法 |
| cargo feature | `recursor` | 镜像上游 `hickory-server/recursor` 命名，Cargo.toml 一眼可对 |
| cargo 默认编入 | 否 | 递归依赖、攻击面、内存都只在需要的部署里付 |
| 官方镜像 / release | 编入 `recursor`；cargo 默认与配置默认仍关闭 | 部署方无需自编译即可启用 |
| 运行时隔离 | 默认在 DNS runtime 上执行（仍经 `handle.spawn`）；配置 `worker_threads` 后改到独立多线程池 | 不配置不付线程成本；配置后递归风暴不占 DNS worker；两种模式都保证"一个实例只在一个 runtime 上被驱动" |
| 独立池线程数 | `worker_threads`（recursive-only，> 0） | 与 `[server].worker_threads` 同名同义 |
| 并发溢出 | `try_acquire` 失败立即 `SERVFAIL` | 不积累等待任务；权威路径与 XDP 不受影响 |
| 探测 | 异步 `. NS` + 指数退避（上限 60s），状态进 `/readyz` | 不阻塞启动；根可达性可见 |
| `deny_server` | 钉死，不提供 `allow_server` | 递归只面向真正的公网委派 |
| 测试 | `RecursiveLookup` trait + 假实现 + `#[ignore]` 网络 e2e | CI 不依赖特权端口与真实网络 |
| 构造方式 | 自解析 roots → `Recursor::with_options` | 不引入 hickory `serde` feature，DNSSEC-unaware |
| 控制流 | 同 `ForwardAuthority` | 成功 `Break`、空 answers 按 NODATA、负答案按 `authoritative` 决定 `Break`/`Skip`、SERVFAIL/传输失败 `Continue` |
| DNSSEC | `SecurityUnaware` | 与链上 "DO 不转发" 的现状一致，不引入半套验证语义 |
| `case_randomization` | 默认 `true`（可配 `false`） | DNS 0x20 额外熵；坏权威服务器需要逃生阀 |
| `cache_size` | 代码默认 65536（`PLUGIN_DEFAULT_CACHE_SIZE`）；示例配置写 131072 | 与 `native`/`forward` 共用同一个 getter；示例承担递归推荐值 |
| 执行器 | 两种模式都 `handle.spawn(fut).await`；`Shared` 持有 DNS runtime handle，`Dedicated` 持有独立池 handle | 一个 `Recursor` 实例只能在一个 runtime 上被驱动（连接与 `spawn_bg` 后台任务跟随 ambient runtime） |
| 错误映射 | 显式 match `RecursorError`，映射成 forward 的 `LookupError` 形状 | `NetError::from(RecursorError)` 会把 `Negative` 之外的错误压成字符串；`LookupError::RecursiveError` 核心 crate 不认 |
| `clear all` | `ArcSwap` 重建整个 `Recursor` | 上游无 purge API；构造是纯内存操作 |
| `clear names` | no-op，且不上报该层 | 避免一次定向 flush 把整个递归缓存打冷 |
| `refresh names` | 不清递归缓存，按现有缓存重解析 | 与上一条一致；只有 `clear all` 强制新鲜 |

## 5. 配置面

### 5.1 示例

与 `config/doggy-dns.toml` 的注释块一致：

```toml
[[plugins]]
kind = "recursive"
enabled = true
#zones = ["."]                        # 可选：限定递归作用域；空 = 全部名字
roots = "/usr/share/dns/root.hints"   # IANA root hints（dns-root-data 包）
cache_size = 131072                   # response entries；代码默认 65536
max_inflight_lookups = 1024           # 在途递归上限；超出立即 SERVFAIL
#worker_threads = 4                   # 配置则独立递归线程池；不配共享 DNS workers
min_ttl = 10
max_ttl = 300
case_randomization = true             # 本 kind 默认 true
#authoritative = true                 # 默认；false 时负答案交给后续插件
```

### 5.2 字段与默认值

| 字段 | 类型 | 默认 | 映射 / 说明 |
|---|---|---|---|
| `kind` | enum | — | 新增 `PluginKind::Recursive` |
| `enabled` | bool | `true` | 与其它 kind 一致 |
| `zones` | `Vec<String>` | 空（全部名字） | resolver 通用字段（#102）：空集=所有名字，`.` 合法；用 `ZoneSet`/`ZoneScopedAuthority` 包装 |
| `roots` | `Option<String>` | 无（必填） | root hints 文件路径 |
| `cache_size` | `Option<u32>` | 未配置时 getter 给 65536 | `cache_size()` 有效值 → `RecursorOptions::response_cache_size`（按完整报文计）；hickory 自己的默认是 1_048_576，doggy 总会显式覆盖 |
| `min_ttl` / `max_ttl` | `Option<u32>` 秒 | getter 默认 10 / 300 | `min_ttl()`/`max_ttl()` → `cache_policy`，与 forward 一致 |
| `case_randomization` | `Option<bool>` | `true` | `RecursorOptions::case_randomization` |
| `max_inflight_lookups` | `Option<usize>` | 1024 | 与 SQL 共用字段，按 kind 取默认值（SQL 为 256）；recursive 的在途上限，溢出立即 `SERVFAIL` |
| `worker_threads` | `Option<usize>` | 无（共享） | recursive-only；`> 0` 时建独立多线程 runtime，不配则共享 DNS workers |
| `authoritative` | bool | `true` | 复用：`false` 时 `NXDOMAIN`/`NODATA` 交给后续插件 |

固定项（**不进配置**，写进文档与常量）：

| `RecursorOptions` 字段 | 取值 |
|---|---|
| `ns_cache_size` | 1024 |
| `recursion_limit` / `ns_recursion_limit` | 24 / 24 |
| `allow_server` | 空 |
| `deny_server` | hickory 的 `RECOMMENDED_SERVER_FILTERS`（回环、RFC 1918、CGNAT、link-local、多播等） |
| `allow_answers` / `deny_answers` | 空 |
| `avoid_local_udp_ports` | 空 |
| `edns_payload_len` | 1232 |
| `qname_minimization` | `Strict` |
| `opportunistic_encryption` | `Disabled` |
| `dnssec_policy` | `SecurityUnaware` |

### 5.3 校验

分成两层，保持 `doggy-dns-basic` 的 serde/toml/anyhow-only 约束：

`validate_config`（结构校验，不读文件）：

- `roots` 必填且非空。
- `cache_size`（若配置）大于 0；`max_inflight_lookups`（若配置）大于 0；`worker_threads`（若配置）大于 0；`min_ttl <= max_ttl`（复用 `validate_resolver_ttls`）。
- `zones` 走 `validate_zone_list(label, zones, allow_root = true)`：允许 `.`，拒绝重复。
- 跨 kind 字段：`upstream`、`database_url`、`nameservers`、`dns_zone`、`service_pattern` 等出现在 `recursive` 上时校验失败；`roots`/`case_randomization`/`worker_threads` 出现在其它四个 kind 上同样失败（给非 recursive 分支加一个 `reject_recursive_fields` 调用）。
- `max_inflight_lookups` 由 SQL 与 recursive 共用：Recursive 分支不能直接复用 `reject_sql_fields`，需要把该字段从拒绝列表中排除或传入白名单。

插件构建期（启动失败，错误包含原因）：

- 二进制未编入 `recursor` feature 时配置了该 kind：`src/plugins.rs` 的构建分支返回明确错误（"built without the `recursor` feature"），而不是让 serde 报"未知 kind"（`PluginKind::Recursive` 变体始终存在）。
- 读取与解析 roots 文件；解析失败或结果不含任何 `A`/`AAAA` 地址时拒绝启动（与 `forward` 上游校验同阶段）。必须自己判空：hickory 的 `RecursorDnsHandle::new` 对空 roots 是 `assert!` panic，不是返回 `Err`。

## 6. 实现

### 6.1 crate 与 feature

- `doggy-dns-basic`：`PluginKind::Recursive`（补 `as_str`=`"recursive"`、`owns_zone=false`、`supports_any_policy=false`）、`roots`、`case_randomization`、`worker_threads` 字段与校验；`max_inflight_lookups` 的注释从 SQL-only 改为 SQL/recursive 共用，并加 recursive 的 effective getter（默认 1024）。
- `doggy-dns-plugin`：新增可选 feature `recursor = ["hickory-resolver/recursor", "dep:arc-swap"]`；新模块 `builtin/recursive.rs`（`#[cfg(feature = "recursor")]`）。
- `doggy-dns-plugin` 依赖 `hickory-proto`（已存在）用于 zone 解析；`arc-swap` 加入可选依赖（workspace 已有 `arc-swap = "1"`）；**`tokio` 必须从 dev-dependency 提升为正式依赖**（新模块要 `tokio::runtime` / `sync::Semaphore` / `time`）。
- `src/plugins.rs`：新增 `PluginKind::Recursive` 构建分支（feature gated），标签 `recursive[{i}]`；用 `ZoneAuthority::external_with_authoritative` 包装，`zones` 非空时再套 `ZoneScopedAuthority`（与 `native`/`forward` 同构）；把 authority 注册进 `caches` 层；把独立池的 `(Handle, "recursive")` 收进 `AuthorityBuild.runtimes`，把 `(label, Arc<RecursiveAuthority>)` 收进 `AuthorityBuild.recursive`（构建期**不启动探测**，探测由 `async_main` 在 `dns::start_server` 返回后启动）。`build_authority_chain` 增加 `dns_handle: &tokio::runtime::Handle` 参数（`Shared` 执行器要用）。feature 未编入时该分支返回明确的启动错误。
- 根 `Cargo.toml` 传递 feature，保证 `cargo build --features recursor` 可用。
- `Dockerfile` 与 release CI 的构建参数加入 `--features recursor`（与现有 feature 组合并列）；纯源码 `cargo build` 默认仍不含。
- 独立池：`tokio::runtime::Builder::new_multi_thread().worker_threads(n).thread_name("doggy-dns-recursive").enable_all().build()`；句柄交给 telemetry 注册（见 6.6）。`cpu_affinity` 不作用于该池。
- 池生命周期：`Dedicated` 持有 `Runtime` 包装器，Drop/关闭时调用 `Runtime::shutdown_background()`（非阻塞，可在 async 上下文安全调用），避免直接 drop runtime 触发 panic；关闭前先 abort 探测任务。

### 6.2 Recursor 构建

```rust
struct RecursiveAuthority {
    current: ArcSwap<Recursor<TokioRuntimeProvider>>,
    roots: Vec<IpAddr>,             // 启动时解析一次
    options: RecursorOptions,       // 与重建共用
    executor: RecursionExecutor,    // Shared(Handle) | Dedicated(Arc<RecursionPool>)
    gate: Arc<Semaphore>,           // max_inflight_lookups
    prime: Arc<PrimeState>,         // primed / last_error / last_success
    origin: LowerName,
    max_ttl: Duration,
}

enum RecursionExecutor {
    /// DNS worker runtime 的 handle（`build_authority_chain` 传入）。
    Shared(tokio::runtime::Handle),
    /// 持有独立 Runtime；Drop 时 shutdown_background()，避免 async 上下文 drop panic。
    Dedicated(Arc<RecursionPool>),
}
```

构建步骤：

1. 读 `roots` 文件，用 `hickory_proto::serialize::txt::Parser::new(text, Some(path), Some(Name::root()))` 解析 `.` 区，收集 `RData::ip_addr`（与 hickory 自己的 `Recursor::from_config` 同法；`Parser` 在 hickory-proto 的 `std` 下可用，默认已开）。**解析结果为空时必须自己拒绝启动**：hickory 的 `RecursorDnsHandle::new` 对空 roots 是 `assert!` panic，不是返回 `Err`。
2. `cache_policy` 只能通过 `TtlConfig::from_opts(&ResolverOpts { positive_min_ttl, positive_max_ttl, negative_max_ttl, ..Default::default() })` 构造——`TtlConfig` 与 `TtlBounds` 的字段都是私有的。`negative_max_ttl` 必须一起设，否则负缓存不受 `max_ttl` 约束。
3. `RecursorOptions { response_cache_size: cache_size as u64, cache_policy, case_randomization, ..Default::default() }`。5.2 的固定项恰好都是 hickory 的 `Default`（`deny_server` 默认即 `RECOMMENDED_SERVER_FILTERS`、`qname_minimization` 默认 `Strict`、`edns_payload_len` 默认 1232、`opportunistic_encryption` 默认 `Disabled`），唯一偏离默认的是 `case_randomization`；`response_cache_size` 的 hickory 默认是 1_048_576，doggy 总会显式覆盖。
4. `Recursor::with_options(&roots, options.clone(), TokioRuntimeProvider::default())`，DNSSEC-unaware。构造只建内存结构（`NameServerPool::from_config` 不建连接、机会加密钉死关闭也不会启动探测/持久化任务），因此在哪个 runtime 上构造都可以。
5. 不再读文件、不再解析；`roots`/`options` 留给 `clear all` 重建。
6. 按 `worker_threads` 构建 `RecursionExecutor`（未配置为 `Shared(dns_handle)`），按 `max_inflight_lookups`（默认 1024）建信号量。

### 6.3 查询与控制流

`ZoneHandler::lookup` 与 `ForwardAuthority` 同形：

- 从 `ArcSwap` 取快照 `let recursor = self.current.load_full();`，调用
  `recursor.resolve(Query::query(name, rtype), now, false /* dnssec_ok */)`。
  `now` 是 **`std::time::Instant`**（hickory 的签名），而 `.clippy.toml` 的
  `disallowed-types` 禁用了这个类型，CI 的 `clippy --all-features -D warnings` 会红：
  实现处需要一处 `#[allow(clippy::disallowed_types)]` 并注释"上游签名如此"。
  `now` 在进入信号量之前取，避免等待时间被算进缓存有效期。
- **执行器**：两种模式都 `handle.spawn(fut).await`，`JoinError` 映射为 provisional
  `Continue(ServFail)`；`Shared(dns_handle)` 用 DNS worker runtime 的 handle，
  `Dedicated(pool)` 用独立池的 handle。future 只持有 `Arc<Recursor>`/`Query`，满足
  `Send + 'static`。
  - **一个 `Recursor` 实例只能在一个 runtime 上被驱动。** `TokioRuntimeProvider`
    确实不捕获 runtime handle（只持 `Arc<Mutex<JoinSet<()>>>`），所以 socket 与后台
    任务跟随**调用时**的 ambient runtime；但解析路径上确实会 spawn 后台任务
    （udp/tcp client stream、`NameServer`、`NameServerPool` 都调 `spawn_bg`），连接又
    缓存在 recursor 内部，跨 runtime 复用既不保证正确也不保证安全。
  - 因此**探测、`clear all` 后的重探测、`flush_cache refresh` 的解析都必须走同一个
    handle**。`refresh` 经 `cache_admin` 的 `JoinSet` 跑在单线程的 management runtime
    上，若在那里直接 `await`，一次递归（几十个往返 × 5s）会卡住 `/healthz`、
    `/readyz`、XDP 轮询与 shutdown 编排。
- **并发上限**：lookup 入口 `Arc<Semaphore>` + `try_acquire_owned()`；拿不到令牌立即返回
  `Continue(Err(ServFail))`（与后端失败的 provisional 语义一致；recursive 通常位于链尾，最终即 `SERVFAIL`）。`OwnedSemaphorePermit` 留在 `lookup` future 里，不进入 `handle.spawn` 的 inner future（inner future 必须 `'static`）；探测与 `refresh` 的解析同样受此上限约束。默认上限 1024，按 `max_inflight_lookups` 覆盖。
- **整体 deadline**：常量 `RECURSIVE_LOOKUP_DEADLINE = Duration::from_secs(20)`，`tokio::time::timeout_at` 包住 spawned resolve；超时、`JoinError` 与内部错误一样按 provisional `Continue(Err(ServFail))` 返回，permit 随 future 结束释放。没有 deadline 时最坏扇出是 200 次上游查询 × 5s × 2 次重试。
- **正答案**：`Break(Ok(AuthLookup::Response(message)))`。现有 `ExternalView` 已支持 `AuthLookup::Response`，answers/authorities/additionals 原样进入响应；`response_metadata` 强制 `AA=0`/`RA=1`、RCODE 固定 NoError。
  - **空 answers 守卫**：`DnsError::from_response` 只在 `!contains_answer() && !truncation` 时把应答转成错误，被截断的应答会以 `Ok` 回来；recursor 侧也只在过滤前 `answers_len != 0` 时才转 Negative。而 `AuthorityResponse::External` 会无条件按 NoError 发出，XDP 中间件只看 RCODE 与 `response_bytes`，会把空应答当正答案写进内核缓存。因此与 forward 一致：`message.answers.is_empty()` 时返回 `Break(Err(LookupError::NameExists))`。
  - 上游应答的 OPT 在解码时已被提到 `Message::edns`，不会留在 `additionals` 里与 doggy 自己回显的 OPT 重复；`message.queries` 被忽略，响应问题段由 `MessageResponseBuilder::from_message_request` 回显，所以 0x20 的大小写随机化不会改变客户端看到的提问（答案记录的 owner 大小写可能与提问不同，DNS 语义上无害）。
- **负答案与失败**：显式 match `RecursorError`（`#[non_exhaustive]`，必须有兜底分支），**不要**用 `NetError::from(RecursorError)`——它只保留 `Negative`，其余一律压成字符串，SOA / RCODE / NXDOMAIN 结构全丢。

  | `RecursorError` | 映射 |
  |---|---|
  | `Negative(AuthorityData)` | `NoRecords::from(data)` → 复用 forward 的 `clamp_negative_soa` → `LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(..)))`；`AuthorityData` 不带 `negative_ttl`，钳制落到 `max_ttl` |
  | `Net(net)` | 复用 forward 的 `classify_error(&net)`（`hickory_resolver::net` 与 `hickory_server::net` 是同一个 `hickory_net`）：`NXDOMAIN`/`NODATA` 走 `Err`，`SERVFAIL` → `Continue`，其它上游 RCODE → `Break` |
  | `ForwardNS(_)` | 既非 `is_nx_domain()` 也非 `is_no_records_found()`；按 provisional `Continue(Err(ServFail))` 处理并 `warn` |
  | `Timeout` / `RecursionLimitExceeded` / `QueryBudgetExceeded` / `MaxRecordLimitExceeded` / `Io` / `Msg` / `Message` / 其它 | provisional `Continue(Err(ServFail))` |

  - **不要用 hickory-server 的 `LookupError::RecursiveError`**（feature gated）：`doggy-dns-core` 的 `zone_negative`、`is_negative_error`、`response_code_for_lookup_error`、`carried_soa` 都不认它，`authoritative = false` 不再 `Skip`、SOA 丢失、XDP 负缓存失效。保持 forward 的形状，核心 crate 零改动。
  - `authoritative = false` 时由 `ZoneAuthority` 适配器 `Skip` 给后续插件。
- 适配器是 `External`：`AA=0`/`RA=1`，`is_recursive() == true`，早期错误也会按链上存在 resolver 置 `RA=1`。
- `zones` 非空时由 `ZoneScopedAuthority` 在进入 handler 前过滤，作用域语义与 `native`/`forward` 相同；空集表示所有名字。
- 视图忽略；RRL 不计费（`ResponseClass::Recursive` 已映射为 `None`）。

### 6.4 缓存与 flush_cache

- **`clear all`**：用缓存的 `roots`/`options` 构造新 `Recursor`，`ArcSwap::store` 原子替换；构造失败保留旧实例并 `warn`。在途查询由旧实例的 `Arc` 持有，结束后释放；旧缓存、NS 缓存、连接缓存与 socket 一并回收，provider 的 `JoinSet` 在最后一个 `Arc` 释放时 drop，其后台连接任务随之 abort。瞬时内存为旧+新两份，文档提示与容器限额一起定。
- **`clear names`**：recursive 层**不做任何动作**。理由：一次定向 flush 不应把整个递归缓存打冷；条目按 TTL 自然过期。
- **上报如实**：`CachePurge` 增加能力方法
  ```rust
  fn flushes_by_name(&self) -> bool { true }
  ```
  `cache_admin::clear_layers` 跳过返回 `false` 的层（不调用、不记入 `resolvers_flushed`）；recursive 返回 `false`。`flush_all` 不受影响，仍调用 `clear_all` 并上报。默认方法对现有 `native`/`forward`/`sql` 实现无影响；`cache_admin::ensure_layers` 的报错文案（"forward, native or sql"）实现时补上 recursive。
- **`refresh`**：`flush_names` 先清层再重解析；recursive 层不清，因此对的仍是其现有缓存条目，XDP 会被写回同一答案，直到 TTL 到期。只有 `clear all` 能强制新鲜。已写入 `docs/resolvers.md`。
- 只配置 recursive 且 XDP 关闭时，name-scoped flush 的结果是 `resolvers_flushed: []`，如实表达"没有层按名清除"，不作为错误。
- **与探测联动**：swap 后 `primed` 置 false，取消旧探测任务，并在新实例上重新探测（见 6.5）。

### 6.5 探测与就绪

- DNS 端口绑定成功后（`dns::start_server` 返回后），由 `async_main` 调用 authority 的
  `spawn_prime()`，通过 6.3 的执行器（**同一个 handle**）异步发一次 `. NS` 查询
  （`resolve(Query::query(Name::root(), RecordType::NS), ...)`），成功后 `primed = true`。
- **定位**：这是一次"根可达性探针 + 就绪信号"，不缩短首次解析延迟——`ns_pool_for_name` 从第 1 个 label（TLD）开始查，root 的 NS 应答不会被解析路径复用。文档与日志措辞统一用"探测"，不承诺延迟收益。
- 失败按 1s→2s→4s… 指数退避，上限 60s，持续重试；不阻塞启动、不影响服务。日志只在状态迁移时打（首次失败、恢复、错误内容变化），避免刷屏。
- 每插件状态：`primed: bool`、`last_error: Option<String>`、`last_success_age_secs: Option<u64>`（用 `tokio::time::Instant`）。
- `readyz` 与 `get_runtime_status` 共用 `LiveState`：`AuthorityBuild` 增加 `recursive: Vec<(String, Arc<PrimeState>)>`，`control_plane::build_live_state` 接收并注册，输出 `recursive: [{ name, pool, worker_threads, primed, last_error, last_success_age_secs }]`。两个入口自动一致；readyz 保持"报告不是裁决"，HTTP 恒为 200。落地上用通用的 `LiveState::register(name, probe)` 在 binary 侧注册一个本地可序列化结构（`doggy-dns-control` 零改动）；若要与 `register_sql` 风格一致再在 control crate 加类型化信号，二选一，在实现 PR 决定。
- `clear all` 换新实例后：状态重置为未探测，旧探测任务取消，新任务启动（同样走 6.3 的 handle）。
- 探测查询是出站动作：不走 ACL、不计 RRL，但计入 6.3 的并发上限。
- **关闭顺序**：在 `async_main` 现有的 xdp poller → mcp → sql task 序列里，先 abort 探测任务，再对独立池调 `Runtime::shutdown_background()`（非阻塞，async 上下文安全）；两者都要在 `main` 关闭 DNS runtime 之前完成。

### 6.6 观测

- 新 span `dns.recursive`，与 `dns.forward` 同构：`otel.kind = "client"`（向上游查询）、`dns.question.name/type`、`dns.answers.count`、`otel.status_code`。
- 指标标签：`recursive`（`metrics_label`），不新增指标名。
- 日志：负答案 `debug`，失败 `warn`（含 RCODE 与错误）；探测只在状态迁移时记录。
- 独立池的 handle 收进 `AuthorityBuild.runtimes`；把 `main.rs` 现有的唯一一次 `register_tokio_runtimes` 从 `async_main` 之前移到 `build_authority_chain` 之后，与 `dns` 句柄合并成一次调用，避免重复注册 gauge 回调。name 标签固定 `recursive`，使 `tokio.runtime.*` 覆盖递归池；未配置独立池时不新增项。
- `/readyz` 与 `get_runtime_status` 的 recursive 状态块见 6.5。

### 6.7 hickory 固定边界（不可配）

| 项 | 值 | 说明 |
|---|---|---|
| 根 NS 传输 | `udp_and_tcp` | 截断自动 TCP 回退 |
| 单次上游请求超时 | 5s | `ResolverOpts::default().timeout`；`RecursorOptions` 不暴露 |
| 重试 | 2 次 | `attempts` |
| 并发上游请求 | 1 | hickory recursor 的 `recursor_opts` 固定为 1（`ResolverOpts::default()` 是 2） |
| CNAME 链 | 64 | `MAX_CNAME_LOOKUPS` |
| 无 glue NS 追 | 5 | `MAX_GLUELESS_FOLLOW` |
| 单请求上游查询 | 200 | `MAX_QUERIES_PER_REQUEST` |
| 递归深度 | 24 | `recursion_limit` |

这些常量同时是放大攻击面的上界，`configuration.md` 中注明"不可配"。

## 7. 安全

- **入口**：`[acl]` 在链前执行；文档明确递归必须只对内网开放。XDP ACL 对两个 family 的 UDP 同样生效。
- **查询过滤**：固定 `deny_server` 保证解析过程不会向私网/特殊地址发查询，本期不提供 `allow_server`。因此"公网域的权威 NS 落在 RFC 1918"的分区无法通过递归解析，需由 zone 插件拥有或 `forward` 处理（已知兼容性限制）。
- **过载**：每实例在途上限（默认 1024）用 `try_acquire` 做 load shedding，超出立即 `SERVFAIL`；不排队、不放大内存。权威路径与 XDP 命中不受影响。
- **0x20**：`case_randomization` 默认 true。离线伪造需同时猜中 ID、源端口与 QNAME 大小写模式；不回显大小写的权威服务器会得到硬失败（`QueryCaseMismatch`），因此保留 `false` 逃生阀。
- **DNSSEC**：明确不做验证；不返回 AD/RRSIG。文档与 `configuration.md` 都要写明，避免运维误以为 `dig +dnssec` 能验证。
- **爆炸半径**：默认在 DNS worker runtime 上执行，用 `max_inflight_lookups` 做 load shedding；配置 `worker_threads` 后递归改到独立多线程池，递归风暴不占 DNS worker。探测与 `flush_cache refresh` 也走同一 handle，不会占住单线程的 management runtime。XDP 命中始终不过用户态、ACL 最先执行、缓存有界。
- **放大上界**：CNAME 链 64、无 glue NS 追 5、单请求上游查询 200、递归深度 24 与 5s/请求超时共同限制单个客户端查询的扇出（见 6.7）。
- **root hints 信任**：文件只用于 bootstrap；后续地址从根 NS 应答学习。不内置远程自动更新。
- **内网名泄漏**：未被任何 zone 插件拥有的内网后缀会按公网名去根解析，这是与 `forward` 相同的既有隐私面；本期通过文档与部署建议（让 zone 插件拥有这些后缀，或用 ACL 切断）缓解，不实现名字黑名单。

## 8. 测试

- **假实现单测**：引入 `trait RecursiveLookup`（生产实现包 `Recursor`，测试用脚本化假实现；trait 需同时抽象"重建"，否则 `clear all` 的代际无法在假实现上模拟）。覆盖：
  - 错误映射表逐项：`Negative`（`NXDOMAIN` / `NODATA`、SOA 钳制）、`Net`（上游 `REFUSED` / `SERVFAIL`）、`ForwardNS`、超时 / 递归上限 / 查询预算 / 记录上限；
  - 正答案 `AuthLookup::Response` 经 `ExternalView` 后 sections 正确；**空 answers 的 `Ok` 不被当成正答案**（落到 `NameExists`）；
  - 响应问题段与请求大小写一致（0x20 开启时），答案记录的大小写不影响；
  - SOA 钳制到 `max_ttl`；
  - 并发上限：占满令牌后立即 `SERVFAIL`，释放后恢复；
  - 探测状态机：失败退避、恢复、错误变化；
  - `clear all` 后实例代际变化且 `primed` 重置；`clear names` no-op；`flushes_by_name` 上报正确。
- 配置：kind/字段校验、`roots` 必填、跨 kind 字段拒绝、`cache_size > 0`、`max_inflight_lookups > 0`、`worker_threads > 0`、`zones` 的 root/重复规则、feature 未编入时的启动错误、`case_randomization` 默认 true。
- 执行器：resolve 确实跑在指定 handle 上（用 `Handle::current()` 或线程名断言），**探测与 `flush_cache refresh` 两条路径都要断言**；`JoinError` 映射 `SERVFAIL`；独立池 Drop/关闭走 `shutdown_background` 不在 async 上下文 panic；未配置 `worker_threads` 时是 DNS runtime。
- roots 解析：合法 IANA 样例（小 fixture）、空文件、坏记录、无 A/AAAA（必须返回启动错误，而不是落到 hickory 的 `assert!` panic）。
- 网络 e2e：`#[ignore]`，真实根环境下解析一个已知名字，验证 AA/RA、TTL 与 RCODE；无网 CI 不跑。
- 不做本地根层级：hickory 的 roots 只接受 IP、端口固定 53，测试需要特权端口，CI 不采用（如未来需要，单独作为 sudo/容器用例）。
- 构建 gate：`cargo build --features recursor`、`cargo clippy --all-features --all-targets -- -D warnings`、`cargo fmt --all -- --check`。
- XDP（可选，root/lo）：递归答案被 `XdpCacheMiddleware` 写入后，第二次同形查询由内核命中，RRL 不计费。

## 9. 文档

- `docs/resolvers.md`：已完成；实现时补充异步探测/`readyz`、并发上限与溢出语义、`worker_threads` 的两种执行模式、`deny_server` 的兼容性限制、官方镜像已编入 feature，然后移除 "Status: planned"。同时修正三处 `cache_size` 的默认值注释（`native`/`forward`/`recursive` 都是 65536，不是 4096）。
- `docs/configuration.md`：补字段表（含 `max_inflight_lookups` 与 `worker_threads` 的 recursive 语义）、校验规则、`flush_cache` 的 recursive 例外、6.7 的不可配边界、`/readyz` 的 recursive 块。
- `docs/observability.md`：`dns.recursive` span、recursive 指标标签、独立池的 `tokio.runtime.*` 注册、readyz/get_runtime_status 状态块。
- `README.md` 文档索引：已加入。
- `config/doggy-dns.toml`：已加注释块（`cache_size` 的默认值注释同步改为 65536）；实现后保持注释状态（示例默认仍演示 native/forward）或改为 `enabled = false` 的活动条目，二选一在实现 PR 决定。
- `AGENTS.md`：实现后在 Behavior Contract 增加 recursive 段（Admission、缓存/flush、DO、XDP、RRL）。

## 10. 风险与开放问题

- **上游成熟度**：hickory 的 `recursor` 是较新、feature-gated 的路径；API 变化风险由默认不编入 + 适配层隔离。
- **并发上限调优**：默认 1024 与"溢出立即 SERVFAIL"是按保护优先选的；若实测误杀明显，再评估带 deadline 的排队语义。
- **整体 deadline（已定）**：常量 20s，`tokio::time::timeout_at` 包住 resolve，超时按 provisional `SERVFAIL`、permit 释放（6.3）。理由：6.7 的上界是 200 次上游查询 × 5s 超时 × 2 次重试，信号量只限并发不限时长；不设 deadline 时慢递归会长期占用 permit，1024 个占满后全部 `SERVFAIL`。20s 覆盖正常最长 CNAME/委派链，又把单个 permit 的占用上界钉死。
- **runtime 绑定回归**：`flush_cache refresh` 与探测若绕过 6.3 的 handle，会在单线程的 management runtime 上跑递归并跨 runtime 复用连接；测试必须覆盖这两条路径（见 §8）。
- **独立池生命周期**：用 `Runtime::shutdown_background()` 规避在 async 上下文 drop runtime 的 panic；退出时在途递归会被取消。
- **线程成本**：每个启用独立池的 recursive 插件常驻 N 个线程（空闲亦然）；不配置则不产生。`cpu_affinity` 暂不覆盖该池。
- **指标标签**：多个 recursive 插件共用固定 `recursive` runtime 标签，`tokio.runtime.*` 按标签聚合而非按插件区分；需要区分时再扩展注册 API 为动态标签。
- **镜像体积与休眠代码**：官方镜像编入 feature 后，所有镜像都带 recursor 代码与 `lru-cache` 依赖（约数百 KB 级别），换取开箱即用。
- **探测退避**：1s 起步、60s 上限是常量；若根不可达很长时间，重试日志只在状态迁移时输出，避免刷屏。探测只提供就绪信号，不缩短首次解析延迟（见 6.5）。
- **root hints 分发**：默认路径是否存在取决于镜像；容器部署需要 `dns-root-data` 或挂载。实现时在文档给出两种方式。
- **内存**：131072 条完整报文可能到百 MB 量级，`clear all` 期间峰值翻倍；文档要求与容器限额一起规划。
- **refresh 粒度**：name-scoped refresh 对递归不保证新鲜，已在文档写明；若运维反馈强烈，再评估上游 `clear_query` API。
- **上游 purge API**：若上游提供 `Recursor::clear_cache()`，可替换 `ArcSwap` 重建；name-scoped purge 仍需要额外接口。
- **内网名泄漏**：已接受为与 `forward` 同类的既有隐私面；若后续成为硬需求，再评估"不做递归的后缀列表"。
- **私网权威兼容性**：`deny_server` 钉死意味着此类分区不能递归；需要时用 zone 插件或 `forward`，文档写明替代方案。
- **固定项是否后续开放**：`deny_answers`/`allow_answers`（rebinding 防护）、`qname_minimization` 可能是下一轮需求，先不扩配置面。
