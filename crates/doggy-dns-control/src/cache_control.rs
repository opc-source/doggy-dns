//! Response-cache purge contract behind the MCP `flush_cache` tool.

use async_trait::async_trait;
use serde::Serialize;

/// How `flush_cache` treats the selected entries: drop them or re-resolve them.
/// Refresh resolves each pair through the server. SQL retains the old entry
/// until a successful lookup replaces it in the selected view.
// The `JsonSchema` derive's generated impl calls `unwrap`, which this workspace bans.
#[allow(clippy::disallowed_methods)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FlushStrategy {
    #[default]
    Clear,
    Refresh,
}

/// Record types a flush touches when the caller names none.
pub const DEFAULT_FLUSH_RECORD_TYPES: [&str; 2] = ["A", "AAAA"];

/// One answer record from a refresh resolution.
#[derive(Debug, Clone, Serialize)]
pub struct AnswerRecord {
    /// Record owner, FQDN-normalized.
    pub name: String,
    pub record_type: String,
    pub ttl: u32,
    /// RDATA in its textual form (an address, a target name, ...).
    pub data: String,
}

/// One refreshed `(name, type)` pair and what its resolution produced.
#[derive(Debug, Clone, Serialize)]
pub struct RefreshedName {
    pub name: String,
    pub record_type: String,
    /// `NOERROR`, `NODATA` (NOERROR with no answers), `NXDOMAIN`, `SERVFAIL`,
    /// or another RFC mnemonic.
    pub status: String,
    pub answers: u16,
    pub records: Vec<AnswerRecord>,
}

/// Per-layer result of one flush call.
#[derive(Debug, Serialize)]
pub struct CacheFlushOutcome {
    pub strategy: FlushStrategy,
    pub record_types: Vec<String>,
    /// The view a refresh resolved through: the requested name, or `default`
    /// when the call named none. `None` for `clear` and `flush_all`, which
    /// touch no view.
    pub view: Option<String>,
    /// `None` when the XDP layer did not run (disabled, or refresh strategy);
    /// otherwise the deletion count, which may be 0.
    pub xdp_entries_removed: Option<u64>,
    pub resolvers_flushed: Vec<String>,
    pub refreshed: Vec<RefreshedName>,
}

#[derive(Debug)]
pub enum CacheAdminError {
    Invalid(String),
    Internal(String),
}

/// Shared `flush_cache` argument rule for `view`, enforced both by the MCP
/// handler before dispatch and by [`CacheAdmin::flush_names`] for direct
/// callers. `all` says whether the request clears every cache.
pub fn validate_flush_view(
    strategy: FlushStrategy,
    view: Option<&str>,
    all: bool,
) -> Result<(), String> {
    if view.is_some() && all {
        return Err("`view` cannot be combined with `all`".into());
    }
    if view.is_some() && strategy != FlushStrategy::Refresh {
        return Err("`view` requires `strategy = refresh`".into());
    }
    Ok(())
}

/// What the MCP `flush_cache` tool calls into: one implementation per process,
/// joining the XDP map, the authority caches and the in-process resolver.
#[async_trait]
pub trait CacheAdmin: Send + Sync {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError>;

    /// Flush or refresh `names`. `view` selects the view a refresh resolves
    /// through (an unknown name is `Invalid`); `default` is valid and omitting
    /// it means the same.
    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
        view: Option<&str>,
    ) -> Result<CacheFlushOutcome, CacheAdminError>;
}
