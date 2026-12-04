# 通用权威 DNS 核心（阶段 1）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 `AuthorityChain` 从 hickory `ZoneHandler` 换成插件级 `AuthorityHandler`，并让响应发射按 `AuthorityResponse` 的 Answer/Negative/Referral/External 四类变体完整输出 answer/authority/additional 三个段。

**Architecture:** 新增插件层响应模型 `AuthorityResponse` 与 `AuthorityHandler` trait；用一个 `ZoneAuthority` 适配器把现有 `ZoneHandler`（Nacos/native/forward）包成新契约，权威负答案在适配器里携带构造期 SOA，chain 不再二次查询。`DoggyDnsHandler` 按变体选择 AA/RA 三态与段落，XDP payload 复用同一条发射路径。本阶段不引入任何 SQL 代码。

**Tech Stack:** Rust 2024、hickory-server/hickory-proto 0.26.4、Tokio、criterion 0.8。

**Spec:** `docs/superpowers/specs/2026-12-03-general-authoritative-dns-platform-design.md`（本计划只覆盖 §12「阶段 1」）

## 范围说明

spec 的四个阶段是顺序层叠，不是并行子系统：
- 本计划 = 阶段 1（通用权威核心），可以独立合入；除 AXFR/IXFR 由链内 NODATA 变为 `REFUSED` 外，不改变任何线上响应字节。
- 阶段 2（`LazyZoneHandler` + 伪 `ZoneSource`）和阶段 3（`doggy-dns-sql`）在本计划合入后各写一份计划；阶段 2 若先于阶段 3 合入会产生没有生产消费者的代码，届时按 spec 决定是否合成一个 PR。
- 阶段 4（运维/文档收口）并入各阶段自己的文档任务。

## Global Constraints

- Rust edition 2024，stable；`rustfmt.toml` max_width 100。
- `.clippy.toml` 禁用 `.unwrap()`、`std::time::Instant`、`std::thread::sleep`、`std::env::set_var/remove_var`；测试 crate 根部 `#![allow(clippy::disallowed_methods)]`。
- 提交前必须通过：
  - `cargo fmt --all -- --check`
  - `cargo clippy --all-features --all-targets -- -D warnings`
  - `cargo test --workspace`（forward/native 用例会走真实网络）
  - `cargo bench --no-run --workspace`
- 本阶段不新增第三方依赖。`doggy-dns-testutil` 只新增对本仓库 `doggy-dns-plugin` 的依赖（dev-only 循环合法，tokio ↔ tokio-test 即此模式）。
- 现有 Nacos 响应的 wire bytes 不得变化：`crates/doggy-dns-core/tests/wire_golden_test.rs` 的 `NACOS_HIT` / `NACOS_NODATA` / `NACOS_NXDOMAIN` / `NACOS_APEX_SOA` 是硬约束。
- answer rotation 只作用于 answer 段尾部 A/AAAA；authority/additional 不参与。
- XDP 行为不变：正响应走 `serialize_for_xdp`，负响应走 `xdp_error_payload`；SERVFAIL/REFUSED 不写 XDP。
- 不实现任何 AXFR/IXFR 传输能力，只做统一 `REFUSED`。

---

### Task 1: 插件响应模型与 `ZoneAuthority` 适配器

**Files:**
- Create: `crates/doggy-dns-plugin/src/response.rs`
- Modify: `crates/doggy-dns-plugin/src/authority.rs`（删除未使用的 `AuthorityPlugin` 工厂，改为新 trait + 适配器）
- Modify: `crates/doggy-dns-plugin/src/lib.rs`
- Modify: `crates/doggy-dns-testutil/Cargo.toml`
- Modify: `crates/doggy-dns-testutil/src/lib.rs`
- Test: `crates/doggy-dns-plugin/tests/zone_authority_test.rs`

**Interfaces:**
- Consumes: `hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneHandler, ZoneType}`。
- Produces（后续任务依赖的精确签名）：
  - `doggy_dns_plugin::response::AuthorityResponse`，变体见下。
  - `doggy_dns_plugin::authority::AuthorityHandler` trait：`async fn lookup(&self, name: &LowerName, record_type: RecordType, request_info: Option<&RequestInfo<'_>>, options: LookupOptions) -> LookupControlFlow<AuthorityResponse, LookupError>` 与 `fn is_authoritative(&self) -> bool`。
  - `doggy_dns_plugin::authority::ZoneAuthority::{authoritative(Arc<dyn ZoneHandler>, Arc<Record>, u32), external(Arc<dyn ZoneHandler>)}`。
  - `doggy_dns_testutil::{authoritative_authority, external_authority, test_soa}`。

- [x] **Step 1: 写失败测试**

创建 `crates/doggy-dns-plugin/tests/zone_authority_test.rs`：

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_testutil::{MockZoneHandler, test_soa};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneType,
};
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;

fn name() -> LowerName {
    LowerName::from(Name::from_str("www.example.com.").expect("valid name"))
}

fn a_record(owner: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        A(Ipv4Addr::new(192, 0, 2, 1)),
    )
}

async fn lookup(handler: &dyn AuthorityHandler) -> LookupControlFlow<AuthorityResponse> {
    handler
        .lookup(&name(), RecordType::A, None, LookupOptions::default())
        .await
}

#[tokio::test]
async fn authoritative_answer_keeps_additionals() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            Some(LookupRecords::Section(vec![a_record("glue.example.com.")])),
        )))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers,
            additionals,
        })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(additionals.len(), 1);
        }
        other => panic!("expected an answer, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_name_exists_becomes_nodata_with_apex_soa() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 30)),
        30,
    );

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code,
            soa,
            negative_ttl,
        })) => {
            assert_eq!(response_code, ResponseCode::NoError);
            assert_eq!(soa.name, Name::from_str("example.com.").expect("valid zone"));
            assert_eq!(negative_ttl, 30);
        }
        other => panic!("expected a NODATA negative, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_nxdomain_carries_the_same_soa() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code,
            soa,
            ..
        })) => {
            assert_eq!(response_code, ResponseCode::NXDomain);
            assert_eq!(soa.record_type(), RecordType::SOA);
        }
        other => panic!("expected NXDOMAIN, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_empty_answer_becomes_nodata() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(Vec::new()),
            None,
        )))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );

    match lookup(&authority).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn authoritative_servfail_stays_an_error() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn external_answer_stays_borrowed_auth_lookup() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        LookupControlFlow::Continue(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![a_record("www.example.com.")]),
            None,
        )))
    });
    let authority = ZoneAuthority::external(Arc::new(mock));

    match lookup(&authority).await {
        LookupControlFlow::Continue(Ok(AuthorityResponse::External(lookup))) => {
            assert_eq!(lookup.iter().count(), 1);
        }
        other => panic!("expected a provisional external answer, got {other}"),
    }
}

#[tokio::test]
async fn external_negative_keeps_its_error_and_carried_soa() {
    let mock = doggy_dns_testutil::external_negative_soa(ResponseCode::NXDomain);
    let authority = ZoneAuthority::external(Arc::new(mock));

    match lookup(&authority).await {
        LookupControlFlow::Break(Err(LookupError::NetError(_))) => {}
        other => panic!("expected the carried negative error, got {other}"),
    }
}

#[tokio::test]
async fn skip_passes_through_either_adapter() {
    let mock = MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| LookupControlFlow::Skip);
    let authority = ZoneAuthority::external(Arc::new(mock));
    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn continue_variant_is_preserved_through_conversion() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |_, _, _, _| {
        LookupControlFlow::Continue(Err(LookupError::NameExists))
    });
    let authority = ZoneAuthority::authoritative(
        Arc::new(mock),
        Arc::new(test_soa("example.com.", 60)),
        60,
    );

    assert!(matches!(
        lookup(&authority).await,
        LookupControlFlow::Continue(Ok(AuthorityResponse::Negative { .. }))
    ));
}
```

- [x] **Step 2: 运行测试，确认失败**

Run: `cargo test -p doggy-dns-plugin --test zone_authority_test`
Expected: 编译失败，`unresolved import doggy_dns_plugin::response` 等。

- [x] **Step 3: 实现 `response.rs`**

`crates/doggy-dns-plugin/src/response.rs`：

```rust
//! Plugin-level response model for the authority chain.
//!
//! hickory's `AuthLookup` carries only answers and additionals and has no way
//! to say "referral"; the chain needs AA/RA class and the three wire sections.

use hickory_proto::op::ResponseCode;
use hickory_proto::rr::Record;
use hickory_server::zone_handler::AuthLookup;
use std::sync::Arc;

/// One authority's result for a query.
#[derive(Debug)]
pub enum AuthorityResponse {
    /// Authoritative positive answer (AA=1, RA=0).
    Answer {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    /// Authoritative NXDOMAIN or NODATA (AA=1, RA=0); the SOA is part of the
    /// result so the response cannot be assembled from a newer zone serial.
    Negative {
        response_code: ResponseCode,
        soa: Arc<Record>,
        negative_ttl: u32,
    },
    /// Delegation referral (AA=0, RA=0).
    Referral {
        authorities: Arc<[Record]>,
        additionals: Arc<[Record]>,
    },
    /// native/forward answer, kept as hickory produced it so
    /// `AuthLookup::Resolved` still borrows instead of cloning.
    External(AuthLookup),
}
```

- [x] **Step 4: 实现 `authority.rs`**

把 `crates/doggy-dns-plugin/src/authority.rs` 整体替换为：

```rust
//! Plugin-level authority contract and the hickory adapter.

use crate::response::AuthorityResponse;
use async_trait::async_trait;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords, ZoneHandler,
};
use std::sync::Arc;

/// One entry of the authority chain: a whole plugin, possibly owning several zones.
#[async_trait]
pub trait AuthorityHandler: Send + Sync {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError>;

    /// Only the error path needs this: successful responses carry their own
    /// AA/RA class, while `Err` has no response variant to read it from.
    fn is_authoritative(&self) -> bool;
}

struct NegativeMeta {
    soa: Arc<Record>,
    ttl: u32,
}

/// Adapts one hickory [`ZoneHandler`] to [`AuthorityHandler`].
pub struct ZoneAuthority {
    handler: Arc<dyn ZoneHandler>,
    authoritative: bool,
    negative: Option<NegativeMeta>,
}

impl ZoneAuthority {
    /// A zone-owning handler. Every negative answer carries `soa`, clamped to
    /// `negative_ttl` by the caller.
    pub fn authoritative(handler: Arc<dyn ZoneHandler>, soa: Arc<Record>, negative_ttl: u32) -> Self {
        Self {
            handler,
            authoritative: true,
            negative: Some(NegativeMeta {
                soa,
                ttl: negative_ttl,
            }),
        }
    }

    /// A resolver-backed handler (native/forward): AA=0, RA=1.
    pub fn external(handler: Arc<dyn ZoneHandler>) -> Self {
        Self {
            handler,
            authoritative: false,
            negative: None,
        }
    }

    fn negative(&self, response_code: ResponseCode) -> Result<AuthorityResponse, LookupError> {
        let meta = self
            .negative
            .as_ref()
            .expect("authoritative adapters always carry an apex SOA");
        Ok(AuthorityResponse::Negative {
            response_code,
            soa: Arc::clone(&meta.soa),
            negative_ttl: meta.ttl,
        })
    }

    fn on_lookup(&self, lookup: AuthLookup) -> Result<AuthorityResponse, LookupError> {
        if !self.authoritative {
            return Ok(AuthorityResponse::External(lookup));
        }
        let (answers, additionals) = split_lookup(lookup);
        if answers.is_empty() {
            return self.negative(ResponseCode::NoError);
        }
        Ok(AuthorityResponse::Answer {
            answers: answers.into(),
            additionals: additionals.into(),
        })
    }

    fn on_error(&self, error: LookupError) -> Result<AuthorityResponse, LookupError> {
        if !self.authoritative {
            return Err(error);
        }
        match error {
            LookupError::NameExists => self.negative(ResponseCode::NoError),
            LookupError::ResponseCode(code @ (ResponseCode::NoError | ResponseCode::NXDomain)) => {
                self.negative(code)
            }
            other => Err(other),
        }
    }
}

/// Split an authoritative lookup into answers and additionals, moving the
/// `Section` vector when the handler produced one.
fn split_lookup(mut lookup: AuthLookup) -> (Vec<Record>, Vec<Record>) {
    let additionals = lookup
        .take_additionals()
        .map(|records| records.iter().cloned().collect())
        .unwrap_or_default();
    let answers = match lookup {
        AuthLookup::Records {
            answers: LookupRecords::Section(records),
            ..
        } => records,
        other => other.iter().cloned().collect(),
    };
    (answers, additionals)
}

#[async_trait]
impl AuthorityHandler for ZoneAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        options: LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        let result = self
            .handler
            .lookup(name, record_type, request_info, options)
            .await;
        let convert = |result: Result<AuthLookup, LookupError>| {
            result
                .and_then(|lookup| self.on_lookup(lookup))
                .or_else(|error| self.on_error(error))
        };
        match result {
            LookupControlFlow::Skip => LookupControlFlow::Skip,
            LookupControlFlow::Continue(result) => LookupControlFlow::Continue(convert(result)),
            LookupControlFlow::Break(result) => LookupControlFlow::Break(convert(result)),
        }
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative
    }
}
```

- [x] **Step 5: 更新 `lib.rs`**

替换导出：

```rust
pub mod authority;
pub mod authority_chain;
pub mod builtin;
pub mod cache_purge;
pub mod naming;
pub mod plugin;
pub mod registry;
pub mod response;
pub mod zone_handler;

pub use authority::{AuthorityHandler, ZoneAuthority};
pub use cache_purge::CachePurge;
pub use plugin::{Middleware, MiddlewareAction, RequestOutcome};
pub use response::AuthorityResponse;
```

`AuthorityPlugin` 的导出删除；它在本仓库没有任何使用者。

- [x] **Step 6: 给 `doggy-dns-testutil` 加适配器与 SOA 夹具**

`crates/doggy-dns-testutil/Cargo.toml` 的 `[dependencies]` 增加：

```toml
doggy-dns-plugin = { path = "../doggy-dns-plugin" }
```

`crates/doggy-dns-testutil/src/lib.rs` 顶部补 import：

```rust
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use hickory_proto::rr::RData;
```

并在文件末尾追加：

```rust
/// A deterministic apex SOA for tests that need an authoritative adapter.
pub fn test_soa(zone: &str, ttl: u32) -> Record {
    let origin = Name::from_str(zone).expect("valid test zone");
    let admin = Name::from_str(&format!("hostmaster.{zone}")).expect("valid admin name");
    Record::from_rdata(
        origin.clone(),
        ttl,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, ttl)),
    )
}

/// Wrap a hickory zone handler as an external (native/forward) authority.
pub fn external_authority<Z>(handler: Z) -> Arc<dyn AuthorityHandler>
where
    Z: ZoneHandler + 'static,
{
    Arc::new(ZoneAuthority::external(Arc::new(handler)))
}

/// Wrap a hickory zone handler as a zone-owning authority.
pub fn authoritative_authority<Z>(
    handler: Z,
    soa: Record,
    negative_ttl: u32,
) -> Arc<dyn AuthorityHandler>
where
    Z: ZoneHandler + 'static,
{
    Arc::new(ZoneAuthority::authoritative(
        Arc::new(handler),
        Arc::new(soa),
        negative_ttl,
    ))
}
```

- [x] **Step 7: 运行测试，确认通过**

Run:
```bash
cargo test -p doggy-dns-plugin --test zone_authority_test
cargo test -p doggy-dns-plugin
cargo check -p doggy-dns-testutil
```
Expected: 全部 PASS。若 `doggy-dns-testutil → doggy-dns-plugin` 报循环依赖，先停下确认 Cargo 版本；正常路径下 dev-dependency 循环是允许的（tokio ↔ tokio-test 同构）。

- [x] **Step 8: 提交**

```bash
git add crates/doggy-dns-plugin/src/response.rs \
        crates/doggy-dns-plugin/src/authority.rs \
        crates/doggy-dns-plugin/src/lib.rs \
        crates/doggy-dns-plugin/tests/zone_authority_test.rs \
        crates/doggy-dns-testutil/Cargo.toml \
        crates/doggy-dns-testutil/src/lib.rs
git commit -m "refactor(plugin): add AuthorityResponse and zone-handler adapter"
```

---

### Task 2: 管线切换到 `AuthorityHandler`

这是本阶段唯一会移动大量调用点的任务。**先跑一遍 golden 测试确认干净基线**，再动代码；本任务结束时 wire bytes 必须完全不变。

**Files:**
- Modify: `crates/doggy-dns-plugin/src/authority_chain.rs`
- Modify: `crates/doggy-dns-nacos/src/authority.rs`
- Modify: `src/plugins.rs`
- Modify: `crates/doggy-dns-core/src/handler/mod.rs`
- Modify: `crates/doggy-dns-core/src/handler/xdp_payload.rs`
- Modify: `crates/doggy-dns-plugin/tests/authority_chain_test.rs`
- Modify: `crates/doggy-dns-core/tests/{handler_test.rs, wire_golden_test.rs, edns_wire_test.rs, log_fields_test.rs, refresh_test.rs}`
- Modify: `crates/doggy-dns-nacos/tests/authority_test.rs`
- Modify: `crates/doggy-dns-xdp/tests/refresh_write_test.rs`
- Modify: `tests/integration_test.rs`
- Modify: `crates/doggy-dns-core/benches/handler_bench.rs`
- Modify: `crates/doggy-dns-plugin/benches/chain_bench.rs`

**Interfaces:**
- Consumes: Task 1 的 `AuthorityResponse`、`AuthorityHandler`、`ZoneAuthority`、testutil helpers。
- Produces:
  - `AuthorityChain::new(Vec<(String, Arc<dyn AuthorityHandler>)>)`。
  - `ResolveResult { outcome: LookupControlFlow<AuthorityResponse, LookupError>, handler_name: Option<Arc<str>>, authoritative: bool }`。
  - `NacosAuthority::into_authority(self) -> Arc<dyn AuthorityHandler>`。
  - `DoggyDnsHandler` 发射函数签名不变（`RequestHandler` impl 不变）。

- [x] **Step 1: 基线**

Run:
```bash
cargo test -p doggy-dns-core --test wire_golden_test
cargo test -p doggy-dns-plugin --test authority_chain_test
```
Expected: PASS。

- [x] **Step 2: 重写 `authority_chain.rs`**

整体替换为：

```rust
use crate::authority::AuthorityHandler;
use crate::response::AuthorityResponse;
use hickory_proto::rr::{LowerName, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::sync::Arc;

/// Result of a chain resolution, including which handler responded.
pub struct ResolveResult {
    pub outcome: LookupControlFlow<AuthorityResponse, LookupError>,
    /// Name of the handler that produced the result, or `None` if all skipped.
    pub handler_name: Option<Arc<str>>,
    /// Whether the responding (or provisional) handler owns its zone. Only the
    /// error path still needs it: successful responses carry AA/RA themselves.
    pub authoritative: bool,
}

/// A plugin-level entry in the chain.
struct NamedHandler {
    name: Arc<str>,
    handler: Arc<dyn AuthorityHandler>,
}

/// Iterates through a chain of [`AuthorityHandler`]s.
///
/// Stops at the first `Break`. A `Continue` is provisional: the first one is
/// remembered while later handlers are tried, and returned only if none of
/// them breaks. That lets a failed `native` lookup fall back to `forward`.
pub struct AuthorityChain {
    handlers: Vec<NamedHandler>,
}

impl AuthorityChain {
    pub fn new(handlers: Vec<(String, Arc<dyn AuthorityHandler>)>) -> Self {
        let handlers = handlers
            .into_iter()
            .map(|(name, handler)| NamedHandler {
                name: Arc::from(name),
                handler,
            })
            .collect();
        Self { handlers }
    }

    /// Resolve a query by iterating the chain.
    ///
    /// Returns the first `Break` with the handler name. If no handler breaks,
    /// returns the first `Continue` as a fallback; if every handler skips,
    /// returns `Skip`.
    pub async fn resolve(
        &self,
        name: &LowerName,
        record_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
    ) -> ResolveResult {
        let lookup_options = LookupOptions::default();
        let mut deferred: Option<(&NamedHandler, LookupControlFlow<AuthorityResponse, LookupError>)> =
            None;

        for entry in &self.handlers {
            let result = entry
                .handler
                .lookup(name, record_type, request_info, lookup_options)
                .await;

            match result {
                LookupControlFlow::Skip => continue,
                result @ LookupControlFlow::Break(_) => {
                    return ResolveResult {
                        outcome: result,
                        handler_name: Some(Arc::clone(&entry.name)),
                        authoritative: entry.handler.is_authoritative(),
                    };
                }
                // A provisional answer is a fallback, not a verdict.
                result @ LookupControlFlow::Continue(_) => {
                    if deferred.is_none() {
                        deferred = Some((entry, result));
                    }
                }
            }
        }

        match deferred {
            Some((entry, outcome)) => ResolveResult {
                outcome,
                handler_name: Some(Arc::clone(&entry.name)),
                authoritative: entry.handler.is_authoritative(),
            },
            None => ResolveResult {
                outcome: LookupControlFlow::Skip,
                handler_name: None,
                authoritative: false,
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }
}
```

- [x] **Step 3: Nacos 增加 `into_authority`**

`crates/doggy-dns-nacos/src/authority.rs`：
- 顶部 import 增加：
```rust
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
```
- 在 `impl<C: ServiceCatalog + 'static> NacosAuthority<C>` 内追加：

```rust
    /// Wrap this zone handler in the plugin-level adapter, carrying the apex
    /// SOA and TTL its negative answers need.
    pub fn into_authority(self) -> Arc<dyn AuthorityHandler> {
        let soa = Arc::new(self.apex_soa.clone());
        let negative_ttl = self.ttl;
        Arc::new(ZoneAuthority::authoritative(
            Arc::new(self),
            soa,
            negative_ttl,
        ))
    }
```

不要删除现有的 `ZoneHandler` impl：nacos 自己的 `authority_test`/`nacos_bench` 直接调用它，Phase 1 不动这些行为。

- [x] **Step 4: 改 `src/plugins.rs` 装配**

- `use hickory_server::zone_handler::ZoneHandler;` 删除；新增：
```rust
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
```
- `handlers` 类型改为：
```rust
let mut handlers: Vec<(String, Arc<dyn AuthorityHandler>)> = Vec::new();
```
- 无插件默认 forward 分支：
```rust
let forward = Arc::new(forward);
let name = format!("{}[default]", PluginKind::Forward.as_str());
handlers.push((name.clone(), Arc::new(ZoneAuthority::external(forward.clone()))));
caches.push((name, forward));
```
- Nacos 分支：
```rust
let authority = NacosAuthority::with_nameservers(
    watcher.clone(),
    zone,
    grp,
    ns,
    plugin.ttl,
    nameservers,
);
handlers.push((name.clone(), authority.into_authority()));
```
- Native 分支：
```rust
let authority = Arc::new(
    NativeAuthority::new(
        plugin.cache_size as u64,
        Duration::from_secs(plugin.min_ttl as u64),
        Duration::from_secs(plugin.max_ttl as u64),
    )
    .await?,
);
handlers.push((
    name.clone(),
    Arc::new(ZoneAuthority::external(authority.clone())),
));
caches.push((name, authority));
```
- Forward 分支：
```rust
let authority = Arc::new(
    ForwardAuthority::new(
        addrs,
        plugin.cache_size as u64,
        Duration::from_secs(plugin.min_ttl as u64),
        Duration::from_secs(plugin.max_ttl as u64),
    )
    .await?,
);
handlers.push((
    name.clone(),
    Arc::new(ZoneAuthority::external(authority.clone())),
));
caches.push((name, authority));
```

- [x] **Step 5: 改 core 的响应发射**

`crates/doggy-dns-core/src/handler/mod.rs`：

1. 顶部 import 增加：
```rust
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::Message;
use hickory_server::net::{DnsError, NetError};
```
2. `QueryContext` 增加字段：
```rust
    /// Only the error path still uses it; successful responses derive AA/RA
    /// from their `AuthorityResponse` variant.
    authoritative: bool,
```
在 `handle_request` 构造 `ctx` 时加入 `authoritative`。
3. 删除 `AnswerRecords` / `answer_records` / `min_ttl_from_records`，替换为下面的新类型与函数。
4. 在文件级（`impl` 之外，紧邻 `QueryContext`）定义：

```rust
/// AA/RA class of one emitted response.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseClass {
    Authoritative,
    Recursive,
    Referral,
}

/// The sections and flags one response emits. `soa` goes into the authority
/// section through the builder's dedicated slot.
struct Sections<'a> {
    class: ResponseClass,
    response_code: ResponseCode,
    negative: bool,
    answers: &'a [Record],
    authorities: &'a [Record],
    additionals: &'a [Record],
    soa: Option<&'a Record>,
}
```

（`ResponseClass` 必须 `pub(crate)`，因为 `xdp_payload.rs` 的 `xdp_error_payload` 参数使用它。）

5. 在 `DoggyDnsHandler` 内用以下实现替换 `send_ok`：

```rust
    async fn send_response<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        response: AuthorityResponse,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        match response {
            AuthorityResponse::Answer { answers, additionals } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code: ResponseCode::NoError,
                    negative: false,
                    answers: &answers,
                    authorities: &[],
                    additionals: &additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::Negative { response_code, soa, .. } => {
                let sections = Sections {
                    class: ResponseClass::Authoritative,
                    response_code,
                    negative: true,
                    answers: &[],
                    authorities: &[],
                    additionals: &[],
                    soa: Some(&soa),
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::Referral { authorities, additionals } => {
                let sections = Sections {
                    class: ResponseClass::Referral,
                    response_code: ResponseCode::NoError,
                    negative: false,
                    answers: &[],
                    authorities: &authorities,
                    additionals: &additionals,
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
            AuthorityResponse::External(lookup) => {
                let view = ExternalView::from(&lookup);
                let sections = Sections {
                    class: ResponseClass::Recursive,
                    response_code: ResponseCode::NoError,
                    negative: false,
                    answers: view.answers(),
                    authorities: view.authorities(),
                    additionals: view.additionals(),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx).await
            }
        }
    }

    /// Emit one response from borrowed sections. The response message and the
    /// XDP payload are built from the same slices, so a cache hit and a miss
    /// cannot disagree.
    async fn emit<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        sections: &Sections<'_>,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let (tail_start, offset) = self.rotation.turn(sections.answers);
        let answer_count = sections.answers.len();
        let edns = response_edns(request);
        let metadata = response_metadata(request, sections.response_code, sections.class);

        let resp_bytes = if self.xdp_enabled {
            if sections.negative {
                // Only NXDOMAIN/NODATA are cacheable negatives; a negative
                // variant carrying any other code must stay out of the cache.
                if matches!(
                    sections.response_code,
                    ResponseCode::NoError | ResponseCode::NXDomain
                ) {
                    xdp_error_payload(
                        request,
                        sections.response_code,
                        sections.class,
                        sections.soa,
                    )
                } else {
                    None
                }
            } else {
                serialize_for_xdp(request, |probe| {
                    MessageResponseBuilder::from_message_request(request)
                        .build(
                            metadata,
                            rotated(sections.answers, tail_start, offset),
                            sections.authorities,
                            sections.soa,
                            sections.additionals,
                        )
                        .destructive_emit(probe)
                        .is_ok()
                })
            }
        } else {
            None
        };

        let min_ttl = if self.xdp_enabled && !sections.negative {
            min_ttl_from_sections(sections)
        } else {
            None
        };

        let send_builder = response_builder(request, edns.as_ref());
        let response = send_builder.build(
            metadata,
            rotated(sections.answers, tail_start, offset),
            sections.authorities,
            sections.soa,
            sections.additionals,
        );

        match response_handle.send_response(response).await {
            Ok(info) => {
                if sections.negative {
                    tracing::debug!(
                        request_id = ctx.request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        authority = ctx.authority_name(),
                        response_code = ?sections.response_code,
                        "authority returned negative response"
                    );
                } else {
                    tracing::info!(
                        request_id = ctx.request_id,
                        query = %ctx.query,
                        qtype = ?ctx.qtype,
                        authority = ctx.authority_name(),
                        answers = answer_count,
                        duration_ms = ctx.start.elapsed().as_millis() as u64,
                        response_code = ?sections.response_code,
                        "query resolved"
                    );
                }

                let outcome = if sections.negative {
                    let mut outcome = RequestOutcome::authority_error(
                        sections.response_code,
                        ctx.authority_owned(),
                    );
                    outcome.response_bytes = resp_bytes;
                    outcome
                } else {
                    RequestOutcome::success(
                        ctx.authority_owned(),
                        answer_count,
                        resp_bytes,
                        min_ttl,
                    )
                };
                (info, outcome)
            }
            Err(e) => {
                tracing::error!(
                    request_id = ctx.request_id,
                    query = %ctx.query,
                    qtype = ?ctx.qtype,
                    authority = ctx.authority_name(),
                    error = %e,
                    "failed to send response"
                );
                (
                    send_error(
                        request,
                        response_handle,
                        ResponseCode::ServFail,
                        ResponseClass::Recursive,
                        None,
                    )
                    .await,
                    RequestOutcome::authority_error(ResponseCode::ServFail, ctx.authority_owned()),
                )
            }
        }
    }
```

6. 在文件级（`impl` 之外）追加 `ExternalView` 与 `min_ttl_from_sections`：

```rust
/// Borrowed view of a native/forward lookup. `Resolved` and `Response` stay
/// borrowed; the record-set shapes materialize because they are not contiguous.
enum ExternalView<'a> {
    Lookup(&'a Lookup),
    Message(&'a Message),
    Owned {
        answers: Vec<Record>,
        authorities: Vec<Record>,
        additionals: Vec<Record>,
    },
    Empty,
}

impl<'a> ExternalView<'a> {
    fn from(lookup: &'a AuthLookup) -> Self {
        match lookup {
            AuthLookup::Resolved(lookup) => Self::Lookup(lookup),
            AuthLookup::Response(message) => Self::Message(message),
            AuthLookup::Records {
                answers,
                additionals,
            } => Self::Owned {
                answers: answers.iter().cloned().collect(),
                authorities: Vec::new(),
                additionals: additionals
                    .as_ref()
                    .map(|records| records.iter().cloned().collect())
                    .unwrap_or_default(),
            },
            _ => Self::Empty,
        }
    }

    fn answers(&self) -> &[Record] {
        match self {
            Self::Lookup(lookup) => lookup.answers(),
            Self::Message(message) => &message.answers,
            Self::Owned { answers, .. } => answers,
            Self::Empty => &[],
        }
    }

    fn authorities(&self) -> &[Record] {
        match self {
            Self::Lookup(lookup) => lookup.authorities(),
            Self::Message(message) => &message.authorities,
            Self::Owned { authorities, .. } => authorities,
            Self::Empty => &[],
        }
    }

    fn additionals(&self) -> &[Record] {
        match self {
            Self::Lookup(lookup) => lookup.additionals(),
            Self::Message(message) => &message.additionals,
            Self::Owned { additionals, .. } => additionals,
            Self::Empty => &[],
        }
    }
}

fn min_ttl_from_sections(sections: &Sections<'_>) -> Option<u32> {
    sections
        .answers
        .iter()
        .chain(sections.authorities)
        .chain(sections.additionals)
        .map(|record| record.ttl)
        .min()
}
```

7. 替换 `send_lookup_error`：去掉 `soa` 参数，改为从错误里取：

```rust
    async fn send_lookup_error<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: &mut R,
        error: &LookupError,
        ctx: &QueryContext<'_>,
    ) -> (ResponseInfo, RequestOutcome) {
        let response_code = response_code_for_lookup_error(error);
        let negative_cacheable = matches!(
            response_code,
            ResponseCode::NoError | ResponseCode::NXDomain
        );
        let class = if ctx.authoritative {
            ResponseClass::Authoritative
        } else {
            ResponseClass::Recursive
        };
        let soa = carried_soa(error);
        let resp_bytes = if self.xdp_enabled && negative_cacheable {
            xdp_error_payload(request, response_code, class, soa)
        } else {
            None
        };

        if response_code == ResponseCode::ServFail {
            tracing::warn!(
                request_id = ctx.request_id,
                query = %ctx.query,
                qtype = ?ctx.qtype,
                authority = ctx.authority_name(),
                error = %error,
                response_code = ?response_code,
                "authority returned error"
            );
        } else {
            tracing::debug!(
                request_id = ctx.request_id,
                query = %ctx.query,
                qtype = ?ctx.qtype,
                authority = ctx.authority_name(),
                response_code = ?response_code,
                "authority returned negative response"
            );
        }

        let mut outcome = RequestOutcome::authority_error(response_code, ctx.authority_owned());
        outcome.response_bytes = resp_bytes;
        (
            send_error(request, response_handle, response_code, class, soa).await,
            outcome,
        )
    }
```

文件级新增：

```rust
fn carried_soa(error: &LookupError) -> Option<&Record> {
    match error {
        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))) => {
            no_records.soa.as_deref()
        }
        _ => None,
    }
}
```

8. `send_error` 与 `response_metadata` 改 class：

```rust
fn response_metadata(
    request: &Request,
    response_code: ResponseCode,
    class: ResponseClass,
) -> Metadata {
    let mut metadata = Metadata::response_from_request(&request.metadata);
    metadata.message_type = MessageType::Response;
    metadata.response_code = response_code;
    let (authoritative, recursion_available) = match class {
        ResponseClass::Authoritative => (true, false),
        ResponseClass::Recursive => (false, true),
        ResponseClass::Referral => (false, false),
    };
    metadata.authoritative = authoritative;
    metadata.recursion_available = recursion_available;
    metadata
}

async fn send_error<R: ResponseHandler>(
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    class: ResponseClass,
    soa: Option<&Record>,
) -> ResponseInfo {
    let edns = response_edns(request);
    let builder = response_builder(request, edns.as_ref());
    let response = builder.build(
        response_metadata(request, response_code, class),
        std::iter::empty::<&Record>(),
        &[],
        soa,
        &[],
    );
    match response_handle.send_response(response).await {
        Ok(info) => info,
        Err(e) => {
            tracing::error!(
                response_code = ?response_code,
                error = %e,
                "failed to send error response"
            );
            Header {
                metadata: response_metadata(request, ResponseCode::ServFail, ResponseClass::Recursive),
                counts: HeaderCounts::default(),
            }
            .into()
        }
    }
}
```

`finish_with_error`/`send_unhandled` 里的 `send_error(..., false, None)` 改为 `ResponseClass::Recursive`。

9. `handle_request` 的结果分支改为：

```rust
            let (response_info, outcome) = match resolve_result.outcome {
                LookupControlFlow::Continue(Ok(response)) | LookupControlFlow::Break(Ok(response)) => {
                    self.send_response(request, &mut response_handle, response, &ctx)
                        .await
                }
                LookupControlFlow::Continue(Err(e)) | LookupControlFlow::Break(Err(e)) => {
                    self.send_lookup_error(request, &mut response_handle, &e, &ctx)
                        .await
                }
                LookupControlFlow::Skip => {
                    self.send_unhandled(request, &mut response_handle, &ctx)
                        .await
                }
            };
```

`ctx` 构造加 `authoritative: resolve_result.authoritative`。

- [x] **Step 6: 改 `xdp_payload.rs`**

- import `use super::{response_metadata, ResponseClass};`
- `xdp_error_payload` 的 `authoritative: bool` 参数改为 `class: ResponseClass`，内部 `response_metadata(request, response_code, class)`。
- 单测里 `response_metadata(&request, ResponseCode::NoError, true)` 改为 `ResponseClass::Authoritative`。

- [x] **Step 7: 更新测试与基准的构造方式**

统一替换规则（逐文件执行）：

1. `NacosAuthority::new(...)` / `with_nameservers(...)` 之后接 `.into_authority()`，原 `Arc::new(authority)` 改为 `authority`。
2. `Arc::new(MockZoneHandler::new(ZoneType::Primary, "<zone>", ...))` →
   `authoritative_authority(MockZoneHandler::new(ZoneType::Primary, "<zone>", ...), test_soa("<zone>", <ttl>), <ttl>)`。
   `<zone>` 用该 mock 的 origin，`<ttl>` 用测试原来期望的负缓存 TTL（多为 60）。
3. `Arc::new(MockZoneHandler::new(ZoneType::External, ".", ...))` → `external_authority(MockZoneHandler::new(ZoneType::External, ".", ...))`。
4. `Arc::new(external_negative_soa(code))` → `external_authority(external_negative_soa(code))`。
5. `let handler: Arc<dyn ZoneHandler> = Arc::new(forward); AuthorityChain::new(vec![("forward".into(), handler)])` → `AuthorityChain::new(vec![("forward".into(), external_authority(forward))])`。没有 testutil 依赖的 crate（`doggy-dns-xdp`、根目录 `tests/`）直接用 `Arc::new(ZoneAuthority::external(Arc::new(forward)))`，并从 `doggy_dns_plugin::authority` 导入 `ZoneAuthority`/`AuthorityHandler`。

逐文件：

- `crates/doggy-dns-plugin/tests/authority_chain_test.rs`
  - 导入 `doggy_dns_plugin::authority::AuthorityHandler`、`doggy_dns_plugin::response::AuthorityResponse`、testutil 的 `authoritative_authority, external_authority, test_soa`。
  - 所有 mock/`NacosAuthority` 构造按上面规则包一层。
  - 断言改为变体断言：
    - `single_handler_hit_returns_break`：`Break(Ok(AuthorityResponse::Answer { .. }))`。
    - `single_handler_miss_is_authoritative_nxdomain`：`Break(Ok(AuthorityResponse::Negative { response_code: ResponseCode::NXDomain, .. }))` 且 `result.authoritative`。
    - `authoritative_negative_carries_apex_soa`：匹配 `Break(Ok(Negative { soa, .. }))`，断言 `soa.name == nacos.local.` 且 `soa.ttl == 60`。
    - `break_result_stops_chain...`：`break_handler` 的空 Ok 变成 `Break(Ok(Negative { response_code: NoError, .. }))`，仍断言停在 `breaker`。
    - `external_servfail_falls_through...`：最终 `Break(Ok(AuthorityResponse::External(_)))`。
    - `continue_ok_is_returned_as_a_fallback`：匹配 `Continue(Ok(External(lookup)))`，用 `lookup.iter().count()` 断言 1。
    - `external_negative_is_not_authoritative_and_has_no_soa`：改为断言 `Break(Err(LookupError::NameExists))` 且 `!result.authoritative`。
    - `negative_answers_fetch_the_apex_soa_only_once` 重写为 `adapter_negative_costs_one_lookup`：计数 mock 每次 resolve 只应被调用 1 次（适配器不再回查 SOA），两次 resolve 共 2 次，且两次都是 `Negative`。
    - `non_authoritative_negative_surfaces_its_soa`：改为匹配 `Break(Err(LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(n)))))`，断言 `n.soa` 的 TTL 为 60。
    - `bare_nxdomain_error_still_carries_no_soa`：断言错误是 `ResponseCode(NXDomain)`，`NoRecordsFound` 分支不存在。

- `crates/doggy-dns-core/tests/handler_test.rs`
  - 改 `make_nacos_authority_with_ips` 返回 `Arc<dyn AuthorityHandler>`：末尾 `NacosAuthority::new(...).into_authority()`；所有 `Arc::new(authority)` 去掉 `Arc::new`。
  - 其余 mock 按规则 2/3/4 包装。
  - 新增 import：`doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority}`、`doggy_dns_plugin::response::AuthorityResponse`、testutil helpers。
  - 现有断言（AA/RA、SOA 名/TTL、REFUSED、NOTIMP）全部保持不变——它们就是本任务的回归网。

- `crates/doggy-dns-core/tests/wire_golden_test.rs`：Nacos `.into_authority()`；期望常量**不得修改**。

- `crates/doggy-dns-core/tests/edns_wire_test.rs`：Primary mock → `authoritative_authority(mock, test_soa("example.", 60), 60)`。

- `crates/doggy-dns-core/tests/log_fields_test.rs`：`hit_authority()` 末尾 `.into_authority()`，调用点去掉 `Arc::new`。

- `crates/doggy-dns-core/tests/refresh_test.rs`：forward handler → `external_authority(forward)`。

- `crates/doggy-dns-nacos/tests/authority_test.rs`
  - 第 467 行附近：`handler: Arc<dyn ZoneHandler>` 改为 `.into_authority()`。
  - `apex_soa_matches_the_record_a_negative_answer_carries` 改写为直接调 `authority.into_authority().lookup(&missing, RecordType::A, None, default)`，匹配 `Break(Ok(AuthorityResponse::Negative { soa, .. }))` 并与 `published` 比较。删除对 `chain.resolve(...).soa` 的引用。

- `crates/doggy-dns-xdp/tests/refresh_write_test.rs`：forward → `Arc::new(ZoneAuthority::external(Arc::new(forward)))`，类型标注 `Arc<dyn AuthorityHandler>`。

- 根目录 `tests/integration_test.rs`：Nacos `.into_authority()`、forward `external_authority`（根 crate 没有 testutil dev-dep 时用 `ZoneAuthority::external` 直接构造）。

- `crates/doggy-dns-core/benches/handler_bench.rs`：所有 Nacos 构造接 `.into_authority()`；`resolved_handler` 用 `external_authority(...)`；`Argument` 类型随 `AuthorityChain::new` 变化。

- `crates/doggy-dns-plugin/benches/chain_bench.rs`：Nacos `.into_authority()`。

- [x] **Step 8: 编译与回归**

Run:
```bash
cargo test -p doggy-dns-plugin
cargo test -p doggy-dns-core
cargo test -p doggy-dns-nacos
cargo test -p doggy-dns-xdp
cargo test --test integration_test
cargo test --workspace
```
Expected: 全部 PASS；`wire_golden_test` 四个常量一字未动且通过。

- [x] **Step 9: 基准可编译**

Run: `cargo bench --no-run --workspace`
Expected: 编译通过。

- [x] **Step 10: 提交**

```bash
git add crates/doggy-dns-plugin/src/authority_chain.rs \
        crates/doggy-dns-nacos/src/authority.rs \
        src/plugins.rs \
        crates/doggy-dns-core/src/handler/mod.rs \
        crates/doggy-dns-core/src/handler/xdp_payload.rs \
        crates/doggy-dns-plugin/tests/authority_chain_test.rs \
        crates/doggy-dns-core/tests \
        crates/doggy-dns-nacos/tests/authority_test.rs \
        crates/doggy-dns-xdp/tests/refresh_write_test.rs \
        tests/integration_test.rs \
        crates/doggy-dns-core/benches/handler_bench.rs \
        crates/doggy-dns-plugin/benches/chain_bench.rs
git commit -m "refactor(core): switch authority chain to plugin-level responses"
```

---

### Task 3: 补充 referral / additional / 三段一致性测试

Task 2 的发射路径已经支持 `Referral` 与 additionals；本任务只补契约测试，不新增生产代码（若某个测试需要新生产代码，说明 Task 2 漏了实现，回到 Task 2 修）。

**Files:**
- Modify: `crates/doggy-dns-core/tests/handler_test.rs`
- Test: `crates/doggy-dns-core/tests/handler_test.rs`（新增用例）

**Interfaces:**
- Consumes: `AuthorityResponse`、`AuthorityHandler`、`CapturingHandler`。
- Produces: 无。

- [x] **Step 1: 写 referral 测试（先看它通过，确认实现完整）**

在 `handler_test.rs` 增加一个本地 handler：

```rust
struct ReferralHandler;

#[async_trait::async_trait]
impl AuthorityHandler for ReferralHandler {
    async fn lookup(
        &self,
        _name: &hickory_proto::rr::LowerName,
        _record_type: RecordType,
        _request_info: Option<&hickory_server::server::RequestInfo<'_>>,
        _options: hickory_server::zone_handler::LookupOptions,
    ) -> LookupControlFlow<AuthorityResponse> {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral {
            authorities: vec![Record::from_rdata(
                Name::from_str("sub.example.com.").unwrap(),
                60,
                RData::NS(NS(Name::from_str("ns1.sub.example.com.").unwrap())),
            )]
            .into(),
            additionals: vec![Record::from_rdata(
                Name::from_str("ns1.sub.example.com.").unwrap(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 53))),
            )]
            .into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn referral_emits_authority_and_additional_without_aa() {
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        Arc::new(ReferralHandler) as Arc<dyn AuthorityHandler>,
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("www.sub.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(!message.metadata.authoritative, "referral is not authoritative");
    assert!(!message.metadata.recursion_available, "referral is not recursive");
    assert!(message.answers.is_empty());
    assert_eq!(message.authorities.len(), 1);
    assert_eq!(message.additionals.len(), 1);
    assert_eq!(message.authorities[0].record_type(), RecordType::NS);
    assert_eq!(message.additionals[0].record_type(), RecordType::A);
}
```

补齐 import：`RData::NS`、`NS`、`AuthorityHandler`、`AuthorityResponse`。

- [x] **Step 2: 写 additionals 测试**

```rust
#[tokio::test]
async fn authoritative_answer_emits_additionals() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |name, _, _, _| {
        let mx = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::MX(MX::new(10, Name::from_str("mail.example.com.").unwrap())),
        );
        let glue = Record::from_rdata(
            Name::from_str("mail.example.com.").unwrap(),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 25))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![mx]),
            Some(LookupRecords::Section(vec![glue])),
        )))
    });
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mock, test_soa("example.com.", 60), 60),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("example.com.", RecordType::MX);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert!(message.metadata.authoritative);
    assert_eq!(message.answers.len(), 1);
    assert_eq!(message.additionals.len(), 1);
    assert_eq!(message.additionals[0].record_type(), RecordType::A);
}
```

- [x] **Step 3: 写“命中与未命中逐字节一致”测试**

对同一个 `answer + additional` 响应，用 `DoggyDnsHandler` 直接在 `xdp_enabled=false` 下抓两份 bytes 对比（rotation 关闭）：

```rust
#[tokio::test]
async fn repeated_responses_match_byte_for_byte() {
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", |name, _, _, _| {
        let mx = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::MX(MX::new(10, Name::from_str("mail.example.com.").unwrap())),
        );
        let glue = Record::from_rdata(
            Name::from_str("mail.example.com.").unwrap(),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 25))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![mx]),
            Some(LookupRecords::Section(vec![glue])),
        )))
    });
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mock, test_soa("example.com.", 60), 60),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));
    let request = make_dns_request("example.com.", RecordType::MX);

    let first = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, first.clone())
        .await;
    let second = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, second.clone())
        .await;

    assert_eq!(first.bytes(), second.bytes());
    assert!(!first.bytes().is_empty());
}
```

- [x] **Step 4: 运行**

Run: `cargo test -p doggy-dns-core --test handler_test`
Expected: PASS。若 referral 用例失败，检查 Task 2 的 `Sections { class: Referral }` 与 `authority`/`additional` 参数是否真正传进了 `build`。

- [x] **Step 5: 提交**

```bash
git add crates/doggy-dns-core/tests/handler_test.rs
git commit -m "test(core): cover referral, additionals and repeated responses"
```

---

### Task 4: AXFR/IXFR 统一 `REFUSED`

**Files:**
- Modify: `crates/doggy-dns-core/src/handler/mod.rs`
- Test: `crates/doggy-dns-core/tests/handler_test.rs`

**Interfaces:**
- Consumes: 现有 `early_refusal`/class 检查位置。
- Produces: 无新类型；AXFR/IXFR 在进入 chain 之前返回 `REFUSED`。

- [x] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn transfer_queries_are_refused_before_the_chain() {
    let calls = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&calls);
    let mock = MockZoneHandler::new(ZoneType::Primary, "example.com.", move |_, _, _, _| {
        counted.fetch_add(1, Ordering::Relaxed);
        LookupControlFlow::Break(Err(LookupError::NameExists))
    });
    let chain = AuthorityChain::new(vec![(
        "sql".to_string(),
        authoritative_authority(mock, test_soa("example.com.", 60), 60),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    for qtype in [RecordType::AXFR, RecordType::IXFR] {
        let request = make_dns_request("example.com.", qtype);
        let mock = CapturingHandler::new();
        handler
            .handle_request::<_, TokioTime>(&request, mock.clone())
            .await;

        assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
        let message = mock.message().expect("response captured");
        assert!(!message.metadata.authoritative);
        assert!(message.answers.is_empty());
        assert!(message.authorities.is_empty());
    }

    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "transfer queries must not reach the authority chain"
    );
}
```

- [x] **Step 2: 运行，确认失败**

Run: `cargo test -p doggy-dns-core --test handler_test transfer_queries_are_refused_before_the_chain`
Expected: FAIL（当前会进入 chain，`calls` 为 2）。

- [x] **Step 3: 实现**

在 `handle_request` 中，`request_info` 解析成功、`record_query_fields` 之后，紧跟现有 class 检查之后加入：

```rust
            // Zone transfers are not implemented. Refuse them before the chain
            // so no authority can turn them into NODATA or a partial answer.
            let query_type = request_info.query.query_type();
            if matches!(query_type, RecordType::AXFR | RecordType::IXFR) {
                tracing::warn!(
                    request_id,
                    query = %request_info.query.name(),
                    qtype = %query_type,
                    client = %request_info.src,
                    protocol = ?request_info.protocol,
                    "zone transfer refused"
                );
                return self
                    .finish_with_error(
                        request,
                        &mut response_handle,
                        ResponseCode::Refused,
                        middleware_count,
                        start,
                        &span_for_body,
                    )
                    .await;
            }
```

（原有的 `let query_type = ...` 在更下面，删除重复定义。）

- [x] **Step 4: 运行**

Run:
```bash
cargo test -p doggy-dns-core --test handler_test transfer_queries_are_refused_before_the_chain
cargo test -p doggy-dns-core --test handler_test
```
Expected: PASS。

- [x] **Step 5: 提交**

```bash
git add crates/doggy-dns-core/src/handler/mod.rs crates/doggy-dns-core/tests/handler_test.rs
git commit -m "feat(core): refuse AXFR and IXFR before the authority chain"
```

---

### Task 5: 文档与全量门禁

**Files:**
- Modify: `docs/architecture.md`
- Modify: `AGENTS.md`（`CLAUDE.md` 是它的符号链接，直接改 `AGENTS.md`）
- Modify: `docs/configuration.md`（仅当其中描述了插件/权威链行为）

**Interfaces:**
- Consumes: 前四个任务的最终行为。
- Produces: 文档与代码一致。

- [x] **Step 1: 更新 `docs/architecture.md`**

找到描述 authority chain / plugin types 的段落，改为：
- chain entry 现在是插件级 `AuthorityHandler`；一个插件可拥有多个 zone（本阶段仍是一插件一 zone）。
- 成功响应由 `AuthorityResponse` 的 Answer/Negative/Referral/External 表达；AA/RA 分别为 (1,0)/(1,0)/(0,0)/(0,1)。
- 权威负答案自带 SOA，chain 不再二次查询。
- AXFR/IXFR 在进入链前返回 `REFUSED`。
- `ZoneHandler` 仍是各实现对 hickory 的适配接口，外面统一套 `ZoneAuthority`。

- [x] **Step 2: 更新 `AGENTS.md`**

- 「Request Processing Pipeline」：补充 AXFR/IXFR 的 `REFUSED`；说明响应模型与 AA/RA 三态。
- 「Authority Plugin Types」：说明所有 kind 通过 `ZoneAuthority` 适配为 `AuthorityHandler`；负答案 SOA 由适配器携带。
- 保持命令与流程段落不变。

- [x] **Step 3: 检查 `docs/configuration.md`**

若该文档提到“权威链只认 `ZoneHandler`/`origin()`”，同步改为新契约；没有相关描述就不改。

- [x] **Step 4: 全量门禁**

Run:
```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```
Expected: 全部通过。`cargo test --workspace` 中 forward/native 用例需要网络；若本机无网络，记录失败用例并在 CI 上确认，不要跳过本地 clippy/fmt。

- [x] **Step 5: 提交**

```bash
git add docs/architecture.md AGENTS.md docs/configuration.md
git commit -m "docs: describe the plugin-level authority response model"
```

---

## 完成标准

- `AuthorityChain::new` 只接受 `Vec<(String, Arc<dyn AuthorityHandler>)>`；全仓库没有把它传 `Arc<dyn ZoneHandler>` 的残留。
- `crates/doggy-dns-core/tests/wire_golden_test.rs` 四个常量未修改且通过。
- Nacos 的 hit/NODATA/NXDOMAIN 线格式与本次重构前逐字节一致。
- 权威 NXDOMAIN/NODATA 的 SOA 来自适配器，不需要 `lookup(origin, SOA)` 的第二次调用。
- `Referral` 响应 AA=0、RA=0，authority/additional 均出现在 wire 上。
- AXFR/IXFR 返回 `REFUSED`，且不会调用任何 authority。
- `cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --workspace`、`cargo bench --no-run` 全绿。
