# flush_cache MCP 工具实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为控制面新增 `flush_cache` MCP 工具，按域名（可选记录类型）或全量清理 XDP 内核缓存与 forward/native resolver 缓存，支持 `clear` 与 `refresh` 两种策略。

**Architecture:** control crate 定义 async `CacheAdmin` trait 与工具契约；binary 侧适配器组合三个 seam：XDP 清理（fd dup 的 `DnsCacheMap`）、resolver 清理（`doggy-dns-plugin` 的 `CachePurge` trait）、进程内重新解析（`doggy-dns-core` 新增的 `resolve_in_process`）。`clear` 先清 resolver 再删 XDP；`refresh` 先清 resolver 再经完整 handler 管线解析、由既有 middleware 覆盖 XDP。

**Tech Stack:** Rust 2024、rmcp 3.12（MCP 工具）、aya 0.16（BPF map 遍历/删除）、hickory 0.26.4（`Resolver::clear_cache` / `clear_lookup_cache`、`Request::from_bytes`）、tokio。

**Spec:** `docs/superpowers/specs/2026-12-01-cache-purge-mcp-design.md`

## Global Constraints

- 禁止 `.unwrap()`（CI `-D warnings`、`.clippy.toml` 拦截）；产品代码用 `expect("reason")` 或 `?`，测试文件在 crate 根加 `#![allow(clippy::disallowed_methods)]`。
- 禁止 `std::time::Instant` / `std::thread::sleep` / `std::env::set_var`。
- 测试放 `tests/` 或 `crates/*/tests/`，不写 inline `#[cfg(test)]` 模块。
- 格式化 `cargo fmt --all -- --check`；lint `cargo clippy --all-features --all-targets -- -D warnings`。
- 默认记录类型集合固定为 `["A","AAAA","CNAME","TXT","MX"]`（`DEFAULT_FLUSH_RECORD_TYPES`）。
- 不新增配置项；不改 BPF ABI、内核程序、TTL/rotation 语义。
- clear 与 refresh 的执行顺序固定：**先 resolver、后 XDP**。
- 提交信息沿用仓库风格（`feat(control): ...`、`feat(xdp): ...`）。
- 每个任务提交前做一次变异验证：临时移除被验证的关键逻辑（删除/覆盖/清缓存），确认新测试变红，再恢复并复跑。

## File Structure

| 文件 | 责任 |
|------|------|
| `crates/doggy-dns-xdp/src/cache.rs` | `name_hash`、`PurgeFilter`、`matches_filter`（跨平台纯逻辑） |
| `crates/doggy-dns-xdp/src/cache/bpf_map.rs` | `DnsCacheMap::purge`（Linux，keys/remove） |
| `crates/doggy-dns-xdp/tests/cache_test.rs` | 哈希与过滤纯逻辑测试 |
| `crates/doggy-dns-xdp/tests/purge_test.rs` | 真实 LRU map 上的 purge（root + `--ignored`） |
| `crates/doggy-dns-plugin/src/cache_purge.rs` | `CachePurge` trait |
| `crates/doggy-dns-plugin/src/builtin/{forward,native}.rs` | trait 实现 |
| `crates/doggy-dns-plugin/tests/cache_purge_test.rs` | 本地 mock upstream 验证按名/按类型清理 |
| `crates/doggy-dns-core/src/handler.rs` | `resolve_in_process` + `impl RequestHandler for Arc<DoggyDnsHandler>` |
| `crates/doggy-dns-core/tests/refresh_test.rs` | 进程内解析 rcode 与上游请求计数 |
| `crates/doggy-dns-control/src/cache_control.rs` | `CacheAdmin` trait、outcome、`CacheAdminError`、默认类型 |
| `crates/doggy-dns-control/src/server.rs` | `flush_cache` 工具、`FlushCacheArgs`、`FlushStrategy` |
| `crates/doggy-dns-control/src/state.rs` / `lib.rs` | `cache_control` 注入 |
| `crates/doggy-dns-control/tests/*` | mock `CacheAdmin` 的契约测试 |
| `src/control_plane.rs` | `XdpCachePurge` seam trait、`Caches` 适配器、`build_cache_admin` |
| `src/xdp/linux.rs` / `src/xdp/stub.rs` | `Xdp::take_cache_purge`（linux 实现 / stub 返回 None） |
| `src/plugins.rs` | 返回 `AuthorityBuild { watchers, chain, caches }` |
| `src/dns.rs` / `src/main.rs` | `Arc<DoggyDnsHandler>` 共享与装配 |
| `docs/configuration.md`、`crates/doggy-dns-control/README.md`、`docs/xdp.md`、`README.md` | 工具文档 |

---

### Task 1: XDP 名字哈希与清理过滤（纯逻辑）

**Files:**
- Modify: `crates/doggy-dns-xdp/src/cache.rs`
- Test: `crates/doggy-dns-xdp/tests/cache_test.rs`

**Interfaces:**
- Produces:
  - `pub fn name_hash(name: &Name) -> u64` —— 小写 wire FNV-1a 64，与 `make_cache_key(...).name_hash` 一致。
  - `pub struct PurgeFilter { pub name_hashes: HashSet<u64>, pub qtypes: HashSet<u16> }`
  - `pub fn matches_filter(key: &CacheKey, filter: &PurgeFilter) -> bool` —— `name_hash` ∈ 集合且 `(qtype_class >> 16) as u16` ∈ qtypes（qclass 不参与）。

- [ ] **Step 1: 写失败测试**

在 `crates/doggy-dns-xdp/tests/cache_test.rs` 追加（文件已有 `#![allow(clippy::disallowed_methods)]` 与 `use hickory_proto::rr::Name;` 等导入，缺的自行补齐）：

```rust
use doggy_dns_xdp::cache::{matches_filter, make_cache_key, name_hash, PurgeFilter};
use doggy_dns_xdp::types::CacheKey;
use std::collections::HashSet;
use std::str::FromStr;

#[test]
fn name_hash_matches_make_cache_key() {
    for text in ["example.com.", "Example.COM.", "a.b.c.", ".", "web-app.DEFAULT_GROUP.public.nacos.local."] {
        let name = Name::from_str(text).expect("valid name");
        let key = make_cache_key(&name, 1, 1);
        assert_eq!(name_hash(&name), key.name_hash, "wire hash for {text}");
    }
}

#[test]
fn name_hash_is_case_insensitive() {
    let lower = Name::from_str("example.com.").expect("valid name");
    let upper = Name::from_str("EXAMPLE.COM.").expect("valid name");
    assert_eq!(name_hash(&lower), name_hash(&upper));
}

fn filter(names: &[&str], qtypes: &[u16]) -> PurgeFilter {
    PurgeFilter {
        name_hashes: names
            .iter()
            .map(|n| name_hash(&Name::from_str(n).expect("valid name")))
            .collect::<HashSet<_>>(),
        qtypes: qtypes.iter().copied().collect(),
    }
}

#[test]
fn matches_filter_requires_name_and_type() {
    let target = Name::from_str("a.example.com.").expect("valid name");
    let other = Name::from_str("b.example.com.").expect("valid name");
    let f = filter(&["a.example.com."], &[1, 28]);

    assert!(matches_filter(&make_cache_key(&target, 1, 1), &f), "A IN matches");
    assert!(matches_filter(&make_cache_key(&target, 28, 1), &f), "AAAA IN matches");
    assert!(!matches_filter(&make_cache_key(&target, 15, 1), &f), "MX not requested");
    assert!(!matches_filter(&make_cache_key(&other, 1, 1), &f), "other name excluded");
}

#[test]
fn matches_filter_ignores_query_class() {
    let name = Name::from_str("a.example.com.").expect("valid name");
    let f = filter(&["a.example.com."], &[1]);
    let key: CacheKey = make_cache_key(&name, 1, 3); // CH class
    assert!(matches_filter(&key, &f));
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-xdp --test cache_test`
Expected: 编译失败，`name_hash` / `matches_filter` / `PurgeFilter` 未定义。

- [ ] **Step 3: 实现**

在 `cache.rs` 中把现有 wire 编码与哈希抽成 `name_hash`，`make_cache_key` 调用它（保留原有注释与 `debug_assert`）：

```rust
/// Hash of the lowercased wire form of `name` (FNV-1a 64).
pub fn name_hash(name: &Name) -> u64 {
    let mut storage = MaybeUninit::<[u8; Name::MAX_LENGTH + 2]>::uninit();
    let wire = storage.as_mut_ptr().cast::<u8>();
    let mut pos = 0;
    for label in name.iter() {
        unsafe { *wire.add(pos) = label.len() as u8 };
        pos += 1;
        for &byte in label {
            unsafe { *wire.add(pos) = byte.to_ascii_lowercase() };
            pos += 1;
        }
    }
    unsafe { *wire.add(pos) = 0 };
    pos += 1;
    debug_assert!(pos <= Name::MAX_LENGTH, "wire name {pos} bytes");
    let wire = unsafe { slice::from_raw_parts(wire, pos) };
    fnv1a_64(wire)
}

pub fn make_cache_key(name: &Name, qtype: u16, qclass: u16) -> CacheKey {
    CacheKey {
        name_hash: name_hash(name),
        qtype_class: ((qtype as u32) << 16) | (qclass as u32),
        _pad: 0,
    }
}

/// Name (all qtypes) plus requested qtypes for a per-name purge.
pub struct PurgeFilter {
    pub name_hashes: HashSet<u64>,
    pub qtypes: HashSet<u16>,
}

/// Whether `key` names one of the filtered names with one of the filtered types.
pub fn matches_filter(key: &CacheKey, filter: &PurgeFilter) -> bool {
    filter.name_hashes.contains(&key.name_hash) && filter.qtypes.contains(&((key.qtype_class >> 16) as u16))
}
```

补充 imports：`use std::collections::HashSet;`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p doggy-dns-xdp --test cache_test`
Expected: PASS（旧用例全部保持通过）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-xdp/src/cache.rs crates/doggy-dns-xdp/tests/cache_test.rs
git commit -m "feat(xdp): expose name_hash and purge filter"
```

---

### Task 2: `DnsCacheMap::purge`（真实 LRU map）

**Files:**
- Modify: `crates/doggy-dns-xdp/src/cache/bpf_map.rs`
- Test: `crates/doggy-dns-xdp/tests/purge_test.rs`（新建，`#[ignore]`，root）

**Interfaces:**
- Consumes: Task 1 的 `PurgeFilter`、`matches_filter`。
- Produces: `pub fn purge(&mut self, filter: Option<&PurgeFilter>) -> Result<u64>` —— `None` 全删；`Some` 只删匹配条目；返回删除条数；并发淘汰导致的 `NotFound` 容忍，其余错误上抛。

- [ ] **Step 1: 写失败测试（ignored，root）**

创建 `crates/doggy-dns-xdp/tests/purge_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

// Requires Linux + root (bpffs pin).
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test purge_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_xdp::cache::{make_cache_key, name_hash, DnsCacheMap, PurgeFilter};
    use doggy_dns_xdp::middleware::compute_cache_entry;
    use doggy_dns_xdp::cache::now_ktime_ns;
    use hickory_proto::op::ResponseCode;
    use hickory_proto::rr::Name;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::str::FromStr;

    const MAP_ENTRIES: u32 = 256;

    struct Fixture {
        cache: DnsCacheMap,
        pin: PathBuf,
        _ebpf: aya::Ebpf,
    }

    fn setup(tag: &str) -> Fixture {
        let pin = PathBuf::from(format!("/sys/fs/bpf/doggy-dns-purge-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_file(&pin);
        let elf_bytes = include_bytes!(env!("XDP_EBPF_ELF"));
        let mut ebpf = aya::EbpfLoader::new()
            .map_max_entries("DNS_CACHE", MAP_ENTRIES)
            .map_pin_path("DNS_CACHE", pin.clone())
            .load(elf_bytes)
            .expect("load the eBPF ELF (needs root)");
        let map = ebpf.take_map("DNS_CACHE").expect("DNS_CACHE map");
        let cache = DnsCacheMap::from_map(map).expect("wrap DNS_CACHE");
        Fixture { cache, pin, _ebpf: ebpf }
    }

    fn write(cache: &mut DnsCacheMap, name: &str, qtype: u16) {
        let name = Name::from_str(name).expect("valid name");
        let (key, value) = compute_cache_entry(
            &name,
            qtype,
            1,
            ResponseCode::NoError,
            &[0u8; 12],
            Some(30),
            30,
            now_ktime_ns(),
        );
        cache.insert(&key, &value).expect("insert entry");
    }

    #[test]
    #[ignore] // Requires root, Linux, bpffs.
    fn purge_removes_only_filtered_entries() {
        let mut f = setup("filtered");
        write(&mut f.cache, "a.example.com.", 1);
        write(&mut f.cache, "a.example.com.", 28);
        write(&mut f.cache, "a.example.com.", 15);
        write(&mut f.cache, "b.example.com.", 1);

        let filter = PurgeFilter {
            name_hashes: [name_hash(&Name::from_str("a.example.com.").expect("valid name"))]
                .into_iter()
                .collect::<HashSet<_>>(),
            qtypes: [1u16, 28].into_iter().collect(),
        };
        assert_eq!(f.cache.purge(Some(&filter)).expect("purge"), 2, "A + AAAA of a");

        let a_a = make_cache_key(&Name::from_str("a.example.com.").expect("n"), 1, 1);
        let a_mx = make_cache_key(&Name::from_str("a.example.com.").expect("n"), 15, 1);
        let b_a = make_cache_key(&Name::from_str("b.example.com.").expect("n"), 1, 1);
        assert!(f.cache.get(&a_a).expect("get").is_none());
        assert!(f.cache.get(&a_mx).expect("get").is_some(), "unrequested type stays");
        assert!(f.cache.get(&b_a).expect("get").is_some(), "other name stays");

        assert_eq!(f.cache.purge(None).expect("purge all"), 2, "remaining entries");
        assert!(f.cache.get(&b_a).expect("get").is_none());
        let _ = std::fs::remove_file(&f.pin);
    }

    #[test]
    #[ignore]
    fn purge_tolerates_missing_entries() {
        let mut f = setup("repeat");
        write(&mut f.cache, "c.example.com.", 1);
        assert_eq!(f.cache.purge(None).expect("first purge"), 1);
        assert_eq!(f.cache.purge(None).expect("second purge"), 0);
        let _ = std::fs::remove_file(&f.pin);
    }
}
```

- [ ] **Step 2: 运行确认编译失败**

Run: `cargo test -p doggy-dns-xdp --test purge_test --no-run`
Expected: 编译失败，`DnsCacheMap::purge` 不存在。

- [ ] **Step 3: 实现 `purge`**

在 `bpf_map.rs` 增加 imports `use crate::cache::{matches_filter, PurgeFilter};` 与 `use std::io;`，并添加方法：

```rust
    /// Delete every entry, or only those matching `filter`.
    ///
    /// Keys are snapshotted first: `bpf_map_get_next_key` skips or repeats when
    /// the map mutates mid-iteration, so deleting while iterating would leave
    /// gaps. A key evicted between the snapshot and the delete is not an error.
    pub fn purge(&mut self, filter: Option<&PurgeFilter>) -> Result<u64> {
        let keys: Vec<_> = self.inner.keys().collect::<Result<_, _>>()?;
        let mut removed = 0;
        for key in keys {
            if filter.is_some_and(|f| !matches_filter(&key, f)) {
                continue;
            }
            match self.inner.remove(&key) {
                Ok(()) => removed += 1,
                Err(aya::maps::MapError::SyscallError(e))
                    if e.io_error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(removed)
    }
```

（`Result` 为 `anyhow::Result`，`MapError` 经 `Into<anyhow::Error>` 传播；`aya::maps::MapError` 路径若编译不过，改为文件顶部 `use aya::maps::{..., MapError}` 后直接 `MapError::SyscallError`。）

- [ ] **Step 4: 运行测试**

Run: `cargo test -p doggy-dns-xdp --test purge_test --no-run`（确认编译）
Run: `sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test purge_test -- --ignored --nocapture`（有 root 时）
Expected: 编译通过；有 root 时 2 个用例 PASS；无 root 时用例被 ignore 跳过。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-xdp/src/cache/bpf_map.rs crates/doggy-dns-xdp/tests/purge_test.rs
git commit -m "feat(xdp): add cache purge by name and qtype"
```

---

### Task 3: resolver 层 `CachePurge`（plugin crate）

**Files:**
- Create: `crates/doggy-dns-plugin/src/cache_purge.rs`
- Modify: `crates/doggy-dns-plugin/src/lib.rs`
- Modify: `crates/doggy-dns-plugin/src/builtin/forward.rs`
- Modify: `crates/doggy-dns-plugin/src/builtin/native.rs`
- Test: `crates/doggy-dns-plugin/tests/cache_purge_test.rs`

**Interfaces:**
- Produces:
  - `pub trait CachePurge: Send + Sync { fn clear_all(&self); fn clear_name(&self, name: &Name, record_types: &[RecordType]); }`（`doggy_dns_plugin::CachePurge`）
  - `ForwardAuthority` / `NativeAuthority` 实现该 trait。

- [ ] **Step 1: 写失败测试**

创建 `crates/doggy-dns-plugin/tests/cache_purge_test.rs`（复用 `forward_test.rs` 的 mock 形态，增加请求计数）：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use doggy_dns_plugin::CachePurge;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType, rdata::A};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions, ZoneHandler};
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;

/// Mock upstream that answers every A query and counts the requests it saw.
async fn spawn_counting_mock() -> (SocketAddr, Arc<AtomicUsize>) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("bind");
    let addr = socket.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else { continue };
            let Some(query) = request.queries.first().cloned() else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut response = Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = true;
            response.metadata.recursion_available = true;
            response.metadata.response_code = ResponseCode::NoError;
            response.add_query(query.clone());
            response.add_answer(Record::from_rdata(query.name().clone(), 30, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))));
            let _ = socket.send_to(&response.to_vec().expect("encode"), src).await;
        }
    });
    (addr, hits)
}

async fn build_authority(upstream: SocketAddr) -> ForwardAuthority {
    ForwardAuthority::new(vec![upstream], 128, Duration::from_secs(30), Duration::from_secs(60))
        .await
        .expect("forward authority")
}

async fn lookup_a(authority: &ForwardAuthority) -> usize {
    let name = LowerName::from(Name::from_str("cache.test.").expect("name"));
    match authority.lookup(&name, RecordType::A, None, LookupOptions::default()).await {
        LookupControlFlow::Break(Ok(lookup)) => lookup.iter().count(),
        other => panic!("expected resolved lookup, got {other}"),
    }
}

#[tokio::test]
async fn clear_name_forces_a_refetch_for_that_type_only() {
    let (upstream, hits) = spawn_counting_mock().await;
    let authority = build_authority(upstream).await;
    let name = Name::from_str("cache.test.").expect("name");

    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "second lookup served from cache");

    authority.clear_name(&name, &[RecordType::A]);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "A refetched after clear_name");

    authority.clear_name(&name, &[RecordType::AAAA]);
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "unrequested type stays cached");

    authority.clear_all();
    assert_eq!(lookup_a(&authority).await, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 3, "clear_all drops everything");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-plugin --test cache_purge_test`
Expected: 编译失败，`doggy_dns_plugin::CachePurge` 未定义。

- [ ] **Step 3: 实现 trait 与两个 authority**

`src/cache_purge.rs`：

```rust
//! Response-cache purge contract over the forward/native resolver caches.

use hickory_proto::rr::{Name, RecordType};

/// Purges entries from one authority's hickory resolver cache.
///
/// `name` must be fully qualified: `clear_lookup_cache` builds its key through
/// `build_names`, whose search-list path produces non-FQDN keys that the cache
/// (written from wire queries) never holds.
pub trait CachePurge: Send + Sync {
    /// Drop every cached entry.
    fn clear_all(&self);
    /// Drop the `(name, type)` lookups for each requested type.
    fn clear_name(&self, name: &Name, record_types: &[RecordType]);
}
```

`src/lib.rs`：加 `pub mod cache_purge;` 与 `pub use cache_purge::CachePurge;`。

`forward.rs`（`native.rs` 完全相同，仅类型名不同）：

```rust
impl crate::CachePurge for ForwardAuthority {
    fn clear_all(&self) {
        self.resolver.clear_cache();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        for &rtype in record_types {
            self.resolver.clear_lookup_cache(name.clone(), rtype);
        }
    }
}
```

两文件已导入 `Name`、`RecordType`，无需新增 import。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p doggy-dns-plugin --test cache_purge_test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-plugin/src/cache_purge.rs crates/doggy-dns-plugin/src/lib.rs crates/doggy-dns-plugin/src/builtin/forward.rs crates/doggy-dns-plugin/src/builtin/native.rs crates/doggy-dns-plugin/tests/cache_purge_test.rs
git commit -m "feat(plugin): add resolver cache purge contract"
```

---

### Task 4: 进程内解析与共享 handler（core + binary dns）

**Files:**
- Modify: `crates/doggy-dns-core/src/handler.rs`
- Modify: `src/dns.rs`
- Modify: `src/main.rs`
- Test: `crates/doggy-dns-core/tests/refresh_test.rs`

**Interfaces:**
- Produces:
  - `pub async fn doggy_dns_core::handler::resolve_in_process(handler: &DoggyDnsHandler, name: &Name, rtype: RecordType) -> ResponseCode` —— 构造 wire 查询、走完整 `handle_request` 管线（middleware 在返回前写 XDP）、返回响应 rcode。
  - `impl RequestHandler for Arc<DoggyDnsHandler>` —— 让 `build_server` 接受共享句柄。
  - `src/dns.rs::start_server(dns_handle, config, handler: Arc<DoggyDnsHandler>)`。

- [ ] **Step 1: 写失败测试**

创建 `crates/doggy-dns-core/tests/refresh_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_core::handler::{resolve_in_process, AnswerRotation, DoggyDnsHandler};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::builtin::forward::ForwardAuthority;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType, rdata::A};
use hickory_server::server::RequestHandler;
use hickory_server::zone_handler::ZoneHandler;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UdpSocket;

async fn spawn_mock(rcode: ResponseCode) -> (SocketAddr, Arc<AtomicUsize>) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("bind");
    let addr = socket.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else { continue };
            let Some(query) = request.queries.first().cloned() else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut response = Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_available = true;
            response.metadata.response_code = rcode;
            response.add_query(query.clone());
            if rcode == ResponseCode::NoError {
                response.add_answer(Record::from_rdata(query.name().clone(), 30, RData::A(A(Ipv4Addr::new(192, 0, 2, 9)))));
            }
            let _ = socket.send_to(&response.to_vec().expect("encode"), src).await;
        }
    });
    (addr, hits)
}

async fn handler_with(upstream: SocketAddr) -> Arc<DoggyDnsHandler> {
    let forward = ForwardAuthority::new(vec![upstream], 128, Duration::from_secs(30), Duration::from_secs(60))
        .await
        .expect("forward authority");
    let handler: Arc<dyn ZoneHandler> = Arc::new(forward);
    let chain = AuthorityChain::new(vec![("forward".to_string(), handler)]);
    Arc::new(DoggyDnsHandler::new(Vec::new(), Arc::new(chain), false, AnswerRotation::new(false)))
}

#[tokio::test]
async fn resolve_in_process_reports_the_upstream_rcode() {
    let (upstream, hits) = spawn_mock(ResponseCode::NoError).await;
    let handler = handler_with(upstream).await;
    let name = Name::from_str("refresh.test.").expect("name");

    assert_eq!(resolve_in_process(&handler, &name, RecordType::A).await, ResponseCode::NoError);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // The resolver cache serves the second call; refresh itself is the caller's
    // purge, which this unit does not perform.
    assert_eq!(resolve_in_process(&handler, &name, RecordType::A).await, ResponseCode::NoError);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resolve_in_process_reports_servfail() {
    let (upstream, _hits) = spawn_mock(ResponseCode::ServFail).await;
    let handler = handler_with(upstream).await;
    let name = Name::from_str("broken.test.").expect("name");
    assert_eq!(resolve_in_process(&handler, &name, RecordType::A).await, ResponseCode::ServFail);
}

#[test]
fn shared_handler_implements_request_handler() {
    fn assert_handler<H: RequestHandler>(_: &H) {}
    let rt = tokio::runtime::Runtime::new().expect("rt");
    let handler = rt.block_on(async {
        let (upstream, _hits) = spawn_mock(ResponseCode::NoError).await;
        handler_with(upstream).await
    });
    assert_handler(&handler);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-core --test refresh_test`
Expected: 编译失败，`resolve_in_process` 未定义。

- [ ] **Step 3: 实现**

`handler.rs` 追加 imports：`hickory_proto::op::{Message, Query}`、`hickory_proto::rr::Name`、`hickory_server::net::runtime::TokioTime`、`std::net::{Ipv4Addr, SocketAddr}`、`std::sync::Mutex`。

```rust
/// `ResponseHandler` that keeps only the rcode.
#[derive(Clone, Default)]
struct RcodeSink(Arc<Mutex<Option<ResponseCode>>>);

#[async_trait]
impl ResponseHandler for RcodeSink {
    async fn send_response<'a>(
        &mut self,
        response: hickory_server::zone_handler::MessageResponse<
            '_,
            'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
        >,
    ) -> Result<ResponseInfo, hickory_server::net::NetError> {
        let metadata = *response.metadata();
        *self.0.lock().expect("rcode sink poisoned") = Some(metadata.response_code);
        Ok(ResponseInfo::from(Header { metadata, counts: HeaderCounts::default() }))
    }
}

/// Resolve one query through the full handler pipeline (middlewares included).
///
/// The XDP cache middleware writes its entry before `handle_request` returns,
/// so a completed call is also the cache overwrite.
pub async fn resolve_in_process(
    handler: &DoggyDnsHandler,
    name: &Name,
    rtype: RecordType,
) -> ResponseCode {
    static NEXT_ID: AtomicU16 = AtomicU16::new(1);
    let mut message = Message::new(NEXT_ID.fetch_add(1, Ordering::Relaxed), MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(rtype);
    message.add_query(query);
    let Ok(bytes) = message.to_vec() else { return ResponseCode::ServFail };
    let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let Ok(request) = Request::from_bytes(bytes, src, Protocol::Udp) else {
        return ResponseCode::ServFail;
    };
    let sink = RcodeSink::default();
    handler.handle_request::<_, TokioTime>(&request, sink.clone()).await;
    sink.0.lock().expect("rcode sink poisoned").unwrap_or(ResponseCode::ServFail)
}
```

`impl RequestHandler for Arc<DoggyDnsHandler>` 放在现有 impl 之后：

```rust
#[async_trait]
impl RequestHandler for Arc<DoggyDnsHandler> {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        (**self).handle_request::<R, T>(request, response_handle).await
    }
}
```

（`AtomicU16` 用 `std::sync::atomic::{AtomicU16, Ordering}`，文件已有 `AtomicUsize, Ordering` import，补充 `AtomicU16`。）

`src/dns.rs`：`start_server` / `serve` 的 `handler` 参数改为 `Arc<DoggyDnsHandler>`，`serve` 内 `build_server(&config, handler)`；文件顶部加 `use std::sync::Arc;`。

`src/main.rs`：

```rust
    let handler = Arc::new(DoggyDnsHandler::new(
        middlewares,
        Arc::new(authority_chain),
        xdp.enabled(),
        AnswerRotation::new(config.server.rotate_answers),
    ));

    let dns::ServerHandle { stop: server_stop, mut done } =
        dns::start_server(dns_handle, config.clone(), handler.clone()).await?;
```

- [ ] **Step 4: 运行测试与全量编译**

Run: `cargo test -p doggy-dns-core --test refresh_test`
Expected: PASS。
Run: `cargo check`
Expected: 通过（`handler` 的 Arc 共享已就位）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-core/src/handler.rs crates/doggy-dns-core/tests/refresh_test.rs src/dns.rs src/main.rs
git commit -m "feat(core): resolve a query in process and share the handler"
```

---

### Task 5: control crate 契约与状态注入

**Files:**
- Create: `crates/doggy-dns-control/src/cache_control.rs`
- Modify: `crates/doggy-dns-control/src/lib.rs`
- Modify: `crates/doggy-dns-control/src/state.rs`
- Modify: `crates/doggy-dns-control/src/server.rs`（只加 `FlushStrategy`）
- Modify: `crates/doggy-dns-control/Cargo.toml`
- Test: `crates/doggy-dns-control/tests/common/mod.rs` + 三个调用 `from_parts` 的测试文件

**Interfaces:**
- Produces:
  - `server::args::FlushStrategy { Clear, Refresh }`（serde `snake_case`，`Default = Clear`，derive `Serialize/Deserialize/JsonSchema`；`pub use args::{FlushStrategy, LogLevelArgs};`）
  - `pub trait CacheAdmin: Send + Sync { async fn flush_all(..); async fn flush_names(&self, names: &[String], record_types: &[String], strategy: FlushStrategy) -> ..; }`
  - `pub struct CacheFlushOutcome { strategy, record_types, xdp_entries_removed, resolvers_flushed, refreshed }`、`RefreshedName`、`CacheAdminError`、`DEFAULT_FLUSH_RECORD_TYPES`
  - `McpState.cache_control: Arc<dyn CacheAdmin>`；`from_parts` / `build_state` 增加参数。

- [ ] **Step 1: 先改测试夹具，制造编译失败**

`tests/common/mod.rs`：新增 fixture 与参数（其余不动）：

```rust
use doggy_dns_control::cache_control::{
    CacheAdmin, CacheAdminError, CacheFlushOutcome, RefreshedName,
};
use doggy_dns_control::server::FlushStrategy;

#[derive(Clone, Debug)]
pub struct CacheCall {
    pub names: Vec<String>,
    pub record_types: Vec<String>,
    pub strategy: FlushStrategy,
}

pub struct FakeCaches {
    pub calls: Mutex<Vec<CacheCall>>,
    pub all_calls: Mutex<u32>,
}

impl FakeCaches {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { calls: Mutex::new(Vec::new()), all_calls: Mutex::new(0) })
    }
}

#[async_trait::async_trait]
impl CacheAdmin for FakeCaches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        *self.all_calls.lock().unwrap() += 1;
        Ok(CacheFlushOutcome {
            strategy: FlushStrategy::Clear,
            record_types: Vec::new(),
            xdp_entries_removed: Some(0),
            resolvers_flushed: vec!["fake".to_string()],
            refreshed: Vec::new(),
        })
    }

    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        self.calls.lock().unwrap().push(CacheCall {
            names: names.to_vec(),
            record_types: record_types.to_vec(),
            strategy,
        });
        let refreshed = if strategy == FlushStrategy::Refresh {
            names
                .iter()
                .flat_map(|name| {
                    record_types.iter().map(move |rtype| RefreshedName {
                        name: name.clone(),
                        record_type: rtype.clone(),
                        rcode: 0,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(CacheFlushOutcome {
            strategy,
            record_types: record_types.to_vec(),
            xdp_entries_removed: Some(0),
            resolvers_flushed: vec!["fake".to_string()],
            refreshed,
        })
    }
}
```

`test_state_with_logs` 在 `McpState::from_parts(...)` 末尾追加 `FakeCaches::new()`；并在 `state_test.rs`、`tools_test.rs`、`response_shape_test.rs` 的每个直接 `from_parts` 调用末尾追加 `common::FakeCaches::new()`（`tools_test.rs` 用 `common::` 前缀或已 `use common::...`，按文件现有风格补）。

- [ ] **Step 2: 运行确认编译失败**

Run: `cargo test -p doggy-dns-control --no-run`
Expected: 编译失败（`cache_control` 模块、`cache_control` 字段与参数不存在）。

- [ ] **Step 3: 实现契约与注入**

`Cargo.toml` 的 `[dependencies]` 增加 `async-trait = { workspace = true }`。

`src/server.rs` 的 `mod args` 内（与 `LogLevelArgs` 并列，沿用该模块的 `disallowed_methods` allow），追加并把导出改为 `pub use args::{FlushStrategy, LogLevelArgs};`：

```rust
    /// Which layers `flush_cache` touches: `clear` only drops entries;
    /// `refresh` also re-resolves every (name, type) through the server.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum FlushStrategy {
        #[default]
        Clear,
        Refresh,
    }
```

`src/cache_control.rs`：

```rust
//! Response-cache purge contract behind the MCP `flush_cache` tool.

use async_trait::async_trait;
use serde::Serialize;

use crate::server::FlushStrategy;

pub const DEFAULT_FLUSH_RECORD_TYPES: [&str; 5] = ["A", "AAAA", "CNAME", "TXT", "MX"];

/// One refreshed `(name, type)` pair and the rcode its resolution produced.
#[derive(Debug, Clone, Serialize)]
pub struct RefreshedName {
    pub name: String,
    pub record_type: String,
    pub rcode: u16,
}

/// Per-layer result of one flush call.
#[derive(Debug, Serialize)]
pub struct CacheFlushOutcome {
    pub strategy: FlushStrategy,
    pub record_types: Vec<String>,
    /// `None` when no XDP entry was deleted (disabled, or refresh strategy).
    pub xdp_entries_removed: Option<u64>,
    pub resolvers_flushed: Vec<String>,
    pub refreshed: Vec<RefreshedName>,
}

#[derive(Debug)]
pub enum CacheAdminError {
    Invalid(String),
    Internal(String),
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

`src/lib.rs`：`pub mod cache_control;` 与 `pub use cache_control::DEFAULT_FLUSH_RECORD_TYPES;`；`build_state` 增加参数 `cache_control: Arc<dyn CacheAdmin>`，透传给 `from_parts`（放在 `log_control` 之后）。

`src/state.rs`：

```rust
use crate::{CacheAdmin, ConfigSnapshot, LogLevelAdmin, PluginSnapshot};
```

（`CacheAdmin` 在 lib.rs re-export：`pub use cache_control::{CacheAdmin, CacheAdminError, CacheFlushOutcome, RefreshedName};`。）

`McpState` 增加字段 `pub cache_control: Arc<dyn CacheAdmin>`；`from_parts` 增加参数 `cache_control: Arc<dyn CacheAdmin>` 并写入结构体。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p doggy-dns-control`
Expected: 全部 PASS（此步尚未新增工具）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-control
git commit -m "feat(control): add cache admin contract and state wiring"
```

---

### Task 6: `flush_cache` 工具与契约测试

**Files:**
- Modify: `crates/doggy-dns-control/src/server.rs`
- Modify: `crates/doggy-dns-control/tests/common/mod.rs`（`test_state_with_caches`）
- Test: `crates/doggy-dns-control/tests/tools_test.rs`

**Interfaces:**
- Consumes: Task 5 的 `CacheAdmin`、`CacheAdminError`、`DEFAULT_FLUSH_RECORD_TYPES`、`FlushStrategy`。
- Produces: MCP 工具 `flush_cache`（参数 `names` / `all` / `record_types` / `strategy`），响应为 `CacheFlushOutcome` JSON。

- [ ] **Step 1: 写失败测试**

`tests/common/mod.rs` 追加：

```rust
pub fn test_state_with_caches(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    cache_control: Arc<dyn doggy_dns_control::CacheAdmin>,
) -> McpState {
    McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        FakeLogs::new("info"),
        cache_control,
    )
}
```

`tests/tools_test.rs` 追加（并更新既有 `tools_declare_annotations`，见 Step 3）：

```rust
// 合并进文件顶部现有的 `use doggy_dns_control::server::{DoggyMcpServer, LogLevelArgs};`，
// 不要重复导入 LogLevelArgs：
use doggy_dns_control::server::{FlushCacheArgs, FlushStrategy, LogLevelArgs};
use doggy_dns_control::{CacheAdmin, CacheAdminError, CacheFlushOutcome};
use common::{FakeCaches, test_state_with_caches};

fn flush_args(
    names: Option<&[&str]>,
    all: bool,
    record_types: Option<&[&str]>,
    strategy: FlushStrategy,
) -> Parameters<FlushCacheArgs> {
    Parameters(FlushCacheArgs {
        names: names.map(|v| v.iter().map(|s| s.to_string()).collect()),
        all,
        record_types: record_types.map(|v| v.iter().map(|s| s.to_string()).collect()),
        strategy,
    })
}

fn server_with_caches(caches: Arc<dyn CacheAdmin>) -> DoggyMcpServer {
    DoggyMcpServer::new(
        Arc::new(test_state_with_caches(forward_plugins(), CONFIG_TEXT, caches)),
        test_live(),
    )
}

#[tokio::test]
async fn flush_cache_clear_uses_default_types() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(Some(&["a.example.com"]), false, None, FlushStrategy::Clear))
            .await
            .unwrap(),
    );
    assert_eq!(json["strategy"], "clear");
    assert_eq!(json["record_types"], serde_json::json!(["A", "AAAA", "CNAME", "TXT", "MX"]));
    assert_eq!(json["xdp"]["entries_removed"], 0);
    assert_eq!(json["refreshed"], serde_json::json!([]));

    let calls = caches.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].names, vec!["a.example.com".to_string()]);
    assert_eq!(calls[0].strategy, FlushStrategy::Clear);
}

#[tokio::test]
async fn flush_cache_refresh_echoes_per_type_results() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(
                Some(&["a.example.com"]),
                false,
                Some(&["A", "AAAA"]),
                FlushStrategy::Refresh,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(json["strategy"], "refresh");
    assert_eq!(json["refreshed"].as_array().unwrap().len(), 2);
    assert_eq!(json["refreshed"][0]["record_type"], "A");
    assert_eq!(json["refreshed"][1]["record_type"], "AAAA");
    assert_eq!(json["refreshed"][0]["rcode"], 0);
}

#[tokio::test]
async fn flush_cache_all_routes_to_flush_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server.flush_cache(flush_args(None, true, None, FlushStrategy::Clear)).await.unwrap(),
    );
    assert_eq!(json["record_types"], serde_json::json!([]));
    assert_eq!(*caches.all_calls.lock().unwrap(), 1);
    assert!(caches.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn flush_cache_rejects_ambiguous_or_unsupported_arguments() {
    let server = server_with_caches(FakeCaches::new());
    let invalid = |args: Parameters<FlushCacheArgs>| async move {
        let error = server.flush_cache(args).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    };

    invalid(flush_args(Some(&["a.example.com"]), true, None, FlushStrategy::Clear)).await;
    invalid(flush_args(None, false, None, FlushStrategy::Clear)).await;
    invalid(flush_args(None, true, None, FlushStrategy::Refresh)).await;
    invalid(flush_args(None, true, Some(&["A"]), FlushStrategy::Clear)).await;
    invalid(flush_args(Some(&[]), false, None, FlushStrategy::Clear)).await;
    invalid(flush_args(Some(&["a.example.com"]), false, Some(&[]), FlushStrategy::Clear)).await;
}

struct RejectingCaches;

#[async_trait::async_trait]
impl CacheAdmin for RejectingCaches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        Err(CacheAdminError::Internal("no cache layer is configured".to_string()))
    }

    async fn flush_names(
        &self,
        _names: &[String],
        _record_types: &[String],
        _strategy: FlushStrategy,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        Err(CacheAdminError::Invalid("invalid name `?`".to_string()))
    }
}

#[tokio::test]
async fn flush_cache_maps_adapter_errors() {
    let server = server_with_caches(Arc::new(RejectingCaches));

    let error = server
        .flush_cache(flush_args(None, true, None, FlushStrategy::Clear))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);

    let error = server
        .flush_cache(flush_args(Some(&["a.example.com"]), false, None, FlushStrategy::Clear))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-control --test tools_test`
Expected: 编译失败，`flush_cache` / `FlushCacheArgs` 不存在。

- [ ] **Step 3: 实现工具**

`server.rs`：

1. `mod args` 增加（Task 5 已有 `FlushStrategy`）：

```rust
    /// Arguments of `flush_cache`; exactly one of `names` and `all` is required.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    pub struct FlushCacheArgs {
        /// Names to purge; mutually exclusive with `all`.
        pub names: Option<Vec<String>>,
        /// Purge every entry in every cache layer.
        #[serde(default)]
        pub all: bool,
        /// Record types to touch; defaults to A, AAAA, CNAME, TXT, MX.
        pub record_types: Option<Vec<String>>,
        /// `clear` (default) drops entries; `refresh` re-resolves them.
        #[serde(default)]
        pub strategy: FlushStrategy,
    }
```

2. 导出改为 `pub use args::{FlushCacheArgs, FlushStrategy, LogLevelArgs};`，并 `use crate::cache_control::{CacheAdminError, DEFAULT_FLUSH_RECORD_TYPES};`。

3. `#[tool_router] impl` 中追加（放在 `set_log_level` 之后）：

```rust
    #[tool(
        name = "flush_cache",
        description = "Purge the DNS response caches: XDP entries and forward/native resolver caches for the given names (optionally restricted to record_types), or everything. `strategy = refresh` re-resolves the given names through the server so the XDP entries are overwritten with fresh answers; it requires `names`.",
        annotations(
            title = "Flush DNS caches",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn flush_cache(
        &self,
        Parameters(args): Parameters<FlushCacheArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let outcome = match (args.names, args.all) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `names` or `all`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params("pass `names` or `all`", None));
            }
            (None, true) => {
                if args.strategy == FlushStrategy::Refresh {
                    return Err(ErrorData::invalid_params(
                        "`strategy = refresh` requires `names`",
                        None,
                    ));
                }
                if args.record_types.is_some() {
                    return Err(ErrorData::invalid_params(
                        "`record_types` cannot be combined with `all`",
                        None,
                    ));
                }
                self.state.cache_control.flush_all().await
            }
            (Some(names), false) => {
                if names.is_empty() {
                    return Err(ErrorData::invalid_params("`names` must not be empty", None));
                }
                let record_types = args
                    .record_types
                    .unwrap_or_else(|| DEFAULT_FLUSH_RECORD_TYPES.iter().map(|t| t.to_string()).collect());
                if record_types.is_empty() {
                    return Err(ErrorData::invalid_params(
                        "`record_types` must not be empty",
                        None,
                    ));
                }
                self.state
                    .cache_control
                    .flush_names(&names, &record_types, args.strategy)
                    .await
            }
        };
        let outcome = outcome.map_err(|error| match error {
            CacheAdminError::Invalid(message) => ErrorData::invalid_params(message, None),
            CacheAdminError::Internal(message) => ErrorData::internal_error(message, None),
        })?;
        json_text(&outcome)
    }
```

4. 更新既有 `tools_declare_annotations`：工具数与名单

```rust
    assert_eq!(tools.len(), 6);
    assert!(names.contains(&"flush_cache"));
```

并把这行断言

```rust
        assert_eq!(
            annotations.read_only_hint,
            Some(tool.name.as_ref() != "set_log_level"),
            "unexpected read_only_hint on {}",
            tool.name
        );
```

改为

```rust
        let mutating = matches!(tool.name.as_ref(), "set_log_level" | "flush_cache");
        assert_eq!(
            annotations.read_only_hint,
            Some(!mutating),
            "unexpected read_only_hint on {}",
            tool.name
        );
```

- [ ] **Step 4: 运行测试**

Run: `cargo test -p doggy-dns-control`
Expected: 全部 PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-control
git commit -m "feat(control): add flush_cache MCP tool"
```

---

### Task 7: binary 装配（XDP seam、AuthorityBuild、适配器、main）

**Files:**
- Modify: `src/control_plane.rs`
- Modify: `src/xdp/linux.rs`
- Modify: `src/xdp/stub.rs`
- Modify: `src/plugins.rs`
- Modify: `src/main.rs`
- Modify: `Cargo.toml`（binary 的 `[dependencies]` 增加 `async-trait = { workspace = true }`，`CacheAdmin` 的 async 实现需要）

**Interfaces:**
- Consumes: Task 1–6 的全部产物。
- Produces:
  - `pub(crate) trait XdpCachePurge { fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String>; fn purge_all(&self) -> Result<u64, String>; }`
  - `Xdp::take_cache_purge(&mut self) -> Option<Arc<dyn XdpCachePurge>>`（linux/stub 同形）
  - `plugins::build_authority_chain(&config) -> Result<AuthorityBuild>`，`AuthorityBuild { watchers, chain, caches: Vec<(String, Arc<dyn CachePurge>)> }`
  - `control_plane::build_cache_admin(xdp, caches, handler) -> Arc<dyn CacheAdmin>`
  - `start_control_plane(..., cache_admin: Arc<dyn CacheAdmin>)`

- [ ] **Step 1: XDP seam 与 purge 实现**

`src/xdp/linux.rs`：

```rust
use crate::control_plane::XdpCachePurge;
use doggy_dns_xdp::cache::{name_hash, DnsCacheMap, PurgeFilter};
use hickory_server::proto::rr::{Name, RecordType};
use std::sync::Mutex;
```

`Xdp` 由元组结构改为：

```rust
pub struct Xdp {
    _manager: Option<XdpManager>,
    purge: Option<Arc<dyn XdpCachePurge>>,
}

impl Xdp {
    pub fn enabled(&self) -> bool {
        self._manager.is_some()
    }

    /// Hand the control plane its purge handle, once.
    pub fn take_cache_purge(&mut self) -> Option<Arc<dyn XdpCachePurge>> {
        self.purge.take()
    }
}

struct MapPurger(Mutex<DnsCacheMap>);

impl XdpCachePurge for MapPurger {
    fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String> {
        let filter = PurgeFilter {
            name_hashes: names.iter().map(name_hash).collect(),
            qtypes: record_types.iter().map(|&t| u16::from(t)).collect(),
        };
        self.0
            .lock()
            .map_err(|_| "xdp purge handle poisoned".to_string())?
            .purge(Some(&filter))
            .map_err(|error| format!("{error:#}"))
    }

    fn purge_all(&self) -> Result<u64, String> {
        self.0
            .lock()
            .map_err(|_| "xdp purge handle poisoned".to_string())?
            .purge(None)
            .map_err(|error| format!("{error:#}"))
    }
}
```

`init` 中在 `take_cache` 之后、构造 middleware 之前复制句柄并组装返回值：

```rust
            let cache = mgr.take_cache();
            let purge = match cache.try_clone() {
                Ok(handle) => Some(Arc::new(MapPurger(Mutex::new(handle))) as Arc<dyn XdpCachePurge>),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "failed to duplicate the XDP cache for control-plane purge; \
                         flush_cache will not touch XDP"
                    );
                    None
                }
            };
            let middleware = XdpCacheMiddleware::new(cache, &config.xdp);
            middlewares.push(Arc::new(middleware));
```

末尾 `Ok(Xdp(Some(mgr)))` 改为 `Ok(Xdp { _manager: Some(mgr), purge })`，失败分支改为 `Xdp { _manager: None, purge: None }`。

`start_stats` 内的 `xdp.0.as_mut()?` 同步改为 `xdp._manager.as_mut()?`。

`src/xdp/stub.rs`：

```rust
impl Xdp {
    pub fn enabled(&self) -> bool {
        false
    }

    pub fn take_cache_purge(&mut self) -> Option<Arc<dyn crate::control_plane::XdpCachePurge>> {
        None
    }
}
```

- [ ] **Step 2: `AuthorityBuild`（plugins.rs）**

```rust
use doggy_dns_plugin::CachePurge;

pub(crate) struct AuthorityBuild {
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
}
```

`build_authority_chain` 返回类型改为 `Result<AuthorityBuild>`，新增 `let mut caches = Vec::new();`。默认 forward 分支：

```rust
        let forward = Arc::new(
            ForwardAuthority::new(
                default_forward_upstreams()?,
                DEFAULT_FORWARD_CACHE_SIZE,
                DEFAULT_FORWARD_MIN_TTL,
                DEFAULT_FORWARD_MAX_TTL,
            )
            .await?,
        );
        handlers.push((format!("{}[default]", PluginKind::Forward.as_str()), forward.clone()));
        caches.push((format!("{}[default]", PluginKind::Forward.as_str()), forward));
        return Ok(AuthorityBuild { watchers, chain: AuthorityChain::new(handlers), caches });
```

Native / Forward 分支把每个 authority 先包成 `Arc`，同一标签分别推入 `handlers` 与 `caches`：

```rust
                let authority = Arc::new(
                    NativeAuthority::new(
                        plugin.cache_size as u64,
                        Duration::from_secs(plugin.min_ttl as u64),
                        Duration::from_secs(plugin.max_ttl as u64),
                    )
                    .await?,
                );
                let name = PluginKind::Native.as_str().to_string();
                handlers.push((name.clone(), authority.clone()));
                caches.push((name, authority));
```

（Forward 分支同形，标签沿用现有 `format!("forward[{configured}]")`；Nacos 分支只推 `handlers`。）最后 `Ok(AuthorityBuild { watchers, chain: AuthorityChain::new(handlers), caches })`。

- [ ] **Step 3: 适配器（control_plane.rs）**

新增 imports：

```rust
use doggy_dns_control::cache_control::{
    CacheAdmin, CacheAdminError, CacheFlushOutcome, RefreshedName,
};
use doggy_dns_control::server::FlushStrategy;
use doggy_dns_core::handler::{resolve_in_process, DoggyDnsHandler};
use doggy_dns_plugin::CachePurge;
use hickory_server::proto::rr::{Name, RecordType};
use std::collections::HashSet;
use std::str::FromStr;
use tokio::task::JoinSet;

// 同时加 `use async_trait::async_trait;`（binary Cargo.toml 已在 Task 7 Files 中声明依赖）。
```

新增：

```rust
/// Purge seam over the XDP cache handle, implemented by `src/xdp/linux.rs`.
pub(crate) trait XdpCachePurge: Send + Sync {
    fn purge_names(&self, names: &[Name], record_types: &[RecordType]) -> Result<u64, String>;
    fn purge_all(&self) -> Result<u64, String>;
}

struct Caches {
    xdp: Option<Arc<dyn XdpCachePurge>>,
    resolvers: Vec<(String, Arc<dyn CachePurge>)>,
    handler: Arc<DoggyDnsHandler>,
}

pub(crate) fn build_cache_admin(
    xdp: Option<Arc<dyn XdpCachePurge>>,
    resolvers: Vec<(String, Arc<dyn CachePurge>)>,
    handler: Arc<DoggyDnsHandler>,
) -> Arc<dyn CacheAdmin> {
    Arc::new(Caches { xdp, resolvers, handler })
}

fn parse_inputs(
    names: &[String],
    record_types: &[String],
) -> Result<(Vec<Name>, Vec<RecordType>), CacheAdminError> {
    let mut parsed_names = Vec::new();
    let mut seen_names = HashSet::new();
    for raw in names {
        let mut name = Name::from_str(raw)
            .map_err(|error| CacheAdminError::Invalid(format!("invalid name `{raw}`: {error}")))?;
        name.set_fqdn(true);
        if seen_names.insert(name.clone()) {
            parsed_names.push(name);
        }
    }
    let mut parsed_types = Vec::new();
    let mut seen_types = HashSet::new();
    for raw in record_types {
        let rtype = RecordType::from_str(raw)
            .map_err(|error| CacheAdminError::Invalid(format!("invalid record type `{raw}`: {error}")))?;
        if seen_types.insert(rtype) {
            parsed_types.push(rtype);
        }
    }
    Ok((parsed_names, parsed_types))
}

fn collect_error(errors: &mut Vec<String>, result: Result<u64, String>) -> Option<u64> {
    match result {
        Ok(count) => Some(count),
        Err(error) => {
            errors.push(error);
            None
        }
    }
}

#[async_trait]
impl CacheAdmin for Caches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        let mut errors = Vec::new();
        let mut resolvers_flushed = Vec::new();
        for (label, resolver) in &self.resolvers {
            resolver.clear_all();
            resolvers_flushed.push(label.clone());
        }
        let mut xdp_entries_removed = None;
        if let Some(xdp) = &self.xdp {
            xdp_entries_removed = collect_error(&mut errors, xdp.purge_all());
        }
        no_layers_or_errors(resolvers_flushed.is_empty() && self.xdp.is_none(), errors)?;
        Ok(CacheFlushOutcome {
            strategy: FlushStrategy::Clear,
            record_types: Vec::new(),
            xdp_entries_removed,
            resolvers_flushed,
            refreshed: Vec::new(),
        })
    }

    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        let (names, record_types) = parse_inputs(names, record_types)?;
        let mut errors = Vec::new();
        let mut resolvers_flushed = Vec::new();
        // Resolver first: a miss in the window must not refill XDP from a stale
        // hickory cache.
        for (label, resolver) in &self.resolvers {
            for name in &names {
                resolver.clear_name(name, &record_types);
            }
            resolvers_flushed.push(label.clone());
        }
        let mut xdp_entries_removed = None;
        let mut refreshed = Vec::new();
        match strategy {
            FlushStrategy::Clear => {
                if let Some(xdp) = &self.xdp {
                    xdp_entries_removed = collect_error(&mut errors, xdp.purge_names(&names, &record_types));
                }
            }
            FlushStrategy::Refresh => {
                refreshed = self.refresh(&names, &record_types, &mut errors).await;
            }
        }
        no_layers_or_errors(resolvers_flushed.is_empty() && self.xdp.is_none(), errors)?;
        Ok(CacheFlushOutcome {
            strategy,
            record_types: record_types.iter().map(ToString::to_string).collect(),
            xdp_entries_removed,
            resolvers_flushed,
            refreshed,
        })
    }
}

impl Caches {
    async fn refresh(
        &self,
        names: &[Name],
        record_types: &[RecordType],
        errors: &mut Vec<String>,
    ) -> Vec<RefreshedName> {
        let mut jobs = JoinSet::new();
        for (i, name) in names.iter().enumerate() {
            for (j, &rtype) in record_types.iter().enumerate() {
                let handler = Arc::clone(&self.handler);
                let name = name.clone();
                jobs.spawn(async move { ((i, j), resolve_in_process(&handler, &name, rtype).await) });
            }
        }
        let mut slots: Vec<Option<RefreshedName>> = vec![None; names.len() * record_types.len()];
        while let Some(joined) = jobs.join_next().await {
            match joined {
                Ok(((i, j), code)) => {
                    slots[i * record_types.len() + j] = Some(RefreshedName {
                        name: names[i].to_string(),
                        record_type: record_types[j].to_string(),
                        rcode: u16::from(code),
                    });
                }
                Err(error) => errors.push(format!("refresh task failed: {error}")),
            }
        }
        slots.into_iter().flatten().collect()
    }
}

fn no_layers_or_errors(no_layers: bool, errors: Vec<String>) -> Result<(), CacheAdminError> {
    if !errors.is_empty() {
        return Err(CacheAdminError::Internal(errors.join("; ")));
    }
    if no_layers {
        return Err(CacheAdminError::Internal(
            "no cache layer is configured (XDP disabled and no forward/native plugin)".to_string(),
        ));
    }
    Ok(())
}
```

`start_control_plane` 增加参数 `cache_admin: Arc<dyn CacheAdmin>` 并传给 `build_state`（放在 `log_control` 之后）。

`resolve_in_process` 内部已固定 `TokioTime` 与 `RcodeSink`，其 future 满足 `Send`；若编译器仍拒绝 `JoinSet::spawn`，改为在 `spawn` 前显式写出泛型，不要引入 `futures` 依赖。

- [ ] **Step 4: main.rs 装配**

```rust
    let build = plugins::build_authority_chain(&config).await?;

    let handler = Arc::new(DoggyDnsHandler::new(
        middlewares,
        Arc::new(build.chain),
        xdp.enabled(),
        AnswerRotation::new(config.server.rotate_answers),
    ));

    let dns::ServerHandle { stop: server_stop, mut done } =
        dns::start_server(dns_handle, config.clone(), handler.clone()).await?;
```

以及控制面启动处：

```rust
    let live = control_plane::build_live_state(&build.watchers, xdp.enabled());
    let cache_admin =
        control_plane::build_cache_admin(xdp.take_cache_purge(), build.caches, handler.clone());
    let mcp_handle = control_plane::start_control_plane(
        &config,
        config_content,
        live,
        telemetry.log_level(),
        cache_admin,
    );
```

- [ ] **Step 5: 编译与门禁**

Run: `cargo check`
Expected: 通过（默认构建，stub 路径）。
Run（Linux）: `cargo build --features xdp`
Expected: 通过（linux 路径）。
Run: `cargo clippy --all-features --all-targets -- -D warnings` 与 `cargo fmt --all -- --check`
Expected: 干净。

- [ ] **Step 6: 提交**

```bash
git add src/control_plane.rs src/xdp/linux.rs src/xdp/stub.rs src/plugins.rs src/main.rs Cargo.toml
git commit -m "feat(control): wire flush_cache into the binary"
```

---

### Task 8: 文档

**Files:**
- Modify: `docs/configuration.md`
- Modify: `crates/doggy-dns-control/README.md`
- Modify: `docs/xdp.md`
- Modify: `README.md`（如列出控制面工具）

- [ ] **Step 1: 更新 `docs/configuration.md` 控制面段落**

在既有工具清单（`get_status` … `set_log_level`）后追加一条，内容：

```markdown
- `flush_cache` — purge DNS response caches. Pass `names` (optionally
  `record_types`, default `A/AAAA/CNAME/TXT/MX`) to clear only those names, or
  `all = true` to clear everything. `strategy = "clear"` (default) only removes
  entries, resolver layer first, then XDP; `strategy = "refresh"` first clears
  the resolver entries for the given names, then resolves every (name, type) in
  process so the XDP entries are overwritten with fresh answers. `refresh`
  requires `names`. Nacos' naming cache is not a response cache and is not
  touched.
```

- [ ] **Step 2: 更新 control crate README 的过时断言**

把 "no tools ... clear caches" 之类句子改为实际行为，并补一段与上面一致的参数/策略/响应示例（可直接用 spec 4.2 的 JSON 示例）。同时列出新工具名。

- [ ] **Step 3: 更新 `docs/xdp.md`**

在 "Limitations" 或运维段落补充：

```markdown
- The cache can be purged through the control plane (`flush_cache`). Per-name
  purging matches the FNV64 name hash stored in the key, so an astronomically
  unlikely hash collision could also drop another name's entry; entries refill
  on the next query. Full purges walk the map and delete entries best-effort —
  concurrent writes or LRU evictions may leave stragglers, so run it again if
  needed. `clear` always runs the resolver layer first so a window miss cannot
  refill XDP from a stale resolver cache.
```

- [ ] **Step 4: README 控制面工具清单**

若 README 列出了工具，补 `flush_cache` 一行；未列出则不改。

- [ ] **Step 5: 检查并提交**

Run: `cargo fmt --all -- --check`
（文档改动不影响构建；顺带确认没有遗留 "no tools ... clear caches" 的断言：`grep -rn "clear caches" crates/doggy-dns-control`）

```bash
git add docs/configuration.md docs/xdp.md README.md crates/doggy-dns-control/README.md
git commit -m "docs(control): document flush_cache"
```

---

## Self-Review Checklist（写完本计划后执行，不提交）

1. **Spec coverage**：spec 4.2（工具/参数/校验/响应）→ Task 6；4.3（XDP purge）→ Task 1–2；4.4（resolver `CachePurge`、FQDN 规范化）→ Task 3 + Task 7 Step 3（`set_fqdn(true)`）；4.5（seam/适配器/启动顺序）→ Task 7；4.6（clear 先 resolver 后 XDP；refresh 流程）→ Task 7 Step 3；4.7（运行时/并发）→ Task 7 `JoinSet`；5（语义边界）→ Task 6 校验 + Task 7；6（错误映射）→ Task 6 `CacheAdminError` 映射 + Task 7；7（测试）→ Task 1–6；8（文档）→ Task 8。
2. **Placeholder scan**：本计划不含 TBD/TODO；每步都有命令或完整代码。
3. **Type consistency**：`CachePurge::clear_name(&Name, &[RecordType])`、`XdpCachePurge::purge_names(&[Name], &[RecordType])`、`CacheAdmin::flush_names(&[String], &[String], FlushStrategy)`、`resolve_in_process(&DoggyDnsHandler, &Name, RecordType) -> ResponseCode` 在各任务中一致；`RefreshedName { name, record_type, rcode: u16 }` 一致。

## 已知取舍（执行时不要"顺手修"）

- binary 适配器（`Caches`）的组合顺序与错误聚合没有独立集成测试：受 binary 无 lib target 限制，它由 Task 6 的工具契约测试、Task 2/3/4 的层测试与代码审查覆盖；不要在实现中新增 `#[cfg(test)]` inline 模块。
- 按名清理不会出现在 `record_types` 之外的缓存条目；全部清理才覆盖它们。
- refresh 不预删 XDP 条目；解析失败保留旧条目到 TTL。
- Nacos 命名缓存不在范围。