# 运行时 ACL 与 MCP 控制实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 给 DNS 监听器加一层用户态 ACL，并在控制面用 `set_acl` 原子替换、`reset` 回到启动策略。

**Architecture:** `doggy-dns-basic` 负责配置、CIDR 解析和不可变编译策略；`doggy-dns-core` 用 `ArcSwap` 持运行时策略并在 handler 入口检查；`doggy-dns-control` 定义 `AclAdmin` trait 和 MCP 工具；binary 负责接线和适配。XDP 命中继续绕过 ACL。

**Tech stack:** Rust 2024、hickory-server 0.26、rmcp、ArcSwap、cargo test/clippy/fmt。

**Spec:** [docs/superpowers/specs/2026-12-06-acl-runtime-control-design.md](../specs/2026-12-06-acl-runtime-control-design.md)

## Global Constraints

- 产品代码禁止 `.unwrap()`；测试文件可在 crate 根使用 `#![allow(clippy::disallowed_methods)]`。
- 禁止 `std::time::Instant`、`std::thread::sleep`、`std::env::set_var`/`remove_var`。
- `doggy-dns-basic` 不新增第三方依赖；CIDR 解析用 `std`。
- 只有 `doggy-dns-core` 新增 `arc-swap` direct dependency；不引入 `RwLock` 方案。
- ACL 只约束用户态；XDP 命中绕过是接受的行为，不做 `[xdp]` × ACL 校验。
- 运行时策略不落盘；`reset` 回到启动策略；`get_config` 仍显示启动 TOML。
- ACL 关闭时热路径只做一次 relaxed `AtomicBool` load；不做每请求 allowed 计数。
- 新测试放在 `tests/`，不要写内联 `#[cfg(test)]` 模块。
- 每个任务结束前运行 `cargo fmt --all`，并提交一个独立 commit。

## File Structure

| 文件 | 责任 |
|------|------|
| `crates/doggy-dns-basic/src/acl.rs` | `AclConfig`、`Cidr`、`CompiledAcl`、`AclDecision`、编译与匹配 |
| `crates/doggy-dns-basic/src/lib.rs` | 新模块、re-export、`DoggyDnsConfig.acl` |
| `crates/doggy-dns-basic/src/validate.rs` | 启动时 `acl.compile()` 校验 |
| `crates/doggy-dns-core/src/security/mod.rs` | `security` 模块入口 |
| `crates/doggy-dns-core/src/security/acl.rs` | `Acl` 运行时、`ArcSwap`、计数器 |
| `crates/doggy-dns-core/src/handler/mod.rs` | 入口检查、`REFUSED`/drop、`ResponseClass::Refused` |
| `crates/doggy-dns-control/src/acl_control.rs` | `AclAdmin` trait、wire 类型 |
| `crates/doggy-dns-control/src/state.rs` | `McpState.acl_control` |
| `crates/doggy-dns-control/src/lib.rs` | `build_state` 参数 |
| `crates/doggy-dns-control/src/live.rs` | MCP 专属 `acl` 快照字段 |
| `crates/doggy-dns-control/src/server.rs` | `set_acl` 工具、`get_runtime_status` 接线 |
| `src/main.rs` | 构建 `Arc<Acl>`、传给 handler 和 control |
| `src/control_plane.rs` | `CoreAcl` 适配器、`start_control_plane` 参数 |

---

### Task 1: basic 的 ACL 类型、CIDR 与编译

**Files:**
- Create: `crates/doggy-dns-basic/src/acl.rs`
- Modify: `crates/doggy-dns-basic/src/lib.rs:8-42`
- Test: `crates/doggy-dns-basic/tests/acl_test.rs`

**Interfaces:**
- Produces:
  - `AclConfig { enabled: bool, default: AclDefault, allow: Vec<String>, deny: Vec<String>, action: AclAction }`
  - `AclDefault::{Allow, Deny}`、`AclAction::{Refuse, Drop}`
  - `AclDecision::{Allow, Refuse, Drop}`
  - `Cidr::parse(&str) -> Result<Cidr, String>`、`Cidr::contains(IpAddr) -> bool`
  - `AclConfig::compile() -> Result<CompiledAcl, String>`
  - `CompiledAcl::decide(IpAddr) -> AclDecision`

- [ ] **Step 1: 写失败测试**

Create `crates/doggy-dns-basic/tests/acl_test.rs`:

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDecision, AclDefault, Cidr};
use std::net::IpAddr;

fn ip(value: &str) -> IpAddr {
    value.parse().expect("valid test IP")
}

fn policy(default: AclDefault, allow: &[&str], deny: &[&str]) -> AclConfig {
    AclConfig {
        enabled: true,
        default,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: deny.iter().map(|s| s.to_string()).collect(),
        action: AclAction::Refuse,
    }
}

#[test]
fn defaults_are_disabled_and_deny() {
    let config = AclConfig::default();
    assert!(!config.enabled);
    assert_eq!(config.default, AclDefault::Deny);
    assert!(config.allow.is_empty());
    assert!(config.deny.is_empty());
    assert_eq!(config.action, AclAction::Refuse);
}

#[test]
fn cidr_accepts_v4_v6_and_bare_addresses() {
    let v4 = Cidr::parse("10.0.0.0/8").expect("valid v4 CIDR");
    assert!(v4.contains(ip("10.1.2.3")));
    assert!(!v4.contains(ip("11.1.2.3")));

    let v6 = Cidr::parse("2001:db8::/32").expect("valid v6 CIDR");
    assert!(v6.contains(ip("2001:db8::1")));
    assert!(!v6.contains(ip("2001:db9::1")));

    let bare = Cidr::parse("192.0.2.7").expect("bare IP is a host prefix");
    assert!(bare.contains(ip("192.0.2.7")));
    assert!(!bare.contains(ip("192.0.2.8")));
}

#[test]
fn deny_wins_then_allow_then_default() {
    let compiled = policy(
        AclDefault::Deny,
        &["10.0.0.0/8"],
        &["10.1.0.0/16"],
    )
    .compile()
    .expect("valid policy");

    assert_eq!(compiled.decide(ip("10.1.2.3")), AclDecision::Refuse);
    assert_eq!(compiled.decide(ip("10.2.3.4")), AclDecision::Allow);
    assert_eq!(compiled.decide(ip("192.0.2.1")), AclDecision::Refuse);

    let default_allow = policy(AclDefault::Allow, &[], &[]).compile().expect("valid policy");
    assert_eq!(default_allow.decide(ip("192.0.2.1")), AclDecision::Allow);
}

#[test]
fn drop_action_selects_drop() {
    let mut config = policy(AclDefault::Deny, &[], &["192.0.2.0/24"]);
    config.action = AclAction::Drop;
    let compiled = config.compile().expect("valid policy");
    assert_eq!(compiled.decide(ip("192.0.2.9")), AclDecision::Drop);
}

#[test]
fn ipv4_mapped_v6_matches_v4_rules() {
    let compiled = policy(AclDefault::Deny, &["10.0.0.0/8"], &[])
        .compile()
        .expect("valid policy");
    assert_eq!(
        compiled.decide(ip("::ffff:10.1.2.3")),
        AclDecision::Allow
    );
}

#[test]
fn disabled_policy_allows_everything() {
    let mut config = policy(AclDefault::Deny, &[], &["0.0.0.0/0"]);
    config.enabled = false;
    let compiled = config.compile().expect("valid policy");
    assert_eq!(compiled.decide(ip("203.0.113.9")), AclDecision::Allow);
}

#[test]
fn invalid_cidr_is_rejected() {
    let config = policy(AclDefault::Deny, &["not-an-address"], &[]);
    assert!(config.compile().is_err());

    let config = policy(AclDefault::Deny, &["10.0.0.1/33"], &[]);
    assert!(config.compile().is_err());
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-basic --test acl_test`

Expected: FAIL，`unresolved import doggy_dns_basic::acl` 或模块不存在。

- [ ] **Step 3: 实现 `acl.rs`**

Create `crates/doggy-dns-basic/src/acl.rs`:

```rust
//! Access-control policy: TOML form, parsed CIDRs and the immutable matcher.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct AclConfig {
    pub enabled: bool,
    pub default: AclDefault,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub action: AclAction,
}

impl Default for AclConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default: AclDefault::Deny,
            allow: Vec::new(),
            deny: Vec::new(),
            action: AclAction::Refuse,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AclDefault {
    Allow,
    #[default]
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AclAction {
    #[default]
    Refuse,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclDecision {
    Allow,
    Refuse,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        let (address, prefix) = match value.split_once('/') {
            Some((address, prefix)) => (address.trim(), Some(prefix.trim())),
            None => (value, None),
        };
        let ip: IpAddr = address
            .parse()
            .map_err(|_| format!("invalid ACL address: {value}"))?;
        let max = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix {
            Some(prefix) => prefix
                .parse::<u8>()
                .map_err(|_| format!("invalid ACL prefix: {value}"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!("ACL prefix out of range: {value}"));
        }
        Ok(Self {
            network: mask(ip, prefix),
            prefix,
        })
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, normalize(ip)) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                prefix_eq_v4(network, ip, self.prefix)
            }
            (IpAddr::V4(_), IpAddr::V6(_)) => false,
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                prefix_eq_v6(network, ip, self.prefix)
            }
            (IpAddr::V6(_), IpAddr::V4(_)) => false,
        }
    }
}

fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn mask(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => {
            let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
            IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
        }
        IpAddr::V6(v6) => {
            let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
            IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
        }
    }
}

fn prefix_eq_v4(network: Ipv4Addr, ip: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    u32::from(network) & mask == u32::from(ip) & mask
}

fn prefix_eq_v6(network: Ipv6Addr, ip: Ipv6Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    u128::from(network) & mask == u128::from(ip) & mask
}

#[derive(Debug, Clone)]
pub struct CompiledAcl {
    enabled: bool,
    default: AclDefault,
    allow: Vec<Cidr>,
    deny: Vec<Cidr>,
    action: AclAction,
}

impl AclConfig {
    pub fn compile(&self) -> Result<CompiledAcl, String> {
        let mut allow = self
            .allow
            .iter()
            .map(|value| Cidr::parse(value))
            .collect::<Result<Vec<_>, _>>()?;
        let mut deny = self
            .deny
            .iter()
            .map(|value| Cidr::parse(value))
            .collect::<Result<Vec<_>, _>>()?;
        allow.sort_by_key(|cidr| std::cmp::Reverse(cidr.prefix()));
        deny.sort_by_key(|cidr| std::cmp::Reverse(cidr.prefix()));
        Ok(CompiledAcl {
            enabled: self.enabled,
            default: self.default,
            allow,
            deny,
            action: self.action,
        })
    }
}

impl CompiledAcl {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn decide(&self, ip: IpAddr) -> AclDecision {
        if !self.enabled {
            return AclDecision::Allow;
        }
        if self.deny.iter().any(|cidr| cidr.contains(ip)) {
            return self.deny_decision();
        }
        if self.allow.iter().any(|cidr| cidr.contains(ip)) {
            return AclDecision::Allow;
        }
        match self.default {
            AclDefault::Allow => AclDecision::Allow,
            AclDefault::Deny => self.deny_decision(),
        }
    }

    fn deny_decision(&self) -> AclDecision {
        match self.action {
            AclAction::Refuse => AclDecision::Refuse,
            AclAction::Drop => AclDecision::Drop,
        }
    }
}
```

- [ ] **Step 4: 导出模块**

Modify `crates/doggy-dns-basic/src/lib.rs`:

```rust
pub mod acl;
```

并在现有 `pub use` 区域加：

```rust
pub use acl::{AclAction, AclConfig, AclDecision, AclDefault, Cidr, CompiledAcl};
```

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p doggy-dns-basic --test acl_test`

Expected: PASS，7 个测试通过。

- [ ] **Step 6: 格式化并提交**

```bash
cargo fmt --all
git add crates/doggy-dns-basic/src/acl.rs crates/doggy-dns-basic/src/lib.rs crates/doggy-dns-basic/tests/acl_test.rs
git commit -m "feat(acl): add ACL config, CIDR parsing and matcher"
```

---

### Task 2: `[acl]` 配置字段与启动校验

**Files:**
- Modify: `crates/doggy-dns-basic/src/lib.rs:44-59`
- Modify: `crates/doggy-dns-basic/src/validate.rs:54-66`
- Test: `crates/doggy-dns-basic/tests/acl_config_test.rs`

**Interfaces:**
- Consumes: `AclConfig::compile()` from Task 1.
- Produces: `DoggyDnsConfig.acl: AclConfig`; `validate_config` 拒绝非法 CIDR；XDP + ACL 不互斥。

- [ ] **Step 1: 写失败测试**

Create `crates/doggy-dns-basic/tests/acl_config_test.rs`:

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::validate_config;
use doggy_dns_basic::{AclAction, AclConfig, AclDefault, DoggyDnsConfig};

const SERVER: &str = r#"
[server]
listen_addr = "127.0.0.1"
port = 15353
"#;

#[test]
fn missing_acl_table_defaults_to_disabled() {
    let config: DoggyDnsConfig = toml::from_str(SERVER).expect("parse config");
    assert!(!config.acl.enabled);
    assert_eq!(config.acl.default, AclDefault::Deny);
    assert_eq!(config.acl.action, AclAction::Refuse);
    validate_config(&config).expect("default ACL validates");
}

#[test]
fn acl_table_parses_and_validates() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
default = "deny"
allow = ["10.0.0.0/8", "2001:db8::/32"]
deny = ["10.9.0.0/16"]
action = "drop"
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    assert!(config.acl.enabled);
    assert_eq!(config.acl.default, AclDefault::Deny);
    assert_eq!(config.acl.action, AclAction::Drop);
    assert_eq!(config.acl.allow.len(), 2);
    validate_config(&config).expect("valid ACL");
}

#[test]
fn invalid_cidr_fails_validation() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
allow = ["not-a-cidr"]
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    let error = validate_config(&config).expect_err("invalid CIDR must fail");
    assert!(error.to_string().contains("invalid ACL address"));
}

#[test]
fn xdp_and_acl_are_not_mutually_exclusive() {
    let raw = format!(
        r#"{SERVER}
[acl]
enabled = true
allow = ["127.0.0.0/8"]
[xdp]
enabled = true
"#
    );
    let config: DoggyDnsConfig = toml::from_str(&raw).expect("parse config");
    validate_config(&config).expect("XDP + ACL must be accepted");
}

#[test]
fn acl_config_default_matches_table_defaults() {
    let config = AclConfig::default();
    assert!(!config.enabled);
    assert_eq!(config.default, AclDefault::Deny);
    assert_eq!(config.action, AclAction::Refuse);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-basic --test acl_config_test`

Expected: FAIL，`DoggyDnsConfig` 没有 `acl` 字段。

- [ ] **Step 3: 加字段并校验**

Modify `crates/doggy-dns-basic/src/lib.rs`:

```rust
#[derive(Debug, Clone, Deserialize)]
pub struct DoggyDnsConfig {
    pub server: ServerConfig,
    #[serde(default)]
    pub acl: AclConfig,
    #[serde(default)]
    pub middleware: MiddlewareConfig,
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    #[serde(default)]
    pub remote_config: RemoteConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub xdp: XdpConfig,
    #[serde(default)]
    pub control: ControlConfig,
}
```

Modify `crates/doggy-dns-basic/src/validate.rs`，在 `validate_plugins` 之前加：

```rust
    config
        .acl
        .compile()
        .map_err(|error| anyhow::anyhow!("acl: {error}"))?;
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p doggy-dns-basic`

Expected: PASS，包括新的 `acl_config_test` 和已有配置测试。

- [ ] **Step 5: 格式化并提交**

```bash
cargo fmt --all
git add crates/doggy-dns-basic/src/lib.rs crates/doggy-dns-basic/src/validate.rs crates/doggy-dns-basic/tests/acl_config_test.rs
git commit -m "feat(acl): validate the acl table at startup"
```

---

### Task 3: core 的 `Acl` 运行时与 ArcSwap

**Files:**
- Modify: `Cargo.toml:91-108` (`[workspace.dependencies]`)
- Modify: `crates/doggy-dns-core/Cargo.toml:10-22`
- Modify: `crates/doggy-dns-core/src/lib.rs`
- Create: `crates/doggy-dns-core/src/security/mod.rs`
- Create: `crates/doggy-dns-core/src/security/acl.rs`
- Test: `crates/doggy-dns-core/tests/acl_runtime_test.rs`

**Interfaces:**
- Consumes: `AclConfig`, `AclDecision`, `CompiledAcl` from Task 1.
- Produces:
  - `Acl::new(AclConfig) -> Result<Arc<Acl>, String>`
  - `Acl::check(IpAddr) -> AclDecision`
  - `Acl::set(AclConfig) -> Result<AclConfig, String>`
  - `Acl::reset() -> AclConfig`
  - `Acl::status() -> AclStatus { config, denied, dropped }`

- [ ] **Step 1: 写失败测试**

Create `crates/doggy-dns-core/tests/acl_runtime_test.rs`:

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDecision, AclDefault};
use doggy_dns_core::security::Acl;
use std::net::IpAddr;

fn ip(value: &str) -> IpAddr {
    value.parse().expect("valid test IP")
}

fn policy(default: AclDefault, allow: &[&str], deny: &[&str]) -> AclConfig {
    AclConfig {
        enabled: true,
        default,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: deny.iter().map(|s| s.to_string()).collect(),
        action: AclAction::Refuse,
    }
}

#[test]
fn check_refuses_denied_client() {
    let acl = Acl::new(policy(AclDefault::Deny, &["10.0.0.0/8"], &[]))
        .expect("valid ACL");
    assert_eq!(acl.check(ip("10.1.2.3")), AclDecision::Allow);
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);
}

#[test]
fn check_drops_when_configured() {
    let mut config = policy(AclDefault::Deny, &[], &["192.0.2.0/24"]);
    config.action = AclAction::Drop;
    let acl = Acl::new(config).expect("valid ACL");
    assert_eq!(acl.check(ip("192.0.2.9")), AclDecision::Drop);
}

#[test]
fn set_replaces_and_reset_restores() {
    let startup = policy(AclDefault::Deny, &["10.0.0.0/8"], &[]);
    let acl = Acl::new(startup.clone()).expect("valid ACL");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);

    let replacement = policy(AclDefault::Allow, &[], &[]);
    acl.set(replacement).expect("valid replacement");
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Allow);
    assert_eq!(acl.status().config, policy(AclDefault::Allow, &[], &[]));

    acl.reset();
    assert_eq!(acl.check(ip("192.0.2.1")), AclDecision::Refuse);
    assert_eq!(acl.status().config, startup);
}

#[test]
fn counters_are_cumulative() {
    let acl = Acl::new(policy(AclDefault::Deny, &[], &[])).expect("valid ACL");
    acl.check(ip("192.0.2.1"));
    acl.check(ip("192.0.2.2"));
    let status = acl.status();
    assert_eq!(status.denied, 2);
    assert_eq!(status.dropped, 0);

    acl.reset();
    assert_eq!(acl.status().denied, 2, "reset must not clear counters");
}

#[test]
fn invalid_set_leaves_the_current_policy() {
    let acl = Acl::new(policy(AclDefault::Deny, &[], &[])).expect("valid ACL");
    let error = acl
        .set(policy(AclDefault::Deny, &["not-a-cidr"], &[]))
        .expect_err("invalid policy must fail");
    assert!(error.contains("invalid ACL address"));
    assert_eq!(acl.status().config, policy(AclDefault::Deny, &[], &[]));
}

#[test]
fn disabled_acl_allows_everything() {
    let mut config = policy(AclDefault::Deny, &[], &["0.0.0.0/0"]);
    config.enabled = false;
    let acl = Acl::new(config).expect("valid ACL");
    assert_eq!(acl.check(ip("203.0.113.9")), AclDecision::Allow);
    assert_eq!(acl.status().denied, 0);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-core --test acl_runtime_test`

Expected: FAIL，`doggy_dns_core::security` 不存在。

- [ ] **Step 3: 加依赖和模块**

Root `Cargo.toml` 的 `[workspace.dependencies]` 加：

```toml
arc-swap = "1"
```

`crates/doggy-dns-core/Cargo.toml` 的 `[dependencies]` 加：

```toml
arc-swap = { workspace = true }
```

`crates/doggy-dns-core/src/lib.rs` 加：

```rust
pub mod security;
```

Create `crates/doggy-dns-core/src/security/mod.rs`:

```rust
mod acl;

pub use acl::{Acl, AclStatus};
```

- [ ] **Step 4: 实现运行时**

Create `crates/doggy-dns-core/src/security/acl.rs`:

```rust
use arc_swap::ArcSwap;
use doggy_dns_basic::acl::{AclConfig, AclDecision, CompiledAcl};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

struct Effective {
    config: AclConfig,
    compiled: CompiledAcl,
}

pub struct Acl {
    startup: AclConfig,
    enabled: AtomicBool,
    effective: ArcSwap<Effective>,
    denied: AtomicU64,
    dropped: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct AclStatus {
    pub config: AclConfig,
    pub denied: u64,
    pub dropped: u64,
}

impl Acl {
    pub fn new(config: AclConfig) -> Result<Arc<Self>, String> {
        let compiled = config.compile()?;
        let enabled = config.enabled;
        Ok(Arc::new(Self {
            startup: config.clone(),
            enabled: AtomicBool::new(enabled),
            effective: ArcSwap::from_pointee(Effective { config, compiled }),
            denied: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }))
    }

    pub fn check(&self, ip: IpAddr) -> AclDecision {
        if !self.enabled.load(Ordering::Relaxed) {
            return AclDecision::Allow;
        }
        let effective = self.effective.load();
        let decision = effective.compiled.decide(ip);
        match decision {
            AclDecision::Allow => {}
            AclDecision::Refuse => {
                self.denied.fetch_add(1, Ordering::Relaxed);
            }
            AclDecision::Drop => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        decision
    }

    pub fn set(&self, config: AclConfig) -> Result<AclConfig, String> {
        let compiled = config.compile()?;
        let enabled = config.enabled;
        self.effective
            .store(Arc::new(Effective { config: config.clone(), compiled }));
        self.enabled.store(enabled, Ordering::Relaxed);
        Ok(config)
    }

    pub fn reset(&self) -> AclConfig {
        let compiled = self
            .startup
            .compile()
            .expect("startup ACL was validated");
        self.effective.store(Arc::new(Effective {
            config: self.startup.clone(),
            compiled,
        }));
        self.enabled
            .store(self.startup.enabled, Ordering::Relaxed);
        self.startup.clone()
    }

    pub fn status(&self) -> AclStatus {
        let effective = self.effective.load();
        AclStatus {
            config: effective.config.clone(),
            denied: self.denied.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}
```

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p doggy-dns-core --test acl_runtime_test`

Expected: PASS，6 个测试通过。

- [ ] **Step 6: 格式化并提交**

```bash
cargo fmt --all
git add Cargo.toml Cargo.lock crates/doggy-dns-core/Cargo.toml crates/doggy-dns-core/src/lib.rs crates/doggy-dns-core/src/security crates/doggy-dns-core/tests/acl_runtime_test.rs
git commit -m "feat(acl): add ArcSwap-backed runtime policy"
```

---

### Task 4: handler 入口检查、REFUSED 与 drop

**Files:**
- Modify: `crates/doggy-dns-core/src/handler/mod.rs:58-115`、`200-230`、`433-456`、`485-510`
- Test: `crates/doggy-dns-core/tests/acl_handler_test.rs`

**Interfaces:**
- Consumes: `Acl::check`, `AclConfig::default`.
- Produces: `DoggyDnsHandler::with_acl(middlewares, authority_chain, xdp_enabled, acl: Arc<Acl>, rotation)`；`ResponseClass::Refused`；drop 返回合成的 `ResponseInfo` 且不发包。
- `DoggyDnsHandler::new` 保持原签名，用 disabled default ACL 委托给 `with_acl`，避免改 60+ 个测试调用点。

- [ ] **Step 1: 写失败测试**

Create `crates/doggy-dns-core/tests/acl_handler_test.rs`:

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::security::Acl;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_testutil::{
    CapturingHandler, MockZoneHandler, authoritative_authority, test_soa,
};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupRecords, ZoneType};
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

fn handler_with_acl(acl: Arc<Acl>) -> DoggyDnsHandler {
    let name = Name::from_str("svc.example.").expect("valid name");
    let record = Record::from_rdata(name, 60, RData::A(A(Ipv4Addr::new(192, 0, 2, 10))));
    let authority = MockZoneHandler::new(ZoneType::Primary, "example.", move |_, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![record.clone()]),
            None,
        )))
    });
    let chain = AuthorityChain::new(vec![(
        "mock".to_string(),
        authoritative_authority(authority, test_soa("example.", 60), 60),
    )]);
    DoggyDnsHandler::with_acl(
        vec![],
        Arc::new(chain),
        false,
        acl,
        AnswerRotation::new(false),
    )
}

fn allow_only(allow: &[&str]) -> AclConfig {
    AclConfig {
        enabled: true,
        default: AclDefault::Deny,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

fn request_from(src: &str, op: OpCode, edns: Option<Edns>) -> Request {
    let mut message = Message::new(7, MessageType::Query, op);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str("svc.example.").expect("valid name"));
    query.set_query_type(RecordType::A);
    query.set_query_class(DNSClass::IN);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }
    Request::from_bytes(
        message.to_vec().expect("encode request"),
        SocketAddr::new(src.parse().expect("valid source"), 53000),
        Protocol::Udp,
    )
    .expect("parse request")
}

#[tokio::test]
async fn allowed_client_reaches_the_authority() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request_from("10.1.2.3", OpCode::Query, None), mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response not captured");
    assert_eq!(message.answers.len(), 1);
}

#[tokio::test]
async fn denied_client_gets_refused() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
    let message = mock.message().expect("response not captured");
    assert!(!message.metadata.authoritative);
    assert!(!message.metadata.recursion_available);
    assert!(message.answers.is_empty());
}

#[tokio::test]
async fn denied_notify_is_refused_before_notimp() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Notify, None),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}

#[tokio::test]
async fn denied_edns_version_is_refused_before_badvers() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mut edns = Edns::new();
    edns.set_version(1);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, Some(edns)),
            mock.clone(),
        )
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}

#[tokio::test]
async fn drop_sends_nothing() {
    let mut config = allow_only(&[]);
    config.action = AclAction::Drop;
    let acl = Acl::new(config).expect("valid ACL");
    let handler = handler_with_acl(acl);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(
            &request_from("192.0.2.1", OpCode::Query, None),
            mock.clone(),
        )
        .await;

    assert!(mock.message().is_none());
    assert!(mock.bytes().is_empty());
}

#[tokio::test]
async fn set_takes_effect_on_the_next_request() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let denied = request_from("192.0.2.1", OpCode::Query, None);

    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));

    acl.set(allow_only(&["192.0.2.0/24"])).expect("valid replacement");

    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
}

#[tokio::test]
async fn reset_restores_the_startup_policy() {
    let acl = Acl::new(allow_only(&["10.0.0.0/8"])).expect("valid ACL");
    let handler = handler_with_acl(Arc::clone(&acl));
    let denied = request_from("192.0.2.1", OpCode::Query, None);

    acl.set(allow_only(&["192.0.2.0/24"])).expect("valid replacement");
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));

    acl.reset();
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&denied, mock.clone())
        .await;
    assert_eq!(mock.response_code(), Some(ResponseCode::Refused));
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-core --test acl_handler_test`

Expected: FAIL，`DoggyDnsHandler::with_acl` 不存在，或 ACL 未生效。

- [ ] **Step 3: 加字段、构造器与响应类**

In `crates/doggy-dns-core/src/handler/mod.rs`：

```rust
use crate::security::Acl;
use doggy_dns_basic::acl::{AclConfig, AclDecision};
```

`ResponseClass` 加 `Refused`：

```rust
pub(crate) enum ResponseClass {
    Authoritative,
    Recursive,
    Referral,
    Refused,
}
```

`DoggyDnsHandler` 字段加 `acl: Arc<Acl>`，构造器改为：

```rust
pub fn new(
    middlewares: Vec<Arc<dyn Middleware>>,
    authority_chain: Arc<AuthorityChain>,
    xdp_enabled: bool,
    rotation: AnswerRotation,
) -> Self {
    let acl = Acl::new(AclConfig::default()).expect("the built-in default ACL compiles");
    Self::with_acl(middlewares, authority_chain, xdp_enabled, acl, rotation)
}

pub fn with_acl(
    middlewares: Vec<Arc<dyn Middleware>>,
    authority_chain: Arc<AuthorityChain>,
    xdp_enabled: bool,
    acl: Arc<Acl>,
    rotation: AnswerRotation,
) -> Self {
    Self {
        middlewares,
        authority_chain,
        xdp_enabled,
        acl,
        rotation,
    }
}
```

`response_metadata` 的 match 加：

```rust
ResponseClass::Refused => (false, false),
```

- [ ] **Step 4: 在 `early_refusal` 前检查 ACL**

在 `handle_request` 的 `async move {` 之后、`if let Some((response_code, reason)) = early_refusal(request)` 之前插入：

```rust
match self.acl.check(request.src().ip()) {
    AclDecision::Allow => {}
    AclDecision::Refuse => {
        self.log_acl_denial(request, "refuse");
        return self
            .finish_with_class_error(
                request,
                &mut response_handle,
                ResponseCode::Refused,
                ResponseClass::Refused,
                0,
                start,
                &span_for_body,
            )
            .await;
    }
    AclDecision::Drop => {
        self.log_acl_denial(request, "drop");
        self.finish(
            request,
            start,
            &span_for_body,
            &RequestOutcome::error(ResponseCode::Refused),
            0,
        );
        let mut metadata = Metadata::response_from_request(&request.metadata);
        metadata.message_type = MessageType::Response;
        metadata.response_code = ResponseCode::Refused;
        return ResponseInfo::from(Header {
            metadata,
            counts: HeaderCounts::default(),
        });
    }
}
```

在 `impl DoggyDnsHandler` 中加：

```rust
fn log_acl_denial(&self, request: &Request, action: &'static str) {
    let request_id = request.metadata.id;
    if let Ok(info) = request.request_info() {
        tracing::debug!(
            request_id,
            action,
            client = %info.src,
            protocol = ?info.protocol,
            query = %info.query.name(),
            qtype = ?info.query.query_type(),
            "request denied by ACL"
        );
    } else {
        tracing::debug!(
            request_id,
            action,
            client = %request.src(),
            protocol = ?request.protocol(),
            "request denied by ACL"
        );
    }
}
```

把现有 `finish_with_error` 改为委托，并新增带 class 的版本：

```rust
async fn finish_with_error<R: ResponseHandler>(
    &self,
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    started: usize,
    start: Instant,
    span: &tracing::Span,
) -> ResponseInfo {
    self.finish_with_class_error(
        request,
        response_handle,
        response_code,
        ResponseClass::Recursive,
        started,
        start,
        span,
    )
    .await
}

async fn finish_with_class_error<R: ResponseHandler>(
    &self,
    request: &Request,
    response_handle: &mut R,
    response_code: ResponseCode,
    class: ResponseClass,
    started: usize,
    start: Instant,
    span: &tracing::Span,
) -> ResponseInfo {
    self.finish(
        request,
        start,
        span,
        &RequestOutcome::error(response_code),
        started,
    );
    send_error(request, response_handle, response_code, class, None).await
}
```

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p doggy-dns-core --test acl_handler_test`

Expected: PASS，7 个测试通过。

- [ ] **Step 6: red-check**

临时把 `self.acl.check(request.src().ip())` 的返回值强制改为 `AclDecision::Allow`，运行：

`cargo test -p doggy-dns-core --test acl_handler_test denied_client_gets_refused`

Expected: FAIL。恢复代码后重新运行，Expected: PASS。

- [ ] **Step 7: 跑现有 handler 测试并提交**

Run: `cargo test -p doggy-dns-core`

Expected: PASS，现有 60+ 个 `DoggyDnsHandler::new` 调用点因默认 disabled ACL 不受影响。

```bash
cargo fmt --all
git add crates/doggy-dns-core/src/handler/mod.rs crates/doggy-dns-core/tests/acl_handler_test.rs
git commit -m "feat(acl): enforce the policy before early refusal"
```

---

### Task 5: control 的 wire 类型、`McpState` 与 live 快照

**Files:**
- Create: `crates/doggy-dns-control/src/acl_control.rs`
- Modify: `crates/doggy-dns-control/src/lib.rs:6-19`、`:217-239`
- Modify: `crates/doggy-dns-control/src/state.rs:6-68`
- Modify: `crates/doggy-dns-control/src/live.rs:108-206`
- Test: `crates/doggy-dns-control/tests/live_test.rs`

**Interfaces:**
- Produces:
  - `AclPolicy { enabled, default, allow, deny, action }`（wire，派生 `JsonSchema`）
  - `AclState { policy, denied, dropped }`
  - `AclAdmin { current, set, reset }`
  - `McpState.acl_control`
  - `McpState::from_parts_with_acl`（在 `from_parts` 的参数后追加 `acl_control: Arc<dyn AclAdmin>`）；`from_parts` 保持原签名并用 `UnwiredAcl`
  - `LiveState::snapshot_with_logs_and_acl(logs, acl)`
- `from_parts` 不改签名，避免改 `state_test.rs` / `tools_test.rs` / `response_shape_test.rs` 的 6 个调用点；生产走 `from_parts_with_acl`。

- [ ] **Step 1: 写失败测试**

在 `crates/doggy-dns-control/tests/live_test.rs` 顶部加 import：

```rust
use doggy_dns_control::{AclPolicy, AclState, LogLevelState};
```

追加测试：

```rust
#[test]
fn mcp_snapshot_carries_acl_but_readyz_does_not() {
    let live = LiveState::new();
    let logs = LogLevelState {
        stdout: Some("info".to_string()),
        otlp: None,
    };
    let acl = AclState {
        policy: AclPolicy::default(),
        denied: 3,
        dropped: 1,
    };

    let snapshot = live.snapshot_with_logs_and_acl(logs, acl);
    assert_eq!(snapshot["acl"]["policy"]["enabled"], false);
    assert_eq!(snapshot["acl"]["denied"], 3);
    assert_eq!(snapshot["acl"]["dropped"], 1);

    assert!(
        live.snapshot().get("acl").is_none(),
        "the snapshot behind /readyz carries no ACL state"
    );
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-control --test live_test`

Expected: FAIL，`AclPolicy`/`AclState`/`snapshot_with_logs_and_acl` 不存在。

- [ ] **Step 3: 加 wire 类型和 trait**

Create `crates/doggy-dns-control/src/acl_control.rs`:

```rust
//! Runtime ACL contract behind the MCP `set_acl` tool.

#![allow(clippy::disallowed_methods)]

use rmcp::schemars;
use serde::{Deserialize, Serialize};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AclDefault {
    Allow,
    #[default]
    Deny,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AclAction {
    #[default]
    Refuse,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct AclPolicy {
    pub enabled: bool,
    pub default: AclDefault,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub action: AclAction,
}

impl Default for AclPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            default: AclDefault::Deny,
            allow: Vec::new(),
            deny: Vec::new(),
            action: AclAction::Refuse,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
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

/// Default for `McpState::from_parts` callers that do not wire an ACL admin.
pub(crate) struct UnwiredAcl;

impl AclAdmin for UnwiredAcl {
    fn current(&self) -> AclState {
        AclState {
            policy: AclPolicy::default(),
            denied: 0,
            dropped: 0,
        }
    }

    fn set(&self, _policy: AclPolicy) -> Result<AclState, String> {
        Err("ACL control is not wired".to_string())
    }

    fn reset(&self) -> Result<AclState, String> {
        Err("ACL control is not wired".to_string())
    }
}
```

- [ ] **Step 4: 接进 `McpState` / `build_state`**

`crates/doggy-dns-control/src/lib.rs` 加：

```rust
pub mod acl_control;
pub use acl_control::{AclAction, AclAdmin, AclDefault, AclPolicy, AclState};
```

`crates/doggy-dns-control/src/state.rs`：

```rust
use crate::acl_control::{AclAdmin, UnwiredAcl};
```

字段加：

```rust
pub acl_control: Arc<dyn AclAdmin>,
```

`from_parts` 末尾改为委托：

```rust
pub fn from_parts(
    host: String,
    pid: u32,
    version: String,
    started_at: DateTime<Utc>,
    listen_addr: String,
    protocols: Vec<String>,
    plugins: Vec<PluginSnapshot>,
    config_content: &str,
    log_control: Arc<dyn LogLevelAdmin>,
    cache_control: Arc<dyn CacheAdmin>,
) -> Self {
    Self::from_parts_with_acl(
        host,
        pid,
        version,
        started_at,
        listen_addr,
        protocols,
        plugins,
        config_content,
        log_control,
        cache_control,
        Arc::new(UnwiredAcl),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn from_parts_with_acl(
    host: String,
    pid: u32,
    version: String,
    started_at: DateTime<Utc>,
    listen_addr: String,
    protocols: Vec<String>,
    plugins: Vec<PluginSnapshot>,
    config_content: &str,
    log_control: Arc<dyn LogLevelAdmin>,
    cache_control: Arc<dyn CacheAdmin>,
    acl_control: Arc<dyn AclAdmin>,
) -> Self {
    let instance_id = format!("{host}-{pid}");
    let config = ConfigSnapshot::capture(config_content);
    Self {
        instance_id,
        host,
        pid,
        version,
        started_at,
        listen_addr,
        protocols,
        plugins,
        config,
        log_control,
        cache_control,
        acl_control,
    }
}
```

`crates/doggy-dns-control/src/lib.rs` 的 `build_state` 加参数并调用新构造器：

```rust
pub fn build_state(
    host: String,
    version: String,
    listen_addr: String,
    protocols: Vec<String>,
    plugins: Vec<PluginSnapshot>,
    config_content: &str,
    log_control: Arc<dyn LogLevelAdmin>,
    cache_control: Arc<dyn CacheAdmin>,
    acl_control: Arc<dyn AclAdmin>,
) -> state::McpState {
    state::McpState::from_parts_with_acl(
        host,
        std::process::id(),
        version,
        chrono::Utc::now(),
        listen_addr,
        protocols,
        plugins,
        config_content,
        log_control,
        cache_control,
        acl_control,
    )
}
```

- [ ] **Step 5: 给 MCP 快照加 `acl` 字段**

`crates/doggy-dns-control/src/live.rs`：

```rust
use crate::acl_control::AclState;
```

`RuntimeSnapshot` 加：

```rust
#[serde(skip_serializing_if = "Option::is_none")]
acl: Option<AclState>,
```

替换 `snapshot` / `snapshot_with_logs` / `snapshot_with`：

```rust
pub fn snapshot(&self) -> Value {
    self.snapshot_with(None, None)
}

pub fn snapshot_with_logs(&self, logs: LogLevelState) -> Value {
    self.snapshot_with(Some(logs), None)
}

pub fn snapshot_with_logs_and_acl(&self, logs: LogLevelState, acl: AclState) -> Value {
    self.snapshot_with(Some(logs), Some(acl))
}

fn snapshot_with(&self, logs: Option<LogLevelState>, acl: Option<AclState>) -> Value {
    let signals = self
        .probes
        .iter()
        .map(|(name, probe)| (name.clone(), probe()))
        .collect();
    serde_json::to_value(RuntimeSnapshot { signals, logs, acl })
        .expect("runtime snapshot is serializable")
}
```

- [ ] **Step 6: 运行测试确认通过**

Run: `cargo test -p doggy-dns-control`

Expected: PASS，现有测试不受 `from_parts` 签名影响。

- [ ] **Step 7: 格式化并提交**

```bash
cargo fmt --all
git add crates/doggy-dns-control/src/acl_control.rs crates/doggy-dns-control/src/lib.rs crates/doggy-dns-control/src/state.rs crates/doggy-dns-control/src/live.rs crates/doggy-dns-control/tests/live_test.rs
git commit -m "feat(acl): add control-plane ACL contract and live state"
```

---

### Task 6: `set_acl` 工具与 `get_runtime_status.acl`

**Files:**
- Modify: `crates/doggy-dns-control/src/server.rs:101-154`、`:241-304`
- Modify: `crates/doggy-dns-control/tests/common/mod.rs`
- Modify: `crates/doggy-dns-control/tests/tools_test.rs`
- Modify: `crates/doggy-dns-control/tests/http_contract_test.rs:127-142`

**Interfaces:**
- Consumes: `AclAdmin`, `AclPolicy`, `AclState`, `snapshot_with_logs_and_acl`.
- Produces: MCP tool `set_acl`；`get_runtime_status` 带 `acl` 块。

- [ ] **Step 1: 给测试夹具加 `FakeAcl`**

在 `crates/doggy-dns-control/tests/common/mod.rs` 的 import 里加：

```rust
use doggy_dns_control::{AclAction, AclAdmin, AclDefault, AclPolicy, AclState};
use std::sync::atomic::{AtomicU64, Ordering};
```

追加：

```rust
pub struct FakeAcl {
    baseline: AclPolicy,
    current: Mutex<AclPolicy>,
    denied: AtomicU64,
    dropped: AtomicU64,
}

impl FakeAcl {
    pub fn new() -> Arc<Self> {
        let policy = AclPolicy::default();
        Arc::new(Self {
            baseline: policy.clone(),
            current: Mutex::new(policy),
            denied: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        })
    }

    fn state(&self) -> AclState {
        AclState {
            policy: self.current.lock().unwrap().clone(),
            denied: self.denied.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }
}

impl AclAdmin for FakeAcl {
    fn current(&self) -> AclState {
        self.state()
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, String> {
        for value in policy.allow.iter().chain(policy.deny.iter()) {
            doggy_dns_basic::acl::Cidr::parse(value)?;
        }
        *self.current.lock().unwrap() = policy;
        Ok(self.state())
    }

    fn reset(&self) -> Result<AclState, String> {
        *self.current.lock().unwrap() = self.baseline.clone();
        Ok(self.state())
    }
}

pub fn test_state_with_acl(
    plugins: Vec<PluginSnapshot>,
    config_text: &str,
    acl_control: Arc<dyn AclAdmin>,
) -> McpState {
    McpState::from_parts_with_acl(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        plugins,
        config_text,
        FakeLogs::new("info"),
        FakeCaches::new(),
        acl_control,
    )
}
```

- [ ] **Step 2: 写工具的失败测试**

在 `crates/doggy-dns-control/tests/tools_test.rs` 的 import 里加：

```rust
use doggy_dns_control::server::SetAclArgs;
use doggy_dns_control::{AclAction, AclAdmin, AclDefault, AclPolicy};
```

在 `tools_test.rs` 现有的 `use common::` 导入列表里加入 `FakeAcl`，保留已有项。

追加：

```rust
fn server_with_acl(acl: Arc<dyn AclAdmin>) -> DoggyMcpServer {
    let state = test_state_with_acl(forward_plugins(), CONFIG_TEXT, acl);
    DoggyMcpServer::new(Arc::new(state), test_live())
}

fn acl_policy(allow: &[&str]) -> AclPolicy {
    AclPolicy {
        enabled: true,
        default: AclDefault::Deny,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

fn acl_args(policy: Option<AclPolicy>, reset: bool) -> Parameters<SetAclArgs> {
    Parameters(SetAclArgs { policy, reset })
}

#[tokio::test]
async fn set_acl_changes_the_policy() {
    let server = server_with_acl(FakeAcl::new());
    let json = first_text_json(
        &server
            .set_acl(acl_args(Some(acl_policy(&["10.0.0.0/8"])), false))
            .await
            .unwrap(),
    );
    assert_eq!(json["policy"]["enabled"], true);
    assert_eq!(json["policy"]["allow"][0], "10.0.0.0/8");
    assert_eq!(json["denied"], 0);
}

#[tokio::test]
async fn set_acl_resets_to_the_startup_policy() {
    let server = server_with_acl(FakeAcl::new());
    server
        .set_acl(acl_args(Some(acl_policy(&["10.0.0.0/8"])), false))
        .await
        .unwrap();

    let json = first_text_json(
        &server
            .set_acl(acl_args(None, true))
            .await
            .unwrap(),
    );
    assert_eq!(json["policy"]["enabled"], false);
    assert!(json["policy"]["allow"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn set_acl_rejects_bad_and_ambiguous_input() {
    let server = server_with_acl(FakeAcl::new());

    let error = server
        .set_acl(acl_args(Some(acl_policy(&[])), true))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server
        .set_acl(acl_args(None, false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server
        .set_acl(acl_args(Some(acl_policy(&["bad-cidr"])), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

#[tokio::test]
async fn get_runtime_status_reports_acl() {
    let server = server_with_acl(FakeAcl::new());
    let json = first_text_json(&server.get_runtime_status().await.unwrap());
    assert_eq!(json["acl"]["policy"]["enabled"], false);
    assert_eq!(json["acl"]["denied"], 0);
    assert_eq!(json["acl"]["dropped"], 0);
}
```

- [ ] **Step 3: 运行测试确认失败**

Run: `cargo test -p doggy-dns-control --test tools_test`

Expected: FAIL，`SetAclArgs` / `set_acl` 不存在。

- [ ] **Step 4: 加 `SetAclArgs` 和 `set_acl`**

`crates/doggy-dns-control/src/server.rs` 的 `mod args` 里加：

```rust
    /// Arguments of `set_acl`; exactly one of `policy` and `reset` is required.
    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    pub struct SetAclArgs {
        /// Full replacement policy; mutually exclusive with `reset`.
        pub policy: Option<crate::acl_control::AclPolicy>,
        /// Restore the policy the process started with.
        #[serde(default)]
        pub reset: bool,
    }
```

把 `pub use args::{FlushCacheArgs, FlushStrategy, LogLevelArgs};` 改成 `pub use args::{FlushCacheArgs, FlushStrategy, LogLevelArgs, SetAclArgs};`。

在 `#[tool_router]` impl 里、`set_log_level` 之后加：

```rust
    #[tool(
        name = "set_acl",
        description = "Replace or restore the DNS access-control policy at runtime; a change applies until reset or the next call and does not modify the configuration file.",
        annotations(
            title = "Set DNS access control",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn set_acl(
        &self,
        Parameters(args): Parameters<SetAclArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = match (args.policy, args.reset) {
            (Some(_), true) => {
                return Err(ErrorData::invalid_params(
                    "pass either `policy` or `reset`, not both",
                    None,
                ));
            }
            (None, false) => {
                return Err(ErrorData::invalid_params(
                    "pass `policy` or `reset`; read the current policy with `get_runtime_status`",
                    None,
                ));
            }
            (Some(policy), false) => self
                .state
                .acl_control
                .set(policy)
                .map_err(|message| ErrorData::invalid_params(message, None))?,
            (None, true) => self
                .state
                .acl_control
                .reset()
                .map_err(|message| ErrorData::internal_error(message, None))?,
        };
        json_text(&state)
    }
```

- [ ] **Step 5: 让 `get_runtime_status` 带 ACL**

`crates/doggy-dns-control/src/server.rs` 的 `get_runtime_status` 改为：

```rust
    pub async fn get_runtime_status(&self) -> Result<CallToolResult, ErrorData> {
        let logs = self.state.log_control.current();
        let acl = self.state.acl_control.current();
        json_text(&self.live.snapshot_with_logs_and_acl(logs, acl))
    }
```

并把工具 description 改成：

```text
Return live runtime signals (per-zone subscription counts, fast-path state), the current log filter directives and the effective ACL policy, sampled at call time.
```

- [ ] **Step 6: 更新工具清单测试**

`crates/doggy-dns-control/tests/tools_test.rs` 的 `tools_declare_annotations`：

```rust
    assert_eq!(tools.len(), 7);
    assert!(names.contains(&"set_acl"));
```

并把该文件的 mutating 匹配改成：

```rust
let mutating = matches!(tool.name.as_ref(), "set_log_level" | "flush_cache" | "set_acl");
```

`crates/doggy-dns-control/tests/http_contract_test.rs`：

```rust
    assert_eq!(tools.len(), 7);
    assert!(names.contains(&"set_acl"));
```

并把该文件的 mutating 匹配改成：

```rust
let mutating = matches!(
    tool["name"].as_str(),
    Some("set_log_level" | "flush_cache" | "set_acl")
);
```

- [ ] **Step 7: 运行测试确认通过**

Run: `cargo test -p doggy-dns-control`

Expected: PASS，工具清单、`set_acl`、`get_runtime_status.acl` 和 HTTP contract 全部通过。

- [ ] **Step 8: red-check**

临时把 `set_acl` 的 `(Some(policy), false)` 分支改成 `Ok(self.state.acl_control.current())`（跳过 `set`），运行：

`cargo test -p doggy-dns-control --test tools_test set_acl_changes_the_policy`

Expected: FAIL。恢复后重新运行，Expected: PASS。

- [ ] **Step 9: 格式化并提交**

```bash
cargo fmt --all
git add crates/doggy-dns-control/src/server.rs crates/doggy-dns-control/tests/common/mod.rs crates/doggy-dns-control/tests/tools_test.rs crates/doggy-dns-control/tests/http_contract_test.rs
git commit -m "feat(acl): expose set_acl and the runtime ACL state over MCP"
```

---

### Task 7: binary 接线与 control-plane 适配器

**Files:**
- Modify: `src/main.rs:188-236`
- Modify: `src/control_plane.rs:1-180`

**Interfaces:**
- Consumes: `Acl::new`, `Acl::status`, `Acl::set`, `Acl::reset`, control `AclAdmin`/`AclPolicy`/`AclState`.
- Produces: `control_plane::acl_admin(Arc<Acl>) -> Arc<dyn AclAdmin>`；handler 和 control 共用同一个 `Arc<Acl>`。

- [ ] **Step 1: 写失败测试（编译期）**

本任务没有单独的业务测试文件；先用现有的 handler/control 测试锁住行为：

Run: `cargo test -p doggy-dns-core -p doggy-dns-control`

Expected: PASS（Task 4–6 已覆盖 ACL 行为；此时 binary 还未接线）。

- [ ] **Step 2: 在 `main.rs` 构建共享 ACL**

在 `src/main.rs` 的现有
`let handler = Arc::new(DoggyDnsHandler::new(middlewares, Arc::new(chain), xdp.enabled(), AnswerRotation::new(config.server.rotate_answers)));`
之前加：

```rust
    let acl = doggy_dns_core::security::Acl::new(config.acl.clone())
        .map_err(|error| anyhow::anyhow!("invalid acl config: {error}"))?;
```

把 handler 构造改成：

```rust
    let handler = Arc::new(DoggyDnsHandler::with_acl(
        middlewares,
        Arc::new(chain),
        xdp.enabled(),
        acl.clone(),
        AnswerRotation::new(config.server.rotate_answers),
    ));
```

把 `start_control_plane` 调用改成：

```rust
    let mcp_handle = control_plane::start_control_plane(
        &config,
        config_content,
        live,
        telemetry.log_level(),
        cache_admin,
        control_plane::acl_admin(acl.clone()),
    );
```

- [ ] **Step 3: 在 `src/control_plane.rs` 实现适配器**

在文件顶部加：

```rust
use doggy_dns_basic::acl::{AclAction as BasicAction, AclConfig, AclDefault as BasicDefault};
use doggy_dns_control::acl_control::{
    AclAction, AclAdmin, AclDefault, AclPolicy, AclState,
};
use doggy_dns_core::security::{Acl, AclStatus};
```

在 `start_control_plane` 之前加：

```rust
pub(crate) fn acl_admin(acl: Arc<Acl>) -> Arc<dyn AclAdmin> {
    Arc::new(CoreAcl(acl))
}

struct CoreAcl(Arc<Acl>);

impl AclAdmin for CoreAcl {
    fn current(&self) -> AclState {
        to_acl_state(self.0.status())
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, String> {
        self.0.set(to_acl_config(policy))?;
        Ok(self.current())
    }

    fn reset(&self) -> Result<AclState, String> {
        self.0.reset();
        Ok(self.current())
    }
}

fn to_acl_config(policy: AclPolicy) -> AclConfig {
    AclConfig {
        enabled: policy.enabled,
        default: match policy.default {
            AclDefault::Allow => BasicDefault::Allow,
            AclDefault::Deny => BasicDefault::Deny,
        },
        allow: policy.allow,
        deny: policy.deny,
        action: match policy.action {
            AclAction::Refuse => BasicAction::Refuse,
            AclAction::Drop => BasicAction::Drop,
        },
    }
}

fn to_acl_state(status: AclStatus) -> AclState {
    let AclStatus {
        config,
        denied,
        dropped,
    } = status;
    AclState {
        policy: AclPolicy {
            enabled: config.enabled,
            default: match config.default {
                BasicDefault::Allow => AclDefault::Allow,
                BasicDefault::Deny => AclDefault::Deny,
            },
            allow: config.allow,
            deny: config.deny,
            action: match config.action {
                BasicAction::Refuse => AclAction::Refuse,
                BasicAction::Drop => AclAction::Drop,
            },
        },
        denied,
        dropped,
    }
}
```

`start_control_plane` 签名加参数：

```rust
pub(crate) fn start_control_plane(
    config: &DoggyDnsConfig,
    config_content: &str,
    live: Arc<LiveState>,
    log_level: LogLevelHandle,
    cache_admin: Arc<dyn CacheAdmin>,
    acl_admin: Arc<dyn AclAdmin>,
) -> Option<doggy_dns_control::ControlPlaneHandle> {
```

`build_state` 调用末尾加：

```rust
        cache_admin,
        acl_admin,
```

- [ ] **Step 4: 编译并跑全量测试**

Run: `cargo test --workspace`

Expected: PASS。重点确认 `doggy-dns-control` 的 `build_state` 新参数、`src/control_plane.rs` 适配器和 `src/main.rs` 都能编译。

binary 适配器本身只有编译期和工作区测试覆盖；运行时冒烟可以复用
`tests/runtime_smoke_test.rs` 的 MCP helper，在后续 PR 里再加。

- [ ] **Step 5: 格式化并提交**

```bash
cargo fmt --all
git add src/main.rs src/control_plane.rs
git commit -m "feat(acl): wire the runtime policy into the binary"
```

---

### Task 8: 文档与最终门禁

**Files:**
- Modify: `docs/configuration.md`
- Modify: `crates/doggy-dns-control/README.md`
- Modify: `docs/architecture.md`
- Modify: `AGENTS.md`
- Modify: `README.md`

- [ ] **Step 1: 配置文档**

`docs/configuration.md` 的完整配置示例里，在 `[control]` 块之后加：

```toml
# Optional: listener-wide user-space ACL. deny wins, then allow, then default.
# Runtime changes through set_acl are not persisted.
[acl]
enabled = false
default = "deny"          # allow | deny
allow = ["10.0.0.0/8"]
deny = []
action = "refuse"         # refuse | drop
```

在 `## SQL zones` 之前插入：

```markdown
## ACL

`[acl]` is a listener-wide, user-space access-control policy. It covers UDP,
TCP, DoT and DoH and every opcode, and runs before the unsupported-opcode and
EDNS-version refusals. Matching order is `deny` → `allow` → `default`;
`action = "refuse"` answers `REFUSED` with `AA=0`/`RA=0`, while
`action = "drop"` sends nothing. A bare address means `/32` or `/128`.

XDP cache hits are replayed by the kernel and bypass this policy; the ACL
protects the user-space handler and its Nacos/SQL backends. Runtime changes
through the MCP `set_acl` tool are process state only: they do not modify this
file and do not survive a restart.
```

- [ ] **Step 2: control README**

`crates/doggy-dns-control/README.md`：

- Overview 的 “Two runtime controls” 改成 “Three runtime controls”，并加入
  `set_acl` 一句：替换/恢复 DNS ACL，不落盘。
- 在 `### flush_cache` 之后加 `### set_acl`：

```markdown
### `set_acl`

Replaces or restores the listener-wide DNS access-control policy. It touches no
configuration file and does not survive a restart.

**Input:** exactly one of `policy` and `reset`.

```json
{
  "policy": {
    "enabled": true,
    "default": "deny",
    "allow": ["10.0.0.0/8"],
    "deny": [],
    "action": "refuse"
  }
}
```

- `policy` — full replacement. `deny` wins, then `allow`, then `default`;
  `action` is `refuse` or `drop`.
- `"reset": true` — restore the policy loaded at startup.
- passing both or neither, an invalid CIDR, or an invalid enum is rejected and
  leaves the current policy untouched.
- XDP cache hits bypass the ACL by design.

**Output:** the effective policy and cumulative userspace counters.

```json
{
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
```
```

- `get_runtime_status` 的输出说明加上 `acl`；`/readyz` 明确不包含它。
- Contract Stability 的返回值列表加 `set_acl`；Mutating Surface 表加
  `set_acl`（runtime-only，不落盘）。

- [ ] **Step 3: 架构文档与 AGENTS.md**

`docs/architecture.md` 的 Request flow 第 1 步之前加：

```markdown
0. **ACL check**: a user-space ACL, when enabled, runs before the opcode and
   EDNS checks. `deny` wins, then `allow`, then `default`; `refuse` answers
   `REFUSED` with `AA=0`/`RA=0`, `drop` sends nothing. XDP cache hits never
   reach userspace and bypass it. The policy can be replaced through the
   control-plane `set_acl` tool.
```

`AGENTS.md` 的 “Request Processing Pipeline” 段落同步加一句同样的内容。

- [ ] **Step 4: README 特性**

`README.md` 的 Features 列表加：

```markdown
- **Runtime ACL**: `[acl]` allow/deny/default policy for all DNS protocols,
  replaceable at runtime through the MCP `set_acl` tool (userspace only; XDP
  cache hits bypass it).
```

- [ ] **Step 5: 最终门禁**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```

Expected: 全部通过。若本机 clippy 版本比 CI 新，先按项目 memory 记录确认是否是
已有的本地 lint 漂移；不要为本改动引入新的 `allow`。

- [ ] **Step 6: 检查 diff 并提交**

```bash
git status --short
git diff --stat
git add docs/configuration.md crates/doggy-dns-control/README.md docs/architecture.md AGENTS.md README.md
git commit -m "docs(acl): document the runtime ACL and set_acl"
```

---

## Self-Review 检查表

- Spec §4 配置：Task 1/2；§5 架构：Task 1/3/4；§6 XDP：Task 2 的
  `xdp_and_acl_are_not_mutually_exclusive` 和 Task 4 的行为测试；§7 MCP：
  Task 5/6；§8 接线：Task 7；§9 日志/计数：Task 3/4/6；§10 性能：Task 3 的开关
  路径和 Task 8 的 bench 编译；§11 测试：各任务；§12 文档：Task 8。
- 没有未完成占位符；所有代码步骤都有可复制代码。
- `AclConfig`/`CompiledAcl`/`AclDecision`/`AclStatus`/`AclPolicy`/`AclState`
  在后续任务中的字段名与前面定义一致。
- `DoggyDnsHandler::new` 保持签名，`with_acl` 是新增入口；`McpState::from_parts`
  保持签名，`from_parts_with_acl` 是新增入口。两处都是为了把 60+ 个测试调用点
  的改动降到零，行为不变。