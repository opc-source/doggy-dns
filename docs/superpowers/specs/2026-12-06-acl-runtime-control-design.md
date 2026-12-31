# 运行时 ACL 与 MCP 控制

日期：2026-12-06
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）

## 1. 目标

为 DNS 监听器增加一层访问控制策略，在 `early_refusal` 之前于用户态生效；并允许通过控制面 MCP 在运行时整体替换，`reset` 恢复到启动时的策略。

策略采用 BIND 风格：`allow`、`deny`、`default`。匹配顺序为 `deny` → `allow` → `default`。拒绝动作二选一：`refuse` 返回 `REFUSED`，`drop` 直接不回包。

## 2. 非目标

- RRL（响应速率限制）。ACL 决定“谁能进入用户态”，RRL 是另一个后续特性。
- 按 zone、协议或 plugin 的 ACL。策略是监听器级的，覆盖 UDP、TCP、DoT、DoH。
- `allow-query` 与 `allow-recursion` 分离。公共权威实例和内部递归代理仍分实例/端口部署。
- 内核态执行。XDP 命中绕过 ACL 是设计选择，见 §6。
- 控制面本身。`/mcp`、`/healthz`、`/readyz` 保持各自的 token/探针语义，ACL 只过滤 DNS 请求。
- 持久化。运行时策略只存在于进程内，不修改 TOML；`reset` 回到启动策略。
- ACL 计数的 OTLP 指标。计数先通过 `get_runtime_status` 暴露，导出到 OTel 是后续改动。

## 3. 决策

- 配置放在新的顶层 `[acl]`，默认关闭。
- `AclConfig` 是 TOML/wire 形态（字符串）；`CompiledAcl` 是解析后的匹配形态（CIDR）。两者都放在 `doggy-dns-basic`，启动校验和 core 运行时共用一套解析。
- 运行时状态放在 `doggy-dns-core::security::Acl`。handler 持 `Arc<Acl>`，在 `handle_request` 顶部、`early_refusal` 之前检查。
- `doggy-dns-control` 定义 `AclAdmin` trait 和 JSON wire 类型；binary 实现适配器，模式与 `LogLevelAdmin` 一致。
- MCP 工具为 `set_acl`：`policy`（整体替换）和 `reset: true` 二选一。替换是原子的，下一条请求立即生效。
- 生效策略通过 `get_runtime_status` 的 `acl` 块暴露；不放进 `/readyz`（该端点未认证）。
- 运行时读取用 `ArcSwap`，不用 `RwLock`。`arc-swap` 已在 `Cargo.lock`，给 `doggy-dns-core` 增加 direct dependency。
- `AtomicBool` 门控让关闭路径只做一次 relaxed load，不读 `ArcSwap`。

## 4. 配置

```toml
[acl]
enabled = false          # 默认；false 时策略表不生效
default = "deny"         # allow | deny
allow = ["10.0.0.0/8", "192.168.0.0/16", "2001:db8::/32"]
deny = []
action = "refuse"        # refuse | drop
```

默认值：`enabled = false`、`default = "deny"`、`allow = []`、`deny = []`、`action = "refuse"`。当 `enabled = true` 且两个列表都为空时，全部请求由 `default` 决定：`default = "deny"` 是 deny-all 的 kill switch，`default = "allow"` 是 allow-all 的空操作。

CIDR 语法：IPv4/IPv6 的 `address/prefix`。裸地址按 `/32` 或 `/128` 处理；hostname、zone index 和越界前缀在启动时拒绝。`allow` 与 `deny` 可以重叠，重叠时 `deny` 优先。

## 5. 架构

### 5.1 `doggy-dns-basic`

新增 `src/acl.rs`：

- `AclConfig`：`enabled`、`default`、`allow`、`deny`、`action`；派生
  `Clone`、`Debug`、`Deserialize`、`Serialize`、`PartialEq`、`Eq`。
- `AclDefault`：`Allow | Deny`；`AclAction`：`Refuse | Drop`。
- `Cidr`：解析后的前缀，提供 `contains(IpAddr)`。
- `CompiledAcl`：`enabled`、`default`、`allow: Vec<Cidr>`、`deny: Vec<Cidr>`、
  `action`；`decide(IpAddr) -> AclDecision`，其中 `AclDecision` 为
  `Allow | Refuse | Drop`，按 `deny` → `allow` → `default` 顺序得出。
- `AclConfig::compile() -> Result<CompiledAcl, String>`；`validate_config` 和
  运行时构建共用这一套解析。

`DoggyDnsConfig` 增加 `#[serde(default)] pub acl: AclConfig`。
`validate_config` 调用 `compile()`，拒绝非法 CIDR 和 action。

### 5.2 `doggy-dns-core`

新增 `src/security/mod.rs` 和 `src/security/acl.rs`：

- `Acl { startup: AclConfig, enabled: AtomicBool, effective: ArcSwap<Effective>,
  denied: AtomicU64, dropped: AtomicU64 }`。
- `Effective { config: AclConfig, compiled: CompiledAcl }`。
- `Acl::new(config: AclConfig) -> Result<Arc<Self>, String>`。
- `check(ip: IpAddr) -> Decision`，`Decision = Allow | Refuse | Drop`。
  `enabled` 用 `Relaxed` 读取；为 true 时再取一次 `ArcSwap` 快照并匹配。
- `set(config: AclConfig) -> Result<AclConfig, String>`：校验、编译、替换快照，
  并更新开关。`reset() -> AclConfig` 重新编译启动策略并换回。
- `status() -> AclStatus { config, denied, dropped }`；计数是进程内累计，
  `set`/`reset` 不清零。
- `set`/`reset` 是原子的：并发请求只会看到旧快照或新快照，不会看到半套策略。

`DoggyDnsHandler::new` 多接收一个 `Arc<Acl>` 并保存。
`handle_request` 在 `early_refusal` 之前检查：

```text
let decision = self.acl.check(request.src().ip());
match decision {
    Allow  => 继续走 early_refusal / middleware / authority chain,
    Refuse => 返回 REFUSED（AA=0/RA=0），denied 计数 +1，结束,
    Drop   => 不回包，dropped 计数 +1，返回合成的 ResponseInfo,
}
```

检查位于 `QUERY` 门控之前，所以覆盖所有协议和 opcode。被拒/丢弃的请求不会
运行 middleware，因此也不会触发 `after_request`；ACL 计数就是结果记录。

### 5.3 语义

- 匹配顺序：`deny` → `allow` → `default`。列表无序；重叠时 `deny` 优先。
- 客户端地址先归一：IPv4-mapped IPv6 按 IPv4 匹配。IPv4 规则不匹配原生 IPv6
  客户端，反之亦然。
- `refuse` 返回 `REFUSED`，`AA=0`/`RA=0`。新增专用的
  `ResponseClass::Refused`，不复用 `Referral`，让线上标志保持明确。
- `drop` 不回包。TCP/DoT 连接会悬空等待；DoH 的 HTTP 请求会超时。
- ACL 在 hickory 解析之后检查，所以被拒请求仍要付 socket 读和解析成本；
  包级洪泛仍靠网络层 ACL 或后续 RRL。
- ACL 匹配源 IP。UDP 源地址可伪造，所以这是准入控制，不是认证；反射/放大
  仍属于 RRL 或网络层的职责。
- 关闭时：一次 relaxed atomic load，无分配，无 CIDR 扫描。
- 开启时：一次 `ArcSwap` load 加一次线性扫描，按前缀长度排序。列表预期很小；
  trie 是后续优化。

## 6. XDP 交互

- 不增加 `[xdp]` × ACL 的校验规则，运行时也不禁止在 XDP attached 时启用 ACL。
- XDP 命中由内核直接回放，永远不进用户态，因此绕过 ACL。接受这个行为：XDP
  是快路径，ACL 保护的是用户态进程及其 Nacos/SQL 后端，而不是每次缓存回放。
- 缓存过的名字仍可被任意客户端查询。需要内核级过滤的运维要么等 §13 的
  follow-up，要么用网络 ACL。
- ACL 计数只统计用户态，不含 XDP 命中。
- NOTIFY/UPDATE、非 `QUERY` opcode 和 EDNS 查询不会被 XDP 缓存，会进入用户态
  并受 ACL 约束。
- Follow-up（已记录，不在本次范围）：把 ACL 策略写进 XDP/eBPF（按 CIDR 的
  LPM trie 加 default action），`set_acl` 时通过 BPF map 更新。用户态策略仍是
  唯一事实源。

## 7. 控制面 MCP

新增 `crates/doggy-dns-control/src/acl_control.rs`：

```rust
pub struct AclPolicy {
    pub enabled: bool,
    pub default: AclDefault,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub action: AclAction,
}

pub struct AclState {
    pub policy: AclPolicy,
    pub denied: u64,
    pub dropped: u64,
}

pub trait AclAdmin: Send + Sync {
    fn current(&self) -> AclState;
    fn set(&self, policy: AclPolicy) -> Result<AclState, String>;
    fn reset(&self) -> Result<AclState, String>;
}
```

`AclDefault` 和 `AclAction` 是控制面的 wire enum（派生 `JsonSchema`）；binary
适配器负责映射到 `doggy_dns_basic` 的 enum。只想加一条规则的调用方先从
`get_runtime_status` 读当前策略，改完再整体传回。

`McpState` 增加 `acl_control: Arc<dyn AclAdmin>`；`build_state` 和
`McpState::from_parts` 多一个参数。

### `set_acl`

- 参数：`policy`（整体替换）和 `reset: true` 二选一。两个都传或都不传都是
  `invalid_params`。
- `policy` 的字段和默认值与 `[acl]` 相同；它原子地替换整个策略，没有
  add/remove 操作。
- `reset` 恢复启动时加载的策略（包括启动时就是 `enabled = false` 的情况）。
- 输出：生效的 `AclState`（`policy`、`denied`、`dropped`）。
- 非法 CIDR、非法 enum 或编译错误返回 `invalid_params`，当前策略保持不变；
  `reset` 失败返回 `internal_error`，对已通过启动校验的策略不应发生。
- 注解：`read_only_hint = false`、`destructive_hint = false`、
  `idempotent_hint = true`、`open_world_hint = false`。
- 不写文件，不跨重启保留。`get_config` 仍然显示启动时的 TOML。

### `get_runtime_status`

在 MCP 输出中增加 `acl` 对象：

```json
{
  "signals": {
    "xdp": { "attached": false }
  },
  "logs": {
    "stdout": "info",
    "otlp": null
  },
  "acl": {
    "policy": {
      "enabled": true,
      "default": "deny",
      "allow": ["10.0.0.0/8"],
      "deny": [],
      "action": "refuse"
    },
    "denied": 12,
    "dropped": 0
  }
}
```

`/readyz` 调用 `LiveState::snapshot()`，保持现有形状：未认证探针不能暴露 ACL
列表。`RuntimeSnapshot` 增加 `acl: Option<AclState>`，带
`skip_serializing_if = "Option::is_none"`；只有 MCP 路径填它。

`/mcp` 的 bearer token（若配置）是唯一守卫，与 `set_log_level`、
`flush_cache` 一致；没配 token 时 `/mcp` 是开放的。

## 8. binary 接线

- `src/main.rs` 在构造 handler 之前，从 `config.acl` 构建 `Arc<Acl>`。
- `DoggyDnsHandler::new` 接收 `Arc<Acl>`；控制面拿到实现 `AclAdmin` 的适配器。
- `start_control_plane` 接收适配器并传给 `build_state`。
- 适配器负责控制面 wire 类型与 `doggy_dns_basic::AclConfig` 的双向映射。

## 9. 错误、日志与计数

- 启动：非法 CIDR 或 enum 是配置错误，启动失败。
- 运行时：同样的校验返回 `invalid_params`，当前策略保持不动。
- 策略变更在 INFO 记录 `enabled`、`default`、`action`、allow/deny 规则数和
  是否 reset；完整列表在 DEBUG。
- 被拒或丢弃的请求在 DEBUG 记录 `client`、`protocol`、`qname`、`qtype`；
  绝不每包 INFO/WARN，否则被拒客户端可以刷爆日志。
- 计数：`denied`、`dropped` 两个 `AtomicU64`，进程内累计；不做每请求的
  `allowed` 计数，避免热路径上的共享原子写。

## 10. 性能

- 关闭：一次 relaxed `AtomicBool` load，不读 `ArcSwap`，无分配。
- 开启：一次 `ArcSwap` load 加一次线性 CIDR 扫描；只持有 `Arc` 快照，无分配。
- `set`/`reset` 是 O(规则数) 编译加 O(1) 指针替换，不阻塞 DNS worker。
- `arc-swap` 已在依赖图中，给 `doggy-dns-core` 增加 direct dependency。相比
  `RwLock`，它更适合“每查询读、极少写”的策略。
- ACL 关闭时，现有 handler benchmark 必须在噪声范围内；可以另加一个 ACL 开启
  的 benchmark 臂用于观察，不作为发布门槛。

## 11. 测试

`doggy-dns-basic`：

- 配置默认值：没有 `[acl]` 时关闭；开启但列表为空可接受。
- `compile()` 接受 IPv4、IPv6、裸地址和 `/0`；拒绝 hostname、非法前缀和畸形地址。
- 匹配顺序：`deny` 压过 `allow`，`allow` 压过 `default`；允许重叠。
- IPv4-mapped IPv6 源匹配 IPv4 规则；原生 IPv6 源不匹配 IPv4 规则。

`doggy-dns-core`：

- `Acl::check` 按策略返回 allow/refuse/drop。
- `set` 改变下一次 `check`；`reset` 恢复启动策略；计数不清零。
- handler：允许的查询行为不变；被拒查询返回 `AA=0`/`RA=0` 的 `REFUSED`；
  `drop` 不发包。
- 被拒的 NOTIFY 返回 `REFUSED` 而不是 `NOTIMP`；被拒的 EDNS version 1 查询返回
  `REFUSED` 而不是 `BADVERS`（证明检查在 `early_refusal` 之前）。
- 动态 `set` 对下一条请求生效；`reset` 对下一条请求生效。
- ACL 关闭时现有 handler 路径和字节输出不变。

`doggy-dns-control`：

- `set_acl` 拒绝同时传 `policy` 和 `reset`、两者都不传，以及非法策略。
- `set_acl` 返回新状态；`reset` 返回启动策略。
- `get_runtime_status` 带 `acl` 块；`/readyz` 不带。
- 工具清单、注解和 HTTP contract 把 `set_acl` 算作 mutating tool。

每个新增的行为测试都做 red-check：例如把 ACL 判定强制改成 `Allow`，确认测试
会失败。

## 12. 文档

- `docs/configuration.md`：新增 `[acl]` 段，写清三段式顺序、CIDR 语法、默认值、
  `refuse`/`drop` 行为、XDP 绕过，以及运行时修改不落盘。
- `crates/doggy-dns-control/README.md`：`set_acl` 的输入/输出、错误情况、reset
  语义、MCP 专属的 ACL 状态，以及 `/mcp` token 的注意事项。
- `docs/architecture.md` 和 `AGENTS.md`：检查点在 `early_refusal` 之前、仅限
  用户态、XDP 命中绕过。
- `README.md`：增加一条通过 MCP 运行时管理 ACL 的特性说明。

## 13. 后续

- 把 ACL 策略写进 XDP（LPM trie + `set_acl` 时更新 BPF map）。已在项目 memory
  记录，不属于本次改动。
- RRL / 响应速率限制。
- 按 zone、协议或 allow-recursion 的策略。
- ACL 判定的 OTLP 指标。
- 运行时策略持久化或从配置文件热加载。

## 14. 验收

- `[acl]` 能加载、校验，并在所有协议上执行三段式策略。
- 检查在 `early_refusal` 之前、authority chain 之前运行。
- 允许 XDP 开启；缓存命中按文档绕过 ACL。
- `set_acl` 原子替换策略，`reset` 恢复启动策略，当前状态可从
  `get_runtime_status` 读到。
- `/readyz` 形状不变，且永不暴露 ACL 列表。
- `cargo fmt`、`cargo clippy --all-features --all-targets -- -D warnings`、
  `cargo test --workspace` 和现有 handler benchmark 通过。