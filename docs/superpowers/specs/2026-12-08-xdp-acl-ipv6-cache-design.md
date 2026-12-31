# XDP 内核 ACL 与 IPv6 缓存

日期：2026-12-08
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）
关联：`2026-12-06-acl-runtime-control-design.md`（用户态 ACL）、`docs/xdp.md`

## 1. 目标

1. 把用户态 ACL 策略镜像进 eBPF，使 UDP 查询在进入 socket 之前就被过滤：
   `drop` 在内核直接丢包，`refuse` 在内核直接回 `REFUSED`，缓存命中不再绕过 ACL。
2. `set_acl` / `reset` 在替换用户态策略的同时动态更新 BPF map，不重启、不重载程序。
3. eBPF 程序按尾调用拆成 ACL 阶段和缓存阶段，使两个阶段各自拥有 1,000,000 条
   processed-instruction 的 verifier 预算（现有回放路径已接近上限）。
4. XDP 缓存程序支持 IPv6 UDP 查询：与 IPv4 共用同一份缓存条目，回放时重写
   IPv6 头并计算必需的 UDP 校验和。

用户态 `Acl`（ArcSwap 快照）仍是唯一事实源；内核只是它的镜像与加速层。

## 2. 非目标

- TCP / DoT / DoH 的内核过滤。XDP 只挂 UDP；这些协议继续由用户态 ACL 判定。
- IPv4 的 UDP 校验和计算。IPv4 的 UDP 校验和为 0 合法，保持现状。
- IPv6 扩展头（hop-by-hop、routing、destination options）和分片解析。带这些头的
  包一律 PASS 给用户态；用户态仍会按同一策略判定。
- `allow-query` / `allow-recursion` 分离、按 zone 或协议的策略、RRL。
- 内核 ACL 计数的运行时查询接口。它们进入 OTLP 指标，不进入 `get_runtime_status`。
- 运行时策略持久化。`reset` 仍回到启动时的 TOML 策略。
- 新的配置开关。是否启用内核执行由 `[xdp]` 与 `[acl]` 的组合自然决定。

## 3. 已确认决策

| 决策点 | 结论 |
|---|---|
| ACL 执行范围 | 所有到 `dns_port` 的 IPv4/IPv6 UDP 查询，在缓存查找之前 |
| 程序结构 | 现在就拆：attach 的 `dns_xdp_acl` 尾调用 `dns_xdp`（缓存阶段） |
| IPv6 缓存 | 支持；v4/v6 共用缓存条目；`CACHE_FORMAT_VERSION` 不变 |
| 规则结构 | allow / deny × v4 / v6 四棵 LPM trie（deny-wins 不是最长前缀优先） |
| 更新协议 | `enabled=0` → 重建 trie → 写头 → `enabled=1`；失败保持内核关闭 |
| 交付 | 一个 PR：ACL + 尾调用拆分 + IPv6 缓存 + 测试与文档 |

## 4. 语义

### 4.1 用户态与内核分工

内核在解析完 Ethernet / IPv4 或 IPv6 / UDP，并确认目的端口等于 `XDP_CONFIG.dns_port`
之后、查缓存之前执行 ACL：

```text
来源地址 -> 归一化(::ffff:a.b.c.d -> IPv4) -> 查 deny trie
  deny 命中        -> action: XDP_DROP，或构造 REFUSED 后 XDP_TX
  allow 命中       -> 放行
  都未命中         -> default: allow 放行，deny 走 action
放行 -> IPv4 尾调用缓存阶段；IPv6 交给用户态
```

- `drop` 不需要解析 DNS 头：目的端口匹配即丢。
- `refuse` 只对 `QR=0`、`QDCOUNT=1`、`ARCOUNT=0`、消息至少 17 字节且整条声明长度都在帧内的查询
  在内核构造回应；非 `QUERY` opcode 若满足该形状也在内核拒绝（与用户态 ACL 位于
  opcode 检查之前的顺序一致）；EDNS/TSIG 或头部不完整的包 PASS 给用户态，由用户态
  ACL 返回 `REFUSED`/`FORMERR`。
- 内核过滤在重建窗口或同步失败后处于关闭状态，此时 `bypass_cache=1` 使放行的 IPv4
  查询进入用户态而不是缓存，保证用户态策略仍是事实源。
- 被允许的 IPv4 查询尾调用缓存阶段；被允许的 IPv6 查询交给用户态（缓存回放延期，见 §17；
  后续修订已取代：IPv6 现在同样尾调用缓存阶段）。
- 尾调用失败（目标缺失）时返回 `XDP_PASS`，绝不丢包。
- 用户态 handler 顶部的 ACL 检查保留：它是 TCP/DoT/DoH 的唯一防线，也是 UDP 的
  兜底。被内核拒绝的包不会到达用户态，也不计入用户态计数。

### 4.2 与现有行为契约的差异

- `AGENTS.md` 中“ACL 在 opcode/EDNS 检查之前、XDP 缓存命中绕过 ACL”改为：
  UDP 在 XDP 内先过 ACL；内核只对普通查询构造 `REFUSED`，其余拒绝仍由用户态发出。
- XDP 命中现在遵守 ACL，不再是绕过路径。
- XDP 缓存回放仍只覆盖 IPv4；IPv6 UDP 在内核过 ACL，但回放延期（见 §17；
  后续修订已取代：IPv6 回放已实现）。
- 用户态 `acl.denied` / `acl.dropped` 收窄为“用户态路径的拒绝数”；内核拒绝数进入
  `dns.xdp.queries{result="acl_refused"|"acl_dropped"}`。

## 5. 内核数据结构

### 5.1 ABI（`xdp/doggy-dns-xdp-abi`）

新增：

```rust
#[repr(C)]
pub struct AclRuntimeConfig {
    pub enabled: u8,       // 0/1
    pub default_deny: u8,  // default = deny 时为 1
    pub deny_action: u8,   // ACL_DENY_ACTION_REFUSE | ACL_DENY_ACTION_DROP
    pub _pad: u8,
}

pub const ACL_DENY_ACTION_REFUSE: u8 = 1;
pub const ACL_DENY_ACTION_DROP: u8 = 2;
pub const PROG_INDEX_CACHE: u32 = 0;
pub const ACL_TRIE_MAX_ENTRIES: u32 = 65536;
```

`XdpStats` 追加两个字段：

```rust
pub acl_refused: u64,
pub acl_dropped: u64,
```

`AclRuntimeConfig` 的尺寸断言为 4；`XdpStats` 的断言从 48 改为 64。`CacheKey`、
`CacheValue`、`XDP_CONFIG` 不变，`CACHE_FORMAT_VERSION` 不变。

`aya::Pod` 实现同样按 `target_os = "linux"` 门控，与现有类型一致。

### 5.2 map

| Map | 类型 | 说明 |
|---|---|---|
| `ACL_CONFIG` | `Array<AclRuntimeConfig, 1>` | 开关、默认动作、拒绝动作 |
| `ACL_ALLOW_V4` / `ACL_DENY_V4` | `LpmTrie<[u8; 4], u32>` | IPv4 CIDR，值固定 1 |
| `ACL_ALLOW_V6` / `ACL_DENY_V6` | `LpmTrie<[u8; 16], u32>` | IPv6 CIDR，值固定 1 |
| `PROGS` | `ProgramArray<1>` | 尾调用目标，索引 `PROG_INDEX_CACHE` |

- LPM trie 按内核要求带 `BPF_F_NO_PREALLOC`；实现时用真实加载验证，不以文档假设代替。
- 键数据按网络字节序存放（IPv4 `[u8;4]`、IPv6 `[u8;16]` 原样），插入 key 的
  prefix 为 CIDR 前缀，查找 key 的 prefix 为 32 / 128。
- LPM trie 的 `max_entries` 为 `ACL_TRIE_MAX_ENTRIES`；trie 节点按插入动态分配，
  上限不占初始内存。
- 所有 ACL map 与 `PROGS` **不 pin**，每次启动重建；只有 `DNS_CACHE` 保持现有
  pin 语义。

### 5.3 决策顺序与归一化

```text
if !ACL_CONFIG.enabled            -> allow
if src 是 ::ffff:a.b.c.d          -> 按 IPv4 看待
deny  查找（按地址族）             -> 命中则 deny_action
allow 查找（按地址族）             -> 命中则 allow
ACL_CONFIG.default_deny != 0      -> deny_action
否则                               -> allow
```

与用户态 `CompiledAcl::decide` 完全一致：`deny` 压过 `allow`，`allow` 压过
`default`，重叠无优先级。

## 6. 程序结构

### 6.1 `dns_xdp_acl`（attach 到接口）

1. Ethernet → IPv4 / IPv6 → UDP → 目的端口。
2. 来源地址 → ACL 决策。
3. `drop` → `XDP_DROP`，计 `acl_dropped`。
4. `refuse` → 满足 §4.1 的普通查询条件时构造 `REFUSED`（§7），计 `acl_refused`；
   否则 PASS 给用户态。
5. `allow` → `PROGS.tail_call(ctx, PROG_INDEX_CACHE)`；尾调用返回（失败）后
   `XDP_PASS`。

不解析 QNAME、不查缓存、不触碰 `DNS_CACHE`。

### 6.2 `dns_xdp`（尾调用目标，不 attach）

保留现有缓存阶段的全部 DNS 门控（QR、QDCOUNT、opcode、ARCOUNT、class）与
TTL/lease/回放逻辑，并新增 IPv6 分支：

- IPv4 分支：现有逻辑不变。
- IPv6 分支：按 §8 解析、回放与重写。

`XDP_CONFIG` 的目的端口检查保留，作为纵深防御。

### 6.3 加载顺序（`XdpManager`）

1. `EbpfLoader::load`，得到 ELF 中的全部 map。
2. 取 `DNS_CACHE`、`XDP_STATS`、`XDP_CONFIG`、`ACL_*`、`PROGS`。
3. 写入 `XDP_CONFIG`，并按 `config.acl` 播种 ACL map（§9.4）。
4. load `dns_xdp`（缓存目标），取得 `ProgramFd`，`PROGS.set(PROG_INDEX_CACHE, fd, 0)`。
5. load `dns_xdp_acl`，按 `attach_mode` attach。

任一 ACL 播种步骤失败都使 `XdpManager::new` 返回错误，`xdp::init` 记录 WARN 并
降级为无快路径——宁可没有内核加速，也不留一个可能漏判的过滤器。

### 6.4 eBPF 源码拆分

`xdp/doggy-dns-xdp-ebpf/src/main.rs` 当前已接近可读上限，新增内容按职责拆分：

- `main.rs`：map 声明、两个 `#[xdp]` 入口、`Outcome` 与计数。
- `protocol.rs`：现有 L2/L3/L4 结构与读写辅助，增加 IPv6 头定义。
- `acl.rs`：来源地址提取、归一化、LPM 决策、拒绝回应构造。
- `cache.rs`：IPv4/IPv6 缓存查找、回放、头重写。
- `checksum.rs`：RFC 1624 增量更新与 IPv6 UDP 全量校验和。

## 7. 回应构造

### 7.1 拒绝条件

满足以下全部条件才在内核拒绝：

- `QR=0`、`QDCOUNT=1`、`ARCOUNT=0`；
- DNS 头 12 字节与 UDP 声明长度都在帧内（`dns_offset + udp_len - 8 <= data_end`）；
- 帧已解析到 UDP 目的端口。

`drop` 不受上述限制：目的端口匹配即丢。

### 7.2 IPv4 `REFUSED`

- 只改 DNS 头，不调整帧长：`QR=1`，保留 opcode/RD/CD，`AA=RA=0`，
  `RCODE=REFUSED`，`ANCOUNT=NSCOUNT=ARCOUNT=0`，`QDCOUNT` 不变，问题区原样保留。
- UDP 校验和置 0（IPv4 合法，与现有回放路径一致）。
- MAC、IP 地址、端口互换，DF 置位、总长度与 IP 校验和交给现有
  `finalize_headers`（长度不变时增量校验和自然收敛）。

### 7.3 IPv6 `REFUSED`

- 同样只改 DNS 头，不调整帧长。
- 交换 16 字节源/目的地址与 UDP 端口；IPv6 头无校验和。
- UDP 校验和用增量更新：地址交换与端口交换不改变反码和（加法可交换），长度不变，
  伪首部不变；只有改写过的 DNS 头字（flags、ANCOUNT、NSCOUNT，ARCOUNT 已为 0）
  需要 `HC' = ~(~HC + Σ(~old + new))`，折叠后取反；结果为 0 时写 `0xFFFF`。
- 客户端的原始校验和假定正确；错误校验和的边缘情况由客户端自行承担，不为此增加
  全量重算。

## 8. IPv6 缓存回放

### 8.1 解析

- `h_proto = ETH_P_IPV6`，紧接 40 字节固定头。
- 只接受 `next_header = 17`（UDP）且未分片；`44`（分片头）与扩展头（0/43/60）
  一律 PASS。版本不为 6 时 PASS。
- UDP 长度与 `MAX_UDP_DNS_LEN` 规则沿用 IPv4 分支。

### 8.2 键与查找

`CacheKey` 只含 QNAME 哈希与 `qtype|qclass`，不含地址族；IPv4 与 IPv6 查询共享
同一条目。DNS 回答与传输地址族无关，EDNS 又始终绕过缓存，所以复用是正确且期望的。
现有全部门控（QR、QDCOUNT、opcode、ARCOUNT、class、长度、TTL、stale lease）
保持不变。

### 8.3 回放与重写

1. `bpf_xdp_adjust_tail` 调整到 `resp_len`（与 IPv4 相同）。
2. `write_cached_reply` 复用：保留实时查询 ID、问题区（大小写原样）与 RD/CD，
   拷贝缓存头字与尾部。
3. 重写 IPv6 头：交换源/目的 16 字节地址，`payload_length = UDP_HDR_LEN + resp_len`，
   hop limit 保持原值。
4. 重写 UDP 头：交换端口，`length = UDP_HDR_LEN + resp_len`，先写 0 校验和。
5. 全量计算 UDP 校验和（§8.4），写入。

### 8.4 IPv6 UDP 校验和

从零计算，覆盖重写后的整条 DNS 消息：

- 定长 8 字节分块，每块按 4 个 16 位大端字累加到 `u32`；剩余 1–7 字节用字节循环，
  奇数字节按高字节补齐。每块都做 `p + CHUNK <= data_end` 的常量偏移检查，与现有
  `write_cached_reply` 的拷贝循环同型，满足 verifier 的指针范围要求。
- 伪首部：源地址 8 个 16 位字 + 目的地址 8 个 16 位字 + `0x0000 + udp_len` +
  `0x0011`（next header）。
- 加上 UDP 头的源端口、目的端口与长度。
- 两次折叠到 16 位，取反；结果为 0 时写 `0xFFFF`。

`resp_len > data_end` 的帧在任何读取前已由现有 containment 检查拒绝（返回 `Err`，
丢包），校验和只能在 containment 检查之后执行。

### 8.5 IPv6 ACL 与缓存

ACL 阶段对 `::ffff:a.b.c.d` 按 IPv4 规则判定，但缓存回放按 IPv6 帧处理，二者互不
影响。被允许的 IPv6 查询命中缓存时由内核回包；未命中或超期时 PASS 给用户态。

## 9. 运行时更新

### 9.1 `AclKernelSink`

`doggy-dns-core::security` 新增：

```rust
pub trait AclKernelSink: Send + Sync {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String>;
}
```

`Acl` 增加 `kernel: OnceLock<Arc<dyn AclKernelSink>>` 与
`attach_kernel(&self, sink: Arc<dyn AclKernelSink>)`。core 不依赖
`doggy-dns-xdp`；binary 在 `src/xdp/linux.rs` 中用 `Mutex<XdpAcl>` 实现该 trait。

`CompiledAcl` / `Cidr` 增加只读访问器（`enabled`、`default`、`action`、`allow`、
`deny`、`network`、`prefix`），供内核同步读取；匹配逻辑不变。

### 9.2 `apply` 协议

```text
1. ACL_CONFIG.enabled = 0
2. 清空四棵 trie（先收集 keys，再逐个删除）
3. 插入 allow/deny 的 v4 与 v6 规则
4. 写 ACL_CONFIG { enabled, default_deny, deny_action }
```

第 1 步保证重建期间内核放行、由用户态判定；用户态快照在同步之前已经发布，所以
窗口内不存在漏判。第 4 步是唯一让内核重新生效的写入。

### 9.3 同步顺序与失败

- `Acl::install` 在 `writer` 锁内完成：发布用户态快照 → 写 `enabled` 标志 →
  调用 sink `apply`。内核同步必须在同一把锁里，否则两个并发 `set_acl` 可能让旧策略
  最后写入 map。
- 任一步失败：sink 负责把 `ACL_CONFIG.enabled` 留在 0，`install` 记录 WARN
  （含错误），`set_acl` 仍返回成功状态——用户态策略已生效，内核退化为直通。
  不把“加速层降级”伪装成策略失败。
- `reset` 走同一路径。

### 9.4 启动播种

`XdpManager::new(config, dns_port, acl: &AclConfig)` 用同一套 `apply` 逻辑把启动
策略写入内核（关闭时只写 `enabled=0` 并清空 trie）。播种失败视为 XDP 初始化失败。
binary 在 `Acl::new` 之后、启动服务之前调用 `acl.attach_kernel(...)`，避免控制面
先于同步可用。

## 10. 代码分层

### 10.1 crates

- `doggy-dns-xdp-abi`：§5.1 的新类型与常量。
- `doggy-dns-xdp`：`XdpAcl`（map 句柄 + `apply`）、`XdpManager` 取 ACL map、
  `XdpAcl` 通过 `take_acl()` 交给 binary；`XdpStats` 差值/读取/导出扩展。
- `doggy-dns-core`：`AclKernelSink`、`Acl::attach_kernel`、`CompiledAcl` 访问器。
- `doggy-dns-control`：无 wire 变化。
- binary：`src/xdp/{linux,stub}.rs` 暴露 `take_acl()`；`main.rs` 接线；
  `xdp::init` 传入 `config.acl`。

### 10.2 用户态 XDP 模块

- `crates/doggy-dns-xdp/src/acl.rs`：`XdpAcl`，包装 `ACL_CONFIG` 与四棵 trie，
  提供 `apply(&CompiledAcl)`；内部 `Mutex` 串行化 map 操作。
- `program.rs`：加载两个程序、填充 `PROGS`、按顺序 attach。
- `stats.rs` / `stats/reader.rs`：新计数。

`XdpManager::new` 的签名变化波及 `src/xdp/linux.rs` 与
`xdp_integration_test.rs` 里的公共加载 helper（23 个用例共用它）。

## 11. 计数与可观测

- `XdpStats` 新增 `acl_refused`、`acl_dropped`；`XdpStatsDelta`、`entries()`、
  reader 求和与 `emit_delta` 同步扩展，label 为 `acl_refused` / `acl_dropped`。
- 指标：`dns.xdp.queries{result="acl_refused"|"acl_dropped"}`。
- 用户态 `acl.denied` / `acl.dropped` 含义不变，但文档注明只覆盖用户态路径。
- 日志：内核拒绝不逐包记录；策略变更沿用用户态 INFO + 规则 DEBUG。内核同步失败
  是 WARN。

## 12. 配置

无新字段。`[xdp].enabled` 与 `[acl].enabled` 的组合决定内核执行：

| xdp | acl | 行为 |
|---|---|---|
| off | 任意 | 纯用户态 ACL |
| on | off | `ACL_CONFIG.enabled=0`，零成本直通 |
| on | on | 内核执行；用户态保留兜底 |

`validate_config` 不变；ACL 规则编译失败仍在启动时报错。

## 13 测试

### 13.1 单元 / 非特权

- ABI 尺寸断言（4 / 64）与 `XdpStatsDelta` 新字段的差值、重置语义。
- `CompiledAcl` 访问器与用户态判定一致（deny 压 allow、IPv4-mapped 归一）。
- 非 Linux 占位：`take_acl()` 返回 `None`，`get_runtime_status` 形状不变。

### 13.2 内核集成（Linux、root、`--ignored`）

新增 `tests/xdp_acl_test.rs` 与 `tests/xdp_ipv6_test.rs`（沿用现有 harness）：

- deny + refuse：`127.0.0.2/32` 被拒，收到 `QR=1`、`RCODE=5`、`AA=RA=0`、
  计数 0 的回应；同一名字提前写入缓存也必须被拒（命中不再绕过）。
- deny + drop：无回包，`acl_dropped` 增加。
- allow 压过 default deny；deny 压过 allow（重叠 CIDR）。
- EDNS 查询从被拒客户端仍由用户态返回 `REFUSED`（内核 PASS）。
- 动态 `apply`：先 allow → 缓存命中 → 改为 deny → 同名查询立即 `REFUSED`；
  `reset` 恢复。
- IPv6：`::1/128` allow 命中；default deny 下 `::1` refuse / drop；
  带分片头的 v6 包 PASS 到用户态。
- IPv6 缓存：正/负条目命中、过期 PASS；测试端重新计算 UDP 校验和并断言一致
  （内核会丢弃校验和错误的 v6 回包，收包本身就是第一层证明）。
- `acl_refused` / `acl_dropped` 出现在 stats 快照。
- ACL 关闭时，现有 23 个用例字节输出不变。

每个新行为测试做 red-check：强制内核 ACL 为 allow 时拒绝用例必须失败；把 v6 分支
退回 PASS 时 v6 命中用例必须失败；跳过校验和时 v6 用例必须收不到回包。

### 13.3 校验门

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --features xdp
cargo bench --no-run --workspace
```

eBPF 在 `xdp-gcc` 容器中构建，`readelf` 记录两个程序的静态指令数；真实加载与
attach 通过 `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test ... -- --ignored`
验证。

## 14 文档与契约

- `AGENTS.md`：ADMISSION 段改为 UDP 内核准入；XDP 段加入 ACL、尾调用、IPv6 缓存。
- `docs/xdp.md`：运行图加入 ACL 阶段与两个程序；限制更新（IPv6 扩展头、UDP 校验和、
  内核计数、用户态计数边界）。
- `docs/configuration.md`：`[acl]` 段说明内核镜像与失败降级。
- `docs/architecture.md`：XDP 路径与 crate 责任更新。
- `docs/observability.md`：新增 `acl_refused` / `acl_dropped` label。
- `crates/doggy-dns-control/README.md`：`set_acl` 同时更新 BPF map，失败时内核直通。
- `docs/benchmarks/xdp-kernel-hot-path.md`：两个程序的静态指令数与尾调用说明。

## 15 风险与备选

- **缓存程序 verifier 预算**：IPv6 分支使回放路径状态空间变大。先在容器中真实加载；
  若被拒，退路是把缓存阶段再按地址族拆成两个尾调用目标（`v4` / `v6`），各自独立
  验证，代价是 DNS 门控与查找逻辑静态编译两份。不采用 per-CPU scratch 传参。
- **`PROG_ARRAY` 加载顺序**：目标程序必须先 load 再 `set`；`XdpManager` 持有两个
  程序句柄，保证生命周期覆盖 attach。
- **LPM trie 创建标志**：`BPF_F_NO_PREALLOC` 在真实内核上验证，失败即启动失败而非
  静默降级。
- **IPv6 校验和性能**：≤512 字节、每包一次遍历；先测静态指令与集成加载，不做预算
  外的微优化。
- **内核/用户态计数分裂**：以文档和 OTLP label 明确边界，不合并计数。

## 16 验收

- UDP ACL 在 XDP 内执行，命中与未命中都被覆盖；TCP/DoT/DoH 仍由用户态执行。
- `set_acl` / `reset` 动态更新内核策略，失败时内核直通、用户态生效并 WARN。
- IPv4/IPv6 缓存命中在 XDP 内回包，v6 回包校验和正确；v4/v6 共享条目。
- 两个 eBPF 程序在目标内核上通过 verifier 并成功 attach。
- 新增计数进入 `dns.xdp.queries`；`get_runtime_status` 与 `/readyz` 形状不变。
- 上文全部校验门通过，集成测试与 red-check 通过。

## 17. 执行记录（2026-12-08）

- 已实现：ABI ACL 配置与计数、`XdpStats` 导出、`CompiledAcl` 访问器、eBPF 拆分为
  ACL/缓存两个尾调用程序、内核 IPv4/IPv6 ACL（drop/refuse，IPv6 拒绝用 RFC 1624
  增量校验和）、`XdpAcl` 用户态句柄、core `AclKernelSink`、二进制接线、6 个内核
  ACL 用例与 23 个既有用例。
- 延期：IPv6 缓存回放（§8）。实测 verifier 在共享回放路径的 IPv6 实例上反复触发
  `pkt_end` 算术、拷贝循环的 map 偏移范围丢失与 1M 状态预算；按地址族拆分、增量
  校验和和 scratch map 都未能稳定通过。IPv6 UDP 仍在 ACL 阶段过滤，v6 查询交给
  用户态。后续需要常量偏移的按族复制或 map staging buffer。
- 因此 §8 的 IPv6 回放设计保留为后续；`CacheValue` 不增加 `tail_sum`，
  `CACHE_FORMAT_VERSION` 保持 1。
- 实测程序规模：`dns_xdp` 47,264 B / 5,908 条指令；`dns_xdp_acl` 21,632 B /
  2,704 条指令（容器内核 7.2.7）。
- 后续修订（2026-12-08）：IPv6 缓存回放已实现。`dns_xdp_v6` 作为独立缓存
  程序（与 IPv4 共用条目与 key），重写头后尾调用 `dns_xdp_v6_finish` 计算
  必需的 UDP 校验和；校验和按 16 字节块读取最终包体，分块边界用不透明比较
  保留 verifier 所需的分支。`CacheValue` 与 `CACHE_FORMAT_VERSION` 不变。
  当前规模：`dns_xdp_v6` 43,480 B / 5,435 条指令，`dns_xdp_v6_finish`
  26,096 B / 3,262 条指令（含 review 修复与 `cache/v4`、`cache/v6` 拆分后的版本）。
