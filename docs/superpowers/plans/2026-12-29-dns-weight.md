# DNS 域名级权重解析 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** SQL zone 的 A/AAAA 按域名开关与记录权重解析：SQL 返回全量带权记录，用户态每次响应抽样返回 1 条，并绕过 XDP 缓存；TTL 由管控台/运维在开启权重模式时调低 `rrsets.ttl`，服务端不钳制。

**Architecture:** `names.weighted` 域名开关 + `records.weight` 权重。SQL `query::answer` 不预先选择，返回 `AuthorityResponse::Weighted { answers, additionals, start, weights, overlay }`（含 CNAME 前缀，记录 TTL 保持 `rrsets.ttl`）。lazy cache 缓存全量 `CachedValue::Weighted`，snapshot 同样返回全量候选；`doggy-dns-core` 在 `send_response` 中每条响应调用 `resolve_weighted` 抽 1 条，并把 `bypass_xdp = true` 传给 `emit`，使 `xdp_admission = Some(Rejected)`、不写 XDP 缓存。

**Tech Stack:** Rust edition 2024、hickory-proto / hickory-server、sqlx（SQLite / PostgreSQL / MySQL）、tokio。

**Spec:** `docs/superpowers/specs/2026-12-29-dns-weight-design.md`

> **实现后 review 偏差（以最终代码与 `docs/contracts/` 为准）：**
> - `ZoneStore::name_weighted` 未保留：开关判定并入 `SqlStore::load_records`
>   的同一条 SQL（聚合 `names.weighted`），非 A/AAAA 查询不读取该聚合。
> - wildcard/CNAME 链通过 `AnswerChoice`/`RecordSet::into_vec_and_weights`
>   直接取走 `Vec`，避免 Arc↔Vec 二次拷贝；`resolve_weighted` 单候选直接复用原 `Arc`。
> - XDP 权重绕过在无 payload 的 `Rejected` 结果上通过
>   `RequestOutcome::resolve_retire_admission` 仍可 retire 过期 stale 条目；
>   additional 胶水的 `records.weight` 也做校验。

## Global Constraints

- 改行为时同步修改回归测试、契约文件与受影响文档（`AGENTS.md`）。
- 禁止 `.unwrap()`（测试 crate 根需 `#![allow(clippy::disallowed_methods)]`）、`std::time::Instant`、`std::thread::sleep`、`std::env::set_var/remove_var`。
- `rustfmt.toml` edition 2024，max width 100；`cargo clippy --all-features --all-targets -- -D warnings` 必须通过。
- schema 列：`names.weighted INTEGER NOT NULL DEFAULT 0 CHECK (weighted IN (0, 1))`；`records.weight INTEGER NOT NULL DEFAULT 1 CHECK (weight BETWEEN 0 AND 100)`。三份 schema 同步（Postgres/MySQL 用 BIGINT）。
- `MAX_RECORD_WEIGHT = 100`，权重和用 `u64`；权重按记录顺序累加，`weight = 0` 永不选中，全 0 在 SQL 阶段直接返回 NODATA / ChainedNegative。
- 开关取 view 行或 default 行任一 `weighted = 1`；判定使用存储 RRset 的 owner name（wildcard 用通配名、CNAME 链用链终点）。
- 仅 A/AAAA 回答 RRset 抽样；`additional` 胶水、referral、full `ANY` 不抽样、不剔除 0 权重。
- TTL 不在服务端修改：记录沿用 `rrsets.ttl`；短 TTL 由管控台/运维在开启权重模式时设置。
- 权重回答必须绕过 XDP 缓存写路径（`XdpAdmission::Rejected`，不产生 XDP payload）。
- 遵循 SQL 现有错误处理：非法值 lazy 返回 `invalid_zone`，snapshot 构建拒绝 zone。

## File Structure

| 文件 | 职责 |
|---|---|
| `crates/doggy-dns-sql/schema*.sql` | `names.weighted`、`records.weight` 列与 CHECK |
| `crates/doggy-dns-sql/src/limits.rs` | `MAX_RECORD_WEIGHT` |
| `crates/doggy-dns-plugin/src/weight.rs`（新）、`response.rs` | 权重抽样纯函数与 RNG；`AuthorityResponse::Weighted`、`resolve_weighted`、`enter_chain` |
| `crates/doggy-dns-core/src/handler/response.rs` | `Weighted` 响应分支；`emit`/`gate_plan` 的 `bypass_xdp` 与 `Rejected` admission |
| `crates/doggy-dns-sql/src/lazy/{cache.rs}`、`lazy/handler/{mod.rs,resolve.rs}` | `CachedValue::Weighted`、retired 匹配 |
| `crates/doggy-dns-sql/src/query.rs` | `RecordSet` 权重、`AnswerChoice`、`Weighted` 构造、全 0 NODATA |
| `crates/doggy-dns-sql/src/store.rs` | lazy 读取/校验 `weight`、`load_records` 内联 `names.weighted` 聚合 SQL |
| `crates/doggy-dns-sql/src/zone.rs` | snapshot 读取/校验 `names.weighted`、`records.weight`、bytes |
| `crates/doggy-dns-sql/src/snapshot.rs` | `ViewData.weighted_names`、`SnapshotRrset` 携带权重 |
| `crates/doggy-dns-sql/tests/common/mod.rs` | 权重夹具助手 |
| `crates/doggy-dns-sql/tests/sqlite_contract_test.rs` | schema 列/CHECK 契约测试 |
| `crates/doggy-dns-sql/tests/weight_test.rs`（新） | lazy / snapshot / core 抽样与 XDP 绕过测试 |
| `docs/contracts/*.md`、`docs/sql-zones.md`、`docs/views.md`、`docs/xdp.md` | 契约与指南同步 |

---

### Task 1: Schema 列、上限常量与测试夹具

**Files:**
- Modify: `crates/doggy-dns-sql/schema.sql`, `schema.postgres.sql`, `schema.mysql.sql`
- Modify: `crates/doggy-dns-sql/src/limits.rs`
- Modify: `crates/doggy-dns-sql/tests/common/mod.rs`
- Test: `crates/doggy-dns-sql/tests/sqlite_contract_test.rs`

**Interfaces:**
- Produces: `MAX_RECORD_WEIGHT: u32 = 100`；schema 中 `names.weighted`、`records.weight`；测试助手 `set_name_weighted`、`insert_rrset_weighted`。

- [ ] **Step 1: 写失败的 schema 契约测试**

在 `sqlite_contract_test.rs` 末尾追加：

```rust
#[tokio::test]
async fn the_schema_defaults_and_bounds_weight_columns() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;

    let bad_switch = sqlx::query(
        "INSERT INTO names (zone_id, name, is_cut, weighted) \
         VALUES (?1, 'bad.example.com.', 0, 2)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await;
    assert!(bad_switch.is_err(), "weighted must be 0 or 1");

    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    let switch: i64 = sqlx::query_scalar(
        "SELECT weighted FROM names WHERE zone_id = ?1 AND name = 'www.example.com.'",
    )
    .bind(zone_id)
    .fetch_one(&mut conn)
    .await
    .expect("read name switch");
    assert_eq!(switch, 0);

    sqlx::query(
        "INSERT INTO rrsets (zone_id, name, record_type, ttl) \
         VALUES (?1, 'www.example.com.', 1, 60)",
    )
    .bind(zone_id)
    .execute(&mut conn)
    .await
    .expect("insert rrset");
    let rrset_id: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
        .fetch_one(&mut conn)
        .await
        .expect("rrset id");
    for (ordinal, weight) in [(0i64, -1i64), (1, 101)] {
        let result = sqlx::query(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) \
             VALUES (?1, ?2, x'00000000', ?3)",
        )
        .bind(rrset_id)
        .bind(ordinal)
        .bind(weight)
        .execute(&mut conn)
        .await;
        assert!(result.is_err(), "weight {weight} must be rejected");
    }
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, 0, x'00000000')")
        .bind(rrset_id)
        .execute(&mut conn)
        .await
        .expect("default weight record");
    let weight: i64 =
        sqlx::query_scalar("SELECT weight FROM records WHERE rrset_id = ?1 AND ordinal = 0")
            .bind(rrset_id)
            .fetch_one(&mut conn)
            .await
            .expect("read weight");
    assert_eq!(weight, 1);
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-sql --test sqlite_contract_test the_schema_defaults_and_bounds_weight_columns -v`
Expected: FAIL，`weighted` column 不存在。

- [ ] **Step 3: 修改三份 schema**

`schema.sql`：

```sql
CREATE TABLE names (
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    view        TEXT NOT NULL DEFAULT 'default'
                CHECK (view <> '' AND view = lower(view)),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    is_cut      INTEGER NOT NULL DEFAULT 0,
    weighted    INTEGER NOT NULL DEFAULT 0
                CHECK (weighted IN (0, 1)),
    PRIMARY KEY (zone_id, view, name)
);

CREATE TABLE records (
    rrset_id     INTEGER NOT NULL REFERENCES rrsets(id),
    ordinal      INTEGER NOT NULL,
    rdata        BLOB NOT NULL,
    weight       INTEGER NOT NULL DEFAULT 1
                 CHECK (weight BETWEEN 0 AND 100),
    PRIMARY KEY (rrset_id, ordinal)
);
```

`schema.postgres.sql` 与 `schema.mysql.sql` 的 `names` 加
`weighted BIGINT NOT NULL DEFAULT 0 CHECK (weighted IN (0, 1)),`，
`records` 加 `weight BIGINT NOT NULL DEFAULT 1 CHECK (weight BETWEEN 0 AND 100),`。

- [ ] **Step 4: 添加常量与测试夹具助手**

`src/limits.rs` 追加：

```rust
pub(crate) const MAX_RECORD_WEIGHT: u32 = 100;
```

`tests/common/mod.rs` 追加：

```rust
/// 开启或关闭一个 `(zone, view, name)` 的权重模式开关；names 行必须已存在。
pub async fn set_name_weighted(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    weighted: bool,
) {
    let updated = sqlx::query(
        "UPDATE names SET weighted = ?1 WHERE zone_id = ?2 AND view = ?3 AND name = ?4",
    )
    .bind(i64::from(weighted))
    .bind(zone_id)
    .bind(view)
    .bind(name)
    .execute(&mut *conn)
    .await
    .expect("set name weighted");
    assert_eq!(updated.rows_affected(), 1, "names row must exist");
}

/// 插入带显式 `(weight, rdata)` 的 RRset，按切片顺序写入 ordinal。
pub async fn insert_rrset_weighted(
    conn: &mut SqliteConnection,
    zone_id: i64,
    view: &str,
    name: &str,
    record_type: RecordType,
    ttl: i64,
    entries: &[(i64, RData)],
) {
    let rrset_id = sqlx::query(
        "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(zone_id)
    .bind(view)
    .bind(name)
    .bind(i64::from(u16::from(record_type)))
    .bind(ttl)
    .execute(&mut *conn)
    .await
    .expect("insert weighted rrset")
    .last_insert_rowid();
    for (ordinal, (weight, rdata)) in entries.iter().enumerate() {
        sqlx::query(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(rrset_id)
        .bind(ordinal as i64)
        .bind(rdata::encode(rdata).expect("encode rdata"))
        .bind(weight)
        .execute(&mut *conn)
        .await
        .expect("insert weighted record");
    }
}
```

- [ ] **Step 5: 运行测试确认通过并提交**

Run: `cargo test -p doggy-dns-sql --test sqlite_contract_test the_schema_defaults_and_bounds_weight_columns -v`
Expected: PASS。

```bash
git add crates/doggy-dns-sql/schema.sql crates/doggy-dns-sql/schema.postgres.sql crates/doggy-dns-sql/schema.mysql.sql crates/doggy-dns-sql/src/limits.rs crates/doggy-dns-sql/tests/common/mod.rs crates/doggy-dns-sql/tests/sqlite_contract_test.rs
git commit -m "feat(sql): add name weight switch and record weight columns"
```

---

### Task 2: 权重响应模型、用户态抽样与 XDP 绕过

**Files:**
- Create: `crates/doggy-dns-plugin/src/weight.rs`
- Modify: `crates/doggy-dns-plugin/src/lib.rs`, `crates/doggy-dns-plugin/src/response.rs`
- Modify: `crates/doggy-dns-sql/src/explain.rs`, `crates/doggy-dns-sql/src/lazy/cache.rs`, `crates/doggy-dns-sql/src/lazy/handler/mod.rs`, `crates/doggy-dns-sql/src/lazy/handler/resolve.rs`
- Modify: `crates/doggy-dns-core/src/handler/response.rs`
- Test: `crates/doggy-dns-core/tests/handler_test.rs`

**Interfaces:**
- Produces: `AuthorityResponse::Weighted { answers, additionals, start, weights, overlay }`；`doggy_dns_plugin::response::resolve_weighted(&Arc<[Record]>, usize, &[u32]) -> Arc<[Record]>`；`CachedValue::Weighted`；core 的 `emit(..., bypass_xdp: bool)` 与 `gate_plan(..., xdp_bypass: bool)`。

- [ ] **Step 1: 写失败的 plugin 单元测试与 core 绕过测试**

在 `crates/doggy-dns-plugin/src/response.rs` 末尾增加测试模块：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::RData;
    use hickory_proto::rr::rdata::A;
    use std::net::Ipv4Addr;

    fn a_record(octet: u8) -> Record {
        Record::from_rdata(
            hickory_proto::rr::Name::from_ascii("www.example.com.").expect("name"),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, octet))),
        )
    }

    #[test]
    fn resolve_weighted_keeps_prefix_and_picks_one_positive_record() {
        let records: Arc<[Record]> = vec![a_record(1), a_record(2), a_record(3)].into();
        let selected = resolve_weighted(&records, 1, &[0, 7]);
        assert_eq!(selected.len(), 2, "prefix plus one selected record");
        assert_eq!(selected[0].data, records[0].data);
        assert_eq!(selected[1].data, records[2].data);
    }

    #[test]
    fn resolve_weighted_falls_back_for_malformed_or_all_zero_weights() {
        let records: Arc<[Record]> = vec![a_record(1), a_record(2)].into();
        let malformed = resolve_weighted(&records, 0, &[1]);
        assert_eq!(malformed.len(), 2);
        let zero = resolve_weighted(&records, 0, &[0, 0]);
        assert_eq!(zero.len(), 2);
    }

    #[test]
    fn enter_chain_marks_weighted_overlay_non_authoritative() {
        let answers: Arc<[Record]> = vec![a_record(1)].into();
        let flow = enter_chain(
            false,
            Ok(AuthorityResponse::Weighted {
                answers,
                additionals: [].into(),
                start: 0,
                weights: vec![1].into(),
                overlay: false,
            }),
        );
        let LookupControlFlow::Break(Ok(AuthorityResponse::Weighted { overlay, .. })) = flow
        else {
            panic!("weighted overlay must break the chain as Weighted");
        };
        assert!(overlay, "overlay flag set for a non-authoritative owner");
    }
}
```

在 `crates/doggy-dns-core/tests/handler_test.rs` 的 imports 中加入
`use doggy_dns_plugin::XdpAdmission;`（若未导出则从 `doggy_dns_plugin::xdp::XdpAdmission` 引入），并追加：

```rust
struct WeightedAuthority;

#[async_trait::async_trait]
impl AuthorityHandler for WeightedAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if record_type != RecordType::A {
            return LookupControlFlow::Skip;
        }
        let owner = Name::from(name.clone());
        let record = |octet: u8| {
            Record::from_rdata(
                owner.clone(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, octet))),
            )
        };
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers: vec![record(1), record(2)].into(),
            additionals: [].into(),
            start: 0,
            weights: vec![0, 5].into(),
            overlay: false,
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn weighted_answer_selects_one_record_and_bypasses_xdp() {
    let chain = AuthorityChain::new(vec![(
        "weighted".to_string(),
        Arc::new(WeightedAuthority) as Arc<dyn AuthorityHandler>,
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    );
    let request = make_dns_request("www.example.com.", RecordType::A);
    let mock = CapturingHandler::new();
    let _info = handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;

    assert_eq!(mock.response_code(), Some(ResponseCode::NoError));
    let message = mock.message().expect("response");
    assert_eq!(message.answers.len(), 1, "weighted answer selects one record");
    assert_eq!(
        message.answers[0].data,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))
    );
    let outcome = capture.outcome().expect("outcome not captured");
    assert_eq!(
        outcome.xdp_admission,
        Some(XdpAdmission::Rejected),
        "weighted answer must bypass the XDP cache"
    );
    assert!(
        outcome.response_bytes.is_none(),
        "no XDP payload for a weighted answer"
    );
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-plugin response::tests -v`
Expected: 编译失败（`Weighted` 变体不存在）。

- [ ] **Step 3: 添加 `weight.rs` 与 `AuthorityResponse::Weighted`**

创建 `crates/doggy-dns-plugin/src/weight.rs`：

```rust
//! Weighted record selection and the process-wide random stream.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Selects one index from `weights` using `roll` as the random draw.
/// Weight 0 never wins; `None` means every weight is zero.
pub(crate) fn pick_index(weights: &[u32], roll: u64) -> Option<usize> {
    let total: u64 = weights.iter().map(|&weight| u64::from(weight)).sum();
    if total == 0 {
        return None;
    }
    let mut remaining = roll % total;
    for (index, &weight) in weights.iter().enumerate() {
        let weight = u64::from(weight);
        if remaining < weight {
            return Some(index);
        }
        remaining -= weight;
    }
    None
}

pub(crate) fn pick_weighted(weights: &[u32]) -> Option<usize> {
    pick_index(weights, next_roll())
}

/// A process-wide SplitMix64 stream seeded from the clock and process id.
fn next_roll() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = *SEED.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32)
    });
    let step = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    splitmix64(seed.wrapping_add(step))
}

fn splitmix64(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::pick_index;

    #[test]
    fn boundaries_follow_cumulative_weights() {
        let weights = [2, 0, 3, 1];
        let picks: Vec<_> = (0..6).map(|roll| pick_index(&weights, roll)).collect();
        assert_eq!(
            picks,
            vec![Some(0), Some(0), Some(2), Some(2), Some(2), Some(3)]
        );
        assert_eq!(pick_index(&weights, 6), Some(0));
    }

    #[test]
    fn zero_weights_never_win_and_all_zero_is_none() {
        assert_eq!(pick_index(&[0, 5, 0, 5], 4), Some(1));
        assert_eq!(pick_index(&[0, 5, 0, 5], 5), Some(3));
        assert_eq!(pick_index(&[0, 0, 0], 7), None);
        assert_eq!(pick_index(&[], 0), None);
    }
}
```

在 `crates/doggy-dns-plugin/src/lib.rs` 模块声明处加 `mod weight;`。

`crates/doggy-dns-plugin/src/response.rs` 的 `AuthorityResponse` 增加变体：

```rust
    /// Positive weighted answer: `answers[start..]` is an A/AAAA RRset whose
    /// weights are `weights`, and the handler selects one positive-weight record
    /// per response and bypasses the XDP cache. `overlay` selects the AA/RA
    /// class after a non-authoritative chain conversion.
    Weighted {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
        start: usize,
        weights: Arc<[u32]>,
        overlay: bool,
    },
```

并在同文件添加公开选择函数：

```rust
/// Selects the weighted record for a `Weighted` response. Malformed metadata
/// or all-zero weights fall back to the full candidate slice; SQL guarantees
/// positive weights reach the handler.
pub fn resolve_weighted(answers: &Arc<[Record]>, start: usize, weights: &[u32]) -> Arc<[Record]> {
    let end = answers.len();
    if start > end || weights.len() != end - start {
        return Arc::clone(answers);
    }
    let Some(offset) = crate::weight::pick_weighted(weights) else {
        return Arc::clone(answers);
    };
    let mut selected = Vec::with_capacity(start + 1);
    selected.extend(answers[..start].iter().cloned());
    selected.push(answers[start + offset].clone());
    selected.into()
}
```

`enter_chain` 在 `Ok(_) => LookupControlFlow::Skip` 之前插入非权威权重分支：

```rust
        Ok(AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            ..
        }) => LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            overlay: true,
        })),
```

- [ ] **Step 4: 更新 SQL explain 与 lazy cache 支持 `Weighted`**

`crates/doggy-dns-sql/src/explain.rs` 的 `match response` 增加：

```rust
        AuthorityResponse::Weighted { overlay, .. } => (
            Some(ResultExplain {
                status: "NOERROR".to_string(),
                aa: authoritative && !overlay,
                ra: !authoritative || overlay,
            }),
            None,
        ),
```

`crates/doggy-dns-sql/src/lazy/cache.rs`：

1. `CachedValue` 增加：

```rust
    Weighted {
        answers: Arc<[Record]>,
        additionals: Arc<[Record]>,
        start: usize,
        weights: Arc<[u32]>,
    },
```

2. `to_response` 增加分支：

```rust
            Self::Weighted {
                answers,
                additionals,
                start,
                weights,
            } => AuthorityResponse::Weighted {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
                start: *start,
                weights: Arc::clone(weights),
                overlay: false,
            },
```

3. `bytes()` 的 `sections` match 增加：

```rust
            Self::Weighted {
                answers,
                additionals,
                weights,
                ..
            } => {
                section_bytes(answers)
                    + section_bytes(additionals)
                    + weights.len() * std::mem::size_of::<u32>()
            }
```

`crates/doggy-dns-sql/src/lazy/handler/mod.rs::cached_form` 在 `External` 前增加：

```rust
        AuthorityResponse::Weighted {
            answers,
            additionals,
            start,
            weights,
            ..
        } => Some((
            route.key(name, Slot::Typed(record_type)),
            CachedValue::Weighted {
                answers: Arc::clone(answers),
                additionals: Arc::clone(additionals),
                start: *start,
                weights: Arc::clone(weights),
            },
            min_ttl(answers)
                .into_iter()
                .chain(min_ttl(additionals))
                .min(),
        )),
```

`crates/doggy-dns-sql/src/lazy/handler/resolve.rs` 的 retired 判断增加：

```rust
                    CachedValue::Positive { .. }
                        | CachedValue::Weighted { .. }
                        | CachedValue::Referral { .. }
```

- [ ] **Step 5: 修改 core 响应路径（抽样 + XDP 绕过）**

`crates/doggy-dns-core/src/handler/response.rs`：

1. 导入 `resolve_weighted`：
   `use doggy_dns_plugin::response::{AuthorityResponse, resolve_weighted};`
2. `gate_plan` 签名增加 `xdp_bypass: bool`，admission 改为：

```rust
        let xdp_admission = if xdp_bypass {
            Some(XdpAdmission::Rejected)
        } else {
            xdp_cacheable.then(|| {
                xdp_cache_admission(request).map_or(XdpAdmission::Rejected, XdpAdmission::Admitted)
            })
        };
```

3. `emit` 签名增加 `bypass_xdp: bool`，并调整：

```rust
        let xdp_cacheable = self.xdp_enabled
            && !bypass_xdp
            && matches!(
                sections.response_code,
                ResponseCode::NoError | ResponseCode::NXDomain
            );
        let plan = self.gate_plan(request, sections, xdp_cacheable, bypass_xdp);
```

4. 所有既有 `self.emit(request, response_handle, &sections, ctx).await` 调用补 `false` 参数。
5. `send_response` 的 `match response` 增加：

```rust
            AuthorityResponse::Weighted {
                answers,
                additionals,
                start,
                weights,
                overlay,
            } => {
                let answers = resolve_weighted(&answers, start, &weights);
                let sections = Sections {
                    class: if overlay {
                        ResponseClass::Recursive
                    } else {
                        ResponseClass::Authoritative
                    },
                    response_code: ResponseCode::NoError,
                    answers: Records::borrowed(&answers),
                    authorities: Records::empty(),
                    additionals: Records::borrowed(&additionals),
                    soa: None,
                };
                self.emit(request, response_handle, &sections, ctx, true)
                    .await
            }
```

6. `emit_error` 中的 `self.gate_plan(request, &sections, xdp_cacheable)` 改为传入 `false` 作为 `xdp_bypass`。

- [ ] **Step 6: 运行测试**

Run:
```bash
cargo test -p doggy-dns-plugin -v
cargo test -p doggy-dns-core --test handler_test weighted_answer -v
cargo check --workspace --all-targets
```
Expected: PASS（其它 exhaustive `match AuthorityResponse` 编译错误按 `Weighted` 语义补全；不得用 `unreachable!()` 处理正常响应）。本任务结束时 SQL 尚未产生 `Weighted`，既有测试行为不变。

- [ ] **Step 7: Commit**

```bash
git add crates/doggy-dns-plugin/src/weight.rs crates/doggy-dns-plugin/src/lib.rs crates/doggy-dns-plugin/src/response.rs crates/doggy-dns-sql/src/explain.rs crates/doggy-dns-sql/src/lazy/cache.rs crates/doggy-dns-sql/src/lazy/handler/mod.rs crates/doggy-dns-sql/src/lazy/handler/resolve.rs crates/doggy-dns-core/src/handler/response.rs crates/doggy-dns-core/tests/handler_test.rs
git commit -m "feat: add weighted answer model with per-response selection and XDP bypass"
```

---

### Task 3: SQL 查询、存储与快照输出全量带权回答

**Files:**
- Modify: `crates/doggy-dns-sql/src/query.rs`
- Modify: `crates/doggy-dns-sql/src/query/tests.rs`
- Modify: `crates/doggy-dns-sql/src/store.rs`
- Modify: `crates/doggy-dns-sql/src/zone.rs`
- Modify: `crates/doggy-dns-sql/src/snapshot.rs`

**Interfaces:**
- Consumes: Task 1 schema 列与 `MAX_RECORD_WEIGHT`，Task 2 `AuthorityResponse::Weighted`。
- Produces: `RecordSet` 携带 `weights`；`ZoneStore::name_weighted(&mut self, name) -> Result<bool>`；SQL query 返回 `Weighted`（保留记录原 TTL）或全 0 的 NODATA/ChainedNegative。

- [ ] **Step 1: 更新 `query/tests.rs` 的 fake 与新增失败测试**

把 `ManyA` 与 `WideCnameChain` 中的 `RecordSet::Owned(records)` 改为：

```rust
Ok(Some(RecordSet::Owned {
    records,
    weights: vec![1; records.len()],
}))
```

两个 impl 都增加：

```rust
    async fn name_weighted(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
```

追加加权 fake 与测试：

```rust
struct WeightedA {
    records: Vec<RData>,
    weights: Vec<u32>,
    weighted: bool,
    owner: LowerName,
}

impl WeightedA {
    fn new(records: Vec<RData>, weights: Vec<u32>, weighted: bool) -> Self {
        Self {
            records,
            weights,
            weighted,
            owner: LowerName::from(Name::from_str("www.example.com.").expect("owner")),
        }
    }
}

impl ZoneStore for WeightedA {
    async fn is_cut(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        Ok(name == &self.owner)
    }
    async fn name_weighted(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self.weighted && name == &self.owner)
    }
    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>> {
        if lookup != &self.owner || record_type != RecordType::A {
            return Ok(None);
        }
        let records = self
            .records
            .iter()
            .map(|rdata| Record::from_rdata(Name::from(owner.clone()), 60, rdata.clone()))
            .collect();
        Ok(Some(RecordSet::Owned {
            records,
            weights: self.weights.clone(),
        }))
    }
    async fn all_rrsets(
        &mut self,
        _lookup: &LowerName,
        _owner: &LowerName,
    ) -> Result<Vec<Record>> {
        Ok(Vec::new())
    }
    async fn has_dnssec(&mut self) -> Result<bool> {
        Ok(false)
    }
}

fn a_records(count: u8) -> Vec<RData> {
    (0..count)
        .map(|index| RData::A(A(Ipv4Addr::new(192, 0, 2, index + 1))))
        .collect()
}

#[tokio::test]
async fn weighted_name_returns_all_candidates_with_original_ttl() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(4), vec![0, 5, 0, 5], true);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    match answer {
        AuthorityResponse::Weighted {
            answers,
            start,
            weights,
            overlay,
            ..
        } => {
            assert_eq!(start, 0);
            assert_eq!(answers.len(), 4, "SQL keeps every weighted record");
            assert_eq!(weights.as_ref(), &[0, 5, 0, 5]);
            assert!(!overlay);
            assert!(
                answers.iter().all(|record| record.ttl == 60),
                "the service does not clamp record TTLs"
            );
        }
        other => panic!("expected a weighted answer, got {other:?}"),
    }
}

#[tokio::test]
async fn switch_off_returns_all_records_without_weighting() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(4), vec![0, 5, 0, 5], false);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    match answer {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 4);
            assert!(answers.iter().all(|record| record.ttl == 60));
        }
        other => panic!("expected a plain answer, got {other:?}"),
    }
}

#[tokio::test]
async fn all_zero_weights_answer_nodata() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(3), vec![0, 0, 0], true);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    assert!(
        matches!(
            answer,
            AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                ..
            }
        ),
        "all-zero weights answer NODATA, got {answer:?}"
    );
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test -p doggy-dns-sql --lib weighted_name_returns_all_candidates_with_original_ttl -v`
Expected: 编译失败（`RecordSet` 无 `weights` / `name_weighted` 未实现）。

- [ ] **Step 3: 修改 `query.rs`**

1. `RecordSet` 改为：

```rust
pub(crate) enum RecordSet {
    Shared {
        records: Arc<[Record]>,
        weights: Arc<[u32]>,
    },
    Owned {
        records: Vec<Record>,
        weights: Vec<u32>,
    },
}
```

方法：

```rust
impl RecordSet {
    pub(crate) fn as_slice(&self) -> &[Record] {
        match self {
            Self::Shared { records, .. } => records,
            Self::Owned { records, .. } => records,
        }
    }

    pub(crate) fn weights(&self) -> &[u32] {
        match self {
            Self::Shared { weights, .. } => weights,
            Self::Owned { weights, .. } => weights,
        }
    }

    pub(crate) fn into_vec(self) -> Vec<Record> {
        match self {
            Self::Shared { records, .. } => records.iter().cloned().collect(),
            Self::Owned { records, .. } => records,
        }
    }

    pub(crate) fn into_arc(self) -> Arc<[Record]> {
        match self {
            Self::Shared { records, .. } => records,
            Self::Owned { records, .. } => records.into(),
        }
    }

    pub(crate) fn into_weighted(self) -> (Arc<[Record]>, Arc<[u32]>) {
        match self {
            Self::Shared { records, weights } => (records, weights),
            Self::Owned { records, weights } => (records.into(), weights.into()),
        }
    }
}
```

保留现有 `impl From<RecordSet> for Arc<[Record]>`。

2. `ZoneStore` 在 `names_has` 后增加：

```rust
    /// 存储 owner `name` 在该视图下是否开启权重模式（view 或 default 任一
    /// `names.weighted = 1`）。
    async fn name_weighted(&mut self, name: &LowerName) -> Result<bool>;
```

3. 添加选择结果枚举与辅助函数（不修改记录 TTL）：

```rust
enum AnswerChoice {
    Plain(RecordSet),
    Weighted {
        answers: Arc<[Record]>,
        weights: Arc<[u32]>,
    },
    Empty,
}

async fn answer_choice<S: ZoneStore>(
    store: &mut S,
    owner: &LowerName,
    record_type: RecordType,
    set: RecordSet,
) -> Result<AnswerChoice> {
    if !matches!(record_type, RecordType::A | RecordType::AAAA)
        || !store.name_weighted(owner).await?
    {
        return Ok(AnswerChoice::Plain(set));
    }
    if set.weights().iter().all(|&weight| weight == 0) {
        return Ok(AnswerChoice::Empty);
    }
    let (answers, weights) = set.into_weighted();
    Ok(AnswerChoice::Weighted { answers, weights })
}

async fn positive_weighted_answer<S: ZoneStore>(
    store: &mut S,
    zone: &ZoneRow,
    answers: impl Into<Arc<[Record]>>,
    start: usize,
    weights: Arc<[u32]>,
) -> Result<AuthorityResponse> {
    let answers: Arc<[Record]> = answers.into();
    let additionals = additionals_for(store, zone, &answers).await?;
    Ok(AuthorityResponse::Weighted {
        answers,
        additionals: additionals.into(),
        start,
        weights,
        overlay: false,
    })
}
```

4. 精确命中处改为：

```rust
    if record_type != RecordType::ANY
        && let Some(answers) = store.rrset(name, name, record_type).await?
    {
        return match answer_choice(store, name, record_type, answers).await? {
            AnswerChoice::Plain(records) => positive_answer(store, zone, records).await,
            AnswerChoice::Weighted { answers, weights } => {
                positive_weighted_answer(store, zone, answers, 0, weights).await
            }
            AnswerChoice::Empty => Ok(negative(
                store.negative_soa(config, zone),
                ResponseCode::NoError,
            )),
        };
    }
```

5. `WildcardMatch` 增加 `weights: Option<Arc<[u32]>>`，所有既有构造处补
`weights: None`；`wildcard_synthesis` 中 `rrset` 命中分支改为：

```rust
    if let Some(answers) = store.rrset(&wildcard, qname, qtype).await? {
        return Ok(Some(match answer_choice(store, &wildcard, qtype, answers).await? {
            AnswerChoice::Plain(records) => WildcardMatch {
                answers: records.into_vec(),
                weights: None,
                cname_target: None,
            },
            AnswerChoice::Weighted { answers, weights } => WildcardMatch {
                answers: answers.iter().cloned().collect(),
                weights: Some(weights),
                cname_target: None,
            },
            AnswerChoice::Empty => WildcardMatch {
                answers: Vec::new(),
                weights: None,
                cname_target: None,
            },
        }));
    }
    Ok(Some(WildcardMatch {
        answers: Vec::new(),
        weights: None,
        cname_target: None,
    }))
```

6. `answer()` 的 wildcard 分支改为：

```rust
    let Some(WildcardMatch {
        answers,
        weights,
        cname_target,
    }) = wildcard_synthesis(config, store, zone, name, record_type).await?
    else {
        return Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NXDomain,
        ));
    };
    match cname_target {
        Some(target) => chase_chain(config, store, zone, name, answers, target, record_type).await,
        _ if answers.is_empty() => Ok(negative(
            store.negative_soa(config, zone),
            ResponseCode::NoError,
        )),
        _ => match weights {
            Some(weights) => positive_weighted_answer(store, zone, answers, 0, weights).await,
            None => positive_answer(store, zone, answers).await,
        },
    }
```

7. `chase_chain` 中目标 RRset 命中分支改为：

```rust
            if let Some(records) = store.rrset(&current, &current, qtype).await? {
                match answer_choice(store, &current, qtype, records).await? {
                    AnswerChoice::Plain(records) => {
                        append_chain_answers(&mut answers, records.into_vec())?;
                        return positive_answer(store, zone, answers).await;
                    }
                    AnswerChoice::Weighted {
                        answers: weighted,
                        weights,
                    } => {
                        let start = answers.len();
                        append_chain_answers(&mut answers, weighted.iter().cloned().collect())?;
                        return positive_weighted_answer(
                            store,
                            zone,
                            answers,
                            start,
                            weights,
                        )
                        .await;
                    }
                    AnswerChoice::Empty => break ResponseCode::NoError,
                }
            }
```

8. `chase_chain` 的 wildcard 分支改为：

```rust
            let Some(WildcardMatch {
                answers: synthesized_answers,
                weights,
                cname_target,
            }) = wildcard_synthesis(config, store, zone, &current, qtype).await?
            else {
                break ResponseCode::NXDomain;
            };
            if synthesized_answers.is_empty() {
                break ResponseCode::NoError;
            }
            let start = answers.len();
            append_chain_answers(&mut answers, synthesized_answers)?;
            match (weights, cname_target) {
                (Some(weights), None) => {
                    return positive_weighted_answer(store, zone, answers, start, weights).await;
                }
                (_, Some(next)) => current = next,
                (None, None) => return positive_answer(store, zone, answers).await,
            }
```

- [ ] **Step 4: 修改 `store.rs`**

1. `load_records` 返回 `Result<(Vec<Record>, Vec<u32>)>`；两处 `SELECT` 增加 `c.weight`；读取并校验：

```rust
            let weight = row.try_get::<i64, _>("weight")?;
            let weight = u32::try_from(weight)
                .ok()
                .filter(|&weight| weight <= MAX_RECORD_WEIGHT)
                .ok_or_else(|| invalid_zone(self.origin, "record weight"))?;
            weights.push(weight);
            records.push(Record::from_rdata(owner_name.clone(), ttl, data));
```

末尾返回 `Ok((records, weights))`；调用方：

```rust
    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<crate::query::RecordSet>> {
        let (records, weights) = self.load_records(lookup, owner, Some(record_type)).await?;
        Ok((!records.is_empty()).then_some(crate::query::RecordSet::Owned { records, weights }))
    }

    async fn all_rrsets(&mut self, lookup: &LowerName, owner: &LowerName) -> Result<Vec<Record>> {
        self.load_records(lookup, owner, None)
            .await
            .map(|(records, _)| records)
    }

    async fn name_weighted(&mut self, name: &LowerName) -> Result<bool> {
        let key = name.to_ascii();
        let sql = render_sql::<DB>(&[
            "SELECT weighted FROM names WHERE zone_id = ",
            " AND name = ",
            " AND view IN (",
            ", 'default')",
        ]);
        let mut rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(self.zone_id)
            .bind(key.as_str())
            .bind(self.view)
            .fetch(&mut *self.conn);
        let mut weighted = false;
        while let Some(row) = rows.try_next().await? {
            match row.try_get::<i64, _>("weighted")? {
                0 => {}
                1 => weighted = true,
                _ => return Err(invalid_zone(self.origin, "name weighted")),
            }
        }
        Ok(weighted)
    }
```

注意导入 `MAX_RECORD_WEIGHT`。

- [ ] **Step 5: 修改 `snapshot.rs` 与 `zone.rs`**

`snapshot.rs`：

- `ViewData` 增加 `pub(crate) weighted_names: HashSet<LowerName>,`
- `SnapshotRrset` 增加 `pub(crate) weights: Arc<[u32]>,`
- `SnapshotRrsetBuilder` 增加 `pub(crate) weights: Vec<u32>,`
- `MergedSnapshotStore::rrset` 共享路径返回
  `RecordSet::Shared { records: Arc::clone(&set.records), weights: Arc::clone(&set.weights) }`；
  wildcard 复制路径返回 `RecordSet::Owned { records: cloned, weights: set.weights.to_vec() }`。
- `MergedSnapshotStore::name_weighted`：

```rust
    async fn name_weighted(&mut self, name: &LowerName) -> Result<bool> {
        Ok(self
            .view
            .is_some_and(|view| view.weighted_names.contains(name))
            || self.default.weighted_names.contains(name))
    }
```

`zone.rs`：

- 导入 `MAX_RECORD_WEIGHT`。
- snapshot 记录查询 `SELECT r.id, r.view, r.name, r.record_type, r.ttl, c.rdata, c.weight ...`；
  读取校验 `weight`（同上 `< MAX_RECORD_WEIGHT` 逻辑，错误字段 `"record weight"`）；
  `bytes` 估算加 4（`stored.len() + blob.len() + 68`）；`SnapshotRrsetBuilder` 初始化
  `weights: vec![weight]` 并在 `Ok(i)` 分支 `sets[i].weights.push(weight)`；构建
  `SnapshotRrset` 加 `weights: builder.weights.into(),`。
- `load_snapshot_names` 查询改为 `SELECT view, name, is_cut, weighted FROM names WHERE zone_id = `；
  读取校验：

```rust
            let weighted = match row.try_get::<i64, _>("weighted")? {
                0 => false,
                1 => true,
                _ => return Err(invalid_zone(origin, "name weighted")),
            };
            if weighted {
                data.weighted_names.insert(name.clone());
            }
```

置于 `data.names.insert(name);` 之前（`name` 会被 move）。

- [ ] **Step 6: 运行 SQL 单元测试**

Run: `cargo test -p doggy-dns-sql --lib -v`
Expected: PASS（新增 3 个 query 测试与既有测试）。

- [ ] **Step 7: Commit**

```bash
git add crates/doggy-dns-sql/src/query.rs crates/doggy-dns-sql/src/query/tests.rs crates/doggy-dns-sql/src/store.rs crates/doggy-dns-sql/src/zone.rs crates/doggy-dns-sql/src/snapshot.rs
git commit -m "feat(sql): emit full weighted A/AAAA candidates"
```

---

### Task 4: 端到端测试、契约文档与全量验证

**Files:**
- Create: `crates/doggy-dns-sql/tests/weight_test.rs`
- Modify: `docs/contracts/sql-zones.md`, `docs/sql-zones.md`, `docs/views.md`, `docs/contracts/xdp-cache.md`, `docs/xdp.md`, `docs/contracts/response-shaping.md`

**Interfaces:**
- Consumes: Task 1 测试夹具，Task 2 `Weighted` + `resolve_weighted`，Task 3 SQL 输出。

- [ ] **Step 1: 创建 `tests/weight_test.rs`**

```rust
#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::{AuthorityResponse, resolve_weighted};
use doggy_dns_sql::ZoneSource;
use doggy_dns_sql::snapshot::ZoneSnapshot;
use doggy_dns_sql::source::{SqlSourceConfig, SqlZoneSource, is_invalid_zone};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, CNAME};
use hickory_proto::rr::{RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use std::net::Ipv4Addr;
use std::sync::Arc;

mod common;
use common::suite::build_authority;
use common::*;

fn source(url: &str) -> SqlZoneSource {
    SqlZoneSource::connect(
        url,
        4,
        SqlSourceConfig::default(),
        Arc::new(ViewCatalog::empty()),
    )
    .expect("connect")
}

async fn snapshot_of(source: &SqlZoneSource) -> ZoneSnapshot {
    source
        .snapshot(&lower("example.com."))
        .await
        .expect("snapshot")
        .expect("zone")
}

fn weighted_tail(response: &AuthorityResponse) -> (&[Record], usize, &[u32]) {
    let AuthorityResponse::Weighted {
        answers,
        start,
        weights,
        ..
    } = response
    else {
        panic!("expected a weighted response, got {response:?}");
    };
    (answers, *start, weights)
}

fn a_ip(record: &Record) -> Ipv4Addr {
    match &record.data {
        RData::A(address) => address.0,
        other => panic!("expected A, got {other:?}"),
    }
}

#[tokio::test]
async fn sql_keeps_all_candidates_and_original_ttl() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "www.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "www.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            (5, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url());
    let snapshot = snapshot_of(&source).await;
    let lazy = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&lazy, &fast] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 3, "all candidates survive to userspace");
        assert_eq!(weights, &[0, 5, 0]);
        assert!(
            answers.iter().all(|record| record.ttl == 60),
            "the service keeps the stored rrset TTL"
        );
        let selected = resolve_weighted(&Arc::from(answers.to_vec()), start, weights);
        assert_eq!(selected.len(), 1);
        assert_eq!(a_ip(&selected[0]), Ipv4Addr::new(192, 0, 2, 2));
    }
}

#[tokio::test]
async fn lazy_cache_hits_keep_every_candidate() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "www.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "www.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            (1, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let authority = build_authority(&db.url()).await;
    for _ in 0..2 {
        let LookupControlFlow::Break(Ok(response)) = authority
            .lookup(
                &lower("www.example.com."),
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await
        else {
            panic!("expected a weighted answer");
        };
        let (answers, start, weights) = weighted_tail(&response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2, "cache hits do not freeze one record");
        assert_eq!(weights, &[0, 1]);
    }
}

#[tokio::test]
async fn switch_off_returns_all_and_all_zero_answers_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "plain.example.com.", false).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "plain.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            (5, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "drained.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "drained.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "drained.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))),
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url());
    let snapshot = snapshot_of(&source).await;
    let plain = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let AuthorityResponse::Answer { answers, .. } = &plain else {
        panic!("switch off must return a plain answer, got {plain:?}");
    };
    assert_eq!(answers.len(), 2);
    let plain_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let AuthorityResponse::Answer { answers, .. } = &plain_fast else {
        panic!("switch off snapshot answer, got {plain_fast:?}");
    };
    assert_eq!(answers.len(), 2);

    let drained = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let drained_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&drained, &drained_fast] {
        assert!(
            matches!(
                response,
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }
            ),
            "all-zero weights answer NODATA, got {response:?}"
        );
    }
}

#[tokio::test]
async fn cname_chain_and_wildcard_carry_start_and_weights() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "*.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "*.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "*.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            (1, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(&mut conn, zone_id, "alias.example.com.", "target.example.com.").await;
    insert_name(&mut conn, zone_id, "target.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "target.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "target.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))),
            (5, RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url());
    let snapshot = snapshot_of(&source).await;
    let wildcard = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&wildcard);
    assert_eq!(start, 0);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 1]);
    let wildcard_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let (_, start, weights) = weighted_tail(&wildcard_fast);
    assert_eq!(start, 0);
    assert_eq!(weights, &[0, 1]);

    let alias = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("alias.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&alias);
    assert_eq!(start, 1, "CNAME link stays ahead of the weighted tail");
    assert!(matches!(answers[0].data, RData::CNAME(CNAME(_))));
    assert_eq!(answers.len(), 3);
    assert_eq!(weights, &[0, 5]);
    let selected = resolve_weighted(&Arc::from(answers.to_vec()), start, weights);
    assert_eq!(selected.len(), 2);
    assert_eq!(a_ip(&selected[1]), Ipv4Addr::new(192, 0, 2, 4));
}

#[tokio::test]
async fn views_union_the_name_switch_and_invalid_data_fails_closed() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "www.example.com.", true).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "www.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            (5, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
        ],
    )
    .await;
    insert_name_in(&mut conn, zone_id, "city", "www.example.com.", false).await;
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "city",
        "www.example.com.",
        RecordType::A,
        60,
        &[
            (0, RData::A(A(Ipv4Addr::new(192, 0, 2, 3)))),
            (5, RData::A(A(Ipv4Addr::new(192, 0, 2, 4)))),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("catalog"),
    );
    let city = views.id("city").expect("city view");
    let source = SqlZoneSource::connect(
        &db.url(),
        4,
        SqlSourceConfig::default(),
        Arc::clone(&views),
    )
    .expect("connect");
    let response = source
        .lookup(
            &lower("example.com."),
            city,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, _, weights) = weighted_tail(&response);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 5]);
    let selected = resolve_weighted(&Arc::from(answers.to_vec()), 0, weights);
    assert_eq!(a_ip(&selected[0]), Ipv4Addr::new(192, 0, 2, 4));

    let mut corrupt = writer(&db.url()).await;
    sqlx::query("PRAGMA ignore_check_constraints = ON")
        .execute(&mut corrupt)
        .await
        .expect("disable checks");
    sqlx::query("UPDATE names SET weighted = 2 WHERE zone_id = ?1 AND name = 'www.example.com.'")
        .bind(zone_id)
        .execute(&mut corrupt)
        .await
        .expect("corrupt name switch");
    corrupt.close().await.expect("close corrupt writer");

    let error = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect_err("corrupt weighted must fail lazy lookup");
    assert!(is_invalid_zone(&error), "{error:#}");
    let error = source
        .snapshot(&lower("example.com."))
        .await
        .expect_err("corrupt weighted must fail snapshot build");
    assert!(is_invalid_zone(&error), "{error:#}");
}
```

- [ ] **Step 2: 运行新测试与既有 SQL 测试**

Run:
```bash
cargo test -p doggy-dns-sql --test weight_test -v
cargo test -p doggy-dns-sql -v
```
Expected: PASS（5 个新测试 + 既有测试；未开启权重的既有测试保持原行为）。

- [ ] **Step 3: 更新契约与文档**

- `docs/contracts/sql-zones.md`：在 `ANY` 上限条目后追加：

```markdown
  A/AAAA answers follow the owner name's weight switch: when any `names` row
  for the stored owner (view or `default`) has `weighted = 1`, the SQL layer
  returns every candidate record with its weight as a weighted answer. The
  userspace handler selects one positive-weight record per response; an
  all-zero RRset answers NODATA (through the CNAME chain with its SOA). With
  no such row, every record returns unchanged and `weight` is ignored. Only
  the queried A/AAAA answer is weighted: full `ANY`, additional glue and
  referrals keep all stored records, including `weight = 0`. Wildcards and
  CNAME chains test the stored RRset owner. Weighted answers bypass the XDP
  cache. The service keeps `rrsets.ttl`; operators/control planes lower it
  when enabling weight mode.
```

- `docs/sql-zones.md`：在 “The writer's contract” 标题后追加：

```markdown
- *Record weights are opt-in per owner name.* `names.weighted` (0/1, default
  0) turns weighted A/AAAA selection on for that `(zone, view, name)`; a view
  or `default` row both count, and views cannot cancel a `default` switch.
  `records.weight` is an integer in `0..=100`, default 1: weighted mode
  selects one positive-weight record per response, `0` excludes a record, and
  an all-zero RRset answers NODATA. Apex needs its own `names` row to carry
  the switch. Invalid values fail closed like other corrupt records. Lower
  `rrsets.ttl` when enabling weight mode so clients re-query quickly; the
  service does not clamp TTL. Lazy caches keep all candidates and selection
  happens on every userspace response, while XDP caching is bypassed for
  weighted answers.
```

- `docs/views.md`：注明 `names.weighted` 按 view/default 并集，`records.weight`
  随胜出 RRset；加权回答在用户态按每次响应抽样。
- `docs/contracts/xdp-cache.md`：说明权重回答不被写入 XDP 缓存；
  `docs/xdp.md` 的 “Limitations & notes” 增加“权重回答绕过内核缓存，避免命中
  冻结选中的单条记录”。
- `docs/contracts/response-shaping.md`：注明加权回答最终只含 1 条 A/AAAA，
  `rotate_answers` 对其空转。

- [ ] **Step 4: 格式、静态检查与全量测试**

Run:
```bash
cargo fmt --all
cargo clippy --all-features --all-targets -- -D warnings
cargo test --workspace
cargo bench --no-run --workspace
```
Expected: 全部通过（未设置 PostgreSQL/MySQL 测试 URL 时相关用例按现有约定跳过）。

- [ ] **Step 5: Commit**

```bash
git add crates/doggy-dns-sql/tests/weight_test.rs docs/contracts/sql-zones.md docs/sql-zones.md docs/views.md docs/contracts/xdp-cache.md docs/xdp.md docs/contracts/response-shaping.md
git commit -m "docs: document weighted A/AAAA candidates and XDP bypass"
```

---

## Self-Review

- Spec 覆盖：域名开关 `names.weighted` 与权重列（Task 1/3）、`Weighted` 响应模型（Task 2）、用户态每次响应抽样（Task 2）、XDP 绕过（Task 2/4 测试）、lazy cache 不冻结选择（Task 2/3/4）、wildcard/CNAME/view/ANY/additional 语义（Task 3/4）、坏数据 fail-closed（Task 3/4）、TTL 沿用 `rrsets.ttl` 不钳制（Task 3/4）、文档同步（Task 4）。
- 类型一致：`AuthorityResponse::Weighted` 字段在 Task 2 定义并在 Task 3/4 使用；`resolve_weighted` 签名一致；`RecordSet` 两变体均带 `weights`；`CachedValue::Weighted` 覆盖 to_response/bytes/retired 匹配。
- 无占位符；所有代码步骤均给出具体文件与片段。
