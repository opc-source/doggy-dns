# LazyZoneHandler（阶段 2）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 `doggy-dns-plugin` 里实现单 zone 的 `LazyZoneHandler`：按需从 `ZoneSource` 取数，用有界正/负/referral 缓存、singleflight、TTL 刷新和 serve-stale 承接重复查询，并随 SOA serial 变化整体失效。

**Architecture:** `ZoneSource` 是阶段 3 SQL 源要实现的只读契约；`LazyZoneHandler` 自己实现 `AuthorityHandler`，直接作为 chain entry 使用（阶段 3 的 `SqlAuthority` 只负责按后缀选 zone）。缓存放在 `lazy/cache.rs`，singleflight 放在 `lazy/flight.rs`，handler 流程在 `lazy/mod.rs`。本阶段不接配置、不接控制面；阶段 3 再接 `PluginKind::Sql`。

**Tech Stack:** Rust 2024、Tokio（time/sync）、`lru` 0.18、hickory 0.26.4。

**Spec:** `docs/superpowers/specs/2026-12-03-general-authoritative-dns-platform-design.md`（§5.4–5.9、§6.7、§7.2–7.4、§8.2、§13.1–13.2）

## 范围说明

- 本计划只做阶段 2。阶段 3（`doggy-dns-sql` crate、SQLite schema、配置、控制面）在阶段 2 合入后另写计划。阶段 2 的代码通过测试里的 `FakeSource` 驱动，生产消费者在阶段 3 出现；两者在同一个 `feat/general-authoritative-dns` 分支上完成后再评审合并。
- 不实现 DNSSEC、AXFR/IXFR、delegation 数据来源；DS 在 cut 点直接由 metadata 合成 NODATA。

## Global Constraints

- Rust edition 2024，stable；`rustfmt` max_width 100。
- `.clippy.toml` 禁用 `.unwrap()`、`std::time::Instant`、`std::thread::sleep`、`std::env::set_var/remove_var`；测试 crate 根部 `#![allow(clippy::disallowed_methods)]`。
- 时间统一用 `tokio::time::Instant`；缓存过期、serve-stale、退避都必须用它，测试用 `#[tokio::test(start_paused = true)]`。
- 新增依赖仅：workspace 增加 `lru = "0.18"`；`doggy-dns-plugin` 增加 `lru = { workspace = true }` 与 `tokio = { workspace = true }`（当前只是 dev-dependency）。
- 提交前：`cargo fmt --all -- --check`、`cargo clippy --all-features --all-targets -- -D warnings`、`cargo test --workspace`、`cargo bench --no-run --workspace`。
- 命中缓存原样发射存储的 TTL，不递减；serve-stale 同样原样发射（spec §5.5）。
- 错误不得写成负缓存；serial 不匹配的结果不得写入缓存。
- 现有 `AuthorityResponse` 契约不变；`ZoneSource` 不得构造 `External`。

## 文件结构

- Create `crates/doggy-dns-plugin/src/lazy/mod.rs` — 公共类型、`LazyZoneHandler`、`ZoneSource`。
- Create `crates/doggy-dns-plugin/src/lazy/cache.rs` — `CacheKey`、`CachedValue`、`CachedEntry`、`BoundedCache`、字节/TTL 工具。
- Create `crates/doggy-dns-plugin/src/lazy/flight.rs` — per-key singleflight。
- Modify `crates/doggy-dns-plugin/src/lib.rs` — `pub mod lazy;`
- Modify `Cargo.toml`（workspace）与 `crates/doggy-dns-plugin/Cargo.toml` — `lru`、`tokio`。
- Test `crates/doggy-dns-plugin/tests/lazy_zone_test.rs` — `FakeSource` 与全部行为测试。

---

### Task 1: 类型、ZoneSource 与 handler 骨架

**Files:**
- Create: `crates/doggy-dns-plugin/src/lazy/mod.rs`
- Modify: `crates/doggy-dns-plugin/src/lib.rs`
- Modify: `Cargo.toml`、`crates/doggy-dns-plugin/Cargo.toml`
- Test: `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`

**Interfaces:**
- Consumes: `AuthorityResponse`、`AuthorityHandler`、`LookupControlFlow`、`LookupOptions`、`LowerName`、`SerialNumber`。
- Produces（后续任务依赖的精确签名）：
  - `LazyZoneConfig`（字段见 Task 3，本任务只需构造与 `Default`）。
  - `ZoneMetadata { pub soa: Record, pub cuts: Arc<HashSet<LowerName>> }`，`fn serial(&self) -> u32`。
  - `LookupResult { pub serial: u32, pub response: AuthorityResponse }`。
  - `#[async_trait] pub trait ZoneSource { async fn metadata(&self, origin: &LowerName) -> anyhow::Result<ZoneMetadata>; async fn lookup(&self, origin: &LowerName, name: &LowerName, record_type: RecordType, options: LookupOptions) -> anyhow::Result<LookupResult>; fn refresh_mode(&self) -> RefreshMode; }`。
  - `RefreshMode { SqliteDataVersion, PostgresListenNotify }`。
  - `LazyZoneHandler::new(origin: LowerName, source: Arc<dyn ZoneSource>, metadata: ZoneMetadata, config: LazyZoneConfig) -> Self`，`origin()`、`metadata()`、`epoch()`。
  - `LazyZoneHandler` 实现 `AuthorityHandler`：zone 外 `Skip`；zone 内 `Break(Ok(..))` 或 `Break(Err(ResponseCode(ServFail)))`。

- [x] **Step 1: 写失败测试**

创建 `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`，先放共享夹具与 Task 1 的用例：

```rust
#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::lazy::{
    LazyZoneConfig, LazyZoneHandler, LookupResult, RefreshMode, ZoneMetadata, ZoneSource,
};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, NS, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

type ResponseFn = dyn Fn(&LowerName, RecordType) -> AuthorityResponse + Send + Sync;

struct FakeSource {
    lookups: AtomicUsize,
    serial: AtomicU32,
    metadata: ZoneMetadata,
    response: Arc<ResponseFn>,
}

impl FakeSource {
    fn new(metadata: ZoneMetadata, serial: u32, response: impl Fn(&LowerName, RecordType) -> AuthorityResponse + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            serial: AtomicU32::new(serial),
            metadata,
            response: Arc::new(response),
        })
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ZoneSource for FakeSource {
    async fn metadata(&self, _origin: &LowerName) -> anyhow::Result<ZoneMetadata> {
        Ok(self.metadata.clone())
    }

    async fn lookup(
        &self,
        _origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
        _options: LookupOptions,
    ) -> anyhow::Result<LookupResult> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        Ok(LookupResult {
            serial: self.serial.load(Ordering::Relaxed),
            response: (self.response)(name, record_type),
        })
    }

    fn refresh_mode(&self) -> RefreshMode {
        RefreshMode::SqliteDataVersion
    }
}

fn name(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

fn a_record(owner: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
}

fn soa(zone: &str, ttl: u32) -> Record {
    let origin = Name::from_str(zone).expect("valid zone");
    let admin = Name::from_str(&format!("hostmaster.{zone}")).expect("valid admin");
    Record::from_rdata(
        origin.clone(),
        ttl,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, ttl)),
    )
}

fn metadata(zone: &str, serial: u32, cuts: &[&str]) -> ZoneMetadata {
    let soa = match soa(zone, 60).data() {
        RData::SOA(data) => {
            let mut data = data.clone();
            data.serial = serial;
            Record::from_rdata(
                Name::from_str(zone).expect("valid zone"),
                60,
                RData::SOA(data),
            )
        }
        _ => unreachable!("soa helper always returns SOA"),
    };
    ZoneMetadata {
        soa,
        cuts: Arc::new(cuts.iter().map(|cut| name(cut)).collect::<HashSet<_>>()),
    }
}

fn answer(name: &LowerName, record_type: RecordType) -> AuthorityResponse {
    if record_type == RecordType::A {
        AuthorityResponse::Answer {
            answers: vec![a_record(&name.to_string())].into(),
            additionals: Vec::new().into(),
        }
    } else {
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa("example.com.", 60)),
            negative_ttl: 60,
        }
    }
}

fn referral() -> AuthorityResponse {
    AuthorityResponse::Referral {
        authorities: vec![Record::from_rdata(
            Name::from_str("sub.example.com.").expect("valid cut"),
            60,
            RData::NS(NS(Name::from_str("ns1.sub.example.com.").expect("valid ns"))),
        )]
        .into(),
        additionals: vec![a_record("ns1.sub.example.com.")].into(),
    }
}

async fn lookup(
    handler: &LazyZoneHandler,
    qname: &str,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse> {
    handler
        .lookup(&name(qname), record_type, None, LookupOptions::default())
        .await
}

#[tokio::test]
async fn skips_names_outside_the_zone() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    );
    assert!(matches!(
        lookup(&handler, "www.other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn answers_from_the_source() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    );
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an answer, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn answers_nodata_from_the_source() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    );
    match lookup(&handler, "www.example.com.", RecordType::AAAA).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn names_below_a_cut_get_a_referral() {
    let source = FakeSource::new(metadata("example.com.", 1, &["sub.example.com."]), 1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    assert!(matches!(
        lookup(&handler, "www.sub.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}

#[tokio::test]
async fn ds_at_a_cut_is_authoritative_nodata_without_the_source() {
    let source = FakeSource::new(metadata("example.com.", 1, &["sub.example.com."]), 1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn a_stale_serial_is_not_served() {
    let source = FakeSource::new(metadata("example.com.", 7, &[]), 6, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn a_failing_source_answers_servfail() {
    let source = Arc::new(FailingSource);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}
```

`FailingSource` 是测试文件里的第二个 source：

```rust
struct FailingSource;

#[async_trait]
impl ZoneSource for FailingSource {
    async fn metadata(&self, _origin: &LowerName) -> anyhow::Result<ZoneMetadata> {
        anyhow::bail!("unavailable")
    }

    async fn lookup(
        &self,
        _origin: &LowerName,
        _name: &LowerName,
        _record_type: RecordType,
        _options: LookupOptions,
    ) -> anyhow::Result<LookupResult> {
        anyhow::bail!("unavailable")
    }

    fn refresh_mode(&self) -> RefreshMode {
        RefreshMode::SqliteDataVersion
    }
}
```

- [x] **Step 2: 运行测试，确认编译失败**

Run: `cargo test -p doggy-dns-plugin --test lazy_zone_test`
Expected: 编译失败，`no module named lazy` / `LazyZoneConfig` 未定义。

- [x] **Step 3: 增加依赖与模块声明**

`Cargo.toml`（workspace `[workspace.dependencies]`）加：

```toml
lru = "0.18"
```

`crates/doggy-dns-plugin/Cargo.toml` 的 `[dependencies]` 加：

```toml
tokio = { workspace = true }
```

`crates/doggy-dns-plugin/src/lib.rs` 加：

```rust
pub mod lazy;
```

- [x] **Step 4: 实现 `lazy/mod.rs` 骨架**

```rust
//! Lazy single-zone authority backed by a [`ZoneSource`].

use crate::authority::AuthorityHandler;
use crate::response::AuthorityResponse;
use async_trait::async_trait;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, RData, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// Tuning knobs for one lazy zone. Phase 3 maps these from `[[plugins]]`.
pub struct LazyZoneConfig {
    pub cache_size: usize,
    pub max_cache_bytes: usize,
    pub max_inflight_lookups: usize,
    pub query_timeout: Duration,
    pub max_stale: Duration,
    pub min_cache_ttl: Duration,
}

impl Default for LazyZoneConfig {
    fn default() -> Self {
        Self {
            cache_size: 65_536,
            max_cache_bytes: 256 * 1024 * 1024,
            max_inflight_lookups: 256,
            query_timeout: Duration::from_secs(3),
            max_stale: Duration::from_secs(3_600),
            min_cache_ttl: Duration::ZERO,
        }
    }
}

/// The zone's current SOA plus its delegation cuts (empty when none).
#[derive(Clone)]
pub struct ZoneMetadata {
    pub soa: Record,
    pub cuts: Arc<HashSet<LowerName>>,
}

impl ZoneMetadata {
    pub fn serial(&self) -> u32 {
        match self.soa.data() {
            RData::SOA(soa) => soa.serial,
            _ => unreachable!("zone metadata always holds an SOA record"),
        }
    }
}

/// One source answer plus the serial the read transaction observed.
pub struct LookupResult {
    pub serial: u32,
    pub response: AuthorityResponse,
}

/// Read-only backend for one zone.
#[async_trait]
pub trait ZoneSource: Send + Sync {
    async fn metadata(&self, origin: &LowerName) -> anyhow::Result<ZoneMetadata>;
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
        options: LookupOptions,
    ) -> anyhow::Result<LookupResult>;
    fn refresh_mode(&self) -> RefreshMode;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshMode {
    SqliteDataVersion,
    PostgresListenNotify,
}

#[derive(Clone)]
pub struct LazyZoneHandler {
    inner: Arc<Inner>,
}

struct Inner {
    origin: LowerName,
    source: Arc<dyn ZoneSource>,
    config: LazyZoneConfig,
    state: RwLock<State>,
}

struct State {
    metadata: ZoneMetadata,
    epoch: u64,
}

impl LazyZoneHandler {
    pub fn new(
        origin: LowerName,
        source: Arc<dyn ZoneSource>,
        metadata: ZoneMetadata,
        config: LazyZoneConfig,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                origin,
                source,
                config,
                state: RwLock::new(State { metadata, epoch: 0 }),
            }),
        }
    }

    pub fn origin(&self) -> &LowerName {
        &self.inner.origin
    }

    pub fn epoch(&self) -> u64 {
        self.inner.state.read().expect("state lock poisoned").epoch
    }

    pub fn metadata(&self) -> ZoneMetadata {
        self.inner.state.read().expect("state lock poisoned").metadata.clone()
    }

    fn current_serial(&self) -> u32 {
        self.inner.state.read().expect("state lock poisoned").metadata.serial()
    }

    fn nearest_cut(&self, name: &LowerName) -> Option<LowerName> {
        let state = self.inner.state.read().expect("state lock poisoned");
        if state.metadata.cuts.is_empty() {
            return None;
        }
        let mut probe = name.clone();
        while probe != self.inner.origin {
            if state.metadata.cuts.contains(&probe) {
                return Some(probe);
            }
            probe = probe.base_name();
        }
        None
    }

    fn apex_nodata(&self) -> AuthorityResponse {
        let soa = self.metadata().soa;
        let negative_ttl = negative_ttl(&soa);
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa),
            negative_ttl,
        }
    }

    async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        if let Some(cut) = self.nearest_cut(name) {
            // The parent owns DS at the cut; with DNSSEC RRsets refused this
            // phase, that answer is NODATA and needs no source.
            if cut == *name && record_type == RecordType::DS {
                return Ok(self.apex_nodata());
            }
            return self.referral(cut, deadline).await;
        }
        self.fetch_checked(name, record_type, deadline).await
    }

    async fn referral(
        &self,
        cut: LowerName,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let response = self.fetch_checked(&cut, RecordType::NS, deadline).await?;
        if matches!(response, AuthorityResponse::Referral { .. }) {
            Ok(response)
        } else {
            warn!(cut = %cut, "zone source did not return a referral for a cut");
            Err(ResponseCode::ServFail)
        }
    }

    async fn fetch_checked(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        for _ in 0..2 {
            let result = self.fetch(name, record_type, deadline).await?;
            // Validate against the serial *after* the fetch: metadata may have
            // moved while the source was reading.
            if result.serial == self.current_serial() {
                return Ok(result.response);
            }
            warn!(name = %name, "zone serial moved during lookup; retrying");
        }
        Err(ResponseCode::ServFail)
    }

    async fn fetch(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<LookupResult, ResponseCode> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ResponseCode::ServFail);
        }
        let lookup = self.inner.source.lookup(
            &self.inner.origin,
            name,
            record_type,
            LookupOptions::default(),
        );
        match tokio::time::timeout(remaining, lookup).await {
            Err(_) => {
                warn!(name = %name, "zone source timed out");
                Err(ResponseCode::ServFail)
            }
            Ok(Err(error)) => {
                warn!(name = %name, error = %error, "zone source lookup failed");
                Err(ResponseCode::ServFail)
            }
            Ok(Ok(result)) => {
                if matches!(result.response, AuthorityResponse::External(_)) {
                    warn!(name = %name, "zone source returned an external response");
                    return Err(ResponseCode::ServFail);
                }
                Ok(result)
            }
        }
    }
}

fn negative_ttl(soa: &Record) -> u32 {
    match soa.data() {
        RData::SOA(data) => data.minimum.min(soa.ttl),
        _ => soa.ttl,
    }
}

#[async_trait]
impl AuthorityHandler for LazyZoneHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if !self.inner.origin.zone_of(name) {
            return LookupControlFlow::Skip;
        }
        let deadline = Instant::now() + self.inner.config.query_timeout;
        match self.resolve(name, record_type, deadline).await {
            Ok(response) => LookupControlFlow::Break(Ok(response)),
            Err(code) => LookupControlFlow::Break(Err(LookupError::ResponseCode(code))),
        }
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}
```

- [x] **Step 5: 运行测试**

Run:
```bash
cargo test -p doggy-dns-plugin --test lazy_zone_test
cargo clippy -p doggy-dns-plugin --all-targets -- -D warnings
```
Expected: 7/7 PASS。

- [x] **Step 6: 提交**

```bash
git add Cargo.toml Cargo.lock crates/doggy-dns-plugin/Cargo.toml \
        crates/doggy-dns-plugin/src/lib.rs crates/doggy-dns-plugin/src/lazy/mod.rs \
        crates/doggy-dns-plugin/tests/lazy_zone_test.rs
git commit -m "feat(plugin): add lazy single-zone handler skeleton"
```

---

### Task 2: 有界缓存与正/负/referral 命中

**Files:**
- Create: `crates/doggy-dns-plugin/src/lazy/cache.rs`
- Modify: `crates/doggy-dns-plugin/src/lazy/mod.rs`
- Modify: `Cargo.toml`、`crates/doggy-dns-plugin/Cargo.toml`（加 `lru`）
- Test: `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`

**Interfaces:**
- Consumes: Task 1 的 `LazyZoneHandler`、`ZoneMetadata`、`AuthorityResponse`。
- Produces: `BoundedCache`、`CacheKey`、`CachedEntry`、`CachedValue`、`min_ttl`、`LazyZoneConfig::{cache_size,max_cache_bytes,min_cache_ttl}` 的实际生效。
- 本任务只处理**未过期**命中；过期/ stale 在 Task 3。

- [x] **Step 1: 追加失败测试**

在 `lazy_zone_test.rs` 顶部补：

```rust
use std::time::Duration;
```

在文件末尾追加：

```rust
fn a_record_ttl(owner: &str, ttl: u32) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        ttl,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2))),
    )
}

fn handler_with(
    source: Arc<FakeSource>,
    zone_metadata: ZoneMetadata,
    config: LazyZoneConfig,
) -> LazyZoneHandler {
    LazyZoneHandler::new(name("example.com."), source, zone_metadata, config)
}

#[tokio::test]
async fn a_repeated_query_hits_the_cache() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn different_qtypes_are_different_entries() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn nxdomain_is_shared_across_qtypes() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, |_, _| {
        AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            soa: Arc::new(soa("example.com.", 60)),
            negative_ttl: 60,
        }
    });
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "missing.example.com.", RecordType::A).await;
    lookup(&handler, "missing.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn nodata_is_per_type() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    lookup(&handler, "www.example.com.", RecordType::TXT).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test(start_paused = true)]
async fn ttl_zero_uses_the_min_cache_ttl() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, |name, _| {
        AuthorityResponse::Answer {
            answers: vec![a_record_ttl(&name.to_string(), 0)].into(),
            additionals: Vec::new().into(),
        }
    });
    let config = LazyZoneConfig {
        min_cache_ttl: Duration::from_secs(10),
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);

    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1, "the 10s floor keeps the entry alive");

    tokio::time::advance(Duration::from_secs(6)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the floor expires after 10s");
}

#[tokio::test]
async fn the_entry_cap_evicts_the_least_recently_used() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let config = LazyZoneConfig {
        cache_size: 1,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    lookup(&handler, "a.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "a was evicted when b was inserted");
}

#[tokio::test]
async fn the_byte_budget_is_enforced() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let config = LazyZoneConfig {
        max_cache_bytes: 1,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "an entry over the byte budget is evicted");
}

#[tokio::test]
async fn a_referral_is_cached_by_cut_not_by_qname() {
    let source = FakeSource::new(metadata("example.com.", 1, &["sub.example.com."]), 1, |_, _| referral());
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &["sub.example.com."]), LazyZoneConfig::default());
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    lookup(&handler, "b.sub.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn ds_nodata_at_a_cut_is_cached() {
    let source = FakeSource::new(metadata("example.com.", 1, &["sub.example.com."]), 1, |_, _| referral());
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &["sub.example.com."]), LazyZoneConfig::default());
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    assert_eq!(source.lookups(), 0);
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-plugin --test lazy_zone_test`
Expected: `a_repeated_query_hits_the_cache` 等失败（lookups 为 2），其余 Task 1 用例通过。

- [x] **Step 3: 实现 `lazy/cache.rs`**

`crates/doggy-dns-plugin/Cargo.toml` 的 `[dependencies]` 加 `lru = { workspace = true }`（workspace 条目在 Task 1 已加）。

```rust
//! Bounded cache shared by every entry kind of one lazy zone.

use crate::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Record, RecordType};
use lru::LruCache;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheKey {
    Positive { name: LowerName, qtype: RecordType },
    NxDomain { name: LowerName },
    NoData { name: LowerName, qtype: RecordType },
    Referral { cut: LowerName },
}

#[derive(Clone)]
pub(crate) enum CachedValue {
    Positive {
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
}

impl CachedValue {
    pub(crate) fn to_response(&self) -> AuthorityResponse {
        match self {
            Self::Positive { answers, additionals } => AuthorityResponse::Answer {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
            },
            Self::Negative { response_code, soa, negative_ttl } => AuthorityResponse::Negative {
                response_code: *response_code,
                soa: Arc::clone(soa),
                negative_ttl: *negative_ttl,
            },
            Self::Referral { authorities, additionals } => AuthorityResponse::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            },
        }
    }

    pub(crate) fn bytes(&self) -> usize {
        let sections = match self {
            Self::Positive { answers, additionals }
            | Self::Referral { authorities: answers, additionals } => {
                section_bytes(answers) + section_bytes(additionals)
            }
            Self::Negative { soa, .. } => record_bytes(soa),
        };
        sections + std::mem::size_of::<Self>()
    }
}

#[derive(Clone)]
pub(crate) struct CachedEntry {
    pub(crate) value: CachedValue,
    pub(crate) expires_at: Instant,
    pub(crate) epoch: u64,
}

impl CachedEntry {
    pub(crate) fn new(value: CachedValue, ttl: Duration, now: Instant, epoch: u64) -> Self {
        Self {
            value,
            expires_at: now + ttl,
            epoch,
        }
    }
}

pub(crate) struct BoundedCache {
    map: LruCache<CacheKey, CachedEntry>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl BoundedCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: LruCache::unbounded(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn get(&mut self, key: &CacheKey) -> Option<CachedEntry> {
        self.map.get(key).cloned()
    }

    pub(crate) fn insert(&mut self, key: CacheKey, entry: CachedEntry) {
        self.bytes += entry.value.bytes();
        if let Some((_, replaced)) = self.map.push(key, entry) {
            self.bytes = self.bytes.saturating_sub(replaced.value.bytes());
        }
        while self.map.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some((_, evicted)) = self.map.pop_lru() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.value.bytes());
        }
    }
}

pub(crate) fn section_bytes(records: &[Record]) -> usize {
    records.iter().map(record_bytes).sum()
}

fn record_bytes(record: &Record) -> usize {
    std::mem::size_of::<Record>() + record.name().len() + 64
}

pub(crate) fn min_ttl(records: &[Record]) -> Option<u32> {
    records.iter().map(|record| record.ttl).min()
}
```

- [x] **Step 4: 接入 `lazy/mod.rs`**

1. 顶部加:

```rust
mod cache;

use crate::lazy::cache::{
    min_ttl, BoundedCache, CacheKey, CachedEntry, CachedValue,
};
use std::sync::Mutex;
```

2. `Inner` 增加:

```rust
    cache: Mutex<BoundedCache>,
```

`new` 初始化:

```rust
                cache: Mutex::new(BoundedCache::new(config.cache_size, config.max_cache_bytes)),
```

3. `resolve` 改为先查缓存:

```rust
    async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        if let Some(cut) = self.nearest_cut(name) {
            if cut == *name && record_type == RecordType::DS {
                let key = CacheKey::NoData {
                    name: name.clone(),
                    qtype: record_type,
                };
                if let Some(entry) = self.cached(&key) {
                    return Ok(entry.value.to_response());
                }
                let response = self.apex_nodata();
                self.store_response(name, record_type, &response);
                return Ok(response);
            }
            return self.referral(cut, deadline).await;
        }

        for key in [
            CacheKey::NxDomain { name: name.clone() },
            CacheKey::NoData {
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Positive {
                name: name.clone(),
                qtype: record_type,
            },
        ] {
            if let Some(entry) = self.cached(&key) {
                return Ok(entry.value.to_response());
            }
        }

        let response = self.fetch_checked(name, record_type, deadline).await?;
        self.store_response(name, record_type, &response);
        Ok(response)
    }
```

4. `referral` 改为:

```rust
    async fn referral(
        &self,
        cut: LowerName,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let key = CacheKey::Referral { cut: cut.clone() };
        if let Some(entry) = self.cached(&key) {
            return Ok(entry.value.to_response());
        }
        let response = self.fetch_checked(&cut, RecordType::NS, deadline).await?;
        if !matches!(response, AuthorityResponse::Referral { .. }) {
            warn!(cut = %cut, "zone source did not return a referral for a cut");
            return Err(ResponseCode::ServFail);
        }
        self.store_response(&cut, RecordType::NS, &response);
        Ok(response)
    }
```

5. 在 `impl LazyZoneHandler` 内追加:

```rust
    /// Only unexpired entries; staleness arrives in the next task.
    fn cached(&self, key: &CacheKey) -> Option<CachedEntry> {
        let now = Instant::now();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        let entry = cache.get(key)?;
        (now < entry.expires_at).then_some(entry)
    }

    fn store_response(&self, name: &LowerName, record_type: RecordType, response: &AuthorityResponse) {
        let (key, ttl) = match response {
            AuthorityResponse::Answer { answers, additionals } => (
                CacheKey::Positive {
                    name: name.clone(),
                    qtype: record_type,
                },
                min_ttl(answers).into_iter().chain(min_ttl(additionals)).min(),
            ),
            AuthorityResponse::Negative {
                response_code,
                negative_ttl,
                ..
            } => (
                if *response_code == ResponseCode::NXDomain {
                    CacheKey::NxDomain { name: name.clone() }
                } else {
                    CacheKey::NoData {
                        name: name.clone(),
                        qtype: record_type,
                    }
                },
                Some(*negative_ttl),
            ),
            AuthorityResponse::Referral {
                authorities,
                additionals,
            } => (
                CacheKey::Referral { cut: name.clone() },
                min_ttl(authorities).into_iter().chain(min_ttl(additionals)).min(),
            ),
            AuthorityResponse::External(_) => return,
        };
        self.store(&key, response, ttl);
    }

    fn store(&self, key: &CacheKey, response: &AuthorityResponse, ttl: Option<u32>) {
        let Some(value) = value_of(response) else {
            return;
        };
        let ttl = Duration::from_secs(u64::from(ttl.unwrap_or(0)));
        let ttl = if matches!(value, CachedValue::Negative { .. }) {
            ttl
        } else {
            ttl.max(self.inner.config.min_cache_ttl)
        };
        let entry = CachedEntry::new(value, ttl, Instant::now(), self.epoch());
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .insert(key.clone(), entry);
    }
```

6. 文件级追加 `value_of`:

```rust
fn value_of(response: &AuthorityResponse) -> Option<CachedValue> {
    match response {
        AuthorityResponse::Answer { answers, additionals } => Some(CachedValue::Positive {
            answers: Arc::clone(answers),
            additionals: Arc::clone(additionals),
        }),
        AuthorityResponse::Negative {
            response_code,
            soa,
            negative_ttl,
        } => Some(CachedValue::Negative {
            response_code: *response_code,
            soa: Arc::clone(soa),
            negative_ttl: *negative_ttl,
        }),
        AuthorityResponse::Referral { authorities, additionals } => {
            Some(CachedValue::Referral {
                authorities: Arc::clone(authorities),
                additionals: Arc::clone(additionals),
            })
        }
        AuthorityResponse::External(_) => None,
    }
}
```

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-plugin --test lazy_zone_test
cargo clippy -p doggy-dns-plugin --all-targets -- -D warnings
```
Expected: 16/16 PASS。

- [x] **Step 6: 提交**

```bash
git add Cargo.toml Cargo.lock crates/doggy-dns-plugin/Cargo.toml \
        crates/doggy-dns-plugin/src/lazy/cache.rs crates/doggy-dns-plugin/src/lazy/mod.rs \
        crates/doggy-dns-plugin/tests/lazy_zone_test.rs
git commit -m "feat(plugin): cache lazy zone answers with an LRU budget"
```

---

### Task 3: serve-stale、退避与 serial/epoch

**Files:**
- Modify: `crates/doggy-dns-plugin/src/lazy/cache.rs`
- Modify: `crates/doggy-dns-plugin/src/lazy/mod.rs`
- Test: `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`

**Interfaces:**
- Consumes: Task 2 的缓存。
- Produces: `LazyZoneHandler::apply_metadata(&self, ZoneMetadata) -> bool`、`max_stale` 生效、`CachedEntry::{refresh_at, next_attempt_at, failures, stale_for}`。

- [x] **Step 1: 扩展测试夹具**

`lazy_zone_test.rs`：

1. import 加 `AtomicBool`：

```rust
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
```

2. `FakeSource` 增加字段与行为：

```rust
struct FakeSource {
    lookups: AtomicUsize,
    serial: AtomicU32,
    failing: AtomicBool,
    metadata: ZoneMetadata,
    response: Arc<ResponseFn>,
}
```

构造函数加 `failing: AtomicBool::new(false)`；`lookup` 开头加：

```rust
        if self.failing.load(Ordering::Relaxed) {
            anyhow::bail!("unavailable");
        }
```

并加方法：

```rust
    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }
```

3. 文件末尾追加：

```rust
fn with_stale(source: Arc<FakeSource>, max_stale: Duration) -> LazyZoneHandler {
    let config = LazyZoneConfig {
        max_stale,
        ..LazyZoneConfig::default()
    };
    handler_with(source, metadata("example.com.", 1, &[]), config)
}

fn one_second_answer(name: &LowerName, _: RecordType) -> AuthorityResponse {
    AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 1)].into(),
        additionals: Vec::new().into(),
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_entry_within_max_stale_is_served() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(2)).await;

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected stale answer, got {other}"),
    }
    assert_eq!(source.lookups(), 2, "the expired entry attempted a refresh");
}

#[tokio::test(start_paused = true)]
async fn stale_beyond_max_stale_is_servfail() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 1, "a rejected stale entry is not re-fetched");
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_backs_off() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);

    tokio::time::advance(Duration::from_millis(500)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "inside the 1s backoff: no new attempt");

    tokio::time::advance(Duration::from_secs(1)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "after the backoff: one more attempt");
}

#[tokio::test]
async fn a_greater_serial_advances_the_epoch_and_clears_the_cache() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    assert!(handler.apply_metadata(metadata("example.com.", 2, &[])));
    assert_eq!(handler.epoch(), 1);
    assert_eq!(handler.metadata().serial(), 2);

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the epoch bump cleared the cache");
}

#[tokio::test]
async fn a_serial_rollback_is_rejected() {
    let source = FakeSource::new(metadata("example.com.", 5, &[]), 5, answer);
    let handler = handler_with(source, metadata("example.com.", 5, &[]), LazyZoneConfig::default());

    assert!(!handler.apply_metadata(metadata("example.com.", 4, &[])));
    assert_eq!(handler.epoch(), 0);
    assert_eq!(handler.metadata().serial(), 5);
}

#[tokio::test]
async fn an_equal_serial_is_a_noop() {
    let source = FakeSource::new(metadata("example.com.", 3, &[]), 3, answer);
    let handler = handler_with(source, metadata("example.com.", 3, &[]), LazyZoneConfig::default());

    assert!(!handler.apply_metadata(metadata("example.com.", 3, &[])));
    assert_eq!(handler.epoch(), 0);
}

#[tokio::test]
async fn a_wrapping_serial_is_an_increase() {
    let source = FakeSource::new(metadata("example.com.", 0xFFFF_FFFF, &[]), 0xFFFF_FFFF, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 0xFFFF_FFFF, &[]),
        LazyZoneConfig::default(),
    );

    assert!(handler.apply_metadata(metadata("example.com.", 0, &[])));
    assert_eq!(handler.epoch(), 1);
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-plugin --test lazy_zone_test`
Expected: `apply_metadata` / `set_failing` 未定义，stale 用例行为不符。

- [x] **Step 3: 扩展 `cache.rs`**

`CachedEntry` 增加字段与构造：

```rust
#[derive(Clone)]
pub(crate) struct CachedEntry {
    pub(crate) value: CachedValue,
    pub(crate) expires_at: Instant,
    pub(crate) next_attempt_at: Instant,
    pub(crate) failures: u8,
    pub(crate) epoch: u64,
}

impl CachedEntry {
    pub(crate) fn new(value: CachedValue, ttl: Duration, now: Instant, epoch: u64) -> Self {
        Self {
            value,
            expires_at: now + ttl,
            next_attempt_at: now,
            failures: 0,
            epoch,
        }
    }

    pub(crate) fn stale_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.expires_at)
    }
}
```

`BoundedCache` 增加：

```rust
    pub(crate) fn remove(&mut self, key: &CacheKey) {
        if let Some(removed) = self.map.pop(key) {
            self.bytes = self.bytes.saturating_sub(removed.value.bytes());
        }
    }

    pub(crate) fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }
```

- [x] **Step 4: 扩展 `lazy/mod.rs`**

1. import 增加：

```rust
use crate::lazy::cache::CachedEntry;
use hickory_proto::rr::SerialNumber;
use std::cmp::Ordering;
```

2. `impl LazyZoneHandler` 增加：

```rust
    /// Apply refreshed metadata. Returns true when the epoch advanced (and the
    /// cache was cleared). Rollbacks and the RFC 1982 half-range keep the old
    /// metadata.
    pub fn apply_metadata(&self, metadata: ZoneMetadata) -> bool {
        let mut state = self.inner.state.write().expect("state lock poisoned");
        let old = state.metadata.serial();
        match SerialNumber::new(metadata.serial()).partial_cmp(&SerialNumber::new(old)) {
            Some(Ordering::Greater) => {
                state.metadata = metadata;
                state.epoch += 1;
                drop(state);
                self.inner.cache.lock().expect("cache lock poisoned").clear();
                true
            }
            Some(Ordering::Equal) => false,
            _ => {
                warn!(
                    old,
                    new = metadata.serial(),
                    "zone serial did not advance; keeping metadata"
                );
                false
            }
        }
    }

    /// Serve a cached entry, refreshing an expired one or falling back to stale.
    async fn handle_entry(
        &self,
        key: &CacheKey,
        entry: CachedEntry,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let now = Instant::now();
        if now < entry.expires_at {
            return Ok(entry.value.to_response());
        }
        if entry.stale_for(now) > self.inner.config.max_stale {
            self.inner
                .cache
                .lock()
                .expect("cache lock poisoned")
                .remove(key);
            return Err(ResponseCode::ServFail);
        }
        if now < entry.next_attempt_at {
            return Ok(entry.value.to_response());
        }
        match self.fetch_checked(name, record_type, deadline).await {
            Ok(response) => {
                // The refreshed answer may live under a different key (NXDOMAIN
                // became a hit, or a type appeared); drop the old entry first.
                self.inner
                    .cache
                    .lock()
                    .expect("cache lock poisoned")
                    .remove(key);
                self.store_response(name, record_type, &response);
                Ok(response)
            }
            Err(_) => {
                self.mark_failure(key, &entry);
                Ok(entry.value.to_response())
            }
        }
    }

    fn mark_failure(&self, key: &CacheKey, entry: &CachedEntry) {
        let failures = entry.failures.saturating_add(1);
        let updated = CachedEntry {
            value: entry.value.clone(),
            expires_at: entry.expires_at,
            next_attempt_at: Instant::now() + backoff(failures),
            failures,
            epoch: entry.epoch,
        };
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .insert(key.clone(), updated);
    }
```

3. `resolve` 的普通分支改为：

```rust
        for key in [
            CacheKey::NxDomain { name: name.clone() },
            CacheKey::NoData {
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Positive {
                name: name.clone(),
                qtype: record_type,
            },
        ] {
            if let Some(entry) = self.peek(&key) {
                return self
                    .handle_entry(&key, entry, name, record_type, deadline)
                    .await;
            }
        }
```

`referral` 的缓存分支同样改为：

```rust
        if let Some(entry) = self.peek(&key) {
            return self
                .handle_entry(&key, entry, &cut, RecordType::NS, deadline)
                .await;
        }
```

`cached` 重命名为 `peek`（只取条目，不做新鲜度判断；新鲜度由 `handle_entry` 和 DS 分支自行判断）：

```rust
    fn peek(&self, key: &CacheKey) -> Option<CachedEntry> {
        let epoch = self.epoch();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        let entry = cache.get(key)?;
        (entry.epoch == epoch).then_some(entry)
    }
```

`resolve` 的 DS 分支改为先判断未过期，再重新合成：

```rust
                if let Some(entry) = self.peek(&key) {
                    if Instant::now() < entry.expires_at {
                        return Ok(entry.value.to_response());
                    }
                }
                let response = self.apex_nodata();
                self.store_response(name, record_type, &response);
                return Ok(response);
```

4. 文件级追加：

```rust
fn backoff(failures: u8) -> Duration {
    let exponent = failures.saturating_sub(1).min(5);
    Duration::from_secs((1u64 << exponent).min(30))
}
```

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-plugin --test lazy_zone_test
cargo clippy -p doggy-dns-plugin --all-targets -- -D warnings
```
Expected: 23/23 PASS。

- [x] **Step 6: 提交**

```bash
git add crates/doggy-dns-plugin/src/lazy/mod.rs \
        crates/doggy-dns-plugin/src/lazy/cache.rs \
        crates/doggy-dns-plugin/tests/lazy_zone_test.rs
git commit -m "feat(plugin): serve stale lazy answers and track zone serial"
```

---

### Task 4: singleflight、在途上限与后台刷新

**Files:**
- Create: `crates/doggy-dns-plugin/src/lazy/flight.rs`
- Modify: `crates/doggy-dns-plugin/src/lazy/mod.rs`
- Modify: `crates/doggy-dns-plugin/src/lazy/cache.rs`（重新加入 `refresh_at`）
- Test: `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`

**Interfaces:**
- Consumes: Task 3 的 `handle_entry`、`fetch_checked`、`store_response`。
- Produces: `Flights<K>`、`Flight<K>`、`FlightState`；`LazyZoneConfig::{max_inflight_lookups, query_timeout}` 的实际生效。

- [x] **Step 1: 扩展测试夹具与用例**

`FakeSource` 增加：

```rust
    blocked: AtomicBool,
    entered: AtomicUsize,
    gate: tokio::sync::Semaphore,
```

构造时初始化 `blocked: AtomicBool::new(false)`、`entered: AtomicUsize::new(0)`、`gate: tokio::sync::Semaphore::new(0)`。

`lookup` 在 failing 检查之后加：

```rust
        if self.blocked.load(Ordering::Relaxed) {
            self.entered.fetch_add(1, Ordering::Relaxed);
            let _ = self.gate.acquire().await;
        }
```

并加方法：

```rust
    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::Relaxed);
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::Relaxed)
    }

    fn release(&self) {
        self.gate.add_permits(16);
    }
```

文件末尾追加：

```rust
async fn wait_for(mut predicate: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if predicate() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("condition was not reached");
}

#[tokio::test]
async fn concurrent_misses_share_one_source_call() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, "www.example.com.", RecordType::A).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(
            task.await.expect("task"),
            LookupControlFlow::Break(Ok(_))
        ));
    }
    assert_eq!(source.lookups(), 1, "only the leader queried the source");
}

#[tokio::test]
async fn the_inflight_limit_refuses_a_second_miss() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    source.set_blocked(true);
    let config = LazyZoneConfig {
        max_inflight_lookups: 1,
        ..LazyZoneConfig::default()
    };
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        config,
    ));

    let first = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move { lookup(&handler, "www.example.com.", RecordType::A).await })
    };
    wait_for(|| source.entered() == 1).await;

    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    source.release();
    assert!(matches!(
        first.await.expect("task"),
        LookupControlFlow::Break(Ok(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_near_expiry_hit_refreshes_in_the_background() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, |name, _| {
        AuthorityResponse::Answer {
            answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
            additionals: Vec::new().into(),
        }
    });
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(source.lookups(), 2, "the near-expiry hit refreshed");

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the refreshed entry is still fresh");
}

#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_keeps_the_entry() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, |name, _| {
        AuthorityResponse::Answer {
            answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
            additionals: Vec::new().into(),
        }
    });
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(source.lookups(), 2, "the background refresh was attempted");

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the cached answer, got {other}"),
    }
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-plugin --test lazy_zone_test`
Expected: 并发合并/在途上限/后台刷新用例失败。

- [x] **Step 3: 实现 `lazy/flight.rs`**

```rust
//! Per-key singleflight: one leader runs the fetch, followers wait for its result.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlightState {
    Running,
    Succeeded,
    Failed,
}

pub(crate) struct Flights<K> {
    map: Arc<Mutex<HashMap<K, watch::Sender<FlightState>>>>,
}

impl<K> Default for Flights<K> {
    fn default() -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<K: Eq + Hash + Clone> Flights<K> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn in_flight(&self, key: &K) -> bool {
        self.map.lock().expect("flight map poisoned").contains_key(key)
    }

    pub(crate) fn join(&self, key: K) -> Flight<K> {
        let mut map = self.map.lock().expect("flight map poisoned");
        if let Some(sender) = map.get(&key) {
            Flight {
                leader: false,
                key,
                map: Arc::clone(&self.map),
                receiver: sender.subscribe(),
                finished: false,
            }
        } else {
            let (sender, receiver) = watch::channel(FlightState::Running);
            map.insert(key.clone(), sender);
            Flight {
                leader: true,
                key,
                map: Arc::clone(&self.map),
                receiver,
                finished: false,
            }
        }
    }
}

pub(crate) struct Flight<K> {
    leader: bool,
    key: K,
    map: Arc<Mutex<HashMap<K, watch::Sender<FlightState>>>>,
    receiver: watch::Receiver<FlightState>,
    finished: bool,
}

impl<K: Eq + Hash + Clone> Flight<K> {
    pub(crate) fn is_leader(&self) -> bool {
        self.leader
    }

    pub(crate) async fn wait(&mut self) -> FlightState {
        let _ = self.receiver.changed().await;
        *self.receiver.borrow()
    }

    pub(crate) fn finish(mut self, state: FlightState) {
        self.finished = true;
        self.remove_and_signal(state);
    }

    fn remove_and_signal(&self, state: FlightState) {
        if !self.leader {
            return;
        }
        if let Some(sender) = self.map.lock().expect("flight map poisoned").remove(&self.key) {
            let _ = sender.send(state);
        }
    }
}

impl<K> Drop for Flight<K> {
    fn drop(&mut self) {
        if self.leader && !self.finished {
            // A cancelled leader closes the channel; followers see Running and
            // treat it as failed.
            self.map.lock().expect("flight map poisoned").remove(&self.key);
        }
    }
}
```

- [x] **Step 4: 接入 singleflight 与后台刷新**

1. `cache.rs` 重新加入 `refresh_at`（Task 3 暂未使用）：

```rust
    pub(crate) refresh_at: Instant,
```

`new` 计算 `refresh_at: now + ttl * 4 / 5`；`mark_failure` 复制该字段：

```rust
        let updated = CachedEntry {
            value: entry.value.clone(),
            expires_at: entry.expires_at,
            refresh_at: entry.refresh_at,
            next_attempt_at: Instant::now() + backoff(failures),
            failures,
            epoch: entry.epoch,
        };
```

2. `lazy/mod.rs` 顶部：

```rust
mod flight;

use crate::lazy::flight::{FlightState, Flights};
use tokio::sync::Semaphore;
```

3. 增加 flight key 与 Inner 字段：

```rust
#[derive(Clone, PartialEq, Eq, Hash)]
enum FlightKey {
    Query { name: LowerName, qtype: RecordType },
    Referral { cut: LowerName },
}
```

`Inner` 增加：

```rust
    flights: Flights<FlightKey>,
    permits: Semaphore,
```

`new` 初始化：

```rust
                flights: Flights::new(),
                permits: Semaphore::new(config.max_inflight_lookups),
```

4. `handle_entry` 的新鲜分支加入后台刷新：

```rust
        if now < entry.expires_at {
            if now >= entry.refresh_at && now >= entry.next_attempt_at {
                self.spawn_refresh(key.clone(), name.clone(), record_type);
            }
            return Ok(entry.value.to_response());
        }
```

过期的刷新改为 singleflight：

```rust
        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        match self
            .resolve_miss(flight_key, Some(key.clone()), name, record_type, deadline)
            .await
        {
            Ok(response) => Ok(response),
            Err(_) => {
                self.mark_failure(key, &entry);
                Ok(entry.value.to_response())
            }
        }
```

5. `resolve` 的 miss 分支改为：

```rust
        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        self.resolve_miss(flight_key, None, name, record_type, deadline)
            .await
```

`referral` 的 miss 分支改为：

```rust
        let flight_key = FlightKey::Referral { cut: cut.clone() };
        let response = self
            .resolve_miss(flight_key, None, &cut, RecordType::NS, deadline)
            .await?;
        if !matches!(response, AuthorityResponse::Referral { .. }) {
            warn!(cut = %cut, "zone source did not return a referral for a cut");
            // The contract was violated; do not leave the bad entry behind.
            let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
            cache.remove(&CacheKey::Referral { cut: cut.clone() });
            cache.remove(&CacheKey::Positive {
                name: cut.clone(),
                qtype: RecordType::NS,
            });
            cache.remove(&CacheKey::NoData {
                name: cut.clone(),
                qtype: RecordType::NS,
            });
            return Err(ResponseCode::ServFail);
        }
        Ok(response)
```

（`referral` 中原来的 `fetch_checked` + 校验 + `store_response` 全部由 `resolve_miss` 取代；仅保留“非 Referral 响应视为失败”的检查，放到 `resolve_miss` 之后。）

6. 在 `impl LazyZoneHandler` 内追加：

```rust
    async fn resolve_miss(
        &self,
        flight_key: FlightKey,
        replace: Option<CacheKey>,
        name: &LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<AuthorityResponse, ResponseCode> {
        let mut flight = self.inner.flights.join(flight_key);
        if !flight.is_leader() {
            let state = match tokio::time::timeout_at(deadline, flight.wait()).await {
                Ok(state) => state,
                Err(_) => return Err(ResponseCode::ServFail),
            };
            if state == FlightState::Succeeded {
                if let Some(response) = self.cached_after_success(replace.as_ref(), name, record_type) {
                    return Ok(response);
                }
            }
            return Err(ResponseCode::ServFail);
        }

        let permit = match self.inner.permits.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                flight.finish(FlightState::Failed);
                return Err(ResponseCode::ServFail);
            }
        };
        let result = self.fetch_checked(name, record_type, deadline).await;
        drop(permit);
        match result {
            Ok(response) => {
                if let Some(old) = replace.as_ref() {
                    self.inner
                        .cache
                        .lock()
                        .expect("cache lock poisoned")
                        .remove(old);
                }
                self.store_response(name, record_type, &response);
                flight.finish(FlightState::Succeeded);
                Ok(response)
            }
            Err(code) => {
                flight.finish(FlightState::Failed);
                Err(code)
            }
        }
    }

    fn cached_after_success(
        &self,
        fallback: Option<&CacheKey>,
        name: &LowerName,
        record_type: RecordType,
    ) -> Option<AuthorityResponse> {
        let epoch = self.epoch();
        let mut cache = self.inner.cache.lock().expect("cache lock poisoned");
        if let Some(entry) = fallback.and_then(|key| cache.get(key)) {
            if entry.epoch == epoch {
                return Some(entry.value.to_response());
            }
        }
        for key in [
            CacheKey::NxDomain { name: name.clone() },
            CacheKey::NoData {
                name: name.clone(),
                qtype: record_type,
            },
            CacheKey::Positive {
                name: name.clone(),
                qtype: record_type,
            },
        ] {
            if let Some(entry) = cache.get(&key) {
                if entry.epoch == epoch {
                    return Some(entry.value.to_response());
                }
            }
        }
        None
    }

    fn spawn_refresh(&self, key: CacheKey, name: LowerName, record_type: RecordType) {
        let flight_key = FlightKey::Query {
            name: name.clone(),
            qtype: record_type,
        };
        if self.inner.flights.in_flight(&flight_key) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let handler = LazyZoneHandler { inner };
            let deadline = Instant::now() + handler.inner.config.query_timeout;
            let _ = handler
                .background_refresh(flight_key, key, name, record_type, deadline)
                .await;
        });
    }

    async fn background_refresh(
        &self,
        flight_key: FlightKey,
        old_key: CacheKey,
        name: LowerName,
        record_type: RecordType,
        deadline: Instant,
    ) -> Result<(), ResponseCode> {
        let mut flight = self.inner.flights.join(flight_key);
        if !flight.is_leader() {
            let _ = flight.wait().await;
            return Ok(());
        }
        let permit = match self.inner.permits.try_acquire() {
            Ok(permit) => permit,
            Err(_) => {
                flight.finish(FlightState::Failed);
                return Ok(());
            }
        };
        let result = self.fetch_checked(&name, record_type, deadline).await;
        drop(permit);
        match result {
            Ok(response) => {
                self.inner
                    .cache
                    .lock()
                    .expect("cache lock poisoned")
                    .remove(&old_key);
                self.store_response(&name, record_type, &response);
                flight.finish(FlightState::Succeeded);
            }
            Err(_) => {
                if let Some(entry) = self.peek(&old_key) {
                    self.mark_failure(&old_key, &entry);
                }
                flight.finish(FlightState::Failed);
            }
        }
        Ok(())
    }
```

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-plugin --test lazy_zone_test
cargo clippy -p doggy-dns-plugin --all-targets -- -D warnings
```
Expected: 27/27 PASS。

- [x] **Step 6: 提交**

```bash
git add crates/doggy-dns-plugin/src/lazy/flight.rs \
        crates/doggy-dns-plugin/src/lazy/cache.rs \
        crates/doggy-dns-plugin/src/lazy/mod.rs \
        crates/doggy-dns-plugin/tests/lazy_zone_test.rs
git commit -m "feat(plugin): coalesce lazy lookups and refresh near expiry"
```

---

### Task 5: CachePurge、统计与门禁

**Files:**
- Modify: `crates/doggy-dns-plugin/src/lazy/cache.rs`
- Modify: `crates/doggy-dns-plugin/src/lazy/mod.rs`
- Test: `crates/doggy-dns-plugin/tests/lazy_zone_test.rs`

**Interfaces:**
- Consumes: 前四个任务的 handler 与缓存。
- Produces: `impl CachePurge for LazyZoneHandler`、`LazyZoneStats`、`LazyZoneHandler::stats()`；阶段 3 的控制面与 `SqlAuthority` 依赖这些。

- [x] **Step 1: 写测试**

文件末尾追加：

```rust
use doggy_dns_plugin::cache_purge::CachePurge;

#[tokio::test]
async fn clear_all_drops_every_entry() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    CachePurge::clear_all(&handler);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn clear_name_drops_only_that_name() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "only a was dropped");
}

#[tokio::test]
async fn clear_name_under_a_cut_drops_the_referral() {
    let source = FakeSource::new(metadata("example.com.", 1, &["sub.example.com."]), 1, |_, _| referral());
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &["sub.example.com."]), LazyZoneConfig::default());
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.sub.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn stats_count_hits_and_misses() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, answer);
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), LazyZoneConfig::default());
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;

    let stats = handler.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
}

#[tokio::test(start_paused = true)]
async fn stats_count_rejected_stale() {
    let source = FakeSource::new(metadata("example.com.", 1, &[]), 1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(7)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;

    assert_eq!(handler.stats().rejected_stale, 1);
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-plugin --test lazy_zone_test`
Expected: `CachePurge`/`stats` 未实现。

- [x] **Step 3: `cache.rs` 增加 purge 支持**

```rust
    pub(crate) fn clear_name(&mut self, name: &LowerName, types: &[RecordType]) {
        self.map.retain(|key, _| !key_matches(key, name, types));
        self.bytes = self.map.iter().map(|(_, entry)| entry.value.bytes()).sum();
    }

    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
```

文件级：

```rust
fn key_matches(key: &CacheKey, name: &LowerName, types: &[RecordType]) -> bool {
    match key {
        // A name under a cut shares the cut's referral entry.
        CacheKey::Referral { cut } => cut.zone_of(name),
        CacheKey::NxDomain { name: qname } => qname == name,
        CacheKey::Positive { name: qname, qtype }
        | CacheKey::NoData { name: qname, qtype } => {
            qname == name && (types.is_empty() || types.contains(qtype))
        }
    }
}
```

- [x] **Step 4: `lazy/mod.rs` 增加统计与 CachePurge**

1. import：

```rust
use crate::cache_purge::CachePurge;
use hickory_proto::rr::Name;
use std::sync::atomic::{AtomicU64, Ordering};
```

2. 结构：

```rust
#[derive(Default)]
struct Stats {
    hits: AtomicU64,
    misses: AtomicU64,
    stale_hits: AtomicU64,
    refreshes: AtomicU64,
    failures: AtomicU64,
    rejected_stale: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LazyZoneStats {
    pub epoch: u64,
    pub entries: usize,
    pub bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub stale_hits: u64,
    pub refreshes: u64,
    pub failures: u64,
    pub rejected_stale: u64,
}
```

`Inner` 增加 `stats: Stats`，`new` 用 `Stats::default()`。

3. 计数点（逐条加入）：

- `handle_entry` 新鲜命中：`self.inner.stats.hits.fetch_add(1, Ordering::Relaxed);`
- `handle_entry` 超过 max_stale：`rejected_stale.fetch_add(1)`
- `handle_entry` 返回 stale（backoff 或刷新失败）：`stale_hits.fetch_add(1)`
- `handle_entry` 同步刷新成功：`refreshes.fetch_add(1)`
- `resolve` 普通 miss（进入 `resolve_miss` 前）：`misses.fetch_add(1)`
- `background_refresh` 成功：`refreshes.fetch_add(1)`
- `fetch` 的 timeout/Err/External 三个失败分支：`failures.fetch_add(1)`

4. 方法：

```rust
    pub fn stats(&self) -> LazyZoneStats {
        let epoch = self.epoch();
        let cache = self.inner.cache.lock().expect("cache lock poisoned");
        LazyZoneStats {
            epoch,
            entries: cache.len(),
            bytes: cache.bytes(),
            hits: self.inner.stats.hits.load(Ordering::Relaxed),
            misses: self.inner.stats.misses.load(Ordering::Relaxed),
            stale_hits: self.inner.stats.stale_hits.load(Ordering::Relaxed),
            refreshes: self.inner.stats.refreshes.load(Ordering::Relaxed),
            failures: self.inner.stats.failures.load(Ordering::Relaxed),
            rejected_stale: self.inner.stats.rejected_stale.load(Ordering::Relaxed),
        }
    }
```

5. 文件末尾：

```rust
impl CachePurge for LazyZoneHandler {
    fn clear_all(&self) {
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .clear();
    }

    fn clear_name(&self, name: &Name, record_types: &[RecordType]) {
        let lower = LowerName::from(name.clone());
        self.inner
            .cache
            .lock()
            .expect("cache lock poisoned")
            .clear_name(&lower, record_types);
    }
}
```

- [x] **Step 5: 运行**

Run:
```bash
cargo test -p doggy-dns-plugin --test lazy_zone_test
cargo test -p doggy-dns-plugin
cargo clippy -p doggy-dns-plugin --all-targets -- -D warnings
cargo fmt --all -- --check
```
Expected: 32/32 PASS。

- [x] **Step 6: 提交**

```bash
git add crates/doggy-dns-plugin/src/lazy/cache.rs \
        crates/doggy-dns-plugin/src/lazy/mod.rs \
        crates/doggy-dns-plugin/tests/lazy_zone_test.rs
git commit -m "feat(plugin): expose lazy zone purge and cache stats"
```

---

## 验收

- `ZoneSource` + `LazyZoneHandler` 可独立测试；zone 外 `Skip`，zone 内 `Break`。
- 正/负/referral 缓存按 key 区分；NXDOMAIN 跨类型共享，NODATA 按类型；referral 按 cut 共享；DS at cut 为权威 NODATA 且不回源。
- 有界条目/字节预算按 LRU 淘汰；TTL 0 受 `min_cache_ttl` 兜底。
- 过期条目在 `max_stale` 内返回旧值；超过则 SERVFAIL；失败刷新指数退避。
- 并发 miss 只回源一次；在途上限满时无 stale 则 SERVFAIL；接近过期后台刷新不阻塞请求。
- serial 用 RFC 1982 比较：Greater 递增 epoch 并清空缓存；Equal 不动；回退/相差 2^31 拒绝。
- `CachePurge` 可按名/全量清理；`LazyZoneStats` 暴露命中/未命中/stale/拒绝计数。
- 全 workspace 测试、clippy `-D warnings`、fmt、bench 编译通过。

## Self-Review

- Spec 覆盖：§5.4–5.9、§6.7、§7.2–7.4、§8.2 的缓存/负缓存/单飞/stale/epoch 语义均有对应任务；§11 的控制器接入留给阶段 3。
- 占位符：无 TBD/TODO；每个任务给出可执行代码与测试。
- 类型一致性：`CacheKey`/`CachedEntry` 字段按任务递增；`replace: Option<CacheKey>` 在过期刷新与后台刷新中复用；`FlightKey` 与 `Flights<FlightKey>` 一致。
- 已知取舍：`min_cache_ttl` 只作用于正/referral 缓存；负缓存使用源给出的 `negative_ttl`。字节数按 `size_of::<Record>() + name.len() + 64` 估算，是容量约束而非精确内存统计。
- 已知缺口（阶段 3 关闭）：`fetch_checked` 在 fetch 后校验 serial，但与随后的 `store_response` 之间仍有一个极窄窗口；若 metadata 恰好在这之间推进，条目会带新 epoch 写入旧数据。阶段 3 接入 metadata 任务时，应把校验得到的 epoch 传给 `store`，或在同一读锁内完成校验与写入；Phase 2 的测试不并发 `apply_metadata`，因此不暴露。
## Phase 3 carry-over（Phase 2 最终评审结论）

- **缓存预算目前是 per-handler**；spec §5.7/§13.3 要求插件级总预算。Phase 3 要决定：共享一个 `BoundedCache` 并在 `CacheKey` 里加入 origin（同一插件允许父子 zone），或明确记录 per-zone 是首版取舍。
- `LazyZoneConfig` 没有负数 TTL 配置上限；`apex_nodata` 与源返回的负缓存需按 §8.2 加 `min(配置上限, SOA TTL, MINIMUM)`。
- **源返回的负答案 SOA 尚未 clamp**：`store_response` 用源给的 `negative_ttl` 过期，但 SOA 记录保留源的 TTL。spec 把 clamp 放在构造期，Phase 3 的 `SqlZoneSource` 必须做，或在 handler 统一 clamp。
- `LazyZoneStats` 缺 §11 的：在途 lookup 数、被上限拒绝数、最大 stale age、最近成功/失败时间、refresh mode/最近信号。
- purge 与 flights/epoch 未联动：`clear_name`/`clear_all` 之后，在途 leader 仍可能 `store` 回填。Phase 3 的 `flush_cache` refresh 契约必须决定（例如 purge 递增 epoch）。
- `hits`/`misses` 把一个被 singleflight 合并的 follower 计为 miss；各计数器单位不同（miss 按请求、failure 按源调用），Phase 3 文档需写明。
- 实现落点已从 `doggy-dns-plugin` 移到新 crate `doggy-dns-sql`；plugin 不再直接依赖 tokio/lru（tokio 只保留 dev-dependency），阶段 3 在该 crate 内实现 `SqlAuthority`/`SqlZoneSource`。
