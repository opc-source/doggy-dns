# 内置递归解析（`recursive` kind）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 按 `docs/superpowers/specs/2026-12-14-recursive-resolver-design.md` 增加可选的 `kind = "recursive"` 插件，用 hickory `Recursor` 从根做迭代解析，并复用现有链、ACL、XDP、观测与控制面。

**Architecture:** `doggy-dns-basic` 增加 kind/字段/校验；`doggy-dns-plugin` 在 `recursor` feature 下新增 `RecursiveAuthority`（0x20、20s deadline、permit 限流、`ArcSwap` 重建），所有解析经 `RecursionExecutor` 的 handle spawn；二进制在 DNS 端口绑定后启动 `. NS` 探测，并把状态注册进 `LiveState`。

**Tech Stack:** Rust 2024、hickory-resolver 0.26.4（`recursor` feature）、tokio、arc-swap、tracing、serde。

**Spec:** `docs/superpowers/specs/2026-12-14-recursive-resolver-design.md`

## Global Constraints

- 每个任务结束都通过：`cargo fmt --all -- --check`、`cargo clippy --all-features --all-targets -- -D warnings`。
- 禁止 `.unwrap()`（测试文件在 crate 根 `#![allow(clippy::disallowed_methods)]`）、`std::time::Instant`（本计划在 `recursive` 模块/test 处 `#[allow(clippy::disallowed_types)]`，因为 hickory 的 `resolve(.., std::time::Instant, ..)` 签名如此）、`std::thread::sleep`、`std::env::set_var`。
- 集成测试放 `tests/`，不写内联 `#[cfg(test)]`。
- `cargo build` 默认不编入递归；新增 feature `recursor`。`doggy-dns-plugin` 的 tokio 从 dev-dependency 提升为正式依赖。
- 固定值：`RECURSIVE_LOOKUP_DEADLINE = 20s`；`RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS = 1024`；`RecursorOptions` 只覆盖 `response_cache_size`、`cache_policy`、`case_randomization`，其余用 `Default`。
- 负答案形状必须与 `forward` 一致（`NoRecords` + `LookupError::NetError`），禁止 `LookupError::RecursiveError`、禁止 `NetError::from(RecursorError)`。
- 探测在 `dns::start_server` 返回后启动；构建期不 spawn 任务。所有解析（lookup / refresh / probe）都经同一个 executor handle。

## 文件结构

| 文件 | 责任 |
|---|---|
| `crates/doggy-dns-basic/src/plugin.rs` | `PluginKind::Recursive`、`roots`/`case_randomization`/`worker_threads`、getter |
| `crates/doggy-dns-basic/src/validate.rs` | recursive 分支、跨 kind 字段拒绝 |
| `crates/doggy-dns-basic/src/lib.rs` | 导出新常量 |
| `crates/doggy-dns-plugin/Cargo.toml` | `recursor` feature、tokio 正式依赖、可选 arc-swap |
| `Cargo.toml` | 根 feature 传递 |
| `crates/doggy-dns-plugin/src/builtin/mod.rs` | `#[cfg(feature = "recursor")] pub mod recursive;` |
| `crates/doggy-dns-plugin/src/builtin/recursive/{mod,roots,executor,prime}.rs` | authority、roots 解析、执行器、探测状态 |
| `crates/doggy-dns-plugin/src/builtin/forward.rs` | `classify_error`/`clamp_negative_soa` 改 `pub(crate)` |
| `crates/doggy-dns-plugin/src/cache_purge.rs` | `flushes_by_name()` 默认方法 |
| `crates/doggy-dns-control/src/live.rs` | `RecursiveSignal` + `register_recursive` |
| `src/cache_admin.rs` | 跳过不按名清除的层 |
| `src/plugins.rs` | recursive 构建分支、`AuthorityBuild.{runtimes,recursive}`、`dns_handle` 参数 |
| `src/main.rs` | 传 handle、bind 后启动探测、runtime 指标注册、关闭顺序 |
| `docs/**`、`config/doggy-dns.toml`、`Dockerfile`、`.github/workflows/image.yml` | 文档与发布面 |

---

### Task 1: 配置面与校验

**Files:**
- Modify: `crates/doggy-dns-basic/src/plugin.rs`
- Modify: `crates/doggy-dns-basic/src/validate.rs`
- Modify: `crates/doggy-dns-basic/src/lib.rs`
- Test: `crates/doggy-dns-basic/tests/recursive_config_test.rs`

**Interfaces:**
- Produces: `PluginKind::Recursive`、`PluginConfig::{roots, case_randomization, worker_threads}`
- Produces: `PluginConfig::case_randomization() -> bool`、`PluginConfig::max_inflight_lookups() -> usize`
- Produces: `RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS: usize = 1024`

- [ ] **Step 1: 写失败测试**

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::{PluginKind, validate_config};

fn recursive_toml(extra: &str) -> String {
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
kind = "recursive"
enabled = true
roots = "/usr/share/dns/root.hints"
{extra}
"#
    )
}

fn parse(extra: &str) -> anyhow::Result<doggy_dns_basic::DoggyDnsConfig> {
    let config: doggy_dns_basic::DoggyDnsConfig = toml::from_str(&recursive_toml(extra))?;
    validate_config(&config)?;
    Ok(config)
}

#[test]
fn recursive_defaults_are_the_documented_ones() {
    let config = parse("").expect("valid recursive config");
    let plugin = &config.plugins[0];
    assert_eq!(plugin.kind, PluginKind::Recursive);
    assert!(plugin.case_randomization(), "0x20 defaults on for this kind");
    assert_eq!(plugin.max_inflight_lookups(), 1024);
    assert_eq!(plugin.cache_size(), 65_536);
}

#[test]
fn recursive_overrides_are_read() {
    let config = parse("cache_size = 131072\nmax_inflight_lookups = 2048\nworker_threads = 4\ncase_randomization = false").expect("valid overrides");
    let plugin = &config.plugins[0];
    assert_eq!(plugin.cache_size(), 131_072);
    assert_eq!(plugin.max_inflight_lookups(), 2048);
    assert_eq!(plugin.worker_threads, Some(4));
    assert!(!plugin.case_randomization());
}

#[test]
fn roots_is_required() {
    let toml_str = recursive_toml("").replace("roots = \"/usr/share/dns/root.hints\"\n", "");
    let config: doggy_dns_basic::DoggyDnsConfig = toml::from_str(&toml_str).expect("parse");
    let error = validate_config(&config).expect_err("roots must be required");
    assert!(error.to_string().contains("roots"), "{error}");
}

#[test]
fn recursive_rejects_sql_and_forward_fields() {
    for extra in ["upstream = [\"8.8.8.8:53\"]", "database_url = \"sqlite::memory:\"", "max_stale_secs = 10"] {
        let error = parse(extra).expect_err("field must be rejected");
        assert!(error.to_string().contains("not valid"), "{error}");
    }
}

#[test]
fn other_kinds_reject_recursive_fields() {
    let toml_str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
kind = "forward"
enabled = true
worker_threads = 2
"#;
    let config: doggy_dns_basic::DoggyDnsConfig = toml::from_str(toml_str).expect("parse");
    let error = validate_config(&config).expect_err("worker_threads belongs to recursive");
    assert!(error.to_string().contains("worker_threads"), "{error}");
}

#[test]
fn recursive_numeric_limits_must_be_positive() {
    for extra in ["cache_size = 0", "max_inflight_lookups = 0", "worker_threads = 0", "min_ttl = 20\nmax_ttl = 10"] {
        assert!(parse(extra).is_err(), "{extra} must fail");
    }
}

#[test]
fn recursive_zones_accept_the_root_and_reject_duplicates() {
    assert!(parse("zones = [\".\"]").is_ok());
    let error = parse("zones = [\"example.com.\", \"example.com\"]").expect_err("duplicate");
    assert!(error.to_string().contains("duplicates"), "{error}");
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-basic --test recursive_config_test`
Expected: 编译失败（`unknown variant recursive`、字段不存在）。

- [ ] **Step 3: 实现配置面**

`plugin.rs`：

```rust
pub const RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS: usize = 1024;

pub enum PluginKind {
    Nacos,
    Native,
    Forward,
    Sql,
    Recursive,
}

impl PluginKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nacos => "nacos",
            Self::Native => "native",
            Self::Forward => "forward",
            Self::Sql => "sql",
            Self::Recursive => "recursive",
        }
    }

    pub fn owns_zone(&self) -> bool {
        matches!(self, Self::Nacos | Self::Sql)
    }

    pub fn supports_any_policy(&self) -> bool {
        matches!(self, Self::Sql)
    }
}
```

`PluginConfig` 增加字段（放在 `upstream` 之后）：

```rust
    /// Recursive: IANA root hints file; the bootstrap address list.
    pub roots: Option<String>,
    /// Recursive: DNS 0x20 case randomization. This kind defaults to `true`.
    pub case_randomization: Option<bool>,
    /// Recursive: dedicated recursion pool size; unset shares the DNS runtime.
    pub worker_threads: Option<usize>,
```

`impl PluginConfig` 增加：

```rust
    /// Effective recursion concurrency. SQL reads its own default through
    /// `sql_tuning`; a recursive plugin keeps no lookup queue.
    pub fn max_inflight_lookups(&self) -> usize {
        self.max_inflight_lookups.unwrap_or_else(|| match self.kind {
            PluginKind::Recursive => RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS,
            _ => SQL_DEFAULT_MAX_INFLIGHT_LOOKUPS,
        })
    }

    /// DNS 0x20 anti-spoofing; recursive only, on by default.
    pub fn case_randomization(&self) -> bool {
        self.case_randomization.unwrap_or(true)
    }
```

`validate.rs` 增加分支与 `reject_recursive_fields`：

```rust
本分支不能调用 `reject_sql_fields`（它会误拒 shared 的 `max_inflight_lookups`），改为显式拒绝 SQL/forward 专有字段：

```rust
            PluginKind::Recursive => {
                reject_nacos_fields(&label, plugin)?;
                reject_fields(
                    &label,
                    &[
                        ("upstream", plugin.upstream.is_some()),
                        ("database_url", plugin.database_url.is_some()),
                        ("metadata_refresh_interval_secs", plugin.metadata_refresh_interval_secs.is_some()),
                        ("query_timeout_secs", plugin.query_timeout_secs.is_some()),
                        ("max_connections", plugin.max_connections.is_some()),
                        ("max_cache_bytes", plugin.max_cache_bytes.is_some()),
                        ("max_stale_secs", plugin.max_stale_secs.is_some()),
                        ("min_cache_ttl_secs", plugin.min_cache_ttl_secs.is_some()),
                        ("negative_cache_ttl_secs", plugin.negative_cache_ttl_secs.is_some()),
                    ],
                )?;
                anyhow::ensure!(
                    plugin.roots.as_deref().is_some_and(|value| !value.trim().is_empty()),
                    "{label}.roots is required for an enabled recursive plugin"
                );
                for (field, value) in [
                    ("cache_size", plugin.cache_size.map(u64::from)),
                    ("max_inflight_lookups", plugin.max_inflight_lookups.map(|v| v as u64)),
                    ("worker_threads", plugin.worker_threads.map(|v| v as u64)),
                ] {
                    anyhow::ensure!(
                        value.is_none_or(|value| value > 0),
                        "{label}.{field} must be greater than 0"
                    );
                }
                validate_resolver_ttls(&label, plugin)?;
                validate_zone_list(&label, &plugin.zones, true)?;
            }
```

并在 `Nacos`/`Native`/`Forward`/`Sql` 四个分支各加一次：

```rust
                reject_recursive_fields(&label, plugin)?;
```

```rust
fn reject_recursive_fields(label: &str, plugin: &PluginConfig) -> anyhow::Result<()> {
    reject_fields(
        label,
        &[
            ("roots", plugin.roots.is_some()),
            ("case_randomization", plugin.case_randomization.is_some()),
            ("worker_threads", plugin.worker_threads.is_some()),
        ],
    )
}
```

`lib.rs` 的 `pub use plugin::{...}` 增加 `RECURSIVE_DEFAULT_MAX_INFLIGHT_LOOKUPS`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p doggy-dns-basic --test recursive_config_test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-basic/src/plugin.rs crates/doggy-dns-basic/src/validate.rs crates/doggy-dns-basic/src/lib.rs crates/doggy-dns-basic/tests/recursive_config_test.rs
git commit -m "feat(config): add the recursive plugin kind and its validation"
```

### Task 2: cargo feature 与依赖

**Files:**
- Modify: `Cargo.toml:40-46`
- Modify: `crates/doggy-dns-plugin/Cargo.toml`

**Interfaces:**
- Produces: 根 feature `recursor = ["doggy-dns-plugin/recursor"]`
- Produces: plugin feature `recursor = ["dep:arc-swap", "hickory-resolver/recursor"]`

模块声明 `#[cfg(feature = "recursor")] pub mod recursive;` 放在 Task 3：本任务只加 feature 与依赖，此时模块文件还不存在。

- [ ] **Step 1: 运行确认失败**

Run: `cargo build -p doggy-dns-plugin --features recursor`
Expected: FAIL —— `package does not contain this feature: recursor`。

- [ ] **Step 2: 加依赖与 feature**

根 `Cargo.toml`：

```toml
[features]
xdp = ["dep:doggy-dns-xdp"]
recursor = ["doggy-dns-plugin/recursor"]
jemalloc = ["dep:tikv-jemallocator"]
default = []
```

`crates/doggy-dns-plugin/Cargo.toml`：

```toml
[features]
recursor = ["dep:arc-swap", "hickory-resolver/recursor"]

[dependencies]
hickory-server = { workspace = true }
hickory-proto = { workspace = true }
hickory-resolver = { workspace = true }
anyhow = { workspace = true }
async-trait = { workspace = true }
tracing = { workspace = true }
tokio = { workspace = true }
arc-swap = { workspace = true, optional = true }
```

- [ ] **Step 3: 运行确认通过**

```bash
cargo build -p doggy-dns-plugin --features recursor
cargo build            # default build must still exclude the recursor
```
Expected: PASS；默认 `cargo build` 成功且不编入 recursor。

- [ ] **Step 4: 提交**

```bash
git add Cargo.toml crates/doggy-dns-plugin/Cargo.toml
git commit -m "build(recursive): add the recursor feature and tokio dependency"
```

### Task 3: roots 解析与 Recursor 构建

**Files:**
- Create: `crates/doggy-dns-plugin/src/builtin/recursive/mod.rs`
- Create: `crates/doggy-dns-plugin/src/builtin/recursive/roots.rs`
- Modify: `crates/doggy-dns-plugin/src/builtin/mod.rs`（`#[cfg(feature = "recursor")] pub mod recursive;`）
- Modify: `crates/doggy-dns-plugin/src/builtin/forward.rs:104,115`（`pub(crate)`）
- Test: `crates/doggy-dns-plugin/tests/recursive_roots_test.rs`

**Interfaces:**
- Produces: `pub fn parse_roots(path: &Path) -> anyhow::Result<Vec<IpAddr>>`
- Produces: `pub fn recursor_options(cache_size: u64, min_ttl: Duration, max_ttl: Duration, case_randomization: bool) -> RecursorOptions`
- Produces: `pub const RECURSIVE_LOOKUP_DEADLINE: Duration`
- Consumes: `forward::{classify_error, clamp_negative_soa}`（本任务只改可见性）

- [ ] **Step 1: 写失败测试**

```rust
#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::roots::parse_roots;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

fn write_roots(contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "doggy-roots-{}-{}.hints",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, contents).expect("write roots fixture");
    path
}

fn sample() -> &'static str {
    r#".                        3600000  NS    A.ROOT-SERVERS.NET.
A.ROOT-SERVERS.NET.      3600000  A     198.41.0.4
A.ROOT-SERVERS.NET.      3600000  AAAA  2001:503:ba3e::2:30
"#
}

#[test]
fn parses_v4_and_v6_root_addresses() {
    let path = write_roots(sample());
    let roots = parse_roots(&path).expect("valid roots");
    let _ = std::fs::remove_file(&path);
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert!(roots.iter().any(|ip| ip.is_ipv4()));
    assert!(roots.iter().any(|ip| ip.is_ipv6()));
}

#[test]
fn rejects_a_roots_file_without_addresses() {
    let path = write_roots(". 3600000 NS A.ROOT-SERVERS.NET.\n");
    let error = parse_roots(&path).expect_err("empty address set must fail");
    let _ = std::fs::remove_file(&path);
    assert!(error.to_string().contains("no A/AAAA"), "{error}");
}

#[test]
fn rejects_a_missing_roots_file() {
    let error = parse_roots(std::path::Path::new("/nonexistent/root.hints")).expect_err("missing file");
    assert!(error.to_string().contains("root.hints"), "{error}");
}

#[test]
fn the_recursive_module_is_compiled_in() {
    assert!(parse_roots(std::path::Path::new("/nonexistent/root.hints")).is_err());
}
```

测试用 `std::env::temp_dir()` + 进程内自增文件名，不引入新依赖，结束时删除。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_roots_test`
Expected: 编译失败（模块/函数不存在）。

- [ ] **Step 3: 实现 roots 与 options**

`builtin/mod.rs`：

```rust
#[cfg(feature = "recursor")]
pub mod recursive;
```

`recursive/roots.rs`（照 hickory `Recursor::from_config` 的解析法，但自己判空，避免 `RecursorDnsHandle::new` 的 `assert!`）：

```rust
use anyhow::{Context, Result};
use hickory_proto::rr::{Name, RData, RecordSet};
use hickory_proto::serialize::txt::Parser;
use std::net::IpAddr;
use std::path::Path;

/// Read the IANA root hints file and return every A/AAAA address. Only the
/// addresses bootstrap resolution; later ones are learned from the roots.
pub fn parse_roots(path: &Path) -> Result<Vec<IpAddr>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading roots file {}", path.display()))?;
    let (_zone, records) = Parser::new(text, Some(path.to_path_buf()), Some(Name::root()))
        .parse()
        .map_err(|error| anyhow::anyhow!("failed to parse roots {}: {error}", path.display()))?;
    let roots: Vec<IpAddr> = records
        .values()
        .flat_map(RecordSet::records_without_rrsigs)
        .filter_map(|record| record.data().ip_addr())
        .collect();
    anyhow::ensure!(
        !roots.is_empty(),
        "roots file {} contains no A/AAAA address",
        path.display()
    );
    Ok(roots)
}
```

`recursive/mod.rs` 顶部：

```rust
use hickory_resolver::TtlConfig;
use hickory_resolver::config::ResolverOpts;
use hickory_resolver::recursor::RecursorOptions;
use std::time::Duration;

pub mod roots;

pub fn recursor_options(
    cache_size: u64,
    min_ttl: Duration,
    max_ttl: Duration,
    case_randomization: bool,
) -> RecursorOptions {
    // `TtlConfig`/`TtlBounds` fields are private; `from_opts` is the public
    // constructor. `negative_max_ttl` must be set or negatives outlive `max_ttl`.
    let cache_policy = TtlConfig::from_opts(&ResolverOpts {
        positive_min_ttl: Some(min_ttl),
        positive_max_ttl: Some(max_ttl),
        negative_max_ttl: Some(max_ttl),
        ..Default::default()
    });
    RecursorOptions {
        response_cache_size: cache_size,
        cache_policy,
        case_randomization,
        ..Default::default()
    }
}

pub const RECURSIVE_LOOKUP_DEADLINE: Duration = Duration::from_secs(20);
```

`forward.rs` 把两处 `fn` 改为 `pub(crate) fn`：

```rust
pub(crate) fn clamp_negative_soa(no_records: &mut NoRecords, max_ttl: Duration) { ... }
pub(crate) fn classify_error(error: &NetError) -> (ResponseCode, LookupError) { ... }
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_roots_test`
Expected: PASS（本任务只成立 roots/options 与常量，authority 结构体在 Task 5 加）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-plugin/src/builtin/mod.rs crates/doggy-dns-plugin/src/builtin/recursive crates/doggy-dns-plugin/src/builtin/forward.rs crates/doggy-dns-plugin/tests/recursive_roots_test.rs
git commit -m "feat(recursive): parse root hints and build the hickory recursor"
```

### Task 4: 执行器（共享 / 独立池）

**Files:**
- Create: `crates/doggy-dns-plugin/src/builtin/recursive/executor.rs`
- Create: `crates/doggy-dns-plugin/src/builtin/recursive/prime.rs`
- Modify: `crates/doggy-dns-plugin/src/builtin/recursive/mod.rs`（`pub mod executor; pub mod prime;` + re-export）
- Test: `crates/doggy-dns-plugin/tests/recursive_executor_test.rs`

**Interfaces:**
- Produces: `RecursionExecutor::{Shared(Handle), Dedicated(Arc<RecursionPool>)}`、`spawn<F>(&self, F) -> JoinHandle<F::Output>`、`handle() -> &Handle`
- Produces: `RecursionPool::{new(usize) -> Result<Arc<Self>>, handle()}`
- Produces: `PrimeState::{primed, generation, last_error, last_success_age_secs, mark_success, mark_error, reset_for_new_generation, wait_for_generation_after}`

- [ ] **Step 1: 写失败测试**

```rust
#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::{RecursionExecutor, RecursionPool};
use std::sync::Arc;

#[tokio::test]
async fn dedicated_pool_runs_on_its_own_thread() {
    let pool = RecursionPool::new(2).expect("pool builds");
    let executor = RecursionExecutor::Dedicated(Arc::clone(&pool));
    let name = executor
        .spawn(async { std::thread::current().name().map(ToOwned::to_owned) })
        .await
        .expect("task joins");
    assert!(
        name.as_deref().is_some_and(|name| name.starts_with("doggy-dns-recursive")),
        "unexpected worker name: {name:?}"
    );
}

#[tokio::test]
async fn shared_executor_runs_on_the_calling_runtime() {
    let executor = RecursionExecutor::Shared(tokio::runtime::Handle::current());
    let id = executor
        .spawn(async { std::thread::current().id() })
        .await
        .expect("task joins");
    assert_eq!(id, std::thread::current().id());
}

#[test]
fn dropping_a_pool_does_not_panic_from_an_async_context() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let pool = RecursionPool::new(1).expect("pool builds");
        drop(pool);
    });
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_executor_test`
Expected: 编译失败（类型不存在）。

- [ ] **Step 3: 实现执行器与探测状态**

`recursive/mod.rs` 声明并导出：

```rust
pub mod executor;
pub mod prime;

pub use executor::{RecursionExecutor, RecursionPool};
pub use prime::PrimeState;
```

`recursive/executor.rs`：

```rust
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;

/// Where a recursion future runs. `Shared` is the DNS worker runtime;
/// `Dedicated` is the plugin's own pool. One `Recursor` instance is only ever
/// driven through one of these handles: connections and background tasks
/// follow the ambient runtime at call time.
pub enum RecursionExecutor {
    Shared(Handle),
    Dedicated(Arc<RecursionPool>),
}

impl RecursionExecutor {
    pub fn handle(&self) -> &Handle {
        match self {
            Self::Shared(handle) => handle,
            Self::Dedicated(pool) => pool.handle(),
        }
    }

    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle().spawn(future)
    }
}

/// A dedicated recursion runtime. Dropping it must not panic inside an async
/// context, so the runtime is consumed through `shutdown_background`.
pub struct RecursionPool {
    runtime: Option<Runtime>,
    handle: Handle,
}

impl RecursionPool {
    pub fn new(worker_threads: usize) -> Result<Arc<Self>> {
        anyhow::ensure!(worker_threads > 0, "recursion pool needs at least one worker");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .thread_name("doggy-dns-recursive")
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        Ok(Arc::new(Self {
            runtime: Some(runtime),
            handle,
        }))
    }

    pub fn handle(&self) -> &Handle {
        &self.handle
    }
}

impl Drop for RecursionPool {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
```

`recursive/prime.rs`：

```rust
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;
use tokio::time::Instant;

/// Root-reachability state behind `/readyz` and `get_runtime_status`.
/// `generation` lets one long-lived probe task re-arm after `clear all`
/// without cancelling and recreating it.
#[derive(Default)]
pub struct PrimeState {
    primed: AtomicBool,
    generation: AtomicU64,
    last_error: Mutex<Option<String>>,
    last_success: Mutex<Option<Instant>>,
    notify: Notify,
}

pub struct PrimeSnapshot {
    pub primed: bool,
    pub last_error: Option<String>,
    pub last_success_age_secs: Option<u64>,
}

impl PrimeState {
    pub fn primed(&self) -> bool {
        self.primed.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .expect("prime error lock poisoned")
            .clone()
    }

    pub fn last_success_age_secs(&self) -> Option<u64> {
        self.last_success
            .lock()
            .expect("prime success lock poisoned")
            .map(|at| at.elapsed().as_secs())
    }

    pub fn snapshot(&self) -> PrimeSnapshot {
        PrimeSnapshot {
            primed: self.primed(),
            last_error: self.last_error(),
            last_success_age_secs: self.last_success_age_secs(),
        }
    }

    pub fn mark_success(&self) {
        *self
            .last_error
            .lock()
            .expect("prime error lock poisoned") = None;
        *self
            .last_success
            .lock()
            .expect("prime success lock poisoned") = Some(Instant::now());
        self.primed.store(true, Ordering::Release);
    }

    pub fn mark_error(&self, error: String) {
        *self
            .last_error
            .lock()
            .expect("prime error lock poisoned") = Some(error);
        self.primed.store(false, Ordering::Release);
    }

    /// `clear all` swapped in a fresh recursor: mark it unprobed and wake the
    /// probe task. `notify_one` stores a permit, so a reset that lands before
    /// the waiter registers is not lost.
    pub fn reset_for_new_generation(&self) {
        *self
            .last_error
            .lock()
            .expect("prime error lock poisoned") = None;
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.primed.store(false, Ordering::Release);
        self.notify.notify_one();
    }

    pub async fn wait_for_generation_after(&self, seen: u64) {
        while self.generation() == seen {
            self.notify.notified().await;
        }
    }
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_executor_test`
Expected: 3 tests PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-plugin/src/builtin/recursive/executor.rs crates/doggy-dns-plugin/src/builtin/recursive/prime.rs crates/doggy-dns-plugin/tests/recursive_executor_test.rs
git commit -m "feat(recursive): add the shared/dedicated executor and probe state"
```

### Task 5: lookup、错误映射、deadline 与 CachePurge

**Files:**
- Modify: `crates/doggy-dns-plugin/src/builtin/recursive/mod.rs`
- Modify: `crates/doggy-dns-plugin/src/cache_purge.rs:12-17`
- Test: `crates/doggy-dns-plugin/tests/recursive_test.rs`

**Interfaces:**
- Produces: `pub struct RecursiveConfig { roots_path, cache_size, min_ttl, max_ttl, case_randomization, max_inflight, worker_threads }`
- Produces: `RecursiveAuthority::build(RecursiveConfig, tokio::runtime::Handle) -> anyhow::Result<Self>`
- Produces: `pub struct RecursiveAuthority`、`pub trait RecursiveLookup`（`resolve(Query, std::time::Instant) -> Result<Message, RecursorError>`）
- Produces: `RecursiveAuthority::{from_parts, prime_state, worker_threads, is_dedicated}`
- Produces: `CachePurge::flushes_by_name() -> bool`（默认 `true`）
- Consumes: `recursor_options`、`parse_roots`、`forward::{classify_error, clamp_negative_soa}`

- [ ] **Step 1: 写失败测试（lookup 与错误映射部分）**

```rust
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursiveAuthority, RecursiveLookup,
};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType, rdata::A};
use hickory_resolver::recursor::RecursorError;
use hickory_server::net::{DnsError, NetError};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupError, LookupOptions, ZoneHandler};
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn a_message(name: &str) -> Message {
    let mut message = Message::new(0, MessageType::Response, OpCode::Query);
    message.add_answer(Record::from_rdata(
        Name::from_str(name).expect("name"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    ));
    message
}

struct Scripted {
    results: Mutex<VecDeque<Result<Message, RecursorError>>>,
}

impl Scripted {
    fn new(results: Vec<Result<Message, RecursorError>>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into()),
        })
    }
}

#[async_trait::async_trait]
impl RecursiveLookup for Scripted {
    async fn resolve(
        &self,
        _query: Query,
        _now: std::time::Instant,
    ) -> Result<Message, RecursorError> {
        self.results
            .lock()
            .expect("script lock")
            .pop_front()
            .expect("scripted result")
    }
}

fn authority(
    lookup: Arc<dyn RecursiveLookup>,
    max_ttl: Duration,
    deadline: Duration,
) -> Arc<RecursiveAuthority> {
    let rebuild_lookup = Arc::clone(&lookup);
    RecursiveAuthority::from_parts(
        lookup,
        Arc::new(move || Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        max_ttl,
        deadline,
    )
}

#[tokio::test]
async fn positive_answer_breaks_with_the_message() {
    let lookup = Scripted::new(vec![Ok(a_message("www.example."))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Ok(AuthLookup::Response(message))) => {
            assert_eq!(message.answers().len(), 1);
        }
        _ => panic!("expected a positive response"),
    }
}

#[tokio::test]
async fn empty_answer_is_nodata_not_a_positive() {
    let lookup = Scripted::new(vec![Ok(Message::new(0, MessageType::Response, OpCode::Query))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(outcome, LookupControlFlow::Break(Err(LookupError::NameExists))));
}

#[tokio::test]
async fn negative_carries_a_clamped_soa() {
    let query = Box::new(Query::query(
        Name::from_str("missing.example.").expect("name"),
        RecordType::A,
    ));
    let soa = hickory_proto::rr::rdata::SOA::new(
        Name::from_str("example.").expect("mname"),
        Name::from_str("ns.example.").expect("rname"),
        1,
        3600,
        600,
        86_400,
        3600,
    );
    let record = Record::from_rdata(
        Name::from_str("example.").expect("owner"),
        3600,
        RData::SOA(soa),
    );
    let data = hickory_resolver::recursor::AuthorityData::new(
        query,
        Some(Box::new(record)),
        true,
        true,
        None,
    );
    let lookup = Scripted::new(vec![Err(RecursorError::Negative(data))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("missing.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        )))) => {
            assert_eq!(no_records.response_code, ResponseCode::NXDomain);
            let soa = no_records.soa.expect("soa");
            assert!(soa.ttl <= 300, "ttl must be clamped to max_ttl");
        }
        _ => panic!("expected a SOA-bearing negative"),
    }
}

#[tokio::test]
async fn upstream_refused_is_final_but_servfail_is_provisional() {
    let refused = Scripted::new(vec![Err(RecursorError::Net(NetError::Dns(
        DnsError::ResponseCode(ResponseCode::Refused),
    )))]);
    let outcome = authority(refused, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::Refused)))
    ));

    let servfail = Scripted::new(vec![Err(RecursorError::Net(NetError::Dns(
        DnsError::ResponseCode(ResponseCode::ServFail),
    )))]);
    let outcome = authority(servfail, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(outcome, LookupControlFlow::Continue(_)));
}

#[tokio::test]
async fn forward_ns_is_a_provisional_servfail() {
    let lookup = Scripted::new(vec![Err(RecursorError::ForwardNS(Arc::from(
        Vec::<hickory_server::net::ForwardNSData>::new(),
    )))]);
    let outcome = authority(lookup, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_test`
Expected: 编译失败（`from_parts`/lookup 未实现）。

- [ ] **Step 3: 实现 lookup、映射与 purge**

`cache_purge.rs` trait 增加默认方法：

```rust
pub trait CachePurge: Send + Sync {
    fn clear_all(&self);
    fn clear_name(&self, name: &Name, record_types: &[RecordType]);
    /// Whether a name-scoped clear reaches this layer. A recursion cache is
    /// dropped whole; a targeted flush would cold-start it.
    fn flushes_by_name(&self) -> bool {
        true
    }
}
```

`recursive/mod.rs` 先补齐 imports 与 authority：

```rust
use anyhow::{Context, Result};
use hickory_proto::op::{Message, Query, ResponseCode};
use hickory_proto::rr::{LowerName, Name, RecordType, TSigResponseContext};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::recursor::{Recursor, RecursorError, RecursorOptions};
use hickory_server::server::{Request, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, ZoneHandler, ZoneType,
};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;

pub struct RecursiveConfig {
    pub roots_path: PathBuf,
    pub cache_size: u64,
    pub min_ttl: Duration,
    pub max_ttl: Duration,
    pub case_randomization: bool,
    pub max_inflight: usize,
    pub worker_threads: Option<usize>,
}

pub struct RecursiveAuthority {
    current: arc_swap::ArcSwap<dyn RecursiveLookup>,
    /// Captures the parsed roots and options for a whole-cache rebuild; the
    /// struct keeps no second copy that could drift.
    rebuild: Arc<dyn Fn() -> Result<Arc<dyn RecursiveLookup>, RecursorError> + Send + Sync>,
    executor: RecursionExecutor,
    gate: Arc<tokio::sync::Semaphore>,
    prime: Arc<PrimeState>,
    deadline: Duration,
    max_ttl: Duration,
    origin: LowerName,
    worker_threads: Option<usize>,
}

impl RecursiveAuthority {
    pub fn build(config: RecursiveConfig, dns_handle: tokio::runtime::Handle) -> Result<Self> {
        let roots = roots::parse_roots(&config.roots_path)?;
        let options = recursor_options(
            config.cache_size,
            config.min_ttl,
            config.max_ttl,
            config.case_randomization,
        );
        let build = {
            let roots = roots.clone();
            let options = options.clone();
            move || build_recursor(&roots, &options)
        };
        let current = build().context("building the recursor")?;
        let executor = match config.worker_threads {
            Some(threads) => RecursionExecutor::Dedicated(RecursionPool::new(threads)?),
            None => RecursionExecutor::Shared(dns_handle),
        };
        Ok(Self {
            current: arc_swap::ArcSwap::from(current),
            rebuild: Arc::new(build),
            executor,
            gate: Arc::new(tokio::sync::Semaphore::new(config.max_inflight)),
            prime: Arc::new(PrimeState::default()),
            deadline: RECURSIVE_LOOKUP_DEADLINE,
            max_ttl: config.max_ttl,
            origin: LowerName::from(Name::root()),
            worker_threads: config.worker_threads,
        })
    }
}

fn build_recursor(
    roots: &[IpAddr],
    options: &RecursorOptions,
) -> Result<Arc<dyn RecursiveLookup>, RecursorError> {
    let recursor = Recursor::with_options(roots, options.clone(), TokioRuntimeProvider::default())?;
    Ok(Arc::new(recursor))
}

#[async_trait::async_trait]
pub trait RecursiveLookup: Send + Sync {
    async fn resolve(
        &self,
        query: Query,
        now: std::time::Instant,
    ) -> Result<Message, RecursorError>;
}

#[async_trait::async_trait]
impl RecursiveLookup for Recursor<TokioRuntimeProvider> {
    async fn resolve(
        &self,
        query: Query,
        now: std::time::Instant,
    ) -> Result<Message, RecursorError> {
        Recursor::resolve(self, query, now, false).await
    }
}

impl RecursiveAuthority {
    /// Test/utility seam: the recursor and its rebuild are supplied, so a
    /// scripted lookup can drive the chain without a network.
    pub fn from_parts(
        current: Arc<dyn RecursiveLookup>,
        rebuild: Arc<dyn Fn() -> Result<Arc<dyn RecursiveLookup>, RecursorError> + Send + Sync>,
        executor: RecursionExecutor,
        max_inflight: usize,
        max_ttl: Duration,
        deadline: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            current: arc_swap::ArcSwap::from(current),
            rebuild,
            executor,
            gate: Arc::new(tokio::sync::Semaphore::new(max_inflight)),
            prime: Arc::new(PrimeState::default()),
            deadline,
            max_ttl,
            origin: LowerName::from(Name::root()),
            worker_threads: None,
        })
    }

    pub fn prime_state(&self) -> &Arc<PrimeState> {
        &self.prime
    }

    pub fn worker_threads(&self) -> Option<usize> {
        self.worker_threads
    }

    pub fn is_dedicated(&self) -> bool {
        matches!(&self.executor, RecursionExecutor::Dedicated(_))
    }

    fn map_error(&self, error: &RecursorError) -> (ResponseCode, LookupError) {
        use hickory_server::net::{DnsError, NetError, NoRecords};
        match error {
            RecursorError::Negative(data) => {
                let mut no_records = NoRecords::from(data.clone());
                if no_records.soa.is_some() {
                    crate::builtin::forward::clamp_negative_soa(&mut no_records, self.max_ttl);
                }
                (
                    no_records.response_code,
                    LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))),
                )
            }
            RecursorError::Net(error) => crate::builtin::forward::classify_error(error),
            RecursorError::ForwardNS(_) => (
                ResponseCode::ServFail,
                LookupError::ResponseCode(ResponseCode::ServFail),
            ),
            _ => (
                ResponseCode::ServFail,
                LookupError::ResponseCode(ResponseCode::ServFail),
            ),
        }
    }
}
```

`ZoneHandler`（照 `forward.rs` 的结构）：

```rust
#[async_trait::async_trait]
impl ZoneHandler for RecursiveAuthority {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
    }

    fn metrics_label(&self) -> &'static str {
        "recursive"
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn origin(&self) -> &LowerName {
        &self.origin
    }

    async fn lookup(
        &self,
        name: &LowerName,
        rtype: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        let span = tracing::info_span!(
            "dns.recursive",
            otel.kind = "client",
            "dns.question.name" = %name,
            "dns.question.type" = tracing::field::display(rtype),
            "dns.answers.count" = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        // The permit stays in this future: the spawned task must be `'static`.
        let Some(_permit) = self.gate.clone().try_acquire_owned().ok() else {
            span.record("otel.status_code", "ERROR");
            return LookupControlFlow::Continue(Err(LookupError::ResponseCode(
                ResponseCode::ServFail,
            )));
        };
        let recursor = self.current.load_full();
        let query = Query::query(crate::builtin::wire_query_name(name), rtype);
        let now = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + self.deadline;
        let joined = self
            .executor
            .spawn(async move { recursor.resolve(query, now).await });
        match tokio::time::timeout_at(deadline, joined)
            .instrument(span.clone())
            .await
        {
            Err(_) => {
                span.record("otel.status_code", "ERROR");
                tracing::warn!(query = %name, qtype = ?rtype, "recursion deadline exceeded");
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
            Ok(Err(error)) => {
                span.record("otel.status_code", "ERROR");
                tracing::warn!(query = %name, error = %error, "recursion task failed");
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
            Ok(Ok(Err(error))) => {
                let (code, lookup_error) = self.map_error(&error);
                let negative = matches!(code, ResponseCode::NoError | ResponseCode::NXDomain);
                span.record("otel.status_code", if negative { "OK" } else { "ERROR" });
                if negative {
                    tracing::debug!(query = %name, qtype = ?rtype, response_code = ?code, detail = %error, "recursive negative answer");
                    LookupControlFlow::Break(Err(lookup_error))
                } else if code == ResponseCode::ServFail {
                    tracing::warn!(query = %name, qtype = ?rtype, error = %error, "recursive lookup failed");
                    LookupControlFlow::Continue(Err(lookup_error))
                } else {
                    tracing::warn!(query = %name, qtype = ?rtype, response_code = ?code, "recursive upstream error");
                    LookupControlFlow::Break(Err(lookup_error))
                }
            }
            Ok(Ok(Ok(message))) => {
                let answers = message.answers().len();
                span.record("dns.answers.count", tracing::field::display(answers));
                if answers == 0 {
                    tracing::debug!(query = %name, qtype = ?rtype, "recursive returned an empty answer");
                    LookupControlFlow::Break(Err(LookupError::NameExists))
                } else {
                    span.record("otel.status_code", "OK");
                    LookupControlFlow::Break(Ok(AuthLookup::Response(message)))
                }
            }
        }
    }

    async fn search(
        &self,
        request: &Request,
        lookup_options: LookupOptions,
    ) -> (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>) {
        crate::zone_handler::search_via_lookup(self, request, lookup_options).await
    }

    async fn nsec_records(
        &self,
        _name: &LowerName,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }
}

impl crate::CachePurge for RecursiveAuthority {
    fn clear_all(&self) {
        match (*self.rebuild)() {
            Ok(next) => {
                self.current.store(next);
                self.prime.reset_for_new_generation();
            }
            Err(error) => {
                tracing::warn!(%error, "failed to rebuild the recursor; keeping the previous instance");
            }
        }
    }

    fn clear_name(&self, _name: &Name, _record_types: &[RecordType]) {}

    fn flushes_by_name(&self) -> bool {
        false
    }
}
```

`mod.rs` 顶部加 `#![allow(clippy::disallowed_types)] // hickory's `resolve` takes std::time::Instant`，并补 imports：`use tracing::Instrument;`、`AuthLookup/AxfrPolicy/LookupControlFlow/LookupError/LookupOptions/ZoneHandler/ZoneType`、`Request/RequestInfo/{TSigResponseContext}`、`Query/Message/ResponseCode`、`LowerName/Name/RecordType`。

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_test`
Expected: lookup/映射用例 PASS（probe 用例留到 Task 6）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-plugin/src/builtin/recursive/mod.rs crates/doggy-dns-plugin/src/cache_purge.rs crates/doggy-dns-plugin/tests/recursive_test.rs
git commit -m "feat(recursive): map recursor outcomes onto the authority chain"
```

### Task 6: 探测任务、deadline 与并发上限

**Files:**
- Modify: `crates/doggy-dns-plugin/src/builtin/recursive/mod.rs`
- Test: `crates/doggy-dns-plugin/tests/recursive_test.rs`

**Interfaces:**
- Produces: `RecursiveAuthority::spawn_prime(self: &Arc<Self>) -> tokio::task::JoinHandle<()>`
- Consumes: `PrimeState::{reset_for_new_generation, wait_for_generation_after}`

- [ ] **Step 1: 写失败测试（追加到 `recursive_test.rs`）**

```rust
use doggy_dns_plugin::CachePurge;
use tokio::sync::Notify;

/// A lookup that never answers, so the deadline path is exercised.
struct Pending;

#[async_trait::async_trait]
impl RecursiveLookup for Pending {
    async fn resolve(
        &self,
        _query: Query,
        _now: std::time::Instant,
    ) -> Result<Message, RecursorError> {
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn the_deadline_turns_a_stuck_recursion_into_servfail() {
    let handler = authority(Arc::new(Pending), Duration::from_secs(300), Duration::from_millis(50));
    let outcome = handler
        .lookup(
            &Name::from_str("slow.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

struct Gated {
    started: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl RecursiveLookup for Gated {
    async fn resolve(
        &self,
        _query: Query,
        _now: std::time::Instant,
    ) -> Result<Message, RecursorError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(a_message("gated.example."))
    }
}

#[tokio::test]
async fn a_full_gate_sheds_load_immediately() {
    let gated = Arc::new(Gated {
        started: Notify::new(),
        release: Notify::new(),
    });
    let handler = RecursiveAuthority::from_parts(
        gated.clone(),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        1,
        Duration::from_secs(300),
        Duration::from_secs(5),
    );
    let first = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            handler
                .lookup(
                    &Name::from_str("first.example.").expect("name").into(),
                    RecordType::A,
                    None,
                    LookupOptions::default(),
                )
                .await
        })
    };
    gated.started.notified().await;

    let second = handler
        .lookup(
            &Name::from_str("second.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(
        matches!(second, LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))),
        "the second lookup must not wait for a permit"
    );

    gated.release.notify_one();
    assert!(matches!(
        first.await.expect("first lookup joins"),
        LookupControlFlow::Break(Ok(AuthLookup::Response(_)))
    ));
}

/// Fails the first probe, then answers: the probe must back off and recover.
struct Recovering {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl RecursiveLookup for Recovering {
    async fn resolve(
        &self,
        _query: Query,
        _now: std::time::Instant,
    ) -> Result<Message, RecursorError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Err(RecursorError::Timeout)
        } else {
            Ok(a_message("."))
        }
    }
}

#[tokio::test]
async fn the_probe_backs_off_and_recovers() {
    let handler = RecursiveAuthority::from_parts(
        Arc::new(Recovering {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    let task = handler.spawn_prime();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the probe recovers");
    assert!(handler.prime_state().last_error().is_none());
    assert!(handler.prime_state().last_success_age_secs().is_some());
    task.abort();
}

#[tokio::test]
async fn clear_all_re_arms_the_probe_on_the_new_instance() {
    let rebuilds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rebuild = {
        let rebuilds = Arc::clone(&rebuilds);
        Arc::new(move || {
            rebuilds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Arc::new(Scripted::new(vec![Ok(a_message("."))])) as Arc<dyn RecursiveLookup>)
        })
    };
    let handler = RecursiveAuthority::from_parts(
        Scripted::new(vec![Ok(a_message("."))]),
        rebuild,
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    let task = handler.spawn_prime();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first probe");

    handler.clear_all();
    assert!(!handler.prime_state().primed(), "a swapped instance starts unprobed");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("re-probe");
    assert_eq!(rebuilds.load(std::sync::atomic::Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn a_recursion_instance_reports_its_executor() {
    let handler = authority(Arc::new(Pending), Duration::from_secs(300), Duration::from_secs(1));
    assert!(!handler.is_dedicated());
    assert_eq!(handler.worker_threads(), None);
    assert_eq!(handler.metrics_label(), "recursive");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_test`
Expected: 编译失败（`spawn_prime` 不存在）。

- [ ] **Step 3: 实现 `spawn_prime`**

```rust
impl RecursiveAuthority {
    /// Root-reachability probe: one `. NS` resolution, retried with backoff
    /// until it succeeds, then idle until `clear all` bumps the generation.
    /// Runs on the plugin's executor, never inline on the management runtime.
    pub fn spawn_prime(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let this = Arc::clone(self);
        this.executor.spawn(async move {
            let mut seen = this.prime.generation();
            'generation: loop {
                if this.prime.primed() {
                    this.prime.wait_for_generation_after(seen).await;
                    seen = this.prime.generation();
                    continue;
                }
                let mut backoff = Duration::from_secs(1);
                loop {
                    let Some(_permit) = this.gate.clone().try_acquire_owned().ok() else {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    let query = Query::query(Name::root(), RecordType::NS);
                    let now = std::time::Instant::now();
                    let outcome = this.current.load_full().resolve(query, now).await;
                    match outcome {
                        Ok(_) => {
                            this.prime.mark_success();
                            seen = this.prime.generation();
                            continue 'generation;
                        }
                        Err(error) => {
                            this.prime.mark_error(error.to_string());
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(Duration::from_secs(60));
                        }
                    }
                }
            }
        })
    }
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p doggy-dns-plugin --features recursor --test recursive_test`
Expected: 全部 PASS（`the_probe_backs_off_and_recovers` 约 1s）。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-plugin/src/builtin/recursive/mod.rs crates/doggy-dns-plugin/tests/recursive_test.rs
git commit -m "feat(recursive): probe the roots and enforce a per-lookup deadline"
```

### Task 7: 控制面信号与按名刷新例外

**Files:**
- Modify: `crates/doggy-dns-control/src/live.rs`
- Modify: `src/cache_admin.rs:119-143`
- Test: `crates/doggy-dns-control/tests/state_test.rs`
- Test: `crates/doggy-dns-plugin/tests/recursive_test.rs`

**Interfaces:**
- Produces: `doggy_dns_control::live::RecursiveSignal`、`LiveState::register_recursive(name, probe)`
- Consumes: `CachePurge::flushes_by_name`

- [ ] **Step 1: 写失败测试**

追加到 `crates/doggy-dns-plugin/tests/recursive_test.rs`：

```rust
#[test]
fn a_recursion_layer_does_not_flush_by_name() {
    let handler = authority(Arc::new(Pending), Duration::from_secs(300), Duration::from_secs(1));
    assert!(!handler.flushes_by_name());
}
```

追加到 `crates/doggy-dns-control/tests/state_test.rs`：

```rust
#[test]
fn a_recursive_signal_renders_under_its_name() {
    use doggy_dns_control::live::{LiveState, RecursiveSignal};
    let mut state = LiveState::new();
    state.register_recursive("recursive[0]", || RecursiveSignal {
        pool: "shared".to_string(),
        worker_threads: None,
        primed: true,
        last_error: None,
        last_success_age_secs: Some(3),
    });
    let snapshot = state.snapshot();
    let signal = &snapshot["signals"]["recursive[0]"];
    assert_eq!(signal["pool"], "shared");
    assert_eq!(signal["primed"], true);
    assert_eq!(signal["lastSuccessAgeSecs"], 3);
}
```

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p doggy-dns-control --test state_test a_recursive_signal
cargo test -p doggy-dns-plugin --features recursor --test recursive_test a_recursion_layer
```
Expected: 编译失败（`RecursiveSignal`/`flushes_by_name` 未定义）。

- [ ] **Step 3: 实现信号与跳过逻辑**

`crates/doggy-dns-control/src/live.rs`：

```rust
/// Root-reachability signal for one `recursive` plugin. Neutral shape: the
/// binary fills it from `PrimeState`, the control crate never depends on the
/// plugin.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RecursiveSignal {
    /// `shared` (DNS worker runtime) or `dedicated` (own pool).
    pub pool: String,
    pub worker_threads: Option<usize>,
    pub primed: bool,
    pub last_error: Option<String>,
    pub last_success_age_secs: Option<u64>,
}

impl LiveState {
    /// Signal for one `recursive` plugin, keyed by its chain label
    /// (`recursive[<index>]`).
    pub fn register_recursive(
        &mut self,
        name: impl Into<String>,
        probe: impl Fn() -> RecursiveSignal + Send + Sync + 'static,
    ) {
        self.register(name, move || {
            serde_json::to_value(probe()).expect("recursive signal is serializable")
        });
    }
}
```

`src/cache_admin.rs`：

```rust
    fn ensure_layers(&self) -> Result<(), CacheAdminError> {
        if self.xdp.is_none() && self.layers.is_empty() {
            return Err(CacheAdminError::Internal(
                "no cache layer is configured (XDP disabled and no plugin with a response cache: \
                 forward, native, sql or recursive)"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn clear_layers(&self, names: &[Name], record_types: &[RecordType]) -> Vec<String> {
        let mut labels = Vec::with_capacity(self.layers.len());
        for (label, layer) in &self.layers {
            // A recursion cache is dropped whole: a targeted flush would
            // cold-start it, so the layer only answers `clear all`.
            if !layer.flushes_by_name() {
                continue;
            }
            for name in names {
                layer.clear_name(name, record_types);
            }
            labels.push(label.clone());
        }
        labels
    }
```

- [ ] **Step 4: 运行确认通过**

```bash
cargo test -p doggy-dns-control --test state_test
cargo test -p doggy-dns-plugin --features recursor --test recursive_test
```
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/doggy-dns-control/src/live.rs crates/doggy-dns-control/tests/state_test.rs src/cache_admin.rs crates/doggy-dns-plugin/tests/recursive_test.rs
git commit -m "feat(control): report recursive probe state and skip name-scoped flushes"
```

### Task 8: 二进制装配（plugins / main / 启动顺序）

**Files:**
- Modify: `crates/doggy-dns-plugin/src/builtin/recursive/mod.rs`（`dedicated_handle`）
- Modify: `src/plugins.rs:65-90,79,218-278`
- Modify: `src/main.rs:111-119,173-193,269-280,334-340`
- Test: `tests/recursive_feature_gate_test.rs`

**Interfaces:**
- Produces: `AuthorityBuild::{runtimes: Vec<(tokio::runtime::Handle, &'static str)>, recursive: Vec<RecursivePlugin>}`
- Produces: `plugins::RecursivePlugin { name, start_probe: Box<dyn FnOnce() -> JoinHandle<()> + Send>, signal: Box<dyn Fn() -> RecursiveSignal + Send + Sync> }`（feature 无关）
- Produces: `build_authority_chain(config, views, dns_handle: &tokio::runtime::Handle)`
- Produces: `RecursiveAuthority::dedicated_handle() -> Option<tokio::runtime::Handle>`

- [ ] **Step 1: 写失败测试（feature 未编入时的启动错误）**

```rust
#![allow(clippy::disallowed_methods)]
#![cfg(not(feature = "recursor"))]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

#[test]
fn a_recursive_plugin_without_the_feature_fails_at_startup() {
    let path = std::env::temp_dir().join(format!(
        "doggy-recursive-gate-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(
        &path,
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
kind = "recursive"
enabled = true
roots = "/usr/share/dns/root.hints"
"#,
    )
    .expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&path)
        .output()
        .expect("run the binary");
    let _ = std::fs::remove_file(&path);

    assert!(!output.status.success(), "startup must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("recursor"), "unexpected stderr: {stderr}");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test --test recursive_feature_gate_test`
Expected: FAIL —— 进程以“未知 kind”或正常启动退出，stderr 不含 `recursor`。

- [ ] **Step 3: 实现装配**

`recursive/mod.rs` 增加：

```rust
impl RecursiveAuthority {
    /// The dedicated pool's handle, when `worker_threads` configured one.
    pub fn dedicated_handle(&self) -> Option<tokio::runtime::Handle> {
        match &self.executor {
            RecursionExecutor::Dedicated(pool) => Some(pool.handle().clone()),
            RecursionExecutor::Shared(_) => None,
        }
    }
}
```

`src/plugins.rs`：

```rust
#[cfg(feature = "recursor")]
use hickory_server::zone_handler::ZoneHandler;

pub(crate) struct AuthorityBuild {
    pub(crate) watchers: Vec<(String, Arc<NacosServiceWatcher>)>,
    pub(crate) sql: Vec<(String, Arc<SqlAuthority>)>,
    pub(crate) chain: AuthorityChain,
    pub(crate) caches: Vec<(String, Arc<dyn CachePurge>)>,
    /// Runtimes the telemetry gauges must cover, beyond the DNS runtime.
    pub(crate) runtimes: Vec<(tokio::runtime::Handle, &'static str)>,
    /// Probes the binary starts after the DNS port is bound.
    pub(crate) recursive: Vec<RecursivePlugin>,
}

/// A recursive plugin's deferred probe and live signal. Both closures are
/// built inside the feature-gated branch, so this struct and `AuthorityBuild`
/// stay feature-independent.
pub(crate) struct RecursivePlugin {
    pub(crate) name: String,
    pub(crate) start_probe: Box<dyn FnOnce() -> tokio::task::JoinHandle<()> + Send>,
    pub(crate) signal:
        Box<dyn Fn() -> doggy_dns_control::live::RecursiveSignal + Send + Sync>,
}

pub(crate) async fn build_authority_chain(
    config: &DoggyDnsConfig,
    views: &Arc<ViewCatalog>,
    dns_handle: &tokio::runtime::Handle,
) -> Result<AuthorityBuild> {
    // ...
    let mut runtimes = Vec::new();
    let mut recursive = Vec::new();
    // ... existing arms unchanged ...
            PluginKind::Recursive => {
                #[cfg(feature = "recursor")]
                {
                    use doggy_dns_plugin::builtin::recursive::{RecursiveAuthority, RecursiveConfig};
                    let config = RecursiveConfig {
                        roots_path: std::path::PathBuf::from(
                            plugin.roots.as_deref().unwrap_or_default(),
                        ),
                        cache_size: u64::from(plugin.cache_size()),
                        min_ttl: Duration::from_secs(u64::from(plugin.min_ttl())),
                        max_ttl: Duration::from_secs(u64::from(plugin.max_ttl())),
                        case_randomization: plugin.case_randomization(),
                        max_inflight: plugin.max_inflight_lookups(),
                        worker_threads: plugin.worker_threads,
                    };
                    let authority = Arc::new(
                        RecursiveAuthority::build(config, dns_handle.clone())
                            .with_context(|| format!("plugins[{i}].roots"))?,
                    );
                    if let Some(handle) = authority.dedicated_handle() {
                        runtimes.push((handle, "recursive"));
                    }
                    let name = format!("recursive[{i}]");
                    let zones = ZoneSet::new(parse_zone_list(i, plugin)?);
                    let entry: Arc<dyn AuthorityHandler> =
                        Arc::new(ZoneAuthority::external_with_authoritative(
                            authority.clone() as Arc<dyn ZoneHandler>,
                            plugin.authoritative,
                        ));
                    tracing::info!(
                        plugin = %name,
                        zones = plugin.zones.len(),
                        authoritative = plugin.authoritative,
                        worker_threads = ?plugin.worker_threads,
                        "loaded plugin"
                    );
                    handlers.push((name.clone(), zone_scoped(entry, zones)));
                    caches.push((name.clone(), authority.clone()));
                    let signal_authority = Arc::clone(&authority);
                    let start_authority = Arc::clone(&authority);
                    recursive.push(RecursivePlugin {
                        name: name.clone(),
                        start_probe: Box::new(move || start_authority.spawn_prime()),
                        signal: Box::new(move || {
                            let snapshot = signal_authority.prime_state().snapshot();
                            doggy_dns_control::live::RecursiveSignal {
                                pool: if signal_authority.is_dedicated() {
                                    "dedicated"
                                } else {
                                    "shared"
                                }
                                .to_string(),
                                worker_threads: signal_authority.worker_threads(),
                                primed: snapshot.primed,
                                last_error: snapshot.last_error,
                                last_success_age_secs: snapshot.last_success_age_secs,
                            }
                        }),
                    });
                }
                #[cfg(not(feature = "recursor"))]
                {
                    anyhow::bail!(
                        "plugins[{i}]: this binary was built without the `recursor` feature; \
                         rebuild with `--features recursor`"
                    );
                }
            }
    // ...
    Ok(AuthorityBuild {
        watchers,
        sql,
        chain: AuthorityChain::new(handlers),
        caches,
        runtimes,
        recursive,
    })
}
```

`src/main.rs`：

```rust
    // Only the DNS runtime's gauges used to be exported here; the recursive
    // plugins may own pools, so registration moves after the chain is built.
```
删除 `main()` 中的 `telemetry.register_tokio_runtimes(&[(dns_handle, "dns")]);`。

`async_main`：

```rust
    let plugins::AuthorityBuild {
        watchers,
        sql,
        chain,
        caches,
        runtimes,
        recursive,
    } = plugins::build_authority_chain(&config, &views, dns_handle).await?;
    {
        let mut runtime_refs: Vec<(&tokio::runtime::Handle, &'static str)> =
            Vec::with_capacity(1 + runtimes.len());
        runtime_refs.push((dns_handle, "dns"));
        for (handle, label) in &runtimes {
            runtime_refs.push((handle, *label));
        }
        telemetry.register_tokio_runtimes(&runtime_refs);
    }
```

`dns::start_server` 返回后（`tracing::info!("doggy-dns is ready")` 之后），探测与信号一起装配：

```rust
    // The probe starts only after the port is bound: startup (and its logs)
    // reads as "serving, probing the roots", never "probing while unbindable".
    let mut live = control_plane::build_live_state(&watchers, sql_store.as_ref(), xdp.enabled());
    let mut prime_tasks = Vec::with_capacity(recursive.len());
    for plugin in recursive {
        live.register_recursive(plugin.name, plugin.signal);
        prime_tasks.push((plugin.start_probe)());
    }
```

关闭序列（`sql_task` 停止之后、`Ok(drained)` 之前）：

```rust
    // Stop probing before the recursor instances (and their pools) drop.
    for task in prime_tasks {
        task.abort();
    }
```

- [ ] **Step 4: 运行确认通过**

```bash
cargo test --test recursive_feature_gate_test         # 默认构建：启动错误
cargo build --features recursor                        # 编入路径可编译
cargo test -p doggy-dns-plugin --features recursor     # 递归单测
```
Expected: 全部通过；默认二进制不编入递归，配置了该 kind 时启动即报错。

- [ ] **Step 5: 提交**

```bash
git add src/plugins.rs src/main.rs crates/doggy-dns-plugin/src/builtin/recursive/mod.rs tests/recursive_feature_gate_test.rs
git commit -m "feat(recursive): wire the authority, probe and runtime gauges into the binary"
```

### Task 9: 文档、镜像/CI 与网络 e2e

**Files:**
- Modify: `docs/resolvers.md`（三处 `4096`、`Status: planned`、执行器/探测/上限）
- Modify: `docs/configuration.md`、`docs/observability.md`、`AGENTS.md`
- Modify: `config/doggy-dns.toml:159`
- Modify: `Dockerfile:48`、`.github/workflows/image.yml:64-134`
- Create: `tests/recursive_e2e_test.rs`

- [ ] **Step 1: 文档与配置**

`docs/resolvers.md`：

- 删除 `recursive` 一节的 “Status: planned” 引用块，改为已实现。
- `native`/`forward`/`recursive` 示例里的 `cache_size` 注释统一为 `# entries, default 65536`（当前三处写着 4096）。
- 补充：`max_inflight_lookups`（默认 1024，溢出立即 `SERVFAIL`）、20s 整体 deadline、`worker_threads` 的两种执行模式、探测只做就绪信号、`deny_server` 导致私网权威分区必须走 zone 插件或 `forward`。

`docs/configuration.md`：

- `[[plugins]]` 字段表加 `roots`、`case_randomization`、`worker_threads`、`max_inflight_lookups`（SQL/recursive 共用）。
- 校验小节加 recursive 规则（roots 必填、>0 限制、zones 允许 `.`）。
- `flush_cache`：`clear` 覆盖递归层；name-scoped `clear`/`refresh` 不作用于递归层，`resolvers_flushed` 不列出它。
- 补 §6.7 的“不可配边界”表（5s/2 次/200 查询/24 层/CNAME 64）。

`docs/observability.md`：`dns.recursive` span 字段、`recursive` 指标标签、独立池的 `tokio.runtime.*`（name=`recursive`）、`/readyz` 的 recursive 信号块。

`AGENTS.md` Behavior Contract 增加 “Recursive resolver” 段：AA=0/RA=1、正/负/失败控制流、20s deadline、permit、探测时机、flush 例外、XDP/RRL 不计费、feature 门。

`config/doggy-dns.toml` 的注释示例：

```toml
#cache_size = 131072                   # response entries; code default 65536
```

- [ ] **Step 2: 镜像与 CI**

`Dockerfile`：

```dockerfile
# Official images include built-in recursion; `cargo build` still excludes it.
ARG FEATURES=recursor
```

`.github/workflows/image.yml`：不改 matrix 结构，只把每条 `features` 的值加上 `recursor`（`""` → `recursor`，`jemalloc` → `jemalloc,recursor`，`xdp` → `xdp,recursor`，`xdp,jemalloc` → `xdp,jemalloc,recursor`），并把第 131–134 行 `case` 的期望字符串同步成这四组。

- [ ] **Step 3: 网络 e2e（`#[ignore]`）**

```rust
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::{RecursiveAuthority, RecursiveConfig};
use hickory_proto::rr::{Name, RecordType};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupOptions, ZoneHandler};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

#[tokio::test]
#[ignore = "needs egress to the root servers"]
async fn resolves_a_public_name_from_the_roots() {
    let roots_path = std::env::var("DOGGY_ROOT_HINTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/dns/root.hints"));
    let authority = RecursiveAuthority::build(
        RecursiveConfig {
            roots_path,
            cache_size: 4096,
            min_ttl: Duration::from_secs(10),
            max_ttl: Duration::from_secs(300),
            case_randomization: true,
            max_inflight: 16,
            worker_threads: None,
        },
        tokio::runtime::Handle::current(),
    )
    .expect("recursor builds from root hints");

    let outcome = authority
        .lookup(
            &Name::from_str("example.com.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Ok(AuthLookup::Response(message))) => {
            assert!(!message.answers().is_empty());
        }
        _ => panic!("expected a positive recursive answer"),
    }
}
```

Run: `cargo test --features recursor --test recursive_e2e_test -- --ignored`
Expected: 有根网络时 PASS。

- [ ] **Step 4: 全量门禁**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
cargo build
cargo build --features recursor
cargo build --features xdp,recursor
```
Expected: 全绿；默认 `cargo build` 不编入 recursor。

- [ ] **Step 5: 提交**

```bash
git add docs/resolvers.md docs/configuration.md docs/observability.md AGENTS.md config/doggy-dns.toml Dockerfile .github/workflows/image.yml tests/recursive_e2e_test.rs
git commit -m "docs(recursive): document the built-in resolver and ship it in images"
```

---

## Self-Review

**Spec coverage**

| Spec § | Task |
|---|---|
| §4 决策表 | 1（kind/字段）、2（feature）、7（flush）、8（runtime/probe） |
| §5 配置面与校验 | 1 |
| §6.1 crate/feature | 2、8 |
| §6.2 Recursor 构建 | 3 |
| §6.3 控制流/错误映射/deadline/permit | 5、6 |
| §6.4 缓存与 flush | 5、7 |
| §6.5 探测与就绪 | 6、8 |
| §6.6 观测 | 5（span）、8（runtime gauge）、9（文档） |
| §6.7 固定边界 | 3（options 默认）、9（文档） |
| §7 安全 | 3（deny_server 默认）、9（文档） |
| §8 测试 | 1–8 |
| §9 文档 | 9 |
| §10 风险 | 6（deadline/探测）、8（shutdown） |

**Placeholder scan:** 无 TBD/TODO/FIXME；每个代码步骤都是可直接粘贴的片段，临时文件统一用 `std::env::temp_dir()`，未引入新依赖。

**Type consistency:** `RecursiveConfig`/`RecursiveAuthority`/`RecursionExecutor`/`PrimeState`/`RecursiveSignal` 的字段与构造函数在 Task 3–8 中一致；`flushes_by_name` 在 Task 5 定义、Task 7 使用；`dedicated_handle` 在 Task 8 定义并使用。
