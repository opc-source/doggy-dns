//! Neutral, read-only diagnostics shared between the authority chain, core
//! and SQL/Nacos plugins. Nothing here touches counters, caches or the wire.

use hickory_proto::rr::LowerName;

/// One chain entry's read-only routing diagnosis. Returning `None` from
/// `AuthorityHandler::explain` means the entry skips the name; `Some` means it
/// claims it, whether or not its detail is inspectable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityExplain {
    /// The matched zone origin, or `None` when the entry matches every name
    /// (a resolver with empty `zones`) or the SQL zone set is unknown.
    pub matched_zone: Option<LowerName>,
    /// The entry's effective authoritative mode, or `None` when undeterminable.
    pub authoritative: Option<bool>,
    /// Plugin-specific detail; SQL and Nacos plugins are inspectable.
    pub detail: ExplainDetail,
    /// Why detail is missing or not final (for example `cache_miss` or
    /// `overlay_negative_skip`); `None` when the detail is complete.
    pub reason: Option<&'static str>,
}

/// Plugin-specific diagnostic detail. SQL zones and Nacos authorities expose
/// read-only details; every other kind reports [`ExplainDetail::Unsupported`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainDetail {
    Unsupported,
    Sql(SqlExplain),
    Nacos(NacosExplain),
}

/// SQL zone detail: mode, cache state, SOA serial and any result derivable
/// from read-only state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlExplain {
    /// `"lazy"` or `"snapshot"`, or `None` when the zone is not loaded or the
    /// served zone set is unknown.
    pub mode: Option<&'static str>,
    /// Lazy cache state; `None` for snapshot zones and unloaded/unknown zones.
    pub cache: Option<CacheExplain>,
    /// Current zone metadata serial, or `None` when unavailable.
    pub soa_serial: Option<u32>,
    /// The result determined from read-only state, or `None` when the cache is
    /// a miss/stale, the negative is skipped by an overlay, or lookup failed.
    pub result: Option<ResultExplain>,
}

impl SqlExplain {
    /// An all-`None` detail for an unloaded zone or an unknown zone set.
    pub fn empty() -> Self {
        Self {
            mode: None,
            cache: None,
            soa_serial: None,
            result: None,
        }
    }
}

/// Nacos authority detail: cache state where cached evidence exists, the
/// result fixed by read-only evidence, and whether a positive service answer
/// is weighted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NacosExplain {
    /// `"hit"` when the decision came from cached catalog evidence, `"miss"`
    /// when no local evidence exists; `None` for apex answers and local policy
    /// decisions.
    pub cache: Option<CacheExplain>,
    /// The result determined from read-only state, or `None` on cache miss,
    /// an overlay-skipped negative or a failure.
    pub result: Option<ResultExplain>,
    /// Whether a positive A/AAAA answer uses instance weights; `None` when the
    /// answer is not a positive service address answer.
    pub weighted: Option<bool>,
}

/// Lazy and Nacos cache state. `remaining_ttl_secs` is whole seconds until
/// expiry rounded down and is present only for SQL lazy `state = "hit"`;
/// `stale`, `miss` and Nacos entries leave it `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheExplain {
    /// `"hit"`, `"stale"` or `"miss"`.
    pub state: &'static str,
    /// Seconds until expiry for a hit, rounded down; `None` otherwise.
    pub remaining_ttl_secs: Option<u64>,
}

/// A DNS result fixed by read-only state. `aa`/`ra` follow
/// `AuthorityResponse`: an authoritative owner answer or negative is
/// `aa = true, ra = false`; an overlay positive is `aa = false, ra = true`;
/// a referral is both `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultExplain {
    pub status: String,
    /// AA bit semantics for the response class (`true` when AA would be set).
    pub aa: bool,
    /// RA bit semantics for the response class (`true` when RA would be set).
    pub ra: bool,
}

impl AuthorityExplain {
    /// A routing-only entry for a plugin whose cache and result cannot be
    /// inspected; always carries `plugin_not_inspectable`.
    pub fn unsupported(authoritative: Option<bool>) -> Self {
        Self {
            matched_zone: None,
            authoritative,
            detail: ExplainDetail::Unsupported,
            reason: Some("plugin_not_inspectable"),
        }
    }
}
