# XDP ACL 与 IPv6 缓存实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 ACL 镜像进 eBPF（IPv4/IPv6 UDP，动态更新），把 eBPF 程序拆成 ACL 与缓存两个尾调用阶段，并让缓存阶段支持 IPv6 回放。

**Architecture:** 用户态 `Acl`（ArcSwap）仍是唯一事实源，通过 `AclKernelSink` 在写锁内同步到四棵 LPM trie 加一个配置数组；attach 的 `dns_xdp_acl` 负责 L2–L4 解析、ACL 决策和内核 `REFUSED`，放行的查询尾调用 `dns_xdp` 做缓存查找与回放。IPv4/IPv6 共用缓存条目，IPv6 回放额外计算 UDP 校验和。

**Tech Stack:** Rust 2024、aya 0.16（用户态）、aya-ebpf 0.3（内核态）、LpmTrie、ProgramArray tail call、hickory-proto（测试）。

**Spec:** `docs/superpowers/specs/2026-12-08-xdp-acl-ipv6-cache-design.md`

> 执行修订（2026-12-08）：IPv6 缓存回放因 verifier 限制延期（见 spec §17）。
> 实际交付为 ACL 阶段 + 尾调用 + 内核 IPv4/IPv6 过滤；本计划 Task 5 的
> `xdp_ipv6_test.rs` 不再落地，IPv6 行为由 ACL 用例覆盖。
>
> 后续修订（2026-12-08）：IPv6 回放已实现。缓存程序按地址族拆成
> `dns_xdp` / `dns_xdp_v6`，IPv6 重写头后再尾调用 `dns_xdp_v6_finish`
> 计算 UDP 校验和；IPv6 用例落在 `xdp_integration_test.rs`（正/负/stale/
> 大小写/未命中）与 `xdp_acl_test.rs`（放行命中、拒绝优先、bypass 透传）。
> 源码随后拆为 `cache.rs`（入口与共享常量）+ `cache/v4.rs` + `cache/v6.rs`。
> 实测修订：lo 上“能收到回包”不等于校验和正确（本地查询的线缆校验和是
> offload 占位值），已用 AF_PACKET 抓帧重算并新增
> `xdp_cache_hit_ipv6_checksum`；IPv6 ACL 拒绝实际走 RFC 1624 增量更新，
> 未复用 `finalize_headers_v6`。

## Global Constraints

- 编辑后运行 `cargo fmt --all`，最终门为 `cargo fmt --all -- --check`。
- 禁止 `.unwrap()`（测试文件可 `#![allow(clippy::disallowed_methods)]`）；统一 `.expect("原因")` 或 `?`。
- 禁止 `std::time::Instant`、`std::thread::sleep`、`std::env::set_var`。
- 不新增依赖；`arc-swap`、`aya`、`aya-ebpf` 已在依赖图中。
- `CACHE_FORMAT_VERSION` 保持 1；`CacheKey`/`CacheValue`/`XdpRuntimeConfig` 布局不变。
- ABI 尺寸断言：`AclRuntimeConfig` 为 4，`XdpStats` 为 64。
- eBPF 只在 Linux 容器内编译：`cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none`。
- 内核集成测试用 `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test <file> -- --ignored`。
- **宿主是 macOS，没有 bpf-linker，所有 eBPF 编译与内核测试都在容器里跑。** 容器配方（一次建立，多次复用）：
  ```bash
  podman run -d --name xdp-acl-work --privileged \
    -v "$PWD":/work -w /work \
    -v ~/.cache/doggy-target-linux:/work/target-linux \
    -e CARGO_TARGET_DIR=/work/target-linux \
    localhost/xdp-gcc:snap sleep infinity
  podman exec xdp-acl-work dnf install -y cmake clang perl openssl-devel protobuf-compiler pkgconf-pkg-config
  podman exec xdp-acl-work mount -t bpf bpffs /sys/fs/bpf
  podman exec xdp-acl-work rm -rf /sys/fs/bpf/doggy-dns-test
  ```
  之后每条 cargo 命令写成 `podman exec -e PATH=/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin xdp-acl-work cargo …`。
  不要加 `--offline`（镜像缓存缺 aya 0.16）；镜像里没有 `which`/`ps`，用 `command -v`；用完 `podman rm -f xdp-acl-work`。
- 宿主 `cargo check --workspace --features xdp` **不会**编译 Linux-only 模块（`crates/doggy-dns-xdp/src/program.rs`、
  `crates/doggy-dns-xdp/src/acl.rs`、`src/xdp/linux.rs`）；这些必须在容器里用
  `cargo clippy -p doggy-dns-xdp --all-targets -- -D warnings` 验证。
- eBPF 工作区的格式门在宿主跑：`cd xdp && cargo fmt --all -- --check`（容器 nightly 没有 rustfmt）。
- `crates/doggy-dns-xdp` 的 `build.rs` 会在 Linux 目标下自动构建真实 eBPF ELF（需要 bpf-linker 在 PATH 上），
  所以容器里 `cargo test -p doggy-dns-xdp …` 用的就是真实程序。
- 文档使用中文；标识符与代码保持英文。
- 每个新增/修改的文件以换行结尾。

## File Structure

| 文件 | 责任 |
|---|---|
| `xdp/doggy-dns-xdp-abi/src/lib.rs` | ACL 配置布局、动作常量、`XdpStats` 新字段 |
| `xdp/doggy-dns-xdp-ebpf/src/main.rs` | map 声明（含 ACL 与 `PROGS`）、两个 `#[xdp]` 入口、`Outcome`/`record` |
| `xdp/doggy-dns-xdp-ebpf/src/protocol.rs` | IPv4/IPv6/UDP 头、字节读写、16 字节地址交换 |
| `xdp/doggy-dns-xdp-ebpf/src/dns.rs` | DNS 头常量、QNAME 解析与哈希、缓存回放写入 |
| `xdp/doggy-dns-xdp-ebpf/src/cache.rs` | 缓存阶段入口、TTL/lease、IPv4/IPv6 重写 |
| `xdp/doggy-dns-xdp-ebpf/src/acl.rs` | ACL 阶段入口、LPM 决策、内核 `REFUSED` |
| `xdp/doggy-dns-xdp-ebpf/src/checksum.rs` | 折叠、IPv6 UDP 全量校验和、RFC 1624 增量更新 |
| `crates/doggy-dns-xdp/src/acl.rs` | `XdpAcl` map 句柄与 `apply(CompiledAcl)` |
| `crates/doggy-dns-xdp/src/program.rs` | 两个程序的加载顺序、`PROGS` 填充、ACL 播种、`take_acl` |
| `crates/doggy-dns-xdp/src/stats.rs`、`stats/reader.rs` | 新计数求和与导出 |
| `crates/doggy-dns-basic/src/acl.rs` | `CompiledAcl`/`Cidr` 只读访问器 |
| `crates/doggy-dns-core/src/security/acl.rs` | `AclKernelSink`、`attach_kernel`、同步顺序 |
| `src/xdp/linux.rs`、`src/xdp/stub.rs`、`src/main.rs` | 内核 sink 适配器与启动接线 |
| `crates/doggy-dns-xdp/tests/xdp_acl_test.rs`、`tests/xdp_ipv6_test.rs` | 内核行为测试 |

任务顺序保证每一步都能编译；内核集成测试在 Task 9 首次运行 ACL 用例。

---

### Task 1: ABI 增加 ACL 配置与计数

**Files:**
- Modify: `xdp/doggy-dns-xdp-abi/src/lib.rs`

**Interfaces:**
- Produces: `AclRuntimeConfig { enabled, default_deny, deny_action, _pad }`、`ACL_DENY_ACTION_REFUSE`、`ACL_DENY_ACTION_DROP`、`PROG_INDEX_CACHE`、`ACL_TRIE_MAX_ENTRIES`；`XdpStats.acl_refused`、`XdpStats.acl_dropped`。

- [ ] **Step 1: 先写会失败的断言**

在 `lib.rs` 的 `const _: () = { ... }` 断言块里加入：

```rust
    assert!(core::mem::size_of::<AclRuntimeConfig>() == 4);
    assert!(core::mem::align_of::<AclRuntimeConfig>() == 1);
    assert!(core::mem::size_of::<XdpStats>() == 64);
```

- [ ] **Step 2: 运行编译，确认失败**

Run: `cd xdp && cargo check -p doggy-dns-xdp-abi`
Expected: FAIL，报 `cannot find type AclRuntimeConfig` 和 `XdpStats` 尺寸不符。

- [ ] **Step 3: 加类型、常量与字段**

在 `REFRESH_MODE_*` 常量之后加入：

```rust
/// `deny` 命中或 default deny 时执行 `REFUSED`。
pub const ACL_DENY_ACTION_REFUSE: u8 = 1;
/// `deny` 命中或 default deny 时直接丢包。
pub const ACL_DENY_ACTION_DROP: u8 = 2;

/// `PROGS` 中缓存阶段的下标。
pub const PROG_INDEX_CACHE: u32 = 0;

/// 每棵 ACL LPM trie 的条目上限；节点按插入动态分配。
pub const ACL_TRIE_MAX_ENTRIES: u32 = 65536;

/// 内核 ACL 的开关与默认动作，写入 `ACL_CONFIG`。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclRuntimeConfig {
    /// 0 关闭（全部放行，由用户态判定），1 开启。
    pub enabled: u8,
    /// default = deny 时为 1。
    pub default_deny: u8,
    /// `ACL_DENY_ACTION_REFUSE` 或 `ACL_DENY_ACTION_DROP`。
    pub deny_action: u8,
    pub _pad: u8,
}
```

在 `XdpStats` 末尾追加：

```rust
    /// 内核 ACL 构造了 `REFUSED` 回包的查询数。
    pub acl_refused: u64,
    /// 内核 ACL 直接丢弃的查询数。
    pub acl_dropped: u64,
```

在 `#[cfg(target_os = "linux")] unsafe impl aya::Pod for XdpStats {}` 之后补：

```rust
#[cfg(target_os = "linux")]
unsafe impl aya::Pod for AclRuntimeConfig {}
```

- [ ] **Step 4: 运行编译，确认通过**

Run: `cd xdp && cargo check -p doggy-dns-xdp-abi`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add xdp/doggy-dns-xdp-abi/src/lib.rs
git commit -m "feat(xdp): add ACL runtime config and kernel counters to ABI"
```

---

### Task 2: XdpStats 差值、求和与导出新计数

**Files:**
- Modify: `crates/doggy-dns-xdp/src/stats.rs`
- Modify: `crates/doggy-dns-xdp/src/stats/reader.rs`
- Modify: `scripts/perf_ab.py`
- Test: `crates/doggy-dns-xdp/tests/stats_test.rs`

**Interfaces:**
- Consumes: `XdpStats.acl_refused`、`XdpStats.acl_dropped`（Task 1）。
- Produces: `XdpStatsDelta.acl_refused`、`XdpStatsDelta.acl_dropped`；`entries()` 标签 `"acl_refused"`、`"acl_dropped"`。

- [ ] **Step 1: 先更新测试，确认失败**

把 `tests/stats_test.rs` 的三处结构体字面量补齐新字段（其余保持不变）：

```rust
    let current = XdpStats {
        hit: 3,
        negative_hit: 1,
        stale_hit: 6,
        miss: 2,
        expired: 4,
        drop: 5,
        acl_refused: 7,
        acl_dropped: 0,
    };
```

并在第一个测试末尾加入：

```rust
    assert_eq!(delta.acl_refused, 7);
    assert_eq!(delta.acl_dropped, 0);
```

在 `entries_skip_zero_counters` 的字面量里补 `acl_refused: 0, acl_dropped: 4,`，并把断言改成：

```rust
    assert_eq!(
        entries,
        vec![("hit", 2), ("stale_hit", 3), ("miss", 1), ("acl_dropped", 4)]
    );
```

Run: `cargo test -p doggy-dns-xdp --test stats_test`
Expected: FAIL，报缺少字段/方法。

- [ ] **Step 2: 扩展 delta 结构**

`stats.rs` 的 `XdpStatsDelta` 增加：

```rust
    pub acl_refused: u64,
    pub acl_dropped: u64,
```

`entries()` 的数组追加：

```rust
            ("acl_refused", self.acl_refused),
            ("acl_dropped", self.acl_dropped),
```

`delta_from` 增加：

```rust
        let (acl_refused, acl_refused_reset) = step(self.acl_refused, previous.acl_refused);
        let (acl_dropped, acl_dropped_reset) = step(self.acl_dropped, previous.acl_dropped);
```

字段与 `reset` 表达式同步补：

```rust
            acl_refused,
            acl_dropped,
            reset: hit_reset
                || negative_reset
                || stale_reset
                || miss_reset
                || expired_reset
                || drop_reset
                || acl_refused_reset
                || acl_dropped_reset,
```

- [ ] **Step 3: reader 求和**

`stats/reader.rs` 的 `snapshot` 循环里补：

```rust
            total.acl_refused += value.acl_refused;
            total.acl_dropped += value.acl_dropped;
```

- [ ] **Step 3b: 更新 perf_ab.py 的 bpftool fallback 解码**

`scripts/perf_ab.py` 的 `xdp_stats_snapshot` 按固定布局解码 `XDP_STATS`（当前 48 字节 / `<6Q`），
新布局是 64 字节 / `<8Q`。三处改动：

```python
        totals = {
            "hit": 0,
            "negative_hit": 0,
            "stale_hit": 0,
            "miss": 0,
            "expired": 0,
            "drop": 0,
            "acl_refused": 0,
            "acl_dropped": 0,
        }
```

```python
                    totals["acl_refused"] += int(value.get("acl_refused", 0))
                    totals["acl_dropped"] += int(value.get("acl_dropped", 0))
```

```python
                    for offset in range(0, len(raw), 64):
                        chunk = raw[offset : offset + 64]
                        if len(chunk) != 64:
                            break
                        (
                            hit,
                            negative,
                            stale,
                            miss,
                            expired,
                            drop,
                            acl_refused,
                            acl_dropped,
                        ) = struct.unpack("<8Q", chunk)
                        totals["hit"] += hit
                        totals["negative_hit"] += negative
                        totals["stale_hit"] += stale
                        totals["miss"] += miss
                        totals["expired"] += expired
                        totals["drop"] += drop
                        totals["acl_refused"] += acl_refused
                        totals["acl_dropped"] += acl_dropped
```

Run: `python3 -m py_compile scripts/perf_ab.py`
Expected: 无输出（语法通过）。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p doggy-dns-xdp --test stats_test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-xdp/src/stats.rs crates/doggy-dns-xdp/src/stats/reader.rs crates/doggy-dns-xdp/tests/stats_test.rs scripts/perf_ab.py
git commit -m "feat(xdp): export kernel ACL refusal and drop counters"
```

---

### Task 3: CompiledAcl / Cidr 只读访问器

**Files:**
- Modify: `crates/doggy-dns-basic/src/acl.rs`
- Test: `crates/doggy-dns-basic/tests/acl_test.rs`

**Interfaces:**
- Produces: `Cidr::network() -> IpAddr`、`Cidr::prefix() -> u8`、`CompiledAcl::enabled()/default()/action()/allow()/deny()`。

- [ ] **Step 1: 写失败测试**

在 `acl_test.rs` 末尾加入：

```rust
#[test]
fn compiled_policy_exposes_its_rules_for_kernel_sync() {
    let config = AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".to_string(), "2001:db8::/32".to_string()],
        deny: vec!["10.1.0.0/16".to_string()],
        action: AclAction::Drop,
    };
    let compiled = config.compile().expect("policy compiles");

    assert!(compiled.enabled());
    assert_eq!(compiled.default(), AclDefault::Deny);
    assert_eq!(compiled.action(), AclAction::Drop);
    assert_eq!(compiled.allow().len(), 2);
    assert_eq!(compiled.allow()[0].network(), "10.0.0.0".parse().expect("v4"));
    assert_eq!(compiled.allow()[0].prefix(), 8);
    assert_eq!(
        compiled.allow()[1].network(),
        "2001:db8::".parse().expect("v6")
    );
    assert_eq!(compiled.allow()[1].prefix(), 32);
    assert_eq!(compiled.deny().len(), 1);
    assert_eq!(compiled.deny()[0].prefix(), 16);
}
```

Run: `cargo test -p doggy-dns-basic --test acl_test compiled_policy_exposes`
Expected: FAIL，报方法不存在。

- [ ] **Step 2: 实现访问器**

在 `acl.rs` 的 `impl Cidr` 内加入：

```rust
    pub fn network(&self) -> IpAddr {
        self.network
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }
```

在 `impl CompiledAcl` 内 `decide` 之前加入：

```rust
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn default(&self) -> AclDefault {
        self.default
    }

    pub fn action(&self) -> AclAction {
        self.action
    }

    pub fn allow(&self) -> &[Cidr] {
        &self.allow
    }

    pub fn deny(&self) -> &[Cidr] {
        &self.deny
    }
```

- [ ] **Step 3: 运行测试**

Run: `cargo test -p doggy-dns-basic --test acl_test compiled_policy_exposes`
Expected: PASS。

- [ ] **Step 4: 提交**

```bash
git add crates/doggy-dns-basic/src/acl.rs crates/doggy-dns-basic/tests/acl_test.rs
git commit -m "feat(acl): expose compiled policy for kernel sync"
```

---

### Task 4: 拆分 eBPF 缓存阶段（行为不变）

**Files:**
- Create: `xdp/doggy-dns-xdp-ebpf/src/dns.rs`
- Create: `xdp/doggy-dns-xdp-ebpf/src/cache.rs`
- Modify: `xdp/doggy-dns-xdp-ebpf/src/main.rs`

**Interfaces:**
- Produces: `cache::run(&XdpContext) -> Result<(u32, Option<Outcome>), ()>`；`cache::finalize_headers_v4(...)`（Task 6 的 IPv4 拒绝复用）；`dns::parse_dns_question`、`dns::write_cached_reply`。

- [ ] **Step 1: 先做纯移动，跑通现有测试**

把 `main.rs` 中以下内容移到 `dns.rs`，可见性改为 `pub(crate)`：
`MAX_QNAME_LEN`、`DNS_HDR_LEN`、`MIN_CACHED_LEN`、`DNS_FLAG_RD`、`DNS_FLAG_CD`、
`zero_index`、`parse_dns_question`、`write_cached_reply`。`dns.rs` 头部：

```rust
use crate::protocol::{COPY_CHUNK, read_u16_be, write_u16_be};
use aya_ebpf::programs::XdpContext;
use aya_log_ebpf::error;
use doggy_dns_xdp_abi::{
    BYTE_HIGHS, BYTE_ONES, FNV_OFFSET_BASIS, MAX_RESPONSE_SIZE, fnv1a_word, lower_word,
};
```

把 `main.rs` 中以下内容移到 `cache.rs`，可见性改为 `pub(crate)`：
`MAX_UDP_DNS_LEN`、`DNS_CLASS_IN`、`try_dns_xdp`（改名 `run`）、`finalize_headers`（改名 `finalize_headers_v4`）。

`cache.rs` 头部：

```rust
use crate::dns::{
    DNS_HDR_LEN, MIN_CACHED_LEN, parse_dns_question, write_cached_reply,
};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, EthHdr, IPPROTO_UDP, IpHdr, UDP_HDR_LEN, UdpHdr, read_u16_be,
    swap_u16, swap_u32, write_u16_be,
};
use crate::{DNS_CACHE, Outcome, XDP_CONFIG};
use aya_ebpf::{bindings::xdp_action, helpers::bpf_ktime_get_ns, programs::XdpContext};
use aya_log_ebpf::{error, warn};
use doggy_dns_xdp_abi::{CacheKey, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, REFRESH_MODE_STALE};
```

`main.rs` 保留 map、`Outcome`、`record`、入口：

```rust
#![no_std]
#![no_main]

mod cache;
mod dns;
mod protocol;

use aya_ebpf::{
    bindings::xdp_action,
    macros::{map, xdp},
    maps::{Array, LruHashMap, PerCpuArray},
    programs::XdpContext,
};
use doggy_dns_xdp_abi::{CacheKey, CacheValue, XdpRuntimeConfig, XdpStats};

#[map]
static DNS_CACHE: LruHashMap<CacheKey, CacheValue> = LruHashMap::with_max_entries(65536, 0);

#[map]
static XDP_CONFIG: Array<XdpRuntimeConfig> = Array::with_max_entries(1, 0);

#[map]
static XDP_STATS: PerCpuArray<XdpStats> = PerCpuArray::with_max_entries(1, 0);

pub(crate) enum Outcome {
    Hit,
    StaleHit,
    NegativeHit,
    StaleNegativeHit,
    Miss,
    Expired,
    Drop,
}

#[xdp]
pub fn dns_xdp(ctx: XdpContext) -> u32 {
    let (action, outcome) = match cache::run(&ctx) {
        Ok(result) => result,
        Err(()) => (xdp_action::XDP_DROP, Some(Outcome::Drop)),
    };
    if let Some(outcome) = outcome {
        record(outcome);
    }
    action
}

#[inline(always)]
pub(crate) fn record(outcome: Outcome) {
    // 原 record 函数体逐字保留。
}
```

把原 `record` 函数体原样搬进上面的骨架。

- [ ] **Step 2: 在容器里编译 eBPF**

Run: `cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none`
Expected: PASS，无新增 warning。

- [ ] **Step 3: 编译整个工作区**

Run: `cargo check --workspace --features xdp`
Expected: PASS。

- [ ] **Step 4: 跑现有内核集成测试（Linux + root）**

Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored`
Expected: 23 个用例全部 PASS，输出与拆分前一致。

- [ ] **Step 5: 提交**

```bash
git add xdp/doggy-dns-xdp-ebpf/src/main.rs xdp/doggy-dns-xdp-ebpf/src/dns.rs xdp/doggy-dns-xdp-ebpf/src/cache.rs
git commit -m "refactor(xdp): split eBPF cache stage into dns and cache modules"
```

---

### Task 5: 缓存阶段支持 IPv6

**Files:**
- Modify: `xdp/doggy-dns-xdp-ebpf/src/protocol.rs`
- Create: `xdp/doggy-dns-xdp-ebpf/src/checksum.rs`
- Modify: `xdp/doggy-dns-xdp-ebpf/src/cache.rs`
- Modify: `xdp/doggy-dns-xdp-ebpf/src/main.rs`（`mod checksum;`）
- Test: `crates/doggy-dns-xdp/tests/xdp_ipv6_test.rs`

**Interfaces:**
- Consumes: `cache::run`（Task 4）。
- Produces: `IPv6_HDR_LEN`、`Ipv6Hdr`、`swap_addr16`、`checksum::udp6_checksum`、`cache::finalize_headers_v6`（Task 6 的 IPv6 拒绝复用 `finalize_headers_v6`，因此 v6 拒绝不假设客户端校验和正确）。

- [ ] **Step 1: 先写失败的内核测试**

新建 `tests/xdp_ipv6_test.rs`（完整文件；Linux 集成测试忽略运行）：

```rust
#![allow(clippy::disallowed_methods)]

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::{XdpAttachMode, XdpConfig, XdpRefreshMode};
    use doggy_dns_xdp::XdpManager;
    use doggy_dns_xdp::cache::{make_cache_key, now_ktime_ns};
    use doggy_dns_xdp::pin::versioned_pin_path;
    use doggy_dns_xdp::types::CacheValue;
    use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::Name;
    use std::net::UdpSocket;
    use std::str::FromStr;
    use std::time::Duration;

    fn config_for(pin: &str) -> XdpConfig {
        XdpConfig {
            enabled: true,
            interface: "lo".to_string(),
            cache_size: 1024,
            positive_ttl: 30,
            negative_ttl: 30,
            refresh_mode: XdpRefreshMode::Stale,
            refresh_lease_secs: 2,
            attach_mode: XdpAttachMode::Auto,
            pin_path: pin.to_string(),
        }
    }

    fn query_for(name: &str, id: u16) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("name"));
        message.add_query(query);
        message.to_vec().expect("serialize query")
    }

    fn cached_reply(name: &str) -> Vec<u8> {
        let mut message = Message::error_msg(0x1234, OpCode::Query, ResponseCode::NoError);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("name"));
        message.add_query(query);
        message.to_vec().expect("serialize reply")
    }

    /// RFC 8200/UDP 校验和的说明：UDP socket 只交付 DNS 载荷，所以测试无法读到
    /// IPv6/UDP 头，也无法自行重算校验和。能收到回包本身就是校验和正确的证明：
    /// Linux 会在交付前丢弃校验和错误的 IPv6 UDP 包。
    #[test]
    #[ignore] // Requires root, Linux, and XDP support on lo.
    fn ipv6_cache_hit_positive() {
        let port: u16 = 5651;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/v6-hit-{port}");
        let _ = std::fs::remove_file(versioned_pin_path(&pin));
        let _lock = super::LO_XDP_LOCK.lock().unwrap_or_else(|p| p.into_inner());

        let mut manager = XdpManager::new(&config_for(&pin), port).expect("load and attach");
        let mut cache = manager.take_cache();

        let name = "v6.example.";
        let cached = cached_reply(name);
        let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1);
        let value = CacheValue::new_positive(&cached, now_ktime_ns() + 30_000_000_000);
        cache.insert(&key, &value).expect("insert entry");

        let socket = UdpSocket::bind("[::1]:0").expect("bind v6 sender");
        let query_id: u16 = 0x2468;
        socket
            .send_to(&query_for(name, query_id), ("::1", port))
            .expect("send query");
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let mut buf = [0u8; 2048];
        let (len, _) = socket
            .recv_from(&mut buf)
            .expect("v6 cached reply not received; a wrong UDP checksum is dropped before delivery");
        let reply = &buf[..len];

        let mut expected = cached;
        expected[..2].copy_from_slice(&query_id.to_be_bytes());
        assert_eq!(
            reply, expected.as_slice(),
            "the socket delivers the DNS payload; only the transaction id is patched"
        );

        drop(cache);
        drop(manager);
        let _ = std::fs::remove_file(versioned_pin_path(&pin));
    }
}

#[cfg(target_os = "linux")]
static LO_XDP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
```

Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_ipv6_test -- --ignored`
Expected: FAIL（v6 包被 PASS 到无人监听的端口，`recv_from` 超时）。

- [ ] **Step 2: protocol.rs 增加 IPv6 头**

```rust
pub(crate) const ETH_P_IPV6: u16 = 0x86DD;
pub(crate) const IPV6_HDR_LEN: usize = 40;
pub(crate) const IPV6_NH_UDP: u8 = 17;

#[repr(C)]
pub(crate) struct Ipv6Hdr {
    pub ver_tc_flow: u32,
    pub payload_len: u16,
    pub next_header: u8,
    pub hop_limit: u8,
    pub saddr: [u8; 16],
    pub daddr: [u8; 16],
}
```

并在 `swap_u32` 之后加入：

```rust
/// 交换两个 16 字节地址（四对 u64）。
#[inline(always)]
pub(crate) fn swap_addr16(p: *mut u8, a: usize, b: usize) {
    unsafe {
        let a0 = *(p.add(a) as *const u64);
        let a1 = *(p.add(a + 8) as *const u64);
        let b0 = *(p.add(b) as *const u64);
        let b1 = *(p.add(b + 8) as *const u64);
        *(p.add(a) as *mut u64) = b0;
        *((p.add(a) + 8) as *mut u64) = b1;
        *(p.add(b) as *mut u64) = a0;
        *((p.add(b) + 8) as *mut u64) = a1;
    }
}
```

- [ ] **Step 3: 新增 checksum.rs**

```rust
//! IPv6 UDP 校验和与 RFC 1624 增量更新。

use crate::protocol::{IPV6_NH_UDP, read_u16_be};

#[inline(always)]
fn fold(mut sum: u32) -> u16 {
    sum = (sum & 0xFFFF) + (sum >> 16);
    sum = (sum & 0xFFFF) + (sum >> 16);
    let checksum = !(sum as u16);
    if checksum == 0 { 0xFFFF } else { checksum }
}

/// 从零计算 IPv6 UDP 校验和。`dns_len` 必须在 `dns + dns_len <= end` 证明之后调用。
/// `inline(always)` 是为了让 verifier 看到调用方对 `dns_len` 的 `<= 512` 范围约束。
#[inline(always)]
pub(crate) fn udp6_checksum(
    dns: usize,
    end: usize,
    ip: *const u8,
    udp: *const u8,
    dns_len: usize,
) -> Result<u16, ()> {
    let mut sum = 0u32;
    let mut i = 8usize;
    while i < 40 {
        sum += read_u16_be(ip, i) as u32;
        i += 2;
    }
    sum += (8 + dns_len) as u32;
    sum += IPV6_NH_UDP as u32;
    sum += read_u16_be(udp, 0) as u32;
    sum += read_u16_be(udp, 2) as u32;
    sum += read_u16_be(udp, 4) as u32;

    let src = dns as *const u8;
    let mut off = 0usize;
    while off + 8 <= dns_len {
        if dns + off + 8 > end {
            return Err(());
        }
        sum += read_u16_be(src, off) as u32;
        sum += read_u16_be(src, off + 2) as u32;
        sum += read_u16_be(src, off + 4) as u32;
        sum += read_u16_be(src, off + 6) as u32;
        off += 8;
    }
    while off + 2 <= dns_len {
        if dns + off + 2 > end {
            return Err(());
        }
        sum += read_u16_be(src, off) as u32;
        off += 2;
    }
    if off < dns_len {
        if dns + off + 1 > end {
            return Err(());
        }
        let byte = unsafe { *(src.add(off)) } as u32;
        sum += byte << 8;
    }
    Ok(fold(sum))
}
```

在 `main.rs` 顶部加 `mod checksum;`（位于 `mod cache;` 之前，按字母序）。

- [ ] **Step 4: cache.rs 接受 IPv6**

把步骤 2 的常量与结构加入 import：

```rust
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_HDR_LEN, IPV6_NH_UDP, IpHdr,
    Ipv6Hdr, UDP_HDR_LEN, UdpHdr, read_u16_be, swap_addr16, swap_u16, swap_u32, write_u16_be,
};
use crate::checksum::udp6_checksum;
```

把 `run` 里 Ethernet 之后到 UDP 之前的解析改成按协议分支；IPv4 分支逐字保留原有检查，IPv6 分支：

```rust
    let (ip_offset, ip_hdr_len, ipv6) = match u16::from_be(eth.h_proto) {
        ETH_P_IP => { /* 原 IPv4 检查逐字保留 */ (ETH_HDR_LEN, ip_hdr_len, false) }
        ETH_P_IPV6 => {
            let ip6_offset = ETH_HDR_LEN;
            if data + ip6_offset + IPV6_HDR_LEN > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip6 = unsafe { &*((data + ip6_offset) as *const Ipv6Hdr) };
            if ip6.next_header != IPV6_NH_UDP {
                return Ok((xdp_action::XDP_PASS, None));
            }
            (ip6_offset, IPV6_HDR_LEN, true)
        }
        _ => return Ok((xdp_action::XDP_PASS, None)),
    };
```

`udp_offset = ip_offset + ip_hdr_len` 及之后的 DNS 门控、hash、查找、TTL 全部不动。
最后的重写改为：

```rust
    if ipv6 {
        finalize_headers_v6(ctx, ip_offset, udp_offset, new_dns_len)?;
    } else {
        finalize_headers_v4(ctx, ip_hdr_len, udp_offset, new_dns_len, txid)?;
    }
```

新增 `finalize_headers_v6`：

```rust
#[inline(always)]
pub(crate) fn finalize_headers_v6(
    ctx: &XdpContext,
    ip_offset: usize,
    udp_offset: usize,
    new_dns_len: usize,
) -> Result<(), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    if data + ETH_HDR_LEN > end {
        error!(ctx, "ethernet header missing after resize");
        return Err(());
    }
    let eth = data as *mut u8;
    swap_u32(eth, 0, 6);
    swap_u16(eth, 4, 10);

    if data + ip_offset + IPV6_HDR_LEN > end {
        error!(ctx, "ipv6 header missing after resize");
        return Err(());
    }
    let ip = (data + ip_offset) as *mut u8;
    swap_addr16(ip, 8, 24);
    write_u16_be(ip, 4, (UDP_HDR_LEN + new_dns_len) as u16);

    if data + udp_offset + UDP_HDR_LEN > end {
        error!(ctx, "udp header missing after resize");
        return Err(());
    }
    let udp = (data + udp_offset) as *mut u8;
    swap_u16(udp, 0, 2);
    write_u16_be(udp, 4, (UDP_HDR_LEN + new_dns_len) as u16);
    write_u16_be(udp, 6, 0);

    let checksum = udp6_checksum(
        data + udp_offset + UDP_HDR_LEN,
        end,
        (data + ip_offset) as *const u8,
        udp as *const u8,
        new_dns_len,
    )?;
    write_u16_be(udp, 6, checksum);
    Ok(())
}
```

`finalize_headers_v4` 保持原逻辑，只改名为 `pub(crate)`。`copy_chunk` 的 import 留在 `cache.rs`（`write_cached_reply` 在 `dns.rs` 内使用它，需在 `dns.rs` import，而不是 `cache.rs`；若 `cache.rs` 未直接使用则删掉，交由 `cargo clippy` 的 unused import 检查兜底）。

- [ ] **Step 5: 容器编译 eBPF**

Run: `cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none`
Expected: PASS。若 verifier 预算或类型错误，按 spec §15 的退路再拆阶段，不在本步骤临时改写设计。

- [ ] **Step 6: 跑 IPv6 集成测试**

Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_ipv6_test -- --ignored`
Expected: PASS。

- [ ] **Step 7: red-check 校验和**

临时把 `finalize_headers_v6` 中写校验和的两行改成只写 `0`，重跑 Step 5 与 Step 6。
Expected: `ipv6_cache_hit_positive` 收不到回包（Linux 丢弃校验和错误的 v6 包）。恢复代码。

- [ ] **Step 8: 提交**

```bash
git add xdp/doggy-dns-xdp-ebpf/src/protocol.rs xdp/doggy-dns-xdp-ebpf/src/checksum.rs xdp/doggy-dns-xdp-ebpf/src/cache.rs xdp/doggy-dns-xdp-ebpf/src/main.rs crates/doggy-dns-xdp/tests/xdp_ipv6_test.rs
git commit -m "feat(xdp): replay cached replies over IPv6 with UDP checksum"
```

---

### Task 6: eBPF ACL 阶段与尾调用

**Files:**
- Create: `xdp/doggy-dns-xdp-ebpf/src/acl.rs`
- Modify: `xdp/doggy-dns-xdp-ebpf/src/main.rs`

**Interfaces:**
- Consumes: `cache::finalize_headers_v4`、`cache::finalize_headers_v6`（Task 4/5）、`protocol::{...}`、`dns::{DNS_FLAG_RD, DNS_FLAG_CD, DNS_HDR_LEN}`。
- Produces: 程序 `dns_xdp_acl`；maps `ACL_CONFIG`、`ACL_ALLOW_V4`、`ACL_DENY_V4`、`ACL_ALLOW_V6`、`ACL_DENY_V6`、`PROGS`；`Outcome::{AclRefused, AclDropped}`。

- [ ] **Step 1: 加 map 与计数**

`main.rs` 的 map 区追加：

```rust
#[map]
static ACL_CONFIG: Array<AclRuntimeConfig> = Array::with_max_entries(1, 0);

#[map]
static ACL_ALLOW_V4: LpmTrie<[u8; 4], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_DENY_V4: LpmTrie<[u8; 4], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_ALLOW_V6: LpmTrie<[u8; 16], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static ACL_DENY_V6: LpmTrie<[u8; 16], u32> = LpmTrie::with_max_entries(ACL_TRIE_MAX_ENTRIES, 0);

#[map]
static PROGS: ProgramArray = ProgramArray::with_max_entries(1, 0);
```

import 改为：

```rust
use aya_ebpf::{
    bindings::xdp_action,
    macros::{map, xdp},
    maps::{Array, LpmTrie, LruHashMap, PerCpuArray, ProgramArray},
    programs::XdpContext,
};
use doggy_dns_xdp_abi::{
    ACL_TRIE_MAX_ENTRIES, AclRuntimeConfig, CacheKey, CacheValue, XdpRuntimeConfig, XdpStats,
};
```

`Outcome` 增加 `AclRefused`、`AclDropped`，`record` 增加：

```rust
            Outcome::AclRefused => (*stats).acl_refused += 1,
            Outcome::AclDropped => (*stats).acl_dropped += 1,
```

并新增入口（`dns_xdp` 保留）：

```rust
#[xdp]
pub fn dns_xdp_acl(ctx: XdpContext) -> u32 {
    let (action, outcome) = match acl::run(&ctx) {
        Ok(result) => result,
        Err(()) => (xdp_action::XDP_DROP, Some(Outcome::Drop)),
    };
    if let Some(outcome) = outcome {
        record(outcome);
    }
    action
}
```

顶部加 `mod acl;`。

两个 `#[xdp]` 入口同处一个 `xdp` section 是可行的：aya-obj 的 `parse_programs` 遍历该 section 的
每个 Text 符号各生成一个程序，并按函数名索引，所以用户态用 `program_mut("dns_xdp")` /
`program_mut("dns_xdp_acl")` 取用。凡是会被两个程序共用的辅助函数都标 `#[inline(always)]`，
避免它作为独立 Text 符号被误当成程序。

- [ ] **Step 2: 新建 acl.rs**

```rust
//! ACL 阶段：解析 L2-L4、查 LPM trie、内核拒绝或丢弃，放行后尾调用缓存阶段。

use crate::cache::{MAX_UDP_DNS_LEN, finalize_headers_v4, finalize_headers_v6};
use crate::dns::{DNS_FLAG_CD, DNS_FLAG_RD, DNS_HDR_LEN};
use crate::protocol::{
    ETH_HDR_LEN, ETH_P_IP, ETH_P_IPV6, EthHdr, IPPROTO_UDP, IPV6_HDR_LEN, IPV6_NH_UDP, IpHdr,
    Ipv6Hdr, UDP_HDR_LEN, read_u16_be, write_u16_be,
};
use crate::{
    ACL_ALLOW_V4, ACL_ALLOW_V6, ACL_CONFIG, ACL_DENY_V4, ACL_DENY_V6, Outcome, PROGS, XDP_CONFIG,
};
use aya_ebpf::bindings::xdp_action;
use aya_ebpf::maps::lpm_trie::Key;
use aya_ebpf::programs::XdpContext;
use aya_log_ebpf::warn;
use doggy_dns_xdp_abi::{
    ACL_DENY_ACTION_DROP, ACL_DENY_ACTION_REFUSE, AclRuntimeConfig, PROG_INDEX_CACHE,
};

const DNS_FLAG_QR: u16 = 0x8000;
const DNS_OPCODE_MASK: u16 = 0x7800;
const DNS_RCODE_REFUSED: u16 = 0x0005;

pub(crate) fn run(ctx: &XdpContext) -> Result<(u32, Option<Outcome>), ()> {
    let data = ctx.data();
    let end = ctx.data_end();

    if data + ETH_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let eth = unsafe { &*(data as *const EthHdr) };
    let (ip_offset, ip_hdr_len, src4, src6) = match u16::from_be(eth.h_proto) {
        ETH_P_IP => {
            if data + ETH_HDR_LEN + core::mem::size_of::<IpHdr>() > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip = unsafe { &*((data + ETH_HDR_LEN) as *const IpHdr) };
            if ip.protocol != IPPROTO_UDP {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip_hdr_len = (ip.ihl() as usize) * 4;
            if ip_hdr_len < 20 || data + ETH_HDR_LEN + ip_hdr_len > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            if read_u16_be((data + ETH_HDR_LEN) as *const u8, 6) & 0x3FFF != 0 {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let src_ptr = (data + ETH_HDR_LEN + 12) as *const u8;
            let mut src = [0u8; 4];
            let mut i = 0usize;
            while i < 4 {
                src[i] = unsafe { *src_ptr.add(i) };
                i += 1;
            }
            (ETH_HDR_LEN, ip_hdr_len, Some(src), None)
        }
        ETH_P_IPV6 => {
            if data + ETH_HDR_LEN + IPV6_HDR_LEN > end {
                return Ok((xdp_action::XDP_PASS, None));
            }
            let ip6 = unsafe { &*((data + ETH_HDR_LEN) as *const Ipv6Hdr) };
            if ip6.next_header != IPV6_NH_UDP {
                return Ok((xdp_action::XDP_PASS, None));
            }
            (ETH_HDR_LEN, IPV6_HDR_LEN, None, Some(ip6.saddr))
        }
        _ => return Ok((xdp_action::XDP_PASS, None)),
    };

    let udp_offset = ip_offset + ip_hdr_len;
    if data + udp_offset + UDP_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let udp = unsafe { &*((data + udp_offset) as *const UdpHdr) };
    let Some(config) = XDP_CONFIG.get(0) else {
        warn!(ctx, "XDP_CONFIG entry 0 missing, passing packet");
        return Ok((xdp_action::XDP_PASS, None));
    };
    if u16::from_be(udp.dest) != config.dns_port {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let Some(acl) = ACL_CONFIG.get(0) else {
        warn!(ctx, "ACL_CONFIG entry 0 missing, passing to cache stage");
        unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE) };
        return Ok((xdp_action::XDP_PASS, None));
    };
    if acl.enabled == 0 {
        unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE) };
        return Ok((xdp_action::XDP_PASS, None));
    }

    match decide(acl, src4, src6) {
        ACL_DENY_ACTION_REFUSE => {
            refuse(ctx, data, end, ip_offset, ip_hdr_len, udp_offset, src6.is_some())
        }
        ACL_DENY_ACTION_DROP => Ok((xdp_action::XDP_DROP, Some(Outcome::AclDropped))),
        _ => {
            unsafe { PROGS.tail_call(ctx, PROG_INDEX_CACHE) };
            Ok((xdp_action::XDP_PASS, None))
        }
    }
}

fn decide(acl: &AclRuntimeConfig, src4: Option<[u8; 4]>, src6: Option<[u8; 16]>) -> u8 {
    let (v4, v6) = match (src4, src6) {
        (Some(addr), _) => (Some(addr), None),
        (None, Some(addr)) => match mapped_v4(&addr) {
            Some(mapped) => (Some(mapped), None),
            None => (None, Some(addr)),
        },
        (None, None) => (None, None),
    };

    let denied = v4.is_some_and(|addr| hit4(&ACL_DENY_V4, addr))
        || v6.is_some_and(|addr| hit6(&ACL_DENY_V6, addr));
    if denied {
        return acl.deny_action;
    }
    let allowed = v4.is_some_and(|addr| hit4(&ACL_ALLOW_V4, addr))
        || v6.is_some_and(|addr| hit6(&ACL_ALLOW_V6, addr));
    if allowed {
        return 0;
    }
    if acl.default_deny != 0 {
        acl.deny_action
    } else {
        0
    }
}

#[inline(always)]
fn hit4(trie: &aya_ebpf::maps::LpmTrie<[u8; 4], u32>, addr: [u8; 4]) -> bool {
    trie.get(&Key::new(32, addr)).is_some()
}

#[inline(always)]
fn hit6(trie: &aya_ebpf::maps::LpmTrie<[u8; 16], u32>, addr: [u8; 16]) -> bool {
    trie.get(&Key::new(128, addr)).is_some()
}

/// `::ffff:a.b.c.d` 归一成 IPv4，与用户态 `normalize` 一致。
fn mapped_v4(addr: &[u8; 16]) -> Option<[u8; 4]> {
    let mut i = 0usize;
    while i < 10 {
        if addr[i] != 0 {
            return None;
        }
        i += 1;
    }
    if addr[10] != 0xFF || addr[11] != 0xFF {
        return None;
    }
    Some([addr[12], addr[13], addr[14], addr[15]])
}

fn refuse(
    ctx: &XdpContext,
    data: usize,
    end: usize,
    ip_offset: usize,
    ip_hdr_len: usize,
    udp_offset: usize,
    ipv6: bool,
) -> Result<(u32, Option<Outcome>), ()> {
    let dns_offset = udp_offset + UDP_HDR_LEN;
    if data + dns_offset + DNS_HDR_LEN > end {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let dns = (data + dns_offset) as *const u8;
    let old_flags = read_u16_be(dns, 2);
    let qdcount = read_u16_be(dns, 4);
    let arcount = read_u16_be(dns, 10);
    if old_flags & DNS_FLAG_QR != 0 || qdcount != 1 || arcount != 0 {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let udp_len = read_u16_be((data + udp_offset) as *const u8, 4) as usize;
    if !(UDP_HDR_LEN..=MAX_UDP_DNS_LEN).contains(&udp_len) {
        return Ok((xdp_action::XDP_PASS, None));
    }
    let old_dns_len = udp_len - UDP_HDR_LEN;
    if dns_offset + old_dns_len > end {
        return Ok((xdp_action::XDP_PASS, None));
    }

    let txid = read_u16_be(dns, 0);
    let flags =
        DNS_FLAG_QR | (old_flags & (DNS_OPCODE_MASK | DNS_FLAG_RD | DNS_FLAG_CD)) | DNS_RCODE_REFUSED;
    let dns_mut = dns as *mut u8;
    write_u16_be(dns_mut, 2, flags);
    write_u16_be(dns_mut, 6, 0);
    write_u16_be(dns_mut, 8, 0);
    write_u16_be(dns_mut, 10, 0);

    if ipv6 {
        finalize_headers_v6(ctx, ip_offset, udp_offset, old_dns_len)?;
    } else {
        finalize_headers_v4(ctx, ip_hdr_len, udp_offset, old_dns_len, txid)?;
    }
    Ok((xdp_action::XDP_TX, Some(Outcome::AclRefused)))
}
```

- [ ] **Step 3: 容器编译**

Run: `cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none`
Expected: PASS（没有 verifier 加载，只有编译）。

- [ ] **Step 4: 现有集成测试仍通过（loader 尚未切换）**

Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored`
Expected: 23 个用例 PASS；此时 attach 的仍是 `dns_xdp`，ACL map 由 ELF 创建但不被使用。

- [ ] **Step 5: 记录静态指令数**

Run: `readelf -SW xdp/target/bpfel-unknown-none/release/doggy-dns-xdp-ebpf | grep -E ' (xdp|xdp\.acl) '`
Expected: 记录两个程序节的字节数，Task 11 写入文档。

- [ ] **Step 6: 提交**

```bash
git add xdp/doggy-dns-xdp-ebpf/src/main.rs xdp/doggy-dns-xdp-ebpf/src/acl.rs
git commit -m "feat(xdp): add kernel ACL stage with tail call into the cache"
```

---

### Task 7: 用户态 XdpAcl、双程序加载与 PROGS 填充

**Files:**
- Create: `crates/doggy-dns-xdp/src/acl.rs`
- Modify: `crates/doggy-dns-xdp/src/lib.rs`
- Modify: `crates/doggy-dns-xdp/src/types.rs`
- Modify: `crates/doggy-dns-xdp/src/program.rs`
- Modify: `src/xdp/linux.rs`
- Modify: `crates/doggy-dns-xdp/tests/xdp_integration_test.rs`（helper 签名）

**Interfaces:**
- Consumes: ABI（Task 1）、`CompiledAcl` 访问器（Task 3）、eBPF map/程序名（Task 6）。
- Produces: `XdpAcl::from_ebpf`、`XdpAcl::apply(&mut self, &CompiledAcl) -> Result<(), String>`；`XdpManager::new(&XdpConfig, u16, &AclConfig)`、`XdpManager::take_acl() -> XdpAcl`。

- [ ] **Step 1: 新建 src/acl.rs**

```rust
//! ACL map 句柄：把用户态编译后的策略写成四棵 LPM trie 加一个配置项。

use anyhow::{Context as _, Result};
use aya::Pod;
use aya::maps::lpm_trie::{Key, LpmTrie};
use aya::maps::{Array, Map, MapData};
use doggy_dns_basic::acl::{AclAction, AclDefault, Cidr, CompiledAcl};
use doggy_dns_xdp_abi::{ACL_DENY_ACTION_DROP, ACL_DENY_ACTION_REFUSE, AclRuntimeConfig};
use std::net::IpAddr;

pub struct XdpAcl {
    config: Array<MapData, AclRuntimeConfig>,
    allow_v4: LpmTrie<MapData, [u8; 4], u32>,
    deny_v4: LpmTrie<MapData, [u8; 4], u32>,
    allow_v6: LpmTrie<MapData, [u8; 16], u32>,
    deny_v6: LpmTrie<MapData, [u8; 16], u32>,
}

impl XdpAcl {
    pub fn from_ebpf(ebpf: &mut aya::Ebpf) -> Result<Self> {
        fn take(ebpf: &mut aya::Ebpf, name: &str) -> Result<Map> {
            ebpf.take_map(name)
                .with_context(|| format!("{name} map not found in ELF"))
        }
        Ok(Self {
            config: Array::try_from(take(ebpf, "ACL_CONFIG")?)
                .context("ACL_CONFIG has an unexpected value type")?,
            allow_v4: LpmTrie::try_from(take(ebpf, "ACL_ALLOW_V4")?)
                .context("ACL_ALLOW_V4 has an unexpected key or value type")?,
            deny_v4: LpmTrie::try_from(take(ebpf, "ACL_DENY_V4")?)
                .context("ACL_DENY_V4 has an unexpected key or value type")?,
            allow_v6: LpmTrie::try_from(take(ebpf, "ACL_ALLOW_V6")?)
                .context("ACL_ALLOW_V6 has an unexpected key or value type")?,
            deny_v6: LpmTrie::try_from(take(ebpf, "ACL_DENY_V6")?)
                .context("ACL_DENY_V6 has an unexpected key or value type")?,
        })
    }

    /// 先在关闭状态下重建规则，最后一步才启用：任何中途失败都让内核保持直通，
    /// 由用户态继续判定。
    pub fn apply(&mut self, policy: &CompiledAcl) -> Result<(), String> {
        let disabled = AclRuntimeConfig {
            enabled: 0,
            default_deny: 0,
            deny_action: 0,
            _pad: 0,
        };
        self.config
            .set(0, &disabled, 0)
            .map_err(|error| format!("disable kernel ACL: {error}"))?;

        clear(&mut self.allow_v4)?;
        clear(&mut self.deny_v4)?;
        clear(&mut self.allow_v6)?;
        clear(&mut self.deny_v6)?;
        for rule in policy.allow() {
            self.insert(rule, true)?;
        }
        for rule in policy.deny() {
            self.insert(rule, false)?;
        }

        let config = AclRuntimeConfig {
            enabled: u8::from(policy.enabled()),
            default_deny: u8::from(policy.default() == AclDefault::Deny),
            deny_action: match policy.action() {
                AclAction::Refuse => ACL_DENY_ACTION_REFUSE,
                AclAction::Drop => ACL_DENY_ACTION_DROP,
            },
            _pad: 0,
        };
        self.config
            .set(0, &config, 0)
            .map_err(|error| format!("enable kernel ACL: {error}"))
    }

    fn insert(&mut self, rule: &Cidr, allow: bool) -> Result<(), String> {
        let prefix = u32::from(rule.prefix());
        match rule.network() {
            IpAddr::V4(address) => {
                let trie = if allow {
                    &mut self.allow_v4
                } else {
                    &mut self.deny_v4
                };
                trie.insert(&Key::new(prefix, address.octets()), &1u32, 0)
                    .map_err(|error| format!("insert ACL rule {address}/{prefix}: {error}"))
            }
            IpAddr::V6(address) => {
                let trie = if allow {
                    &mut self.allow_v6
                } else {
                    &mut self.deny_v6
                };
                trie.insert(&Key::new(prefix, address.octets()), &1u32, 0)
                    .map_err(|error| format!("insert ACL rule {address}/{prefix}: {error}"))
            }
        }
    }
}

fn clear<K: Pod>(trie: &mut LpmTrie<MapData, K, u32>) -> Result<(), String> {
    let keys = trie
        .keys()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("list ACL keys: {error}"))?;
    for key in keys {
        trie.remove(&key)
            .map_err(|error| format!("remove ACL key: {error}"))?;
    }
    Ok(())
}
```

- [ ] **Step 2: 导出与 ABI 重导出**

`lib.rs` 增加：

```rust
#[cfg(target_os = "linux")]
pub mod acl;
#[cfg(target_os = "linux")]
pub use acl::XdpAcl;
```

`types.rs` 的 `pub use doggy_dns_xdp_abi::{...}` 列表加入 `AclRuntimeConfig`。

- [ ] **Step 3: program.rs 加载两个程序**

`XdpManager::new` 签名改为：

```rust
pub fn new(config: &XdpConfig, dns_port: u16, acl: &AclConfig) -> Result<Self>
```

在 `XDP_CONFIG` 写完之后、`load_dns_program` 之前加入：

```rust
        let mut progs: ProgramArray<MapData> = ProgramArray::try_from(
            ebpf.take_map("PROGS")
                .context("PROGS map not found in ELF")?,
        )
        .context("PROGS has an unexpected value type")?;

        let mut acl_maps = XdpAcl::from_ebpf(&mut ebpf)?;
        let compiled = acl
            .compile()
            .map_err(|error| anyhow::anyhow!("invalid acl config: {error}"))?;
        acl_maps
            .apply(&compiled)
            .map_err(|error| anyhow::anyhow!("failed to seed kernel ACL: {error}"))?;
```

程序加载改为：

```rust
        let cache_program: &mut Xdp = ebpf
            .program_mut("dns_xdp")
            .context("dns_xdp program not found")?
            .try_into()
            .context("dns_xdp is not an XDP program")?;
        cache_program
            .load()
            .context("failed to load dns_xdp cache program")?;
        {
            let fd = cache_program
                .fd()
                .context("dns_xdp has no program file descriptor")?;
            progs.set(PROG_INDEX_CACHE, fd, 0)
                .context("failed to fill PROGS with the cache program")?;
        }

        let program: &mut Xdp = ebpf
            .program_mut("dns_xdp_acl")
            .context("dns_xdp_acl program not found")?
            .try_into()
            .context("dns_xdp_acl is not an XDP program")?;
        program
            .load()
            .context("failed to load dns_xdp_acl program")?;
        let link_id = if config.attach_mode == XdpAttachMode::Auto {
            let iface_c =
                CString::new(iface.as_str()).context("interface name contains a NUL byte")?;
            Some(
                program
                    .attach(iface_c.as_c_str(), XdpMode::Default)
                    .context(format!("failed to attach XDP to interface {iface}"))?,
            )
        } else {
            None
        };
```

结构体增加字段并实现 `take_acl`：

```rust
    acl: Option<XdpAcl>,
    _progs: ProgramArray<MapData>,
```

最终构造改为：

```rust
        Ok(Self {
            _ebpf: ebpf,
            _link: link_id,
            cache: Some(cache),
            stats: Some(stats),
            acl: Some(acl_maps),
            _progs: progs,
            logger,
            interface: iface,
        })
```

```rust
    pub fn take_acl(&mut self) -> XdpAcl {
        self.acl
            .take()
            .expect("XDP ACL maps already taken or were never initialized")
    }
```

`log_cache_provenance` 不变。import 增加：

```rust
use aya::maps::ProgramArray;
use doggy_dns_basic::acl::AclConfig;
use doggy_dns_xdp_abi::PROG_INDEX_CACHE;
use crate::acl::XdpAcl;
```

`load_dns_program` 函数删除，改由上面的两段内联加载取代。

- [ ] **Step 4: linux.rs 传入 ACL 并保留句柄**

`Xdp` 增加 `acl: Option<XdpAcl>`。`init` 中：

```rust
    match XdpManager::new(&config.xdp, config.server.port, &config.acl) {
        Ok(mut mgr) => {
            let acl_maps = mgr.take_acl();
            ...
            tracing::info!(
                interface = %mgr.interface,
                attach_mode = %config.xdp.attach_mode,
                refresh_mode = %config.xdp.refresh_mode,
                refresh_lease_secs = config.xdp.refresh_lease_secs,
                acl_enabled = config.acl.enabled,
                "XDP fast path enabled"
            );
            Xdp {
                manager: Some(mgr),
                purge,
                acl: Some(acl_maps),
            }
        }
```

失败分支与关闭分支补 `acl: None`。

- [ ] **Step 5: 测试 helper 签名**

`tests/xdp_integration_test.rs` 的 `attach_lo`：

```rust
        match XdpManager::new(config, port, &doggy_dns_basic::acl::AclConfig::default()) {
```

`tests/xdp_ipv6_test.rs` 的调用：

```rust
        let mut manager = XdpManager::new(
            &config_for(&pin),
            port,
            &doggy_dns_basic::acl::AclConfig::default(),
        )
        .expect("load and attach");
```

- [ ] **Step 6: 编译与现有测试**

Run: `cargo check --workspace --features xdp`
Run: `cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none`
Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored`
Expected: 全部 PASS；ACL 默认关闭，行为与之前一致。

- [ ] **Step 7: 提交**

```bash
git add crates/doggy-dns-xdp/src/acl.rs crates/doggy-dns-xdp/src/lib.rs crates/doggy-dns-xdp/src/types.rs crates/doggy-dns-xdp/src/program.rs src/xdp/linux.rs crates/doggy-dns-xdp/tests/xdp_integration_test.rs crates/doggy-dns-xdp/tests/xdp_ipv6_test.rs
git commit -m "feat(xdp): load the ACL stage, fill PROGS, and seed kernel ACL maps"
```

---

### Task 8: core 同步钩子与启动接线

**Files:**
- Modify: `crates/doggy-dns-core/src/security/acl.rs`
- Modify: `crates/doggy-dns-core/src/security/mod.rs`
- Modify: `src/xdp/linux.rs`
- Modify: `src/xdp/stub.rs`
- Modify: `src/main.rs`
- Test: `crates/doggy-dns-core/tests/acl_kernel_test.rs`

**Interfaces:**
- Consumes: `XdpAcl`（Task 7）、`CompiledAcl` 访问器（Task 3）。
- Produces: `AclKernelSink` trait、`Acl::attach_kernel(Arc<dyn AclKernelSink>)`；`Xdp::take_acl_sink(&mut self)`。

- [ ] **Step 1: 写 core 失败测试**

新建 `crates/doggy-dns-core/tests/acl_kernel_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault, CompiledAcl};
use doggy_dns_core::security::{Acl, AclKernelSink};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Recording(Mutex<Vec<(bool, usize, usize)>>);

impl AclKernelSink for Recording {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        self.0
            .lock()
            .expect("recording lock")
            .push((policy.enabled(), policy.allow().len(), policy.deny().len()));
        Ok(())
    }
}

struct Failing;

impl AclKernelSink for Failing {
    fn apply(&self, _policy: &CompiledAcl) -> Result<(), String> {
        Err("map full".to_string())
    }
}

fn enabled_policy() -> AclConfig {
    AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".to_string()],
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

#[test]
fn set_and_reset_push_the_policy_to_the_sink() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    let sink = Arc::new(Recording::default());
    acl.attach_kernel(sink.clone());

    acl.set(enabled_policy()).expect("policy compiles");
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1, 0)]
    );

    acl.reset();
    assert_eq!(
        sink.0.lock().expect("recording lock").as_slice(),
        &[(true, 1, 0), (false, 0, 0)]
    );
}

#[test]
fn invalid_policy_never_reaches_the_sink() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    let sink = Arc::new(Recording::default());
    acl.attach_kernel(sink.clone());

    let mut invalid = enabled_policy();
    invalid.allow = vec!["not-a-cidr".to_string()];
    assert!(acl.set(invalid).is_err());
    assert!(sink.0.lock().expect("recording lock").is_empty());
}

#[test]
fn sink_failure_does_not_roll_back_the_userspace_policy() {
    let acl = Acl::new(AclConfig::default()).expect("default policy");
    acl.attach_kernel(Arc::new(Failing));

    acl.set(enabled_policy()).expect("userspace policy still applies");
    assert_eq!(
        acl.check("1.2.3.4".parse().expect("addr")),
        doggy_dns_basic::acl::AclDecision::Refuse
    );
}
```

Run: `cargo test -p doggy-dns-core --test acl_kernel_test`
Expected: FAIL，缺少 trait / attach_kernel。

- [ ] **Step 2: 实现 trait 与同步**

`security/acl.rs` 顶部 import 增加 `CompiledAcl`，并加入：

```rust
/// 内核 ACL 的同步出口。实现方负责在失败时让内核保持关闭（直通），
/// 用户态策略仍是事实源。
pub trait AclKernelSink: Send + Sync {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String>;
}
```

`Acl` 增加字段：

```rust
    kernel: OnceLock<Arc<dyn AclKernelSink>>,
```

`new` 中初始化 `kernel: OnceLock::new()`，import `std::sync::OnceLock`。

增加方法：

```rust
    /// 挂上内核同步出口。只在启动时调用一次；之后的 set/reset 都在写锁内推送。
    pub fn attach_kernel(&self, sink: Arc<dyn AclKernelSink>) {
        if self.kernel.set(sink).is_err() {
            tracing::warn!("acl kernel sink already attached; keeping the first one");
        }
    }
```

`install` 末尾、释放写锁之前加入：

```rust
        if let Some(sink) = self.kernel.get() {
            if let Err(error) = sink.apply(&effective.compiled) {
                tracing::warn!(
                    %error,
                    "failed to sync ACL to the XDP kernel map; kernel ACL stays disabled and \
                     the userspace policy remains authoritative"
                );
            }
        }
```

`security/mod.rs` 改为：

```rust
pub use acl::{Acl, AclKernelSink, AclStatus};
```

- [ ] **Step 3: binary 适配器与接线**

`src/xdp/linux.rs` 加入：

```rust
use doggy_dns_basic::acl::CompiledAcl;
use doggy_dns_core::security::AclKernelSink;
use doggy_dns_xdp::XdpAcl;

struct KernelAcl(Mutex<XdpAcl>);

impl AclKernelSink for KernelAcl {
    fn apply(&self, policy: &CompiledAcl) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "XDP ACL handle poisoned".to_string())?
            .apply(policy)
    }
}
```

`Xdp` 增加：

```rust
    /// 把 ACL map 句柄交给 core 的同步钩子，只成功一次。
    pub fn take_acl_sink(&mut self) -> Option<Arc<dyn AclKernelSink>> {
        self.acl.take().map(|maps| {
            Arc::new(KernelAcl(Mutex::new(maps))) as Arc<dyn AclKernelSink>
        })
    }
```

`src/xdp/stub.rs` 增加同签名方法：

```rust
    pub fn take_acl_sink(
        &mut self,
    ) -> Option<Arc<dyn doggy_dns_core::security::AclKernelSink>> {
        None
    }
```

`src/main.rs` 在 `Acl::new(...)` 之后、构造 handler 之前加入：

```rust
    // The kernel ACL mirror is attached before any query can arrive. A failed
    // attach only means userspace enforces the policy alone.
    if let Some(sink) = xdp.take_acl_sink() {
        acl.attach_kernel(sink);
    }
```

- [ ] **Step 4: 运行测试与编译**

Run: `cargo test -p doggy-dns-core --test acl_kernel_test`
Run: `cargo check --workspace --features xdp`
Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored`
Expected: 全部 PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-core/src/security/acl.rs crates/doggy-dns-core/src/security/mod.rs crates/doggy-dns-core/tests/acl_kernel_test.rs src/xdp/linux.rs src/xdp/stub.rs src/main.rs
git commit -m "feat(acl): sync runtime policy into the XDP kernel maps"
```

---

### Task 9: ACL 内核集成测试（含 IPv6 与动态更新）

**Files:**
- Test: `crates/doggy-dns-xdp/tests/xdp_acl_test.rs`

**Interfaces:**
- Consumes: `XdpManager::new(..., &AclConfig)`、`take_acl()`、`XdpAcl::apply`、`acl_refused`/`acl_dropped` 计数。

- [ ] **Step 1: 写测试文件**

```rust
#![allow(clippy::disallowed_methods)]

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
    use doggy_dns_basic::{XdpAttachMode, XdpConfig, XdpRefreshMode};
    use doggy_dns_xdp::XdpManager;
    use doggy_dns_xdp::cache::{make_cache_key, now_ktime_ns};
    use doggy_dns_xdp::pin::versioned_pin_path;
    use doggy_dns_xdp::stats::XdpStatsReader;
    use doggy_dns_xdp::types::{CacheValue, XdpStats};
    use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::Name;
    use std::net::UdpSocket;
    use std::str::FromStr;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Duration;

    static LO_LOCK: Mutex<()> = Mutex::new(());

    fn config_for(pin: &str) -> XdpConfig {
        XdpConfig {
            enabled: true,
            interface: "lo".to_string(),
            cache_size: 1024,
            positive_ttl: 30,
            negative_ttl: 30,
            refresh_mode: XdpRefreshMode::Stale,
            refresh_lease_secs: 2,
            attach_mode: XdpAttachMode::Auto,
            pin_path: pin.to_string(),
        }
    }

    fn policy(
        default: AclDefault,
        allow: &[&str],
        deny: &[&str],
        action: AclAction,
    ) -> AclConfig {
        AclConfig {
            enabled: true,
            default,
            allow: allow.iter().map(|rule| (*rule).to_string()).collect(),
            deny: deny.iter().map(|rule| (*rule).to_string()).collect(),
            action,
        }
    }

    fn attach(config: &XdpConfig, port: u16, acl: &AclConfig, _lock: &MutexGuard<'static, ()>) -> XdpManager {
        XdpManager::new(config, port, acl).expect("load and attach XDP")
    }

    fn query(name: &str, id: u16) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut question = Query::new();
        question.set_name(Name::from_str(name).expect("name"));
        message.add_query(question);
        message.to_vec().expect("serialize query")
    }

    fn cached_reply(name: &str) -> Vec<u8> {
        let mut message = Message::new(0x1234, MessageType::Response, OpCode::Query);
        message.metadata.response_code = ResponseCode::NoError;
        let mut question = Query::new();
        question.set_name(Name::from_str(name).expect("name"));
        message.add_query(question);
        message.to_vec().expect("serialize reply")
    }

    fn insert_cached(cache: &mut doggy_dns_xdp::cache::DnsCacheMap, name: &str) {
        let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1);
        let value = CacheValue::new_positive(&cached_reply(name), now_ktime_ns() + 30_000_000_000);
        cache.insert(&key, &value).expect("insert entry");
    }

    fn send_from(source: &str, dest: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        let socket = UdpSocket::bind(source).expect("bind sender");
        socket.send_to(bytes, dest).expect("send");
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        let mut buf = [0u8; 2048];
        socket.recv_from(&mut buf).ok().map(|(len, _)| buf[..len].to_vec())
    }

    fn assert_refused(reply: &[u8]) {
        let message = Message::from_vec(reply).expect("parse REFUSED");
        assert_eq!(message.response_code(), ResponseCode::Refused);
        assert!(!message.metadata.authoritative, "ACL refusal is AA=0");
        assert!(!message.metadata.recursion_available, "ACL refusal is RA=0");
        assert_eq!(message.queries().len(), 1);
        assert!(message.answers().is_empty());
    }

    fn wait_for_stats(
        stats: &XdpStatsReader,
        done: impl Fn(&XdpStats) -> bool,
    ) -> XdpStats {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = stats.snapshot().expect("read stats");
            if done(&snapshot) || std::time::Instant::now() >= deadline {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn cleanup(pin: &str) {
        let _ = std::fs::remove_file(versioned_pin_path(pin));
    }

    #[test]
    #[ignore]
    fn acl_refuse_answers_a_cached_name() {
        let port: u16 = 5701;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-refuse-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "cached.example.");

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("cached.example.", 0x5555),
        )
        .expect("kernel should answer REFUSED");
        assert_refused(&reply);
        let snapshot = wait_for_stats(&stats, |s| s.acl_refused >= 1);
        assert!(snapshot.acl_refused >= 1);

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_drop_sends_nothing() {
        let port: u16 = 5702;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-drop-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Drop);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("drop.example.", 0x5556),
        );
        assert!(reply.is_none(), "drop must not answer");
        let snapshot = wait_for_stats(&stats, |s| s.acl_dropped >= 1);
        assert!(snapshot.acl_dropped >= 1);

        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_allow_hits_and_deny_wins_over_allow() {
        let port: u16 = 5703;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-allow-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(
            AclDefault::Allow,
            &["127.0.0.0/8"],
            &["127.0.0.2/32"],
            AclAction::Refuse,
        );
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "allow.example.");

        let denied = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("allow.example.", 0x5557),
        )
        .expect("deny must win over allow");
        assert_refused(&denied);

        let allowed = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("allow.example.", 0x5558),
        )
        .expect("allowed client should hit the cache");
        let message = Message::from_vec(&allowed).expect("parse hit");
        assert_eq!(message.response_code(), ResponseCode::NoError);

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_dynamic_apply_flips_a_cached_name() {
        let port: u16 = 5704;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-dyn-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let open = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &open, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "flip.example.");

        let first = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x5559),
        )
        .expect("open policy should hit");
        assert_eq!(
            Message::from_vec(&first).expect("parse").response_code(),
            ResponseCode::NoError
        );

        let mut acl_maps = manager.take_acl();
        let closed = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        acl_maps
            .apply(&closed.compile().expect("policy compiles"))
            .expect("apply closed policy");

        let second = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x555A),
        )
        .expect("closed policy refuses even a cached name");
        assert_refused(&second);

        acl_maps
            .apply(&open.compile().expect("policy compiles"))
            .expect("apply open policy");
        let third = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x555B),
        )
        .expect("open policy hits again");
        assert_eq!(
            Message::from_vec(&third).expect("parse").response_code(),
            ResponseCode::NoError
        );

        drop(acl_maps);
        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_edns_query_from_denied_client_reaches_userspace() {
        let port: u16 = 5705;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-edns-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let _manager = attach(&config_for(&pin), port, &acl, &lock);

        let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let mut message = Message::new(0x555C, MessageType::Query, OpCode::Query);
        let mut question = Query::new();
        question.set_name(Name::from_str("edns.example.").expect("name"));
        message.add_query(question);
        let mut edns = hickory_proto::op::Edns::new();
        edns.set_max_payload(1232);
        message.set_edns(edns);
        let bytes = message.to_vec().expect("serialize");

        let socket = UdpSocket::bind("127.0.0.2:0").expect("sender");
        socket
            .send_to(&bytes, ("127.0.0.1", port))
            .expect("send EDNS query");
        let mut buf = [0u8; 2048];
        let (len, _) = listener
            .recv_from(&mut buf)
            .expect("denied EDNS query must reach userspace");
        assert_eq!(&buf[..len], bytes.as_slice());

        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_refuses_ipv6() {
        let port: u16 = 5706;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-v6-{port}");
        cleanup(&pin);
        let lock = LO_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let _manager = attach(&config_for(&pin), port, &acl, &lock);

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6acl.example.", 0x555D),
        )
        .expect("IPv6 refusal should be answered in kernel");
        assert_refused(&reply);

        cleanup(&pin);
    }
}
```

Run: `cargo check -p doggy-dns-xdp --tests --features xdp`（先编译）
Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored`
Expected: 全部 PASS。

- [ ] **Step 2: red-check**

临时把 `acl::decide` 的返回值强制为 `0`（allow），重跑 `acl_refuse_answers_a_cached_name`。
Expected: 收到缓存命中而不是 `REFUSED`，测试失败。恢复代码。
再把 `mapped_v4` 的调用去掉（v6 只查 v6 trie），`acl_refuses_ipv6` 仍然通过（因为 policy 无规则、default deny），
所以改为把 IPv6 分支的 `decide` 强制 allow，确认 `acl_refuses_ipv6` 失败。恢复代码。

- [ ] **Step 3: 提交**

```bash
git add crates/doggy-dns-xdp/tests/xdp_acl_test.rs
git commit -m "test(xdp): cover kernel ACL decisions, dynamic updates, and IPv6"
```

---

### Task 10: 行为契约与文档

**Files:**
- Modify: `AGENTS.md`
- Modify: `docs/xdp.md`
- Modify: `docs/configuration.md`
- Modify: `docs/architecture.md`
- Modify: `docs/observability.md`
- Modify: `docs/development.md`
- Modify: `crates/doggy-dns-control/README.md`
- Modify: `.github/workflows/xdp-ci.yml`

- [ ] **Step 1: AGENTS.md**

把 Admission 段的 ACL 条目替换为：

```markdown
- ACL: listener-wide, `deny` wins, then `allow`, then `default`. `refuse`
  answers `REFUSED` with `AA=0`/`RA=0`; `drop` sends nothing. It runs before
  the opcode and EDNS checks. UDP is also enforced in XDP before the cache:
  `drop` is a kernel `XDP_DROP`, and a plain query is answered in kernel.
  EDNS/TSIG, non-`QUERY` and malformed UDP are passed to userspace, where the
  same policy refuses them. Runtime `set_acl`/reset is not persisted; a failed
  kernel sync leaves the kernel side disabled and userspace authoritative.
```

在 XDP 段（“XDP applies the same gates...”之前）插入：

```markdown
- XDP is two programs: `dns_xdp_acl` (attached) parses IPv4/IPv6 UDP, checks
  the source against the ACL LPM tries, and tail-calls `dns_xdp` (cache) for
  allowed traffic; a failed tail call passes the packet. IPv4 and IPv6 share
  cache entries; an IPv6 hit is replayed with a freshly computed UDP checksum.
  IPv6 extension headers and fragments are passed to userspace. `set_acl` and
  `reset` rebuild the kernel maps (disable, rebuild, enable) inside the ACL
  writer lock.
```

- [ ] **Step 2: docs/xdp.md**

运行图开头的步骤区改为：

```text
        |   0  eth / IPv4 or IPv6 / UDP, no fragment?   no -> XDP_PASS      |
        |      dport == XDP_CONFIG.dns_port?            no -> XDP_PASS      |
        |  0a  ACL enabled? deny -> action; allow/default -> tail call      |
        |      drop: XDP_DROP + acl_dropped                                 |
        |      refuse: plain query -> kernel REFUSED + acl_refused          |
        |      allow: bpf_tail_call(PROGS, 0) -> cache program              |
        |  1  QR=0 and QDCOUNT=1?                        no -> XDP_PASS      |
```

并把图下方流程表的 `1`–`8` 标注为“cache program（尾调用目标）”。

在 “Kernel side” 列表追加：

```markdown
- **Two programs.** `dns_xdp_acl` is the attached one: it parses L2–L4, applies
  the ACL, and tail-calls `dns_xdp` for allowed traffic. The split gives each
  program its own 1,000,000-instruction verifier budget; a failed tail call
  falls back to `XDP_PASS`, never a drop.
- **ACL maps.** `ACL_CONFIG` {enabled, default_deny, deny_action} plus four LPM
  tries (allow/deny × IPv4/IPv6). Deny is looked up before allow, matching the
  userspace `deny` → `allow` → `default` order; `::ffff:a.b.c.d` sources use the
  IPv4 tries. The maps are not pinned: a restart reseeds them from `[acl]`.
- **Kernel refusal.** Only a plain query (`QR=0`, `QDCOUNT=1`, `ARCOUNT=0`)
  whose full DNS message is in the frame is rewritten into `REFUSED`
  (`QDCOUNT` and the question kept, `AN/NS/AR=0`, `AA=RA=0`, opcode/RD/CD
  preserved). Everything else is passed so userspace can refuse it.
- **IPv6 replay.** The cache key has no address family, so IPv4 and IPv6 share
  entries. An IPv6 hit swaps the 16-byte addresses, rewrites the payload and
  UDP lengths, and computes the mandatory UDP checksum over the whole DNS
  message in 8-byte chunks; a computed zero is written as `0xFFFF`. Extension
  headers and fragments are passed to userspace.
- **Counters.** `acl_refused` / `acl_dropped` join the per-CPU stats map and the
  `dns.xdp.queries` metric; userspace `acl.denied` / `acl.dropped` cover only
  traffic that reached userspace.
```

把 Limitations 中 “XDP hits bypass the ACL for the whole stale period.” 改为：

```markdown
  XDP hits now obey the ACL; the kernel replay path refuses or drops them the
  same way as a miss.
```

并追加两条限制：

```markdown
- **IPv6 extension headers and fragments are not cached** — only a bare
  `next_header = 17` IPv6 packet is parsed; anything else is passed to
  userspace and answered there.
- **Kernel ACL counters are metrics, not MCP state** — `get_runtime_status`
  keeps reporting the userspace `denied`/`dropped` counters only.
```

- [ ] **Step 3: docs/configuration.md**

把 `[acl]` 说明中的 “XDP cache hits are replayed by the kernel and bypass this
policy...” 整段替换为：

```markdown
When `[xdp]` is enabled, the policy is also written into the kernel ACL maps:
UDP IPv4/IPv6 queries are filtered before the cache, `drop` becomes `XDP_DROP`,
and a plain query is answered with a kernel `REFUSED`. EDNS, non-`QUERY` and
malformed UDP still reach userspace and are refused there. The kernel copy is
rebuilt on every `set_acl`/`reset`; if a map write fails the kernel side stays
disabled (pass-through) and a WARN is logged, while the userspace policy remains
authoritative. Runtime changes through the MCP `set_acl` tool are process state
only: they do not modify this file and do not survive a restart.
```

- [ ] **Step 4: docs/architecture.md**

Request flow 第 0 步替换为：

```markdown
0. **ACL check**: the listener-wide policy runs before the opcode and EDNS
   checks. `deny` wins, then `allow`, then `default`; `refuse` answers
   `REFUSED` with `AA=0`/`RA=0`, `drop` sends nothing. For UDP the same policy
   is mirrored into XDP: `dns_xdp_acl` drops or refuses before the cache and
   tail-calls the cache program for allowed traffic. EDNS, non-`QUERY` and
   malformed UDP still reach userspace and are refused there. The policy can be
   replaced through the control-plane `set_acl` tool, which also rebuilds the
   kernel maps.
```

- [ ] **Step 5: docs/observability.md**

第 241 行的 label 列表改成：

```markdown
| `dns.xdp.queries` | counter | `1` | `dns.xdp.result` (`hit`, `negative_hit`, `stale_hit`, `miss`, `expired`, `drop`, `acl_refused`, `acl_dropped`) |
```

并在 `dns.xdp.queries` 的说明段追加：

```markdown
`acl_refused` counts kernel-generated `REFUSED` replies and `acl_dropped` counts
kernel drops; refusals and drops that reach userspace are not included.
```

- [ ] **Step 6: crates/doggy-dns-control/README.md**

把 “restores the listener-wide user-space ACL” 改为：

```markdown
restores the listener-wide ACL and, when the XDP fast path is enabled, rebuilds
the kernel ACL maps in the same call
```

在 `set_acl` 小节末尾追加：

```markdown
When `[xdp].enabled` is on, the same call rewrites the kernel ACL maps. The map
rebuild happens with the kernel filter disabled, so a failure leaves XDP passing
UDP to userspace (which still enforces the new policy) and logs a warning; the
tool still reports the policy as applied.
```

- [ ] **Step 7: CI 与开发文档接线（新增测试必须进 CI）**

`.github/workflows/xdp-ci.yml` 的 `xdp-integration-test` job，在 `Run XDP purge and refresh-write tests`
之后追加：

```yaml
      - name: Run XDP IPv6 and ACL tests
        run: |
          sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_ipv6_test -- --ignored --nocapture
          sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored --nocapture
```

`docs/development.md` 里 XDP 特权测试命令处补上这两个测试文件；`AGENTS.md` 的
“Build & Test Commands” 在 `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored`
之后补一行：

```bash
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_ipv6_test --test xdp_acl_test -- --ignored
```

- [ ] **Step 8: 提交**

```bash
git add AGENTS.md docs/xdp.md docs/configuration.md docs/architecture.md docs/observability.md docs/development.md crates/doggy-dns-control/README.md .github/workflows/xdp-ci.yml
git commit -m "docs: describe kernel ACL, tail-call split, and IPv6 replay"
```

---

### Task 11: 最终校验与静态测量

**Files:**
- Modify: `docs/benchmarks/xdp-kernel-hot-path.md`

- [ ] **Step 1: 跑完整校验门**

```bash
cargo fmt --all -- --check
(cd xdp && cargo fmt --all -- --check)
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --features xdp
cargo bench --no-run --workspace
# Linux-only 模块与真实 eBPF 程序必须在容器里验证：
podman exec -e PATH=/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin xdp-acl-work \
  cargo clippy -p doggy-dns-xdp --all-targets -- -D warnings
```

Expected: 全部 PASS。若本地 clippy 版本比 CI 新导致历史 lint，先在 `main` 上确认是否既有问题，不要顺手改无关代码。

- [ ] **Step 2: 测静态指令数**

```bash
cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none
readelf -SW target/bpfel-unknown-none/release/doggy-dns-xdp-ebpf | grep -E ' (xdp|xdp\.acl) '
cd ..
```

Expected: 两个程序节的字节数；除以 8 得到指令数。

- [ ] **Step 3: 跑全部内核集成测试**

```bash
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_ipv6_test -- --ignored
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored
```

Expected: 三个文件全部 PASS；记录每个文件的用例数。

- [ ] **Step 4: 把测量写进 benchmark 文档**

在 `docs/benchmarks/xdp-kernel-hot-path.md` 末尾新增：

```markdown
## ACL split and IPv6 replay

Measured on <日期> with the pinned toolchain in `localhost/xdp-gcc:snap`.

| Program | `xdp` section bytes | Instructions |
|---------|---------------------|--------------|
| `dns_xdp_acl` | <readelf 值> | <值 / 8> |
| `dns_xdp` (cache) | <readelf 值> | <值 / 8> |

The ACL stage and the cache stage are separate verifier units because a tail
call resets the 1,000,000-instruction processed budget. The ACL stage adds two
LPM lookups per packet (deny, then allow) and, only for a denied plain query, a
header rewrite plus one header-finalize pass. The IPv6 cache path adds one
8-byte-block checksum loop over at most 512 bytes.
```

把 `<日期>`、`<readelf 值>`、`<值 / 8>` 替换为 Step 2 的真实输出。若某个程序接近 verifier 上限，在此记录并按 spec §15 的退路拆分，不能只写“正常”。

- [ ] **Step 5: 提交**

```bash
git add docs/benchmarks/xdp-kernel-hot-path.md
git commit -m "docs(bench): record ACL and cache program sizes"
```

---

## Self-Review

**Spec coverage:**

| Spec 小节 | 任务 |
|---|---|
| §4 语义（内核 ACL 范围、拒绝条件） | Task 6 |
| §5 ABI 与 map | Task 1、Task 6 |
| §6 程序结构与尾调用 | Task 4、Task 6、Task 7 |
| §7 IPv4/IPv6 REFUSED | Task 6（`acl::refuse` 调用 `finalize_headers_v4/v6`） |
| §8 IPv6 缓存与校验和 | Task 5 |
| §9 动态更新、失败语义、启动播种 | Task 7（播种）、Task 8（同步） |
| §10 代码分层 | Task 4–8 |
| §11 计数与可观测 | Task 1、Task 2、Task 10 |
| §12 配置（无新字段） | Task 10 |
| §13 测试 | Task 3、Task 8、Task 9、Task 11 |
| §14 文档 | Task 10、Task 11 |
| §15 风险与备选 | Task 5 Step 5、Task 11 Step 4 |
| §16 验收 | Task 11 |

**与 spec 的两处实现收敛（以本计划为准）：**

1. Spec §7.3 写的 IPv6 拒绝“增量更新校验和”改为复用 `finalize_headers_v6` 的全量校验和。
   理由：回包只有一次、长度 ≤ 512 字节；复用同一条正确的代码路径，且不假设客户端的
   原始校验和有效。`checksum` 模块因此只保留一个 `udp6_checksum`。
2. Spec §9.2 的 map 写入顺序不变，但 `apply` 位于 binary 适配器的 `Mutex<XdpAcl>` 内，
   不是 `XdpAcl` 自己再套一层锁；串行化点仍然只有一处（`Acl::install` 的写锁 + 适配器锁）。

**Placeholder scan:** 计划中除 Task 11 Step 4 的三个 `<...>`（必须由真实 `readelf` 输出替换）
外没有待填内容；步骤里的代码块均为可直接落地的片段。

**类型一致性:** `AclRuntimeConfig`、`ACL_DENY_ACTION_*`、`PROG_INDEX_CACHE`、
`ACL_TRIE_MAX_ENTRIES`、`XdpAcl::apply(&CompiledAcl)`、`XdpManager::new(&XdpConfig, u16, &AclConfig)`、
`take_acl()`、`AclKernelSink::apply(&CompiledAcl)` 在 Task 1–9 中名称与签名一致。

## Review Round（执行前）

执行前复核（对照 spec、仓库事实与本地环境）发现并修正：

| # | 问题 | 修正 |
|---|---|---|
| 1 | Task 5 的 IPv6 测试按原始帧偏移断言并重算 UDP 校验和 | UDP socket 只交付 DNS 载荷；改为断言 DNS 载荷，“能收到回包”本身即证明校验和正确，删除校验和辅助函数 |
| 2 | Task 5 的缓存回包用 `Message::new` 构造 | 改用 `Message::error_msg`，与现有 `xdp_cache_hit_positive` 的 RD/CD 语义一致 |
| 3 | Task 2 漏了 `scripts/perf_ab.py` 的 48 字节 / `<6Q` 解码 | 新增 Step 3b，改为 64 字节 / `<8Q` 并累加两个新计数 |
| 4 | 新测试文件不会在 CI 运行 | Task 10 新增 Step 7，接入 `xdp-ci.yml`、`docs/development.md`、`AGENTS.md` 命令段 |
| 5 | 缺 eBPF 工作区格式门与容器验证配方 | Global Constraints 补 `cd xdp && cargo fmt --all -- --check`、容器配方、Linux-only 模块的容器 clippy |
| 6 | 未说明两个 `#[xdp]` 入口能否同处一个 section | Task 6 Step 1 注明 aya-obj 按 section 内 Text 符号生成程序；共用辅助函数标 `#[inline(always)]` |

跨任务接口无冲突：Task 1→2（ABI 字段）、Task 3→7/8（访问器）、Task 4→5→6（模块与 `finalize_headers_v4/v6`）、
Task 6→7（map 名与程序名）、Task 7→8/9（`XdpAcl` 与 `XdpManager::new` 签名）。

