# XDP 缓存清理与 MCP 运维接口设计

日期：2026-12-01
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）

## 1. 目标

- 控制面新增 MCP 工具 `flush_cache`：按域名列表清理响应缓存，或全量清理。
- 按名清理接受记录类型列表 `record_types`，默认 `["A","AAAA"]`（CNAME 最终解析为地址族；TXT/MX 极少变动，均按需显式传入）；XDP 与 resolver 两层都按该集合过滤。
- 两种策略：
  - `clear`（默认）：只清理。按名与类型清 XDP 条目，并把 forward/native resolver 对应 (名字, 类型) 查询从 hickory 缓存中清除；全量清空 XDP 与 resolver 缓存。
  - `refresh`：先清 resolver 对应 (名字, 类型)，再在进程内对每个 (名字, 类型) 发起解析，经既有 middleware 把新响应写入并覆盖 XDP 条目。
- 沿用控制面的既有模式：trait 定义在 `doggy-dns-control`，binary 侧适配，control 不依赖 `doggy-dns-xdp`。
- 不新增配置项；不改 BPF ABI、内核程序、缓存写路径与 TTL 语义。

## 2. 非目标

- 不清 Nacos SDK 的命名缓存：它是服务发现数据而非响应缓存，SDK 也没有按服务删除的 API。
- 不做"全量 refresh"：XDP key 只存名字哈希，hickory 缓存不可枚举，全量刷新没有名字来源。
- 不新增指标；不改变 LRU 容量、过期判定和 rotation 语义。
- 不在 `record_types` 内的记录类型不被按名清除，依赖 TTL 到期（需要全类型时可以显式传入或全量清理）。

## 3. 现状与证据

三类缓存，只有前两类可清理：

| 缓存 | 归属 | 现状 |
|------|------|------|
| XDP 内核 LRU 响应缓存 | 本项目 | 65536 条上限；key = `CacheKey { name_hash: u64, qtype_class: u32 }`（`xdp/doggy-dns-xdp-abi/src/lib.rs:37-54`）；value 528B，含绝对过期时间 `expires_at`；内核只读，写入只发生在用户态 middleware |
| forward/native 的 hickory resolver 缓存 | 本项目进程 | 每个 authority 一个 `Resolver`，`cache_size` 来自配置（forward 默认 4096，native 从配置传入）；hickory-resolver 0.26.4 公开 `clear_cache()` 与 `clear_lookup_cache(name, record_type)` |
| Nacos 命名缓存 | nacos-sdk | SDK 持有，不可按服务清除，不在本设计范围 |

已核对的实现事实：

- `DnsCacheMap` 只暴露 `insert/get/try_clone/max_entries/shape`，没有遍历或删除（`crates/doggy-dns-xdp/src/cache/bpf_map.rs:17-77`）。aya 0.16 的 `HashMap::keys(&self)` 与 `remove(&mut self, key)` 可用。
- 名字哈希是小写 wire 形式的 FNV-1a 64 位，`make_cache_key` 在 `crates/doggy-dns-xdp/src/cache.rs:38-80`；qclass 在低 16 位、qtype 在高 16 位。缓存条目按 (name, qtype, qclass) 一条，全局共享，不含客户端信息。
- 内核命中直接回包，用户态不会看到（`xdp/doggy-dns-xdp-ebpf/src/main.rs:185-201`）；因此只清 hickory 而不动 XDP，旧包仍会继续被命中直到条目过期。
- 用户态只在 `NoError`/`NXDomain` 且响应字节存在时写 XDP 缓存（`crates/doggy-dns-xdp/src/middleware/xdp_cache.rs:69-80`），TTL 取 `min_answer_ttl` 或 `negative_ttl`。
- hickory `clear_lookup_cache` 对非 FQDN 名字走 `build_names` 的 search-list 路径（hickory-resolver 0.26.4 `src/resolver.rs:257-305`），可能生成与缓存键（wire 查询必为 FQDN）不等的名字，导致清不到。
- 控制面：`rmcp` 3.12，`#[tool_router]` 声明工具，`/mcp` 有 bearer 守卫；`LogLevelAdmin` 是 trait + binary 适配的现成先例（`crates/doggy-dns-control/src/log_control.rs:13-22`、`src/control_plane.rs:76-97`）。`McpState` 在 `crates/doggy-dns-control/src/state.rs:21` 持有控制句柄，由 `build_state` 注入。
- XDP 初始化在控制面启动之前完成（`src/main.rs:153` 对比 `:199`），middleware 通过 `mgr.take_cache()` 拿走唯一句柄（`src/xdp/linux.rs:38-40`）；`DnsCacheMap::try_clone` 已用于每线程写句柄，证明 fd dup 共享可行。
- 进程内解析可行：`Request::from_bytes`/`from_message`（hickory-server 0.26.4 `server/request_handler.rs:41-66`）；`DoggyDnsHandler::handle_request::<_, TokioTime>`（`crates/doggy-dns-core/src/handler.rs:345-350`）；`finish()` 在 `handle_request` 返回前执行 middleware 的 `after_request`（`handler.rs:472`），即返回时 XDP 条目已写入；`ResponseInfo` 解引用到 `Metadata`（`server/request_handler.rs:153-181`），其中 `response_code` 是公开字段。
- `ResponseHandler` 要求 `Clone + Send + Sync + Unpin + 'static`；其 `send_response` 收到 `MessageResponse`，可读 `metadata()` 拿 rcode，但 answer 迭代器与 counts 都不公开。sink 用 `destructive_emit` 序列化一次，从返回的 `ResponseInfo` 取真实 counts、从 wire 形式重解析 `Message` 取 answer 记录；refresh 是管理路径，这次额外序列化不在查询热路径上。

## 4. 设计

### 4.1 分层与依赖方向

```text
MCP tool flush_cache                (doggy-dns-control)
  └─ async trait CacheAdmin         (control；不依赖 xdp)
       └─ CacheAdminImpl            (binary src/control_plane.rs)
            ├─ xdp::CachePurge seam (binary src/control_plane.rs；linux 实现 / stub 返回 None)
            ├─ (String, Arc<dyn plugin::CachePurge>)   (forward/native)
            └─ Arc<DoggyDnsHandler>  (refresh 用；names 已解析为 Name)
```

XDP 句柄：`xdp::init` 在 `take_cache()` 后 `try_clone()` 一份存入 `Xdp`，经 `Xdp::take_cache_purge()` 交给适配器；clone 失败只记 `warn`，工具退化为没有 XDP 层。

### 4.2 control crate

新增 `crates/doggy-dns-control/src/cache_control.rs`：

```rust
#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum FlushStrategy {
    #[default]
    Clear,
    Refresh,
}

pub struct AnswerRecord {
    pub name: String,        // owner，FQDN
    pub record_type: String,
    pub ttl: u32,
    pub data: String,        // RDATA 文本形式
}

pub struct RefreshedName {
    pub name: String,
    pub record_type: String,
    pub status: String,      // NOERROR / NODATA / NXDOMAIN / SERVFAIL / 其它 RFC 助记符
    pub answers: u16,
    pub records: Vec<AnswerRecord>,
}

pub struct CacheFlushOutcome {
    pub strategy: FlushStrategy,
    pub record_types: Vec<String>,          // 本次生效的类型集合（all 模式为空）
    pub xdp_entries_removed: Option<u64>,   // 仅 clear 且 XDP 启用
    pub resolvers_flushed: Vec<String>,     // 如 "native"、"forward[8.8.8.8:53]"
    pub refreshed: Vec<RefreshedName>,      // 仅 refresh
}

pub enum CacheAdminError {
    Invalid(String),   // 映射为 MCP invalid_params
    Internal(String),  // 映射为 MCP internal_error
}

#[async_trait]
pub trait CacheAdmin: Send + Sync {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError>;
    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
    ) -> Result<CacheFlushOutcome, CacheAdminError>;
}
```

`record_types` 以字符串跨层传递，由 binary 适配器解析为 `hickory_proto::rr::RecordType`（`FromStr` 已实现），control crate 保持不依赖 hickory。默认集合 `DEFAULT_FLUSH_RECORD_TYPES = ["A", "AAAA"]` 定义在 control crate。

`McpState` 增加 `cache_control: Arc<dyn CacheAdmin>`，`from_parts` 与 `build_state` 增加参数（`from_parts` 已有 `#[allow(clippy::too_many_arguments)]`）。`CacheFlushOutcome` / `RefreshedName` / `FlushStrategy` 需要 `Serialize`（`FlushStrategy` 同时 `Deserialize`/`JsonSchema`）；control crate 新增 `async-trait` 依赖（workspace 已声明）。

工具：

```rust
pub struct FlushCacheArgs {
    pub names: Option<Vec<String>>,          // 与 all 互斥
    #[serde(default)]
    pub all: bool,
    pub record_types: Option<Vec<String>>,   // 缺省用 DEFAULT_FLUSH_RECORD_TYPES；仅按名时可用
    #[serde(default)]
    pub strategy: FlushStrategy,             // 默认 clear
}
```

与 `LogLevelArgs` 一样置于 `mod args`（`schemars::JsonSchema` 派生）；`refreshed[].record_type` 与响应的 `record_types` 使用 `RecordType` 的规范字符串。

校验顺序（全部在 `invalid_params` 返回，且不执行任何清理）：

1. `names` 与 `all` 同时给出或都不给；
2. `names` 为空数组；
3. `strategy == Refresh && all`（全量刷新无名字来源）；
4. `record_types` 与 `all` 同时给出（全量清理不接受类型过滤）；
5. `record_types` 为空数组；
6. 任一名字（由适配器解析 `Name`）或类型字符串（`RecordType::from_str`）非法；
7. `refresh` 的（去重后名字数 × 类型数）超过 1024（适配器返回 `Invalid`）。

annotations：`read_only_hint = false, destructive_hint = false, idempotent_hint = true, open_world_hint = false`。清理可回填，不属于破坏性操作。

响应示例：

```json
// clear + names，XDP 启用
{"strategy":"clear","record_types":["A","AAAA"],"xdp":{"entries_removed":12},"resolvers":["native","forward[8.8.8.8:53]"],"refreshed":[]}

// clear + all，XDP 未启用
{"strategy":"clear","record_types":[],"xdp":null,"resolvers":["native"],"refreshed":[]}

// refresh + names
{"strategy":"refresh","record_types":["A","AAAA"],"xdp":null,"resolvers":["native"],"refreshed":[{"name":"a.example.com.","record_type":"A","status":"NOERROR","answers":1,"records":[{"name":"a.example.com.","record_type":"A","ttl":30,"data":"192.0.2.7"}]},{"name":"a.example.com.","record_type":"AAAA","status":"NODATA","answers":0,"records":[]}]}
```

`xdp` 为 `null` 表示本次没有发生 XDP 删除（未启用，或 refresh 策略不做删除）。

无任何可清层（XDP 未启用且没有 forward/native 插件）时返回 `internal_error`，与 `set_log_level` 的"无日志输出"错误对齐。

### 4.3 XDP 层

`crates/doggy-dns-xdp`：

- 从 `make_cache_key` 抽出 `pub fn name_hash(name: &Name) -> u64`，两者共用同一段小写 wire 编码与 FNV 逻辑。
- `DnsCacheMap::purge(&mut self, filter: Option<&PurgeFilter>) -> Result<u64>`，其中
  `PurgeFilter { name_hashes: HashSet<u64>, qtypes: HashSet<u16> }`：
  - 先用 `keys()` 收集全部 key（迭代错误上抛）；
  - `None` 删除全部；`Some` 时删除 `name_hash` ∈ 集合且 `qtype_class >> 16` ∈ qtypes 的条目（qclass 不参与过滤）；
  - 逐条 `remove`；并发 LRU 淘汰导致的 NotFound 容忍并计入未删，其他错误上抛；
  - 返回实际删除条数。
- 删除是 best-effort：遍历期间 DNS worker 仍在写入，残留条目再调一次即可收敛。
- 按名匹配只用哈希，不解析 value 中的 question。65k 条目下 FNV64 碰撞概率约 3.6×10⁻¹⁵，为它解析每条 512B 响应不划算；文档注明此语义。

### 4.4 resolver 层

`crates/doggy-dns-plugin` 新增：

```rust
pub trait CachePurge: Send + Sync {
    fn clear_all(&self);
    fn clear_name(&self, name: &Name, record_types: &[RecordType]);
}
```

- `ForwardAuthority` / `NativeAuthority` 实现：`resolver.clear_cache()`；按 `record_types` 对每个类型调用 `clear_lookup_cache(name, record_type)`。
- 名字入参必须已规范化为 FQDN（`set_fqdn(true)`），由 binary 适配器统一完成，避免 `build_names` search-list 路径清不到 FQDN 键。
- 本项目的解析入口固定 IN 类（`Query::query`），类型集合即可覆盖该名字的缓存键；`record_types` 之外的条目依赖 TTL。
- `NacosAuthority` 不实现（没有响应缓存）。
- `plugins.rs` 的返回值从二元组改为 `AuthorityBuild { watchers, chain, purge }`，`purge` 为 `Vec<(String, Arc<dyn CachePurge>)>`，标签沿用现有插件名。

### 4.5 binary 装配

- binary 没有共享的 `src/xdp/mod.rs`（`main.rs` 用 `#[path]` 直选 `linux.rs`/`stub.rs`），seam trait 定义在 `src/control_plane.rs`：
  ```rust
  pub trait CachePurge: Send + Sync {
      fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String>;
      fn purge_all(&self) -> Result<u64, String>;
  }
  ```
  `linux.rs` 用 `Mutex<DnsCacheMap>`（`std::sync::Mutex`，锁内无 await）实现，按名时先算 `name_hash` 集合；`stub.rs` 返回 `None`。
- `Xdp` 结构增加 purge 句柄字段与 `take_cache_purge(&mut self) -> Option<Arc<dyn CachePurge>>`。
- `src/control_plane.rs` 增加适配器：
  ```rust
  struct Caches {
      xdp: Option<Arc<dyn xdp::CachePurge>>,
      resolvers: Vec<(String, Arc<dyn plugin::CachePurge>)>,
      handler: Arc<DoggyDnsHandler>,
  }
  ```
  实现 `CacheAdmin`：先把全部名字解析为 FQDN `Name`、把全部类型字符串解析为 `RecordType`（任一失败 → `Invalid`，不执行任何清理）、去重保序，按策略执行（见 4.6），逐层收集错误、全部层都尝试后聚合返回。
- `src/main.rs`：在 `dns::start_server` 前 clone `Arc<DoggyDnsHandler>`；`start_control_plane` 增加 `Arc<dyn CacheAdmin>` 参数。

### 4.6 策略流程

`clear`（先 resolver，后 XDP）：

1. resolver 层：逐 authority `clear_name(name, record_types)`；全量时 `clear_all()`；
2. XDP 层：按名时 `purge_names(names, record_types)`，全量时 `purge_all()`；
3. 返回计数与清过的 resolver 标签。

顺序原因：两步之间的窗口里 XDP 命中仍返回旧包（有界），而 XDP miss 会回用户态解析；若 hickory 还留着旧缓存，会把旧数据重新写回 XDP，purge 还可能删掉或与新写入交错。先清 resolver 后，窗口内的 miss 只会拿到新解析结果，随后被清掉的也只会是新鲜条目，代价是多一次回填。

`refresh`（仅按名）：

1. 对去重后的每个名字，resolver 层 `clear_name(name, record_types)`；**不删除** XDP 条目；
2. 对每个 (名字, 类型) 构造查询：`Message::new()` + `set_message_type(Query)` + `set_op_code(OpCode::Query)` + `set_recursion_desired(true)` + `add_query(Query::query(name, rtype))`，编码后 `Request::from_bytes(bytes, 127.0.0.1:0, Protocol::Udp)`；
3. 在管理运行时上 `handler.handle_request::<_, TokioTime>(&request, sink)` 直接 await。sink 为 `CapturingSink`（`Arc<Mutex<Option<Resolution>>>` + `Clone`），在 `send_response` 中 `destructive_emit` 序列化响应、返回真实 `ResponseInfo`，并从 wire 形式重解析出 rcode 与 answer 记录存入 `Resolution`；
4. 从 `Resolution` 派生 `status`（NOERROR 且 answers 为空 → `NODATA`，否则用 `response_code_name` 的 RFC 助记符）、`answers` 计数与 `records` 文本明细写入 `refreshed`。

默认类型集合为 `A/AAAA` 两个（CNAME 最终解析为地址族；TXT/MX 极少变动，按需显式传入），全量清理则本来就不分类型。对 Nacos 名字刷新非 A/AAAA 类型会得到 NODATA，由 middleware 按负缓存规则写入，与未刷新时的行为一致。

选择不先删 XDP 条目：成功解析即被 `insert`（BPF_ANY）覆盖；上游失败（SERVFAIL）时旧条目保留到 TTL 过期，可用性优先，结果在响应的 `status`/`answers`/`records` 中可见。若后续要求"失败即失效"，改成先删再解析即可。

可接受副作用：refresh 查询经过 logging/metrics middleware，计入指标并推进 rotation 游标；命中 Nacos 时不产生上游查询，只刷新 XDP 条目的过期时间。

### 4.7 运行与并发

- 控制面在管理 current_thread runtime 上运行；refresh 直接在该 runtime 上 await，协作调度不会硬阻塞 `/healthz`。
- 名字与类型先去重（保序）；refresh 并发度 = 名字数 × 类型数，上限 1024 对（去重后），超出返回 `invalid_params`。上限存在是因为 `[control].token` 可选，无鉴权的控制面不能给可达调用方提供无界的任务与上游放大器。
- 全量 clear 在管理线程同步执行，最多约 65k 次 syscall，数量级几十毫秒。
- 不碰 AnswerRotation 游标；XDP 命中路径与缓存填充路径不变。

## 5. 语义与边界

| 操作 | XDP | forward/native resolver |
|------|-----|--------------------------|
| clear + names | 删该名 × `record_types` | 清 (名字 × `record_types`) |
| clear + all | 全删（best-effort） | `clear_cache()` 全清 |
| refresh + names | 成功即覆盖（名字 × 类型）；失败保留旧条目 | 先清 (名字 × 类型)，再逐个重新解析 |
| refresh + all | 拒绝（invalid_params） | 拒绝 |

- `record_types` 之外的记录类型不被按名清除，依赖 TTL 到期；需要时显式传入或全量清理。
- `record_types` 与 `all` 互斥：全量清理不接受类型过滤。
- 清理只影响后续查询，不主动回填（refresh 例外，且回填来自真实解析）。
- clear 与 refresh 都先清 resolver 再动 XDP：消除"旧 hickory 缓存回填 XDP"的竞态窗口。
- Nacos 命名缓存与 SDK 订阅状态不受影响。

## 6. 错误处理

- 参数与名字格式错误 → MCP `invalid_params`，且不产生部分清理。
- 无任何可清缓存层 → MCP `internal_error`。
- 层内失败（map syscall、resolver 清理异常）：其余层照常执行，错误串接后返回 `internal_error`；成功的层仍已生效。
- 单个名字 refresh 解析失败（SERVFAIL）不是工具错误，作为该 (名字, 类型) 的 `status`/`answers`/`records` 回报。

## 7. 测试

- control 单测（mock `CacheAdmin`）：`names`/`all` 互斥、空名单、`all + refresh`、`all + record_types`、空类型列表、默认类型集合、默认策略为 clear、非法名字/非法类型映射 `invalid_params`、无缓存层映射 `internal_error`、两种策略的路由与响应 shape（对照现有 `tests/tools_test.rs` 与 `tests/response_shape_test.rs` 风格）。
- xdp：
  - `name_hash` 与 `make_cache_key` 一致性（大小写、尾点、根名）；
  - 纯选择逻辑（key 列表 + 名字哈希集 + 类型集 → 待删集合）跨平台单测，覆盖"同名不同类型只删指定类型"；
  - 真实 LRU map 上的 `purge`（按名+类型、全删、重复删容忍 NotFound）在 Linux 且能创建 map 时运行，无法创建时打印原因并跳过，模式同 `benches/cache_write_bench.rs`。
- plugin：本地 mock upstream（`doggy-dns-testutil` 的 wire builder）验证 `clear_name` 后下一次对应类型解析确实重新请求上游，且未指定类型仍走缓存。
- binary 集成：refresh 路径用 loopback mock upstream 验证"解析发生、`status`/`answers`/`records` 正确、XDP 条目被覆盖"；XDP 覆盖断言放在 Linux 特权测试桶，非特权环境跳过。
- 新测试先做变异验证（去掉删除/覆盖逻辑必须变红）。
- 构建矩阵：默认构建与 `--features xdp` 均需编译通过、clippy `-D warnings` 干净。

## 8. 文档

- `docs/configuration.md`：控制面工具清单增加 `flush_cache` 与参数/策略语义。
- `crates/doggy-dns-control/README.md`：更新"no tools ... clear caches"的过时断言，补充工具与响应示例。
- `docs/xdp.md`：运维入口（可经控制面清理）、按名基于哈希、LRU best-effort、refresh 语义。
- `README.md` 控制面段落如列出工具，一并补上。
- `AGENTS.md` 只在契约变化影响其描述时同步（新增 MCP 工具、clean 语义），不新增无关内容。

## 9. 风险与缓解

| 风险 | 缓解 |
|------|------|
| FNV64 碰撞误删无关条目 | 概率约 3.6×10⁻¹⁵（65k 条目）；文档注明；被误删条目由后续查询自然回填 |
| refresh 对上游产生突发流量 | 每次调用上限 1024 个（名字 × 类型）解析，超出拒绝；失败保留旧条目不影响可用性 |
| 默认类型集合之外的缓存条目未清理 | 文档注明：显式传 `record_types` 或全量清理；默认集合覆盖最常用类型 |
| 全量 clear 在管理线程耗时 | 最坏 ~65k 次 syscall（几十 ms）；协作调度下健康检查仍可服务 |
| 非 Linux / 无 xdp feature 构建 | seam trait 由 stub 返回 None；control crate 不依赖 xdp；两种构建列入 CI 矩阵 |
| 旧 resolver 缓存回填 XDP | 两层都按"先 resolver、后 XDP"顺序执行；refresh 先清 resolver 再解析 |