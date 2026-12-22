# `explain_query` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a nested-JSON MCP `explain_query` tool that diagnoses view/ACL/plugin routing and SQL cache state read-only by default, with optional `resolve = true` through the existing admin resolution path.

**Architecture:** A new neutral explain seam on `AuthorityHandler` is implemented by SQL and routing-only plugins; `DoggyDnsHandler` combines views, ACL, chain explain and optional internal resolution; `doggy-dns-control` exposes it over MCP through an `ExplainAdmin` trait implemented by a binary adapter.

**Tech Stack:** Rust edition 2024, hickory DNS types, rmcp MCP server, async_trait, serde/serde_json, sqlx test fixtures.

**Spec:** `docs/superpowers/specs/2026-12-18-explain-query-design.md`

## Global Constraints

- No `.unwrap()` in production code (tests start with `#![allow(clippy::disallowed_methods)]`).
- Use `tokio::time::Instant`, never `std::time::Instant`.
- Output JSON is nested snake_case; `type` stays the query input/output key for record type.
- Read-only explain must not increment ACL/RRL/SQL/XDP counters, write caches, promote SQL LRU entries, or read the XDP map.
- `resolve = true` reuses the admin resolution path: bypass ACL/RRL, use the view selected from `client_ip`, allow normal cache/XDP writes.
- Keep `cargo test --workspace`, `cargo clippy --all-features --all-targets -- -D warnings`, and `cargo fmt --all -- --check` green after each task.
- Update the affected contract and docs whenever a guarantee changes.

---

### Task 1: Plugin Explain Routing Seam

**Files:**
- Create: `crates/doggy-dns-plugin/src/explain.rs`
- Modify: `crates/doggy-dns-plugin/src/lib.rs` (add `pub mod explain;`)
- Modify: `crates/doggy-dns-plugin/src/authority.rs` (trait method + `ZoneAuthority` impl)
- Modify: `crates/doggy-dns-plugin/src/zone_scope.rs` (scope forwarding)
- Modify: `crates/doggy-dns-plugin/src/authority_chain.rs` (`AuthorityChain::explain`)
- Modify: `crates/doggy-dns-nacos/src/authority.rs` (Nacos routing info)
- Test: `crates/doggy-dns-plugin/tests/explain_route_test.rs`

**Interfaces:**
- Produces:
  - `doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain, CacheExplain, ResultExplain}`
  - `AuthorityHandler::explain(&self, name: &LowerName, record_type: RecordType, view: u32) -> Option<AuthorityExplain>` where `None` means this entry skips `name`.
  - `AuthorityChain::explain(&self, name: &LowerName, record_type: RecordType, view: u32) -> Option<(Arc<str>, AuthorityExplain)>`

- [ ] **Step 1: Write the failing test**

```rust
// crates/doggy-dns-plugin/tests/explain_route_test.rs
#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::zone_scope::{ZoneScopedAuthority, ZoneSet};
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::str::FromStr;
use std::sync::Arc;

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

struct Fixed(Option<AuthorityExplain>);

#[async_trait]
impl AuthorityHandler for Fixed {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        true
    }

    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        self.0.clone()
    }
}

#[tokio::test]
async fn chain_returns_first_matching_explain() {
    let first = Arc::new(Fixed(None)) as Arc<dyn AuthorityHandler>;
    let matched = AuthorityExplain {
        matched_zone: Some(lower("example.com.")),
        authoritative: Some(true),
        detail: ExplainDetail::Unsupported,
        reason: Some("plugin_not_inspectable"),
    };
    let second = Arc::new(Fixed(Some(matched.clone()))) as Arc<dyn AuthorityHandler>;
    let chain = AuthorityChain::new(vec![
        ("first[0]".into(), first),
        ("second[1]".into(), second),
    ]);

    let (label, explain) = chain
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("second entry explains");

    assert_eq!(&*label, "second[1]");
    assert_eq!(explain, matched);
}

#[tokio::test]
async fn zone_scope_filters_and_fills_matched_zone() {
    let inner = Arc::new(Fixed(Some(AuthorityExplain {
        matched_zone: None,
        authoritative: Some(true),
        detail: ExplainDetail::Unsupported,
        reason: Some("plugin_not_inspectable"),
    }))) as Arc<dyn AuthorityHandler>;
    let scoped = ZoneScopedAuthority::new(
        inner,
        ZoneSet::new(vec![lower("example.com."), lower("sub.example.com.")]),
    );

    assert!(
        scoped
            .explain(&lower("other.test."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );
    let explain = scoped
        .explain(&lower("www.sub.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("matched by scope");
    assert_eq!(explain.matched_zone, Some(lower("sub.example.com.")));
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p doggy-dns-plugin --test explain_route_test`
Expected: FAIL to compile — missing `doggy_dns_plugin::explain` and `AuthorityHandler::explain`.

- [ ] **Step 3: Implement the plugin seam**

```rust
// crates/doggy-dns-plugin/src/explain.rs
use hickory_proto::rr::LowerName;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityExplain {
    pub matched_zone: Option<LowerName>,
    pub authoritative: Option<bool>,
    pub detail: ExplainDetail,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainDetail {
    Unsupported,
    Sql(SqlExplain),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlExplain {
    pub mode: Option<&'static str>,
    pub cache: Option<CacheExplain>,
    pub soa_serial: Option<u32>,
    pub result: Option<ResultExplain>,
}

impl SqlExplain {
    pub fn empty() -> Self {
        Self {
            mode: None,
            cache: None,
            soa_serial: None,
            result: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheExplain {
    pub state: &'static str,
    pub remaining_ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultExplain {
    pub status: String,
    pub aa: bool,
    pub ra: bool,
}

impl AuthorityExplain {
    pub fn unsupported(authoritative: Option<bool>) -> Self {
        Self {
            matched_zone: None,
            authoritative,
            detail: ExplainDetail::Unsupported,
            reason: Some("plugin_not_inspectable"),
        }
    }
}
```

In `crates/doggy-dns-plugin/src/lib.rs` add:

```rust
pub mod explain;
```

In `authority.rs`, import `crate::explain::AuthorityExplain`, add the default method to `AuthorityHandler`:

```rust
    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        None
    }
```

and override it on `ZoneAuthority`:

```rust
    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        Some(AuthorityExplain::unsupported(Some(self.is_authoritative())))
    }
```

In `zone_scope.rs`, add `use crate::explain::AuthorityExplain;` and override:

```rust
    async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.zones.contains(name) {
            return None;
        }
        let mut explain = self
            .inner
            .explain(name, record_type, view)
            .await
            .unwrap_or_else(|| AuthorityExplain::unsupported(Some(self.inner.is_authoritative())));
        if explain.matched_zone.is_none() {
            explain.matched_zone = self.zones.longest_match(name).cloned();
        }
        Some(explain)
    }
```

In `authority_chain.rs`, add:

```rust
    /// Read-only routing explain for the first chain entry that claims `name`.
    pub async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<(Arc<str>, crate::explain::AuthorityExplain)> {
        for entry in &self.handlers {
            if let Some(explain) = entry.handler.explain(name, record_type, view).await {
                return Some((Arc::clone(&entry.name), explain));
            }
        }
        None
    }
```

In `crates/doggy-dns-nacos/src/authority.rs`, import `doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail}` and add to the `AuthorityHandler` impl:

```rust
    async fn explain(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        let origin = self.zones.longest_match(name)?;
        Some(AuthorityExplain {
            matched_zone: Some(origin.clone()),
            authoritative: Some(self.authoritative),
            detail: ExplainDetail::Unsupported,
            reason: Some("plugin_not_inspectable"),
        })
    }
```

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p doggy-dns-plugin --test explain_route_test && cargo check -p doggy-dns-nacos`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/doggy-dns-plugin/src/explain.rs crates/doggy-dns-plugin/src/lib.rs crates/doggy-dns-plugin/src/authority.rs crates/doggy-dns-plugin/src/zone_scope.rs crates/doggy-dns-plugin/src/authority_chain.rs crates/doggy-dns-plugin/tests/explain_route_test.rs crates/doggy-dns-nacos/src/authority.rs
git commit -m "feat(plugin): add read-only authority explain seam"
```

---

### Task 2: Core Read-Only Explain (View, ACL, Chain, XDP Flag)

**Files:**
- Modify: `crates/doggy-dns-core/src/security/acl.rs` (non-counting `peek`)
- Create: `crates/doggy-dns-core/src/handler/explain.rs`
- Modify: `crates/doggy-dns-core/src/handler/mod.rs` (`mod explain;` + exports)
- Test: `crates/doggy-dns-core/tests/explain_route_test.rs`

**Interfaces:**
- Consumes: `AuthorityHandler::explain`, `AuthorityChain::explain`, `AuthorityExplain` from Task 1.
- Produces:
  - `Acl::peek(&self, ip: IpAddr) -> AclDecision` (read-only)
  - `DoggyDnsHandler::explain_route(&self, name: &LowerName, record_type: RecordType, client_ip: IpAddr) -> ExplainOutcome`
  - Core types exported from `doggy_dns_core::handler`: `ExplainOutcome`, `ExplainQuery`, `ExplainAcl`, `ExplainRoute`, `ExplainRouteDetail`, `ExplainSql`, `ExplainCache`, `ExplainResult`, `ExplainResolution`.

- [ ] **Step 1: Write the failing test**

```rust
// crates/doggy-dns-core/tests/explain_route_test.rs
#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_core::config::acl::{AclAction, AclConfig, AclDefault};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, ExplainRouteDetail};
use doggy_dns_core::security::Acl;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::explain::{
    AuthorityExplain, CacheExplain, ExplainDetail, ResultExplain, SqlExplain,
};
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::{LowerName, Name, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

struct FakeSql {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AuthorityHandler for FakeSql {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        true
    }

    async fn explain(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Some(AuthorityExplain {
            matched_zone: Some(lower("example.com.")),
            authoritative: Some(true),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("lazy"),
                cache: Some(CacheExplain {
                    state: "hit",
                    remaining_ttl_secs: Some(25),
                }),
                soa_serial: Some(2026121801),
                result: Some(ResultExplain {
                    status: "NOERROR".into(),
                    aa: true,
                    ra: false,
                }),
            }),
            reason: None,
        })
    }
}

struct SkipAuthority;

#[async_trait]
impl AuthorityHandler for SkipAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

fn handler(plugins: Vec<(String, Arc<dyn AuthorityHandler>)>, acl: AclConfig) -> DoggyDnsHandler {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "internal".into(),
            match_clients: vec!["10.0.0.0/8".into()],
        }])
        .expect("views compile"),
    );
    let acl = Acl::new(acl).expect("acl compiles");
    DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(plugins)),
        true,
        acl,
        AnswerRotation::new(false),
    )
    .with_views(views)
}

#[tokio::test]
async fn explain_route_reports_view_acl_sql_route_and_xdp_flag() {
    let calls = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(FakeSql {
        calls: Arc::clone(&calls),
    }) as Arc<dyn AuthorityHandler>;
    let handler = handler(vec![("sql[0]".into(), authority)], AclConfig::default());
    let ip: IpAddr = "10.0.1.20".parse().expect("ip");

    let outcome = handler
        .explain_route(&lower("api.example.com."), RecordType::A, ip)
        .await;

    assert_eq!(outcome.view, "internal");
    assert_eq!(outcome.acl.decision, "allow");
    assert!(outcome.acl.action.is_none());
    assert!(outcome.xdp_enabled);
    assert!(outcome.resolution.is_none());
    assert!(outcome.reason.is_none());
    let route = outcome.route.expect("sql route");
    assert_eq!(route.plugin, "sql[0]");
    assert_eq!(route.kind, "sql");
    assert_eq!(route.matched_zone.as_deref(), Some("example.com."));
    match route.detail {
        ExplainRouteDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.cache.expect("cache").remaining_ttl_secs, Some(25));
            assert_eq!(sql.soa_serial, Some(2026121801));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainRouteDetail::Unsupported => panic!("expected sql detail"),
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn acl_denial_short_circuits_without_counting_or_explaining_chain() {
    let calls = Arc::new(AtomicUsize::new(0));
    let authority = Arc::new(FakeSql {
        calls: Arc::clone(&calls),
    }) as Arc<dyn AuthorityHandler>;
    let acl = AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec!["10.0.0.0/8".into()],
        deny: vec![],
        action: AclAction::Refuse,
    };
    let views = Arc::new(ViewCatalog::empty());
    let acl_runtime = Acl::new(acl).expect("acl compiles");
    let handler = DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(vec![("sql[0]".into(), authority)])),
        false,
        Arc::clone(&acl_runtime),
        AnswerRotation::new(false),
    )
    .with_views(views);
    let ip: IpAddr = "203.0.113.9".parse().expect("ip");

    let outcome = handler
        .explain_route(&lower("api.example.com."), RecordType::A, ip)
        .await;

    assert_eq!(outcome.view, "default");
    assert_eq!(outcome.acl.decision, "deny");
    assert_eq!(outcome.acl.action, Some("refuse"));
    assert!(outcome.route.is_none());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let status = acl_runtime.status();
    assert_eq!(status.denied, 0);
    assert_eq!(status.dropped, 0);
}

#[tokio::test]
async fn no_matching_entry_returns_reason() {
    let handler = handler(
        vec![("native[0]".into(), Arc::new(SkipAuthority))],
        AclConfig::default(),
    );
    let outcome = handler
        .explain_route(
            &lower("api.example.com."),
            RecordType::A,
            "10.0.1.20".parse().expect("ip"),
        )
        .await;
    assert!(outcome.route.is_none());
    assert_eq!(outcome.reason, Some("no_matching_plugin"));
    assert_eq!(DEFAULT_VIEW_ID, 0);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p doggy-dns-core --test explain_route_test`
Expected: FAIL to compile — missing `Acl::peek`, `DoggyDnsHandler::explain_route`, and explain exports.

- [ ] **Step 3: Implement core read-only explain**

Add to `crates/doggy-dns-core/src/security/acl.rs` inside `impl Acl` (next to `check`):

```rust
    /// Decide one client without recording a denial. Diagnostics only: the
    /// query path must keep using `check` so ACL counters stay truthful.
    pub fn peek(&self, ip: IpAddr) -> AclDecision {
        if !self.enabled.load(Ordering::Acquire) {
            return AclDecision::Allow;
        }
        self.effective.load().compiled.decide(ip)
    }
```

Create `crates/doggy-dns-core/src/handler/explain.rs`:

```rust
//! Read-only query explanation: view, ACL, first matching chain entry and its
//! SQL detail without touching counters, caches or middleware.

use super::DoggyDnsHandler;
use doggy_dns_basic::acl::{AclDecision, normalize_ip};
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail};
use hickory_proto::rr::{LowerName, RecordType};
use std::net::IpAddr;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainQuery {
    pub name: LowerName,
    pub record_type: RecordType,
    pub client_ip: IpAddr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainOutcome {
    pub query: ExplainQuery,
    pub view: String,
    pub acl: ExplainAcl,
    pub xdp_enabled: bool,
    pub route: Option<ExplainRoute>,
    pub resolution: Option<ExplainResolution>,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainAcl {
    pub decision: &'static str,
    pub action: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainRoute {
    pub plugin: String,
    pub kind: &'static str,
    pub matched_zone: Option<String>,
    pub authoritative: Option<bool>,
    pub detail: ExplainRouteDetail,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainRouteDetail {
    Sql(ExplainSql),
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainSql {
    pub mode: Option<&'static str>,
    pub cache: Option<ExplainCache>,
    pub soa_serial: Option<u32>,
    pub result: Option<ExplainResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplainCache {
    pub state: &'static str,
    pub remaining_ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainResult {
    pub status: String,
    pub aa: bool,
    pub ra: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainResolution {
    pub status: String,
    pub aa: bool,
    pub ra: bool,
    pub answered_by: Option<String>,
    pub answers: u16,
}

fn plugin_kind(label: &str) -> &'static str {
    match label.split('[').next().unwrap_or("") {
        "sql" => "sql",
        "native" => "native",
        "forward" => "forward",
        "recursive" => "recursive",
        "nacos" => "nacos",
        _ => "unknown",
    }
}

fn route_from(plugin: Arc<str>, explain: AuthorityExplain) -> ExplainRoute {
    let detail = match explain.detail {
        ExplainDetail::Sql(sql) => {
            let detail = ExplainRouteDetail::Sql(ExplainSql {
                mode: sql.mode,
                cache: sql.cache.map(|cache| ExplainCache {
                    state: cache.state,
                    remaining_ttl_secs: cache.remaining_ttl_secs,
                }),
                soa_serial: sql.soa_serial,
                result: sql.result.map(|result| ExplainResult {
                    status: result.status,
                    aa: result.aa,
                    ra: result.ra,
                }),
            });
            (detail, None)
        }
        ExplainDetail::Unsupported => (
            ExplainRouteDetail::Unsupported,
            Some("plugin_not_inspectable"),
        ),
    };
    ExplainRoute {
        kind: plugin_kind(&plugin),
        plugin: plugin.to_string(),
        matched_zone: explain.matched_zone.map(|zone| zone.to_ascii()),
        authoritative: explain.authoritative,
        detail: detail.0,
        reason: explain.reason.or(detail.1),
    }
}

impl DoggyDnsHandler {
    /// Read-only diagnosis of one hypothetical IN/QUERY: selects the view from
    /// `client_ip`, evaluates ACL with `Acl::peek`, and asks the chain for the
    /// first entry that claims `name`.
    pub async fn explain_route(
        &self,
        name: &LowerName,
        record_type: RecordType,
        client_ip: IpAddr,
    ) -> ExplainOutcome {
        let client_ip = normalize_ip(client_ip);
        let view_id = self.views.select(client_ip);
        let view = self.views.name(view_id).to_string();
        let query = ExplainQuery {
            name: name.clone(),
            record_type,
            client_ip,
        };
        let decision = self.acl.peek(client_ip);
        let acl = match decision {
            AclDecision::Allow => ExplainAcl {
                decision: "allow",
                action: None,
            },
            AclDecision::Refuse => ExplainAcl {
                decision: "deny",
                action: Some("refuse"),
            },
            AclDecision::Drop => ExplainAcl {
                decision: "deny",
                action: Some("drop"),
            },
        };
        if decision != AclDecision::Allow {
            return ExplainOutcome {
                query,
                view,
                acl,
                xdp_enabled: self.xdp_enabled,
                route: None,
                resolution: None,
                reason: None,
            };
        }
        let (route, reason) = match self.authority_chain.explain(name, record_type, view_id).await {
            Some((plugin, explain)) => (Some(route_from(plugin, explain)), None),
            None => (None, Some("no_matching_plugin")),
        };
        ExplainOutcome {
            query,
            view,
            acl,
            xdp_enabled: self.xdp_enabled,
            route,
            resolution: None,
            reason,
        }
    }
}
```

In `crates/doggy-dns-core/src/handler/mod.rs`, add next to the other submodules/exports:

```rust
mod explain;
pub use explain::{
    ExplainAcl, ExplainCache, ExplainOutcome, ExplainQuery, ExplainResolution, ExplainResult,
    ExplainRoute, ExplainRouteDetail, ExplainSql,
};
```

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p doggy-dns-core --test explain_route_test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/doggy-dns-core/src/security/acl.rs crates/doggy-dns-core/src/handler/explain.rs crates/doggy-dns-core/src/handler/mod.rs crates/doggy-dns-core/tests/explain_route_test.rs
git commit -m "feat(core): add read-only explain_route"
```

---

### Task 3: SQL Read-Only Explain Probes (Lazy and Snapshot)

**Files:**
- Create: `crates/doggy-dns-sql/src/explain.rs`
- Modify: `crates/doggy-dns-sql/src/lib.rs` (`mod explain;`)
- Modify: `crates/doggy-dns-sql/src/lazy/cache.rs` (`peek_question`)
- Create: `crates/doggy-dns-sql/src/lazy/handler/explain.rs`
- Modify: `crates/doggy-dns-sql/src/lazy/handler/mod.rs` (`mod explain;`)
- Modify: `crates/doggy-dns-sql/src/snapshot.rs` (`SnapshotZoneHandler::explain`)
- Modify: `crates/doggy-dns-sql/src/authority/mod.rs` (`Inner::explain_route`)
- Modify: `crates/doggy-dns-sql/src/authority/wrapper.rs` (`SqlAuthority::explain`)
- Test: `crates/doggy-dns-sql/tests/lazy_zone_test.rs`
- Test: `crates/doggy-dns-sql/tests/sql_authority_test.rs`

**Interfaces:**
- Consumes: `AuthorityExplain`, `ExplainDetail`, `SqlExplain`, `CacheExplain`, `ResultExplain` from Task 1.
- Produces: `AuthorityHandler::explain` for `SqlAuthority`; read-only `LazyZoneHandler::explain` and `SnapshotZoneHandler::explain`.

- [ ] **Step 1: Write the failing tests**

Add to `crates/doggy-dns-sql/tests/lazy_zone_test.rs` (add imports `use doggy_dns_plugin::explain::ExplainDetail;`):

```rust
#[tokio::test]
async fn explain_miss_is_read_only() {
    let source = FakeSource::new(7, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let before = handler.stats();

    let explain = handler
        .explain(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert_eq!(explain.reason, Some("cache_miss"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(7));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn explain_hit_reports_result_without_counting_or_promoting_lru() {
    let mut config = LazyZoneConfig::default();
    config.cache_size = 2;
    let source = FakeSource::new(3, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 3, &[]),
        config,
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "a.example.com.", RecordType::A).await;
    let _ = lookup(&handler, "b.example.com.", RecordType::A).await;
    let before = handler.stats();

    let explain = handler
        .explain(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            assert_eq!(sql.soa_serial, Some(3));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(source.lookups(), 2);

    // A non-promoting peek leaves `a` as the LRU entry, so inserting `c`
    // evicts `a`; a promoting `get` would have evicted `b` instead.
    let _ = lookup(&handler, "c.example.com.", RecordType::A).await;
    let again = handler
        .explain(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match again.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "miss"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_overlay_negative_reports_skip_reason() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "www.example.com.", RecordType::AAAA).await;

    let explain = handler
        .explain(&name("www.example.com."), RecordType::AAAA, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match explain.detail {
        ExplainDetail::Sql(sql) => assert!(sql.result.is_none()),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    assert_eq!(explain.reason, Some("overlay_negative_skip"));
}
```

Add to `crates/doggy-dns-sql/tests/sql_authority_test.rs` (add `use doggy_dns_plugin::explain::ExplainDetail;`):

```rust
#[tokio::test]
async fn explain_lazy_zone_reports_miss_then_hit_without_counters() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 41).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert!(
        authority
            .explain(&lower("other.test."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );

    let miss = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert_eq!(miss.reason, Some("cache_miss"));
    match miss.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(41));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(stats) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(stats.misses, 0);
    assert_eq!(stats.hits, 0);

    let _ = query(&authority, "www.example.com.", RecordType::A).await;
    let ZoneStats::Lazy(before) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    let hit = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(hit.reason.is_none());
    match hit.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(after) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
}

#[tokio::test]
async fn explain_snapshot_zone_does_not_count_lookups() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 42).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 2),
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    let ZoneStats::Snapshot(before) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("snapshot"));
            assert!(sql.cache.is_none());
            assert_eq!(sql.soa_serial, Some(42));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Snapshot(after) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    assert_eq!(before.lookups, after.lookups);
    assert_eq!(before.lookup_failures, after.lookup_failures);
}

#[tokio::test]
async fn explain_tombstoned_zone_reports_reason() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    sqlx::query("DELETE FROM zones WHERE name = 'example.com.'")
        .execute(&mut conn)
        .await
        .expect("delete zone row");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh metadata");

    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("tombstone retains the origin");
    assert_eq!(explain.reason, Some("zone_tombstoned"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p doggy-dns-sql --test lazy_zone_test explain_ && cargo test -p doggy-dns-sql --test sql_authority_test explain_`
Expected: FAIL to compile — missing lazy/snapshot explain methods and `SqlAuthority` explain impl.

- [ ] **Step 3: Implement SQL explain**

Create `crates/doggy-dns-sql/src/explain.rs`:

```rust
//! Classification shared by lazy and snapshot read-only explain probes.

use doggy_dns_plugin::explain::ResultExplain;
use doggy_dns_plugin::naming::response_code_name;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::op::ResponseCode;

fn status_for(code: ResponseCode, has_answers: bool) -> String {
    if code == ResponseCode::NoError && !has_answers {
        "NODATA".to_string()
    } else {
        response_code_name(code).into_owned()
    }
}

/// Map one SQL response to the explain result fields. An overlay negative is
/// not final (the chain skips it), so `result` stays `None` with a reason.
pub(crate) fn classify_response(
    response: &AuthorityResponse,
    authoritative: bool,
) -> (Option<ResultExplain>, Option<&'static str>) {
    match response {
        AuthorityResponse::Answer { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: authoritative,
                ra: !authoritative,
            }),
            None,
        ),
        AuthorityResponse::Negative { response_code, .. } => {
            if !authoritative {
                return (None, Some("overlay_negative_skip"));
            }
            (
                Some(ResultExplain {
                    status: status_for(*response_code, false),
                    aa: true,
                    ra: false,
                }),
                None,
            )
        }
        AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            ..
        } => {
            if !authoritative {
                return (None, Some("overlay_negative_skip"));
            }
            (
                Some(ResultExplain {
                    status: status_for(*response_code, !answers.is_empty()),
                    aa: true,
                    ra: false,
                }),
                None,
            )
        }
        AuthorityResponse::Referral { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: false,
                ra: false,
            }),
            None,
        ),
        AuthorityResponse::Overlay { .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: false,
                ra: true,
            }),
            None,
        ),
        AuthorityResponse::External(_) => (None, Some("lookup_error")),
    }
}
```

In `crates/doggy-dns-sql/src/lib.rs` add `mod explain;`.

In `crates/doggy-dns-sql/src/lazy/cache.rs` add next to `question`/`peek`:

```rust
    /// Non-promoting `question`: same slot fallback as `question`, but an
    /// LRU peek so diagnostics never change eviction order.
    pub(super) fn peek_question(&self, key: &CacheKey) -> Option<(Slot, CachedEntry)> {
        if let Some(entry) = self.peek(key) {
            return Some((key.slot, entry));
        }
        if !matches!(key.slot, Slot::Typed(_)) {
            return None;
        }
        let shared = CacheKey {
            owner: key.owner.clone(),
            slot: Slot::NxDomain,
        };
        self.peek(&shared).map(|entry| (Slot::NxDomain, entry))
    }
```

Create `crates/doggy-dns-sql/src/lazy/handler/explain.rs`:

```rust
//! Read-only explanation of a lazy zone lookup.

use super::super::cache::Slot;
use super::LazyZoneHandler;
use crate::explain::classify_response;
use doggy_dns_plugin::explain::{AuthorityExplain, CacheExplain, ExplainDetail, SqlExplain};
use hickory_proto::rr::{LowerName, RecordType};
use tokio::time::Instant;

impl LazyZoneHandler {
    pub(crate) fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.inner.origin.zone_of(name) {
            return None;
        }
        let (route, cut) = self.route(name, view);
        let authoritative = route.authoritative;
        let mut synthesized = None;
        let key = match &cut {
            Some(cut) if cut == name && record_type == RecordType::DS => {
                let state = self.inner.state.read().expect("state lock poisoned");
                if state.epoch != route.epoch {
                    return None;
                }
                synthesized = Some(self.apex_nodata(&state.metadata));
                route.key(name, Slot::Typed(record_type))
            }
            Some(cut) => route.question(cut, RecordType::NS),
            None => route.question(name, record_type),
        };
        let now = Instant::now();
        let (cache, result, reason) = {
            let cache = self.inner.cache.lock().expect("cache lock poisoned");
            if let Some((_slot, entry)) = cache.peek_question(&key) {
                if now < entry.expires_at {
                    let remaining = entry.expires_at.saturating_duration_since(now).as_secs();
                    let (result, reason) =
                        classify_response(&entry.value.to_response(), authoritative);
                    (
                        Some(CacheExplain {
                            state: "hit",
                            remaining_ttl_secs: Some(remaining),
                        }),
                        result,
                        reason,
                    )
                } else {
                    (
                        Some(CacheExplain {
                            state: "stale",
                            remaining_ttl_secs: None,
                        }),
                        None,
                        Some("cache_stale"),
                    )
                }
            } else if let Some(response) = &synthesized {
                let (result, reason) = classify_response(response, authoritative);
                (
                    Some(CacheExplain {
                        state: "miss",
                        remaining_ttl_secs: None,
                    }),
                    result,
                    reason,
                )
            } else {
                (
                    Some(CacheExplain {
                        state: "miss",
                        remaining_ttl_secs: None,
                    }),
                    None,
                    Some("cache_miss"),
                )
            }
        };
        Some(AuthorityExplain {
            matched_zone: Some(self.inner.origin.clone()),
            authoritative: Some(authoritative),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("lazy"),
                cache,
                soa_serial: Some(route.serial),
                result,
            }),
            reason,
        })
    }
}
```

In `crates/doggy-dns-sql/src/lazy/handler/mod.rs` add `mod explain;` beside `mod fetch; mod resolve;`.

In `crates/doggy-dns-sql/src/snapshot.rs`, import `use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};` and add inside `impl SnapshotZoneHandler`:

```rust
    pub(crate) async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        if !self.origin.zone_of(name) {
            return None;
        }
        let snapshot = self.current();
        let authoritative = snapshot.authoritative();
        let (result, reason) = match snapshot.answer(&self.config, view, name, record_type).await {
            Ok(response) => crate::explain::classify_response(&response, authoritative),
            Err(_) => (None, Some("lookup_error")),
        };
        Some(AuthorityExplain {
            matched_zone: Some(self.origin.clone()),
            authoritative: Some(authoritative),
            detail: ExplainDetail::Sql(SqlExplain {
                mode: Some("snapshot"),
                cache: None,
                soa_serial: Some(snapshot.serial()),
                result,
            }),
            reason,
        })
    }
```

In `crates/doggy-dns-sql/src/authority/mod.rs`, add to the non-read-layer `impl<DB: SqlBackend> Inner<DB>` block (near `unloaded_authoritative`):

```rust
    async fn explain_route(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<doggy_dns_plugin::explain::AuthorityExplain> {
        use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
        if !self.set_known.load(Ordering::Relaxed) {
            return Some(AuthorityExplain {
                matched_zone: None,
                authoritative: Some(self.default_authoritative),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some("zone_set_unknown"),
            });
        }
        let origin = self.owner(name)?;
        let Some(handler) = self.handler(&origin) else {
            let tombstoned = self
                .blocked
                .read()
                .expect("blocked zones lock")
                .contains(&origin);
            return Some(AuthorityExplain {
                matched_zone: Some(origin),
                authoritative: Some(self.unloaded_authoritative(&origin)),
                detail: ExplainDetail::Sql(SqlExplain::empty()),
                reason: Some(if tombstoned {
                    "zone_tombstoned"
                } else {
                    "zone_not_loaded"
                }),
            });
        };
        match handler.as_ref() {
            ZoneHandler::Lazy(lazy) => lazy.explain(name, record_type, view),
            ZoneHandler::Snapshot(snapshot) => {
                snapshot.explain(name, record_type, view).await
            }
        }
    }
```

In `crates/doggy-dns-sql/src/authority/wrapper.rs`, add `use doggy_dns_plugin::explain::AuthorityExplain;` and add to the `impl AuthorityHandler for SqlAuthority` block:

```rust
    async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        view: u32,
    ) -> Option<AuthorityExplain> {
        on_inner!(self, inner => inner.explain_route(name, record_type, view).await)
    }
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p doggy-dns-sql --test lazy_zone_test explain_ && cargo test -p doggy-dns-sql --test sql_authority_test explain_`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/doggy-dns-sql/src/explain.rs crates/doggy-dns-sql/src/lib.rs crates/doggy-dns-sql/src/lazy/cache.rs crates/doggy-dns-sql/src/lazy/handler/explain.rs crates/doggy-dns-sql/src/lazy/handler/mod.rs crates/doggy-dns-sql/src/snapshot.rs crates/doggy-dns-sql/src/authority/mod.rs crates/doggy-dns-sql/src/authority/wrapper.rs crates/doggy-dns-sql/tests/lazy_zone_test.rs crates/doggy-dns-sql/tests/sql_authority_test.rs
git commit -m "feat(sql): add read-only explain probes"
```

---

### Task 4: Core `resolve = true` Capture

**Files:**
- Modify: `crates/doggy-dns-core/src/handler/refresh.rs`
- Modify: `crates/doggy-dns-core/src/handler/mod.rs`
- Modify: `crates/doggy-dns-core/src/handler/explain.rs`
- Test: `crates/doggy-dns-core/tests/explain_route_test.rs`

**Interfaces:**
- Extends `Resolution` with `aa: bool`, `ra: bool`, `answered_by: Option<String>` (existing `flush_cache` callers read only `rcode`/`answers`).
- Produces: `DoggyDnsHandler::explain_query(&self, name: &LowerName, record_type: RecordType, client_ip: IpAddr, resolve: bool) -> ExplainOutcome`.

- [ ] **Step 1: Write the failing test**

Append to `crates/doggy-dns-core/tests/explain_route_test.rs` (also add imports `use doggy_dns_core::handler::ExplainOutcome` not needed, `use hickory_proto::rr::rdata::A;`, `use hickory_proto::rr::{RData, Record};`, `use std::net::Ipv4Addr;`):

```rust
struct AnsweringAuthority;

#[async_trait]
impl AuthorityHandler for AnsweringAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        let record = Record::from_rdata(
            Name::from(name.clone()),
            30,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 7))),
        );
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
            answers: vec![record].into(),
            additionals: Vec::new().into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn explain_query_resolve_bypasses_acl_and_captures_resolution() {
    let authority = Arc::new(AnsweringAuthority) as Arc<dyn AuthorityHandler>;
    let acl_runtime = Acl::new(AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: vec![],
        deny: vec![],
        action: AclAction::Refuse,
    })
    .expect("acl compiles");
    let handler = DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(AuthorityChain::new(vec![("native[0]".into(), authority)])),
        false,
        Arc::clone(&acl_runtime),
        AnswerRotation::new(false),
    )
    .with_views(Arc::new(ViewCatalog::empty()));

    let outcome = handler
        .explain_query(
            &lower("api.example.com."),
            RecordType::A,
            "10.0.1.20".parse().expect("ip"),
            true,
        )
        .await;

    assert_eq!(outcome.acl.decision, "deny");
    assert!(outcome.route.is_none());
    let resolution = outcome.resolution.expect("resolution captured");
    assert_eq!(resolution.status, "NOERROR");
    assert!(resolution.aa);
    assert!(!resolution.ra);
    assert_eq!(resolution.answered_by.as_deref(), Some("native[0]"));
    assert_eq!(resolution.answers, 1);
    assert_eq!(acl_runtime.status().denied, 0);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p doggy-dns-core --test explain_route_test explain_query_resolve`
Expected: FAIL to compile — `Resolution` lacks flags/`answered_by`, `explain_query` missing.

- [ ] **Step 3: Implement resolution capture**

In `crates/doggy-dns-core/src/handler/refresh.rs`:

1. Extend `Resolution`:

```rust
#[derive(Debug)]
pub struct Resolution {
    pub rcode: ResponseCode,
    pub answers: Vec<Record>,
    pub aa: bool,
    pub ra: bool,
    /// Chain label of the handler that answered, when one did.
    pub answered_by: Option<String>,
}
```

2. Update `failed_resolution` and `CapturingSink::send_response` to populate the new fields:

```rust
fn failed_resolution() -> Resolution {
    Resolution {
        rcode: ResponseCode::ServFail,
        answers: Vec::new(),
        aa: false,
        ra: false,
        answered_by: None,
    }
}
```

In `send_response`, after `let metadata = *response.metadata();` capture flags:

```rust
        let metadata = *response.metadata();
        let rcode = metadata.response_code;
        let aa = metadata.authoritative;
        let ra = metadata.recursion_available;
```

and construct both `Resolution` values with:

```rust
Resolution {
    rcode,
    answers: message.answers,
    aa,
    ra,
    answered_by: None,
}
```

and for the failed re-read/emit paths keep the metadata rcode/flags:

```rust
Resolution {
    rcode,
    answers: Vec::new(),
    aa,
    ra,
    answered_by: None,
}
```

(For the emit-error branch where `Header` is still built, use `rcode` and the captured flags rather than `failed_resolution()`.)

3. Add an observer beside `CapturingSink`:

```rust
/// Records which chain entry answered, so explain can report `answered_by`
/// without changing what `flush_cache refresh` reads.
pub(crate) struct ResolutionObserver {
    answered_by: Mutex<Option<Arc<str>>>,
}

impl ResolutionObserver {
    pub(crate) fn new() -> Self {
        Self {
            answered_by: Mutex::new(None),
        }
    }

    pub(crate) fn record(&self, name: Option<Arc<str>>) {
        *self.answered_by.lock().expect("resolution observer poisoned") = name;
    }

    fn take(&self) -> Option<String> {
        self.answered_by
            .lock()
            .expect("resolution observer poisoned")
            .take()
            .map(|name| name.to_string())
    }
}
```

Need `use std::sync::Mutex` already imported and `Arc` already imported in refresh.rs.

4. In `resolve_in_process`, create the observer and call the observed internal path, then merge:

```rust
    let observer = ResolutionObserver::new();
    let sink = CapturingSink::default();
    handler
        .handle_request_internal_observed(&request, sink.clone(), view, &observer)
        .await;
    let mut resolution = sink
        .0
        .lock()
        .expect("resolution sink poisoned")
        .take()
        .unwrap_or_else(failed_resolution);
    resolution.answered_by = observer.take();
    resolution
```

In `crates/doggy-dns-core/src/handler/mod.rs`:

- `refresh` module needs the observer visible to the parent: keep `mod refresh;` and in the `pub use refresh::{...}` list do not re-export the crate-private observer; `dispatch` can refer to `refresh::ResolutionObserver`.
- Change `dispatch` signature to add `observer: Option<&refresh::ResolutionObserver>` at the end.
- Update callers:
  - `handle_request`: `self.dispatch(request, response_handle, true, None, None).await`
  - `handle_request_internal`: `self.dispatch(request, response_handle, false, view_override, None).await`
- Add next to `handle_request_internal`:

```rust
    pub(crate) async fn handle_request_internal_observed<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: R,
        view_override: Option<u32>,
        observer: &refresh::ResolutionObserver,
    ) -> ResponseInfo {
        self.dispatch(request, response_handle, false, view_override, Some(observer))
            .await
    }
```

- After `let resolve_result = self.authority_chain.resolve(...).await;`, record the answering entry:

```rust
            if let Some(observer) = observer {
                observer.record(resolve_result.handler_name.clone());
            }
```

In `crates/doggy-dns-core/src/handler/explain.rs`, add imports and the active method:

```rust
use super::{resolve_in_process, DoggyDnsHandler};
use doggy_dns_plugin::naming::response_code_name;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::{LowerName, Name, RecordType};
```

(it already imports `DoggyDnsHandler`, `LowerName`, `RecordType`, `IpAddr`; merge imports as needed) and append:

```rust
impl DoggyDnsHandler {
    /// Explain a query; with `resolve = true`, also run the admin in-process
    /// resolution into `resolution` (bypasses ACL/RRL like `flush_cache refresh`).
    pub async fn explain_query(
        &self,
        name: &LowerName,
        record_type: RecordType,
        client_ip: IpAddr,
        resolve: bool,
    ) -> ExplainOutcome {
        let mut outcome = self.explain_route(name, record_type, client_ip).await;
        if !resolve {
            return outcome;
        }
        let view_id = self.views.select(outcome.query.client_ip);
        let qname = Name::from(name.clone());
        let resolution = resolve_in_process(self, &qname, record_type, Some(view_id)).await;
        let status = if resolution.rcode == ResponseCode::NoError && resolution.answers.is_empty() {
            "NODATA".to_string()
        } else {
            response_code_name(resolution.rcode).into_owned()
        };
        outcome.resolution = Some(ExplainResolution {
            status,
            aa: resolution.aa,
            ra: resolution.ra,
            answered_by: resolution.answered_by,
            answers: u16::try_from(resolution.answers.len()).unwrap_or(u16::MAX),
        });
        outcome
    }
}
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p doggy-dns-core --test explain_route_test && cargo test -p doggy-dns-core --test refresh_test`
Expected: PASS (existing `flush_cache` refresh result shape unchanged).

- [ ] **Step 5: Commit**

```bash
git add crates/doggy-dns-core/src/handler/refresh.rs crates/doggy-dns-core/src/handler/mod.rs crates/doggy-dns-core/src/handler/explain.rs crates/doggy-dns-core/tests/explain_route_test.rs
git commit -m "feat(core): support explain_query active resolution capture"
```

---

### Task 5: Control-Plane Tool Contract

**Files:**
- Create: `crates/doggy-dns-control/src/explain_control.rs`
- Modify: `crates/doggy-dns-control/src/lib.rs`
- Modify: `crates/doggy-dns-control/src/state.rs`
- Modify: `crates/doggy-dns-control/src/server.rs`
- Modify: `crates/doggy-dns-control/tests/common/mod.rs`
- Modify: `crates/doggy-dns-control/tests/tools_test.rs`
- Modify: `crates/doggy-dns-control/tests/http_contract_test.rs`
- Test: `crates/doggy-dns-control/tests/explain_tool_test.rs`

**Interfaces:**
- Produces:
  - `doggy_dns_control::explain_control::{ExplainAdmin, ExplainAdminError, ExplainRequest, ExplainOutcome, ...}` and `UnsupportedExplain`
  - MCP tool `explain_query`
  - `McpState::with_explain_control(self, Arc<dyn ExplainAdmin>) -> Self`

- [ ] **Step 1: Write the failing control tests**

In `crates/doggy-dns-control/tests/common/mod.rs` add imports and fixture:

```rust
use doggy_dns_control::explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome, SqlOutcome,
    XdpOutcome,
};

/// Records `explain_query` requests and returns a canned nested SQL result.
pub struct FakeExplain {
    pub calls: Mutex<Vec<ExplainRequest>>,
}

impl FakeExplain {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl ExplainAdmin for FakeExplain {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        self.calls.lock().unwrap().push(request.clone());
        if request.name == "bad" {
            return Err(ExplainAdminError::Invalid("invalid name `bad`".into()));
        }
        Ok(ExplainOutcome {
            query: QueryOutcome {
                name: "api.example.com.".into(),
                record_type: request.record_type,
                client_ip: request.client_ip,
            },
            view: "internal".into(),
            acl: AclOutcome {
                decision: "allow",
                action: None,
            },
            xdp: XdpOutcome { enabled: true },
            route: Some(RouteOutcome {
                plugin: "sql[0]".into(),
                kind: "sql",
                matched_zone: Some("example.com.".into()),
                authoritative: Some(true),
                detail: RouteDetailOutcome::Sql {
                    sql: SqlOutcome {
                        mode: Some("lazy"),
                        cache: Some(CacheOutcome {
                            state: "hit",
                            remaining_ttl_secs: Some(25),
                        }),
                        soa_serial: Some(2026121801),
                        result: Some(ResultOutcome {
                            status: "NOERROR".into(),
                            aa: 1,
                            ra: 0,
                        }),
                    },
                },
            }),
            resolution: request.resolve.then(|| ResolutionOutcome {
                status: "NOERROR".into(),
                aa: 1,
                ra: 0,
                answered_by: Some("sql[0]".into()),
                answers: 1,
            }),
            reason: None,
        })
    }
}
```

Create `crates/doggy-dns-control/tests/explain_tool_test.rs`:

```rust
#![allow(clippy::disallowed_methods)]

mod common;

use common::{FakeExplain, forward_plugins, test_live, test_state};
use doggy_dns_control::server::{DoggyMcpServer, ExplainQueryArgs};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ErrorCode;
use std::sync::Arc;

const CONFIG_TEXT: &str = "[server]\nlisten_addr = \"0.0.0.0\"\nport = 15353\n";

fn first_text_json(result: &rmcp::model::CallToolResult) -> serde_json::Value {
    let text = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.as_str())
        .expect("text content");
    serde_json::from_str(text).expect("valid json")
}

fn args(name: &str, resolve: bool) -> Parameters<ExplainQueryArgs> {
    Parameters(ExplainQueryArgs {
        name: name.into(),
        record_type: "A".into(),
        client_ip: "10.0.1.20".into(),
        resolve,
    })
}

#[tokio::test]
async fn explain_query_returns_nested_sql_shape_and_forwards_args() {
    let explain = FakeExplain::new();
    let state = test_state(forward_plugins(), CONFIG_TEXT).with_explain_control(explain.clone());
    let server = DoggyMcpServer::new(Arc::new(state), test_live());

    let json = first_text_json(
        &server
            .explain_query(args("api.example.com.", false))
            .await
            .expect("tool succeeds"),
    );

    assert_eq!(json["query"]["name"], "api.example.com.");
    assert_eq!(json["query"]["type"], "A");
    assert_eq!(json["query"]["client_ip"], "10.0.1.20");
    assert_eq!(json["view"], "internal");
    assert_eq!(json["acl"]["decision"], "allow");
    assert_eq!(json["xdp"]["enabled"], true);
    assert_eq!(json["route"]["plugin"], "sql[0]");
    assert_eq!(json["route"]["kind"], "sql");
    assert_eq!(json["route"]["sql"]["mode"], "lazy");
    assert_eq!(json["route"]["sql"]["cache"]["state"], "hit");
    assert_eq!(json["route"]["sql"]["cache"]["remaining_ttl_secs"], 25);
    assert_eq!(json["route"]["sql"]["soa_serial"], 2026121801);
    assert_eq!(json["route"]["sql"]["result"]["status"], "NOERROR");
    assert_eq!(json["route"]["sql"]["result"]["aa"], 1);
    assert_eq!(json["route"]["sql"]["result"]["ra"], 0);
    assert!(json["resolution"].is_null());

    let calls = explain.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "api.example.com.");
    assert!(!calls[0].resolve);
}

#[tokio::test]
async fn explain_query_resolve_populates_resolution() {
    let explain = FakeExplain::new();
    let state = test_state(forward_plugins(), CONFIG_TEXT).with_explain_control(explain);
    let server = DoggyMcpServer::new(Arc::new(state), test_live());

    let json = first_text_json(
        &server
            .explain_query(args("api.example.com.", true))
            .await
            .expect("tool succeeds"),
    );
    assert_eq!(json["resolution"]["status"], "NOERROR");
    assert_eq!(json["resolution"]["aa"], 1);
    assert_eq!(json["resolution"]["ra"], 0);
    assert_eq!(json["resolution"]["answered_by"], "sql[0]");
    assert_eq!(json["resolution"]["answers"], 1);
}

#[tokio::test]
async fn explain_query_maps_invalid_params() {
    let explain = FakeExplain::new();
    let state = test_state(forward_plugins(), CONFIG_TEXT).with_explain_control(explain);
    let server = DoggyMcpServer::new(Arc::new(state), test_live());

    let error = server
        .explain_query(args("bad", false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}
```

Update `crates/doggy-dns-control/tests/tools_test.rs`:
- `assert_eq!(tools.len(), 9);`
- add `assert!(names.contains(&"explain_query"));`
- extend `mutating` matches with `| "explain_query"`.

Update `crates/doggy-dns-control/tests/http_contract_test.rs` in the tools-list test:
- `assert_eq!(tools.len(), 9);`
- add `assert!(names.contains(&"explain_query"));`
- change the `mutating` matches pattern to
  `Some("explain_query" | "set_log_level" | "flush_cache" | "set_acl" | "set_rrl")`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p doggy-dns-control --test explain_tool_test`
Expected: FAIL to compile — missing `explain_control` module and `ExplainQueryArgs`.

- [ ] **Step 3: Implement the control-crate seam and tool**

Create `crates/doggy-dns-control/src/explain_control.rs`:

```rust
//! Read-only query diagnosis contract behind the MCP `explain_query` tool.

use async_trait::async_trait;
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct ExplainRequest {
    pub name: String,
    pub record_type: String,
    pub client_ip: String,
    pub resolve: bool,
}

#[derive(Debug)]
pub enum ExplainAdminError {
    Invalid(String),
    Internal(String),
}

#[derive(Debug, Serialize)]
pub struct ExplainOutcome {
    pub query: QueryOutcome,
    pub view: String,
    pub acl: AclOutcome,
    pub xdp: XdpOutcome,
    pub route: Option<RouteOutcome>,
    pub resolution: Option<ResolutionOutcome>,
    pub reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct QueryOutcome {
    pub name: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub client_ip: String,
}

#[derive(Debug, Serialize)]
pub struct AclOutcome {
    pub decision: &'static str,
    pub action: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct XdpOutcome {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct RouteOutcome {
    pub plugin: String,
    pub kind: &'static str,
    pub matched_zone: Option<String>,
    pub authoritative: Option<bool>,
    #[serde(flatten)]
    pub detail: RouteDetailOutcome,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum RouteDetailOutcome {
    Sql { sql: SqlOutcome },
    Native { native: UnsupportedOutcome },
    Forward { forward: UnsupportedOutcome },
    Recursive { recursive: UnsupportedOutcome },
    Nacos { nacos: UnsupportedOutcome },
}

#[derive(Debug, Serialize)]
pub struct SqlOutcome {
    pub mode: Option<&'static str>,
    pub cache: Option<CacheOutcome>,
    pub soa_serial: Option<u32>,
    pub result: Option<ResultOutcome>,
}

#[derive(Debug, Serialize)]
pub struct CacheOutcome {
    pub state: &'static str,
    pub remaining_ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ResultOutcome {
    pub status: String,
    pub aa: u8,
    pub ra: u8,
}

#[derive(Debug, Serialize)]
pub struct UnsupportedOutcome {
    pub cache_inspectable: bool,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ResolutionOutcome {
    pub status: String,
    pub aa: u8,
    pub ra: u8,
    pub answered_by: Option<String>,
    pub answers: u16,
}

#[async_trait]
pub trait ExplainAdmin: Send + Sync {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError>;
}

/// Default when no binary adapter is wired: a failed tool call rather than a
/// fabricated diagnosis.
pub struct UnsupportedExplain;

#[async_trait]
impl ExplainAdmin for UnsupportedExplain {
    async fn explain(&self, _request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        Err(ExplainAdminError::Internal(
            "explain_query is not configured on this node".to_string(),
        ))
    }
}
```

In `crates/doggy-dns-control/src/lib.rs` add `pub mod explain_control;` and export:

```rust
pub use explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome, SqlOutcome,
    UnsupportedExplain, UnsupportedOutcome, XdpOutcome,
};
```

In `crates/doggy-dns-control/src/state.rs`:
- import `crate::explain_control::{ExplainAdmin, UnsupportedExplain};`
- add field to `McpState`:

```rust
    pub explain_control: Arc<dyn ExplainAdmin>,
```

- initialize in `from_parts`:

```rust
            explain_control: Arc::new(UnsupportedExplain),
```

- add builder:

```rust
    pub fn with_explain_control(mut self, explain_control: Arc<dyn ExplainAdmin>) -> Self {
        self.explain_control = explain_control;
        self
    }
```

In `crates/doggy-dns-control/src/server.rs`:
- import `crate::explain_control::{ExplainAdminError, ExplainRequest};`
- add args struct in `mod args`:

```rust
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct ExplainQueryArgs {
        /// Query name, normalized to a canonical FQDN.
        pub name: String,
        /// Record type such as `A`, `AAAA` or `TXT`.
        #[serde(rename = "type")]
        pub record_type: String,
        /// Simulated client address used for view and ACL selection.
        pub client_ip: String,
        /// Perform a real admin resolution and populate `resolution`.
        #[serde(default)]
        pub resolve: bool,
    }
```

and `pub use args::{ExplainQueryArgs, FlushCacheArgs, FlushStrategy, LogLevelArgs, SetAclArgs, SetRrlArgs};`

- add the tool method inside the `#[tool_router] impl DoggyMcpServer`:

```rust
    #[tool(
        name = "explain_query",
        description = "Explain how a hypothetical DNS query is handled: view, ACL, first matching plugin/zone and SQL cache detail. Read-only by default; resolve=true performs a real admin resolution and may write caches.",
        annotations(
            title = "Explain DNS query handling",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn explain_query(
        &self,
        Parameters(args): Parameters<ExplainQueryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let request = ExplainRequest {
            name: args.name,
            record_type: args.record_type,
            client_ip: args.client_ip,
            resolve: args.resolve,
        };
        let outcome = self
            .state
            .explain_control
            .explain(request)
            .await
            .map_err(|error| match error {
                ExplainAdminError::Invalid(message) => ErrorData::invalid_params(message, None),
                ExplainAdminError::Internal(message) => ErrorData::internal_error(message, None),
            })?;
        json_text(&outcome)
    }
```

- [ ] **Step 4: Run control tests**

Run: `cargo test -p doggy-dns-control --test explain_tool_test --test tools_test`
Expected: PASS.

- [ ] **Step 5: Commit control seam**

```bash
git add crates/doggy-dns-control/src/explain_control.rs crates/doggy-dns-control/src/lib.rs crates/doggy-dns-control/src/state.rs crates/doggy-dns-control/src/server.rs crates/doggy-dns-control/tests/common/mod.rs crates/doggy-dns-control/tests/tools_test.rs crates/doggy-dns-control/tests/http_contract_test.rs crates/doggy-dns-control/tests/explain_tool_test.rs
git commit -m "feat(control): add explain_query MCP tool contract"
```

---

### Task 6: Binary Adapter and Control-Plane Wiring

**Files:**
- Create: `src/explain_admin.rs`
- Modify: `src/main.rs`
- Modify: `src/control_plane.rs`
- Test: unit tests in `src/explain_admin.rs`

**Interfaces:**
- Consumes: `DoggyDnsHandler::explain_query`, core `ExplainOutcome`/`ExplainRouteDetail`/`ExplainSql`, control `ExplainAdmin`/`ExplainOutcome` types.
- Produces: `explain_admin::build_explain_admin(Arc<DoggyDnsHandler>) -> Arc<dyn ExplainAdmin>`.

- [ ] **Step 1: Write the failing unit tests**

Create `src/explain_admin.rs` with tests first (the module will not compile until implementation is added):

```rust
#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;

    fn request(name: &str, record_type: &str, client_ip: &str) -> ExplainRequest {
        ExplainRequest {
            name: name.into(),
            record_type: record_type.into(),
            client_ip: client_ip.into(),
            resolve: false,
        }
    }

    #[test]
    fn parse_request_validates_and_normalizes() {
        assert!(matches!(
            parse_request(&request("", "A", "10.0.0.1")),
            Err(ExplainAdminError::Invalid(_))
        ));
        assert!(matches!(
            parse_request(&request("a.example.", "BOGUS", "10.0.0.1")),
            Err(ExplainAdminError::Invalid(_))
        ));
        assert!(matches!(
            parse_request(&request("a.example.", "AXFR", "10.0.0.1")),
            Err(ExplainAdminError::Invalid(_))
        ));
        assert!(matches!(
            parse_request(&request("a.example.", "A", "not-an-ip")),
            Err(ExplainAdminError::Invalid(_))
        ));

        let (name, record_type, ip) =
            parse_request(&request("api.example.com", "A", "::ffff:10.0.1.20"))
                .expect("valid request");
        assert!(name.is_fqdn());
        assert_eq!(record_type, RecordType::A);
        assert_eq!(ip, "::ffff:10.0.1.20".parse::<IpAddr>().unwrap());
    }
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --bin doggy-dns explain_admin::tests::parse_request_validates_and_normalizes`
Expected: FAIL to compile — missing `parse_request` and imports.

- [ ] **Step 3: Implement the adapter and wire it**

Add the implementation to `src/explain_admin.rs` above the tests:

```rust
//! Binary adapter over the DNS handler for the `explain_query` MCP tool.

use async_trait::async_trait;
use doggy_dns_control::explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome, SqlOutcome,
    UnsupportedOutcome, XdpOutcome,
};
use doggy_dns_core::handler::{
    DoggyDnsHandler, ExplainOutcome as CoreExplainOutcome, ExplainRouteDetail, ExplainSql,
};
use hickory_server::proto::rr::{LowerName, Name, RecordType};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

pub(crate) fn build_explain_admin(handler: Arc<DoggyDnsHandler>) -> Arc<dyn ExplainAdmin> {
    Arc::new(QueryExplainer { handler })
}

struct QueryExplainer {
    handler: Arc<DoggyDnsHandler>,
}

fn parse_request(
    request: &ExplainRequest,
) -> Result<(Name, RecordType, IpAddr), ExplainAdminError> {
    if request.name.is_empty() {
        return Err(ExplainAdminError::Invalid(
            "name must not be empty".to_string(),
        ));
    }
    let mut name = Name::from_str(&request.name).map_err(|error| {
        ExplainAdminError::Invalid(format!("invalid name `{}`: {error}", request.name))
    })?;
    name.set_fqdn(true);
    let record_type = RecordType::from_str(&request.record_type).map_err(|error| {
        ExplainAdminError::Invalid(format!(
            "invalid record type `{}`: {error}",
            request.record_type
        ))
    })?;
    if matches!(record_type, RecordType::AXFR | RecordType::IXFR) {
        return Err(ExplainAdminError::Invalid(format!(
            "record type `{}` is not supported by explain_query",
            request.record_type
        )));
    }
    let client_ip = request.client_ip.parse::<IpAddr>().map_err(|error| {
        ExplainAdminError::Invalid(format!("invalid client_ip `{}`: {error}", request.client_ip))
    })?;
    Ok((name, record_type, client_ip))
}

#[async_trait]
impl ExplainAdmin for QueryExplainer {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        let (name, record_type, client_ip) = parse_request(&request)?;
        let lower = LowerName::from(name);
        let outcome = if request.resolve {
            doggy_dns_sql::refresh_lookup(
                self.handler
                    .explain_query(&lower, record_type, client_ip, true),
            )
            .await
        } else {
            self.handler
                .explain_query(&lower, record_type, client_ip, false)
                .await
        };
        Ok(map_outcome(outcome))
    }
}

fn map_sql(sql: ExplainSql) -> SqlOutcome {
    SqlOutcome {
        mode: sql.mode,
        cache: sql.cache.map(|cache| CacheOutcome {
            state: cache.state,
            remaining_ttl_secs: cache.remaining_ttl_secs,
        }),
        soa_serial: sql.soa_serial,
        result: sql.result.map(|result| ResultOutcome {
            status: result.status,
            aa: u8::from(result.aa),
            ra: u8::from(result.ra),
        }),
    }
}

fn map_outcome(outcome: CoreExplainOutcome) -> ExplainOutcome {
    let route_reason = outcome
        .route
        .as_ref()
        .and_then(|route| route.reason)
        .filter(|reason| *reason != "plugin_not_inspectable");
    let route = outcome.route.map(|route| {
        let reason = route.reason;
        let detail = match route.detail {
            ExplainRouteDetail::Sql(sql) => RouteDetailOutcome::Sql { sql: map_sql(sql) },
            ExplainRouteDetail::Unsupported => {
                let unsupported = UnsupportedOutcome {
                    cache_inspectable: false,
                    reason: reason.unwrap_or("plugin_not_inspectable"),
                };
                match route.kind {
                    "native" => RouteDetailOutcome::Native { native: unsupported },
                    "forward" => RouteDetailOutcome::Forward { forward: unsupported },
                    "recursive" => RouteDetailOutcome::Recursive { recursive: unsupported },
                    "nacos" => RouteDetailOutcome::Nacos { nacos: unsupported },
                    _ => RouteDetailOutcome::Native { native: unsupported },
                }
            }
        };
        RouteOutcome {
            plugin: route.plugin,
            kind: route.kind,
            matched_zone: route.matched_zone,
            authoritative: route.authoritative,
            detail,
        }
    });
    ExplainOutcome {
        query: QueryOutcome {
            name: outcome.query.name.to_ascii(),
            record_type: outcome.query.record_type.to_string(),
            client_ip: outcome.query.client_ip.to_string(),
        },
        view: outcome.view,
        acl: AclOutcome {
            decision: outcome.acl.decision,
            action: outcome.acl.action,
        },
        xdp: XdpOutcome {
            enabled: outcome.xdp_enabled,
        },
        route,
        resolution: outcome.resolution.map(|resolution| ResolutionOutcome {
            status: resolution.status,
            aa: u8::from(resolution.aa),
            ra: u8::from(resolution.ra),
            answered_by: resolution.answered_by,
            answers: resolution.answers,
        }),
        reason: outcome.reason.or(route_reason),
    }
}
```

In `src/main.rs`:
- add `mod explain_admin;` next to `mod cache_admin;`.
- before `start_control_plane`, create the adapter and pass it:

```rust
    let explain_admin = explain_admin::build_explain_admin(handler.clone());
    tasks.mcp_handle = control_plane::start_control_plane(
        &config,
        config_content,
        live,
        telemetry.log_level(),
        cache_admin,
        explain_admin,
        control_plane::acl_admin(acl.clone()),
        control_plane::rrl_admin(rrl.clone()),
    );
```

In `src/control_plane.rs`:
- add `use doggy_dns_control::explain_control::ExplainAdmin;`
- change `start_control_plane` signature to include `explain_admin: Arc<dyn ExplainAdmin>,` after `cache_admin: Arc<dyn CacheAdmin>,`.
- attach it to the state:

```rust
    let state = Arc::new(
        doggy_dns_control::build_state(
            // ... existing arguments unchanged ...
        )
        .with_explain_control(explain_admin),
    );
```

(Due to the existing call shape, wrap the existing `doggy_dns_control::build_state(...)` call in `Arc::new(...with_explain_control(explain_admin))` rather than changing `build_state` itself; existing test constructors keep the default `UnsupportedExplain`.)

- [ ] **Step 4: Run tests and checks**

Run: `cargo test --bin doggy-dns explain_admin::tests && cargo test -p doggy-dns-control --test explain_tool_test`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/explain_admin.rs src/main.rs src/control_plane.rs
git commit -m "feat: wire explain_query through the MCP control plane"
```

---

### Task 7: Documentation, Contract Update, and Full Verification

**Files:**
- Modify: `crates/doggy-dns-control/README.md`
- Modify: `AGENTS.md`
- Modify: `docs/views.md`
- Modify: `docs/sql-zones.md`
- Modify: `docs/xdp.md`

- [ ] **Step 1: Update control-plane README**

In `crates/doggy-dns-control/README.md`:
1. In **Overview**, change “introspection tools plus four runtime controls” to “introspection tools, the `explain_query` diagnostic and four runtime controls”.
2. In **Tools**, after `get_runtime_status` (before `set_log_level`), add an `### explain_query` section with:
   - Input example `{"name":"api.example.com.","type":"A","client_ip":"10.0.1.20"}` and optional `"resolve": true`.
   - Nested output example exactly matching spec §5.2 (SQL lazy hit): top-level `query`, `view`, `acl`, `xdp`, `route` with `plugin`/`kind`/`matched_zone`/`authoritative`/`sql` containing `mode`/`cache`/`soa_serial`/`result` with `status`/`aa`/`ra`, plus `resolution: null`, `reason: null`.
   - State that `mode`/`cache`/`soa_serial`/`result` are SQL-only; other kinds emit `{kind: {cache_inspectable: false, reason: "plugin_not_inspectable"}}`.
   - State read-only guarantees (no ACL/RRL/SQL/XDP counters, no cache writes/LRU promotion, no upstream/DB access, XDP only reports `enabled`).
   - State ACL deny short-circuits `route` with `action: refuse|drop` and no counters; `resolve = true` bypasses ACL/RRL, resolves through the selected view via the admin path, may write plugin caches/XDP, and fills `resolution` (`status`, `aa`, `ra`, `answered_by`, `answers`).
   - List `reason` values: `no_matching_plugin`, `zone_not_loaded`, `zone_tombstoned`, `zone_set_unknown`, `cache_miss`, `cache_stale`, `overlay_negative_skip`, `lookup_error`, `plugin_not_inspectable`.
   - Note `AXFR`/`IXFR` and malformed name/type/IP/unknown fields return `invalid_params`.
3. In **Contract Stability**, add:
   - `explain_query` → `query.name`, `query.type`, `query.client_ip`, `view`,
     `acl.decision`, `acl.action`, `xdp.enabled`, `route.plugin`, `route.kind`,
     `route.matched_zone`, `route.authoritative`, `route.sql.mode`,
     `route.sql.cache.state`, `route.sql.cache.remaining_ttl_secs`,
     `route.sql.soa_serial`, `route.sql.result.status`, `route.sql.result.aa`,
     `route.sql.result.ra`, per-kind `route.<kind>.cache_inspectable`,
     `route.<kind>.reason`, `resolution.status`, `resolution.aa`,
     `resolution.ra`, `resolution.answered_by`, `resolution.answers`, `reason`
4. In **Mutating Surface**, add `explain_query` to the tools whose annotations set
   `readOnlyHint = false` because `resolve = true` may populate caches/XDP even
   though the default call is read-only; keep the count sentence consistent
   (“five tools declare `readOnlyHint = false`”).

- [ ] **Step 2: Update AGENTS.md behavior contract**

In `AGENTS.md`, under **Control and observability**, add a bullet:

```markdown
- `explain_query` selects the view from `client_ip`, evaluates ACL read-only and
  reports the first matching chain entry. Read-only mode touches no counters,
  caches, LRU order, database/upstream or XDP map and only details `sql` plugins
  (other kinds report `cache_inspectable = false`). `resolve = true` uses the
  admin resolution path (bypasses ACL/RRL, may write caches/XDP) and returns a
  separate `resolution`. Output is nested snake_case; see
  [control README](../../../crates/doggy-dns-control/README.md#explain_query).
```

- [ ] **Step 3: Add short cross-references**

- `docs/views.md`: in the XDP/selection section add one sentence: “`explain_query` selects the view from `client_ip` with the same catalog and reports it as `view`; it never reads the XDP view maps.”
- `docs/sql-zones.md`: add one sentence: “The MCP `explain_query` tool peeks the lazy cache without promoting LRU entries or changing counters and can read snapshot zones in memory without counting lookups.”
- `docs/xdp.md`: add one sentence: “`explain_query` reports only whether XDP is enabled (`xdp.enabled`), never the kernel cache contents or hit/miss state.”

- [ ] **Step 4: Run full verification**

Run:

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
```

Expected: all pass; fix any fixture or import drift before committing.

- [ ] **Step 5: Commit docs**

```bash
git add crates/doggy-dns-control/README.md AGENTS.md docs/views.md docs/sql-zones.md docs/xdp.md
git commit -m "docs: document explain_query contract and read-only guarantees"
```

---

## Self-Review Notes

- Spec §4/§5 input/output contract → Tasks 5/6 (types, serde, binary mapping).
- Spec §6.1 read-only view/ACL/chain/SQL guarantees → Tasks 2/3 plus non-mutating tests.
- Spec §6.2 `resolve = true` admin path → Tasks 4/6 (`refresh_lookup` wrapper in binary adapter).
- Spec §7/§8 architecture, errors and fallbacks → Tasks 1–6.
- Spec §9/§10 tests and doc/contract updates → Tasks 1–7.
- Naming check: plugin `AuthorityExplain`, core `ExplainOutcome`/`ExplainRouteDetail`/`ExplainResolution`, control `ExplainOutcome`/`RouteDetailOutcome`/`ExplainAdmin` are used consistently across tasks.


