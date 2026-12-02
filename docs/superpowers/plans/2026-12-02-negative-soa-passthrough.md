# 负向外发 SOA（forward 上游 NoRecordsFound 透传 + TTL 钳制）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** forward 权威的 NXDOMAIN/NODATA 响应携带上游负向 SOA（TTL 钳制到本插件 `max_ttl`），使下游负缓存由 doggy-dns 的窗口治理，替代当前"无 SOA → 客户端各自瞎猜 → 重复问句全打在 doggy-dns 管线上"。

**Architecture:** 三段管道各改一段：`ForwardAuthority` 在错误分类时保留 `NoRecordsFound` 的 `soa`/`negative_ttl` 并钳制（它持有 `max_ttl`）；`AuthorityChain` 的 `negative_soa` 对非权威 handler 从错误里提取该 SOA 填入 `ResolveResult.soa`（权威 handler 的 apex SOA 路径不动）；`DoggyDnsHandler` 的 `send_lookup_error` 已消费 `soa` 参数并写进响应与 XDP payload，本层零改动、只补线级断言。

**Tech Stack:** Rust edition 2024、hickory 0.26.4（`hickory_server::net::{DnsError, NetError, NoRecords}` = hickory-net 的公开 re-export，字段全 pub 且 Clone）、tokio、criterion 不受影响。

**Spec:** 设计决策来自本仓库 2026-12-02 的对话评审（无独立 spec 文件），关键裁决记录在下文 Design decisions。

## Design decisions（评审已定，不再讨论）

1. **不新增配置字段**：负向钳制复用 `[[plugins]] max_ttl`（默认 300s）。前序提交已把同一值接入 hickory `opts.negative_max_ttl`，内外一个旋钮。
2. **native 不改**：`NativeAuthority` 对 NXDOMAIN/NODATA 走 `Skip`，SOA 在 Skip 时即被丢弃；要外发只有三条路——改 `Break(Err)` 会让 native 抢先终判、否决其后 forward 的判定（split-horizon 下弱判定覆盖强判定）；改 `Continue(Err(负向))` 会占住链的第一个 defer 槽，forward 随后的 `Continue(SERVFAIL)` 不再是 fallback，**断网回答从 SERVFAIL 变成被负缓存的 NXDOMAIN**，违反 architecture.md 的 outage 原则（除非给 `Continue` 引入优先级，属链层重新设计）。唯一不触碰语义的是"侧信道记下被 Skip 的负向 SOA、仅供 all-`Skip` 兜底外发"，而收益只兑现给 native-only 形态——标准配置里负向判定出自 forward（已带 SOA），且 OS 递归器对负响应常按 minimal-responses 剥掉 SOA，透传管道多半空转。故本计划不做；若 native-only 部署真实出现，再按侧信道方案另立 PR。
3. **`send_unhandled` 不加 SOA**：全 Skip 的域名不在任何自持 zone 内，挂 apex SOA 会伪造 closest encloser，宁缺毋滥。
4. **钳制发生在 forward.rs 源头**：`Record TTL` 与 `SOA RDATA minimum` 同时钳到 `min(negative_ttl, max_ttl)`，防住只读 RDATA minimum 的非合规客户端；缓存命中时 hickory 会先递减再被我们 min()，无需额外衰减处理。
5. **仅当上游带 SOA 才换错误变体**：`NoRecordsFound` 无 SOA 时维持现有 `LookupError::ResponseCode(NXDomain)` / `NameExists` 映射，旧测试断言不失效。

## Global Constraints

- 非测试代码禁 `.unwrap()`（`.expect("reason")` 或 `?`）；禁 `std::time::Instant`/`std::thread::sleep`/`std::env::set_var`（`.clippy.toml` + CI `-D warnings`）。
- rustfmt：edition 2024，max_width 100；每任务提交前 `cargo fmt --all -- --check`。
- 只用依赖的公开 API（`Record::from_rdata`/`name()`/`ttl()`/`data()`、`SOA` 的 pub 字段、`NoRecords` pub 字段 + `Clone`）。
- 门控命令：`cargo clippy --all-features --all-targets -- -D warnings`、`cargo test -p doggy-dns-plugin`、`cargo test -p doggy-dns-core`。
- **工作区混有用户的 `[control]` 样例配置改动（`config/doggy-dns.toml`），任何提交都不得 stage 它。**
- 分支从 `origin/main` 切出；本地 main 若落后先 `git fetch` 核对。

---

### Task 0: 提交已有的 negative_max_ttl 钳制

**Files:**
- Modify(已在工作区): `crates/doggy-dns-plugin/src/builtin/forward.rs:53`、`crates/doggy-dns-plugin/src/builtin/native.rs:26`、`docs/configuration.md:83`

**Interfaces:**
- Produces: `ForwardAuthority::new` 构建的 resolver 现在 `opts.negative_max_ttl = Some(max_ttl)`（hickory 缓存层封顶，本计划后续任务的源头语义依赖它不为 None 的直觉一致性，代码上无耦合）。

- [ ] **Step 1: 切分支（保留工作区改动带过去）**

```bash
git fetch origin
git status --short            # 确认只有已知改动：两个 builtin、configuration.md、config/doggy-dns.toml
git switch -c feat/negative-soa-passthrough origin/main
```

- [ ] **Step 2: 只 stage 三个相关文件并提交**

```bash
git add crates/doggy-dns-plugin/src/builtin/forward.rs \
        crates/doggy-dns-plugin/src/builtin/native.rs \
        docs/configuration.md
git commit -m "$(cat <<'EOF'
fix(plugin): cap resolver negative cache TTL at max_ttl

The hickory resolver keeps an upstream negative for as long as the
upstream SOA computes it (hickory's unset bound is 24h), while every
positive was already clamped to max_ttl. Reuse that bound for negatives
so a removed upstream record stops being invisible after one window.
EOF
)"
```

- [ ] **Step 3: 门控**

```bash
cargo fmt --all -- --check
cargo clippy -p doggy-dns-plugin --all-features --all-targets -- -D warnings
cargo test -p doggy-dns-plugin
```

Expected: 全绿（已在评审时本地跑过一遍，此处防切分支丢改动）。此修复无新增测试：钳制发生在 hickory `cache.rs` 的 `upsert_clamped_ttl`，其自身以 `test_negative_max_ttl` 覆盖；本仓库端到端验证需要 mock 上游 + 跨越 300s 等待，不实际。PR 描述注明这一点。

---

### Task 1: ForwardAuthority 外发钳制后的 NoRecordsFound

**Files:**
- Modify: `crates/doggy-dns-plugin/src/builtin/forward.rs`
- Test: `crates/doggy-dns-plugin/tests/forward_test.rs`

**Interfaces:**
- Consumes: hickory `Resolver::lookup` 的 `Err(NetError::Dns(DnsError::NoRecordsFound(NoRecords)))`（`soa: Option<Box<Record<SOA>>>`、`negative_ttl: Option<u32>`，缓存命中时已按 elapsed 递减）。
- Produces: `ForwardAuthority` 在**上游负答案带 SOA** 时返回 `LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(...)))))`，其中 `soa.ttl == soa.data().minimum == negative_ttl == min(上游 negative_ttl, max_ttl)`；无 SOA 时维持旧映射。`ForwardAuthority::from_resolver(resolver, upstream_count, max_ttl: Duration)`（新签名，Task 2/3 的测试不改它）。

- [ ] **Step 1: 写失败的测试（先扩 mock，再断新变体）**

在 `crates/doggy-dns-plugin/tests/forward_test.rs` 追加（imports 增补：`use hickory_proto::op::{DnsRequestMeta, ...}` 不需要，复用现有；新增 `use hickory_proto::rr::rdata::SOA;` 与 `use hickory_server::net::{DnsError, NetError, NoRecords};`）：

```rust
/// Spawn a UDP DNS server that answers every query with `rcode` and an
/// authoritative-section SOA (owner `zone`, record TTL `soa_ttl`, RDATA
/// MINIMUM `soa_minimum`).
async fn spawn_mock_dns_soa(rcode: ResponseCode, zone: &str, soa_ttl: u32, soa_minimum: u32) -> SocketAddr {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("failed to bind mock DNS socket");
    let addr = socket.local_addr().expect("failed to read mock DNS addr");
    let zone_name = Name::from_str(zone).expect("valid mock zone");

    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, src)) = socket.recv_from(&mut buf).await else {
                break;
            };
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };

            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = request.metadata.recursion_desired;
            response.metadata.recursion_available = true;
            response.metadata.authoritative = true;
            response.metadata.response_code = rcode;
            response.add_query(query);
            let soa = Record::from_rdata(
                zone_name.clone(),
                soa_ttl,
                SOA::new(
                    zone_name.clone(),
                    Name::from_str("admin.test.").expect("valid admin name"),
                    1,
                    3600,
                    600,
                    86400,
                    soa_minimum,
                ),
            );
            response.add_name_server(soa);

            let bytes = response.to_vec().expect("failed to encode mock response");
            let _ = socket.send_to(&bytes, src).await;
        }
    });

    addr
}

#[tokio::test]
async fn forward_negative_soa_is_carried_out_clamped() {
    // Upstream says "negative for an hour"; forward_to caps the plugin at 60s.
    let upstream =
        spawn_mock_dns_soa(ResponseCode::NXDomain, "test.", 3600, 3600).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::A, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
        DnsError::NoRecordsFound(no_records),
    )))) = result
    else {
        panic!("a negative answer with an upstream SOA must carry it out: {result}");
    };
    assert_eq!(no_records.response_code, ResponseCode::NXDomain);
    assert_eq!(no_records.negative_ttl, Some(60));
    let soa = no_records.soa.expect("SOA must ride along");
    assert_eq!(soa.ttl(), 60, "record TTL must be clamped to max_ttl");
    assert_eq!(soa.data().minimum, 60, "RDATA MINIMUM must be clamped too");
}

#[tokio::test]
async fn forward_nodata_soa_is_clamped_the_same_way() {
    let upstream = spawn_mock_dns_soa(ResponseCode::NoError, "test.", 3600, 3600).await;
    let authority = forward_to(upstream).await;

    let name = LowerName::from(Name::from_str("no-data.test.").unwrap());
    let result = authority
        .lookup(&name, RecordType::AAAA, None, LookupOptions::default())
        .await;

    let LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
        DnsError::NoRecordsFound(no_records),
    )))) = result
    else {
        panic!("NODATA with an upstream SOA must carry it out: {result}");
    };
    assert_eq!(no_records.response_code, ResponseCode::NoError);
    assert_eq!(no_records.negative_ttl, Some(60));
}
```

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p doggy-dns-plugin --test forward_test -- forward_negative_soa_is_carried_out_clamped forward_nodata_soa_is_clamped_the_same_way
```

Expected: FAIL（panic 消息 "must carry it out"），因为现在返回的是 `ResponseCode(NXDomain)` / `NameExists` 裸变体。

- [ ] **Step 3: 实现**

`forward.rs` 改动三处。结构体与构造（`new` 传入，`from_resolver` 扩参）：

```rust
use hickory_server::net::{DnsError, NetError, NoRecords};

pub struct ForwardAuthority {
    resolver: Resolver<TokioRuntimeProvider>,
    origin: LowerName,
    upstream_count: usize,
    max_ttl: Duration,
}
```

`new` 内 `Ok(Self::from_resolver(resolver, upstream_count, max_ttl))`；`from_resolver` 签名 `pub fn from_resolver(resolver: Resolver<TokioRuntimeProvider>, upstream_count: usize, max_ttl: Duration) -> Self`。

钳制助手（放在 `classify_error` 旁）：

```rust
/// Rebuild an upstream negative so the emitted SOA cannot outlive our own
/// `max_ttl`: both the record TTL and the RDATA MINIMUM are capped, so even
/// a client that reads only the MINIMUM field gets our window, not the
/// zone's. `negative_ttl` is already the resolver's remaining time on a
/// cache hit, so this clamps fresh and decayed values alike.
fn clamp_negative_soa(no_records: &NoRecords, max_ttl: Duration) -> NoRecords {
    let cap = max_ttl.as_secs().min(u64::from(u32::MAX)) as u32;
    let ttl = no_records.negative_ttl.unwrap_or(cap).min(cap);
    let soa = no_records.soa.as_ref().map(|soa| {
        let mut rdata = soa.data().clone();
        rdata.minimum = rdata.minimum.min(ttl);
        Box::new(Record::from_rdata(soa.name().clone(), ttl, rdata))
    });
    NoRecords {
        soa,
        negative_ttl: Some(ttl),
        ..no_records.clone()
    }
}
```

`lookup` 的 `Err(e)` 臂，日志之后、`Continue/Break` 选择之前，替换 `lookup_error`：

```rust
let lookup_error = match &e {
    NetError::Dns(DnsError::NoRecordsFound(no_records)) if no_records.soa.is_some() => {
        LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(
            clamp_negative_soa(no_records, self.max_ttl),
        )))
    }
    _ => lookup_error,
};
```

更新既有调用方 `crates/doggy-dns-plugin/tests/forward_test.rs` 的 `forward_transport_failure_is_a_provisional_servfail`：`ForwardAuthority::from_resolver(builder.build().expect("failed to build test resolver"), 1, Duration::from_secs(60))`。跑 `grep -rn "ForwardAuthority::from_resolver" crates` 确认无其它调用点后再提交。

- [ ] **Step 4: 运行本文件全部测试**

```bash
cargo test -p doggy-dns-plugin --test forward_test
```

Expected: 新 2 条 PASS；`forward_maps_upstream_nxdomain` / `forward_maps_upstream_nodata` 仍 PASS（无 SOA 的 mock 走旧映射）；其余不回归。

- [ ] **Step 5: 红测自证（防"测试没钉住钳制"）**

把 `clamp_negative_soa` 的 `min(cap)` 临时去掉跑 Step 4 —— 两条新测试必须变红（ttl 3600 ≠ 60），随后恢复。再跑 `grep -n "SOA::new" crates/doggy-dns-plugin/src/builtin/forward.rs` 无输出、确认 SOA 构造只存在于测试 mock，属预期。

- [ ] **Step 6: 提交**

```bash
cargo fmt --all && cargo clippy -p doggy-dns-plugin --all-features --all-targets -- -D warnings
git add crates/doggy-dns-plugin/src/builtin/forward.rs crates/doggy-dns-plugin/tests/forward_test.rs
git commit -m "feat(plugin): carry the upstream negative SOA out of forward, clamped to max_ttl"
```

---

### Task 2: AuthorityChain 把上游 SOA 送进 ResolveResult

**Files:**
- Modify: `crates/doggy-dns-plugin/src/authority_chain.rs:156-186`（`negative_soa`）
- Test: `crates/doggy-dns-plugin/tests/authority_chain_test.rs`

**Interfaces:**
- Consumes: Task 1 产出的 `LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound))`。
- Produces: `ResolveResult.soa: Option<Arc<Record>>` 对**非权威** handler 的 `Break(Err)/Continue(Err)` 也可为 `Some`（内容 = 错误里钳制后的 SOA，转成 `Record<RData>`）；权威 handler 的 apex 缓存路径逐行为不变。

- [ ] **Step 1: 写失败的测试**

在 `authority_chain_test.rs` 追加（imports 增补 `use hickory_proto::op::Query;`、`use hickory_server::net::{DnsError, NetError, NoRecords};`，SOA 已导入）：

```rust
/// An external handler that breaks with a clamped upstream negative, the way
/// `forward` does after carrying the SOA out of the resolver.
fn external_negative_soa() -> MockZoneHandler {
    MockZoneHandler::new(ZoneType::External, ".", |_, _, _, _| {
        let soa = Record::from_rdata(
            Name::from_str("test.").unwrap(),
            60,
            SOA::new(
                Name::from_str("test.").unwrap(),
                Name::from_str("admin.test.").unwrap(),
                1,
                3600,
                600,
                86400,
                60,
            ),
        );
        let no_records = NoRecords {
            query: Box::new(Query::new()),
            soa: Some(Box::new(soa)),
            ns: None,
            negative_ttl: Some(60),
            response_code: ResponseCode::NXDomain,
            authorities: None,
        };
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        ))))
    })
}

#[tokio::test]
async fn non_authoritative_negative_surfaces_its_soa() {
    let chain = AuthorityChain::new(vec![("forward".to_string(), Arc::new(external_negative_soa()))]);
    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = chain.resolve(&name, RecordType::A, None).await;

    let soa = result.soa.expect("the carried SOA must reach the resolve result");
    assert_eq!(soa.record_type(), RecordType::SOA);
    assert_eq!(soa.ttl(), 60);
    assert!(!result.authoritative, "an external handler does not own the answer");
}

#[tokio::test]
async fn bare_nxdomain_error_still_carries_no_soa() {
    let chain = AuthorityChain::new(vec![("forward".to_string(), Arc::new(external_nxdomain()))]);
    let name = LowerName::from(Name::from_str("missing.test.").unwrap());
    let result = chain.resolve(&name, RecordType::A, None).await;
    assert!(result.soa.is_none());
}
```

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p doggy-dns-plugin --test authority_chain_test -- non_authoritative_negative_surfaces_its_soa
```

Expected: FAIL（`soa` 为 `None`，`negative_soa` 现在对非权威直接早退）。

- [ ] **Step 3: 实现**

`authority_chain.rs` 重写 `negative_soa` 的前半段（imports 增补 `use hickory_proto::rr::RData;`、`use hickory_server::net::{DnsError, NetError};`；`Record`、`LowerName` 等沿用文件头现有导入）：

```rust
async fn negative_soa(
    entry: &NamedHandler,
    authoritative: bool,
    result: &LookupControlFlow<AuthLookup>,
    request_info: Option<&RequestInfo<'_>>,
) -> Option<Arc<Record>> {
    let error = match result {
        LookupControlFlow::Continue(Err(error)) | LookupControlFlow::Break(Err(error)) => error,
        _ => return None,
    };

    if !authoritative {
        // An external negative brings its own SOA (already clamped by the
        // authority); an apex lookup would name a zone nobody owns here.
        // A SERVFAIL-family error is not a NoRecordsFound and carries nothing.
        if let LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound(no_records))) = error {
            return no_records.soa.as_ref().map(|soa| {
                Arc::new(Record::from_rdata(
                    soa.name().clone(),
                    soa.ttl(),
                    RData::SOA(soa.data().clone()),
                ))
            });
        }
        return None;
    }

    match entry.apex_soa.get() {
        // …原有 apex 缓存逻辑逐行保留…
    }
}
```

- [ ] **Step 4: 运行确认通过（含 nacos apex 回归）**

```bash
cargo test -p doggy-dns-plugin --test authority_chain_test
```

Expected: 新 2 条 PASS；原权威/negative/deferred 用例全绿。

- [ ] **Step 5: 提交**

```bash
cargo fmt --all && cargo clippy -p doggy-dns-plugin --all-features --all-targets -- -D warnings
git add crates/doggy-dns-plugin/src/authority_chain.rs crates/doggy-dns-plugin/tests/authority_chain_test.rs
git commit -m "feat(plugin): surface the carried negative SOA on non-authoritative resolve results"
```

---

### Task 3: handler 线级断言（SOA 到达响应）

**Files:**
- Test: `crates/doggy-dns-core/tests/handler_test.rs`

**Interfaces:**
- Consumes: Task 2 的 `ResolveResult.soa`；`send_lookup_error` 已有的 `soa` 形参（[handler/mod.rs:186](file:///Users/cherishcai/opensource/doggy-dns/crates/doggy-dns-core/src/handler/mod.rs#L186)）。
- Produces: 无（本任务零生产代码，钉住链路端到端行为）。

- [ ] **Step 1: 写测试**

照抄 `external_negative_soa` mock（Task 2 Step 1 的整段代码，连同其 imports）到 `handler_test.rs`，追加：

```rust
#[tokio::test]
async fn forward_negative_soa_reaches_the_wire() {
    let chain = AuthorityChain::new(vec![(
        "forward".to_string(),
        Arc::new(external_negative_soa()),
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false));

    let request = make_dns_request("missing.test.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    let message = mock.message().expect("response captured");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        !message.metadata.authoritative,
        "forward does not own the answer"
    );
    let soas = soa_records(&message);
    assert_eq!(soas.len(), 1, "the carried SOA must be emitted once");
    assert_eq!(soas[0].ttl(), 60);
}
```

`soa_records` 辅助函数已存在于同文件（handler_test.rs:468），直接复用。

- [ ] **Step 2: 运行确认通过**

```bash
cargo test -p doggy-dns-core --test handler_test -- forward_negative_soa_reaches_the_wire
```

Expected: PASS（Task 2 后管道已通；若 FAIL，说明 `send_error`/`build` 消费点有断链，按报错回查 Task 2 产出类型而非改本测试）。

- [ ] **Step 3: 红测自证**

临时把 Task 2 的提取分支改成 `return None;` 跑本测试应变红（`soas.len() == 0`），恢复。跑全量：

```bash
cargo test -p doggy-dns-core
```

Expected: 全绿；nacos 权威负响应与 XDP payload 用例（`handler_authoritative_nxdomain_is_cached_for_xdp`）不受影响——`soa` 槽在权威路径语义未变。

- [ ] **Step 4: 提交**

```bash
git add crates/doggy-dns-core/tests/handler_test.rs
git commit -m "test(core): pin the forward negative SOA reaching the wire response"
```

---

### Task 4: 文档同步 + 全量门控 + PR

**Files:**
- Modify: `docs/configuration.md:82-83`、`docs/architecture.md:32-34,66-69`、`AGENTS.md`（AuthorityChain 段）

**Interfaces:**
- Consumes: Task 1-3 的最终行为。
- Produces: 无代码接口。

- [ ] **Step 1: configuration.md**

`max_ttl` 注释改为（native 块那一处即可，forward 块跟随）：

```toml
max_ttl = 300             # seconds, default 300; also caps the negative (NXDOMAIN/NODATA)
                          # cache — hickory's entry TTL and the emitted SOA's TTL
```

- [ ] **Step 2: architecture.md**

§"Response flags and negative caching"（32-34 行）末句后追加：

```markdown
   `forward` negatives instead carry the upstream's own SOA copy with its TTL
   (record and RDATA MINIMUM) clamped to the plugin's `max_ttl`, so downstream
   negative caching runs on our window; an upstream negative without an SOA
   emits none, and `native`'s negatives stay `Skip` by design.
```

`ForwardAuthority keeps upstream semantics` 段（66-69 行）在 "final negatives" 句后补一句：`so a negative that arrives with an SOA is answered with that SOA, TTL-clamped.`（保持该行宽度 ≤100。）

- [ ] **Step 3: AGENTS.md**

Request Processing Pipeline 的 AuthorityChain 描述里，"an all-`Skip` chain returns `NXDomain`" 之后插入：`Negative answers carry an SOA: the zone apex for an authoritative handler, the upstream's clamped copy (≤ max_ttl) for forward; `native`'s `Skip` drops its negatives by design.`（CLAUDE.md 是 AGENTS.md 的符号链接，只改 AGENTS.md。）

- [ ] **Step 4: 全量门控**

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```

Expected: 全绿。`forward_resolves_known_domain` 需外网（8.8.8.8），若本机不通记录原因并在 PR body 注明，不得删测试。

- [ ] **Step 5: 确认无越权文件后推分支、开 PR**

```bash
git status --short   # 只剩 config/doggy-dns.toml（用户自有改动，不 stage）
git push -u origin feat/negative-soa-passthrough
gh pr create --title "feat(plugin): emit clamped upstream SOA on forward negatives" --body "$(cat <<'EOF'
## Summary
- Cap the hickory resolver's negative cache at `max_ttl` (it defaulted to 24h); one knob, no new config field.
- `forward` now returns upstream NXDOMAIN/NODATA as `NoRecordsFound` carrying the SOA, with record TTL and RDATA MINIMUM clamped to `max_ttl`.
- `AuthorityChain` surfaces that SOA on non-authoritative resolve results; `send_lookup_error` emits it into the response and the XDP payload (existing plumbing, wire-tested).
- `native` (Skip) and the all-`Skip` NXDOMAIN stay SOA-less by design.

## Test plan
- [x] `forward_test`: mock upstream with SOA(3600) → Break(Err(NoRecordsFound)) with ttl/minimum/negative_ttl == 60 (max_ttl); NODATA arm same; no-SOA mocks keep the old variants
- [x] `authority_chain_test`: non-authoritative SOA surfaces; bare `ResponseCode(NXDomain)` still carries None
- [x] `handler_test`: sent response has exactly one SOA at ttl 60, AA=0
- [x] `cargo clippy --all-features --all-targets -D warnings`, `cargo test --workspace`, `cargo bench --no-run`
- Negative-TTL clamp inside hickory is not re-tested here: it lives in `cache.rs::upsert_clamped_ttl` (covered upstream by `test_negative_max_ttl`); e2e proof would need a >300s wait.
EOF
)"
```

---

## Self-review 记录（写作时已核）

- 设计决策 1-5 各有任务承接：1→Task 0/1，2、3→显式"不改"声明（Task 3 Step 3、Task 4 Step 2/3 文档措辞），4→Task 1 Step 3，5→Task 1 Step 3 的 `if no_records.soa.is_some()` 守卫。
- 跨任务类型一致：`LookupError::NetError(NetError::Dns(DnsError::NoRecordsFound))` 与 `ResolveResult.soa: Option<Arc<Record>>`（`Record<RData>`）三处签名核对过 hickory-net `NoRecords` 字段（`soa: Option<Box<Record<SOA>>>`）与 `SOA::new` 七参（对齐 nacos `build_soa_record` 现用调用）。
- 无占位符；所有测试代码含完整断言。
