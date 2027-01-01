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

/// One validated `flush_cache` request, normalized for dispatch.
#[derive(Debug, PartialEq, Eq)]
pub enum FlushPlan<'a> {
    /// Clear every cache layer; the request named no names and no record types.
    All,
    /// Flush or refresh explicit names with the defaulted record types.
    Names {
        names: &'a [String],
        record_types: Vec<String>,
        strategy: FlushStrategy,
        view: Option<&'a str>,
    },
}

/// Validate and normalize a full `flush_cache` request in one place, shared by
/// the MCP handler before dispatch and by direct callers that need the same
/// rules. Preserves the tool's exact error messages.
pub fn plan_flush<'a>(
    names: Option<&'a [String]>,
    record_types: Option<&[String]>,
    strategy: FlushStrategy,
    view: Option<&'a str>,
    all: bool,
) -> Result<FlushPlan<'a>, String> {
    if view.is_some() && all {
        return Err("`view` cannot be combined with `all`".into());
    }
    if view.is_some() && strategy != FlushStrategy::Refresh {
        return Err("`view` requires `strategy = refresh`".into());
    }
    match (names, all) {
        (Some(_), true) => Err("pass either `names` or `all`, not both".into()),
        (None, false) => Err("pass `names` or `all`".into()),
        (None, true) => {
            if strategy == FlushStrategy::Refresh {
                return Err("`strategy = refresh` requires `names`".into());
            }
            if record_types.is_some() {
                return Err("`record_types` cannot be combined with `all`".into());
            }
            Ok(FlushPlan::All)
        }
        (Some(names), false) => {
            let record_types = match record_types {
                Some(types) => types.to_vec(),
                None => DEFAULT_FLUSH_RECORD_TYPES
                    .iter()
                    .map(|t| t.to_string())
                    .collect(),
            };
            validate_names_flush(names, &record_types, strategy, view)?;
            Ok(FlushPlan::Names {
                names,
                record_types,
                strategy,
                view,
            })
        }
    }
}

/// Validate an explicit-name flush (`all = false`). `plan_flush` runs this once
/// at the MCP entry point; implementations of [`CacheAdmin::flush_names`] can
/// rely on a validated request rather than repeating the checks.
pub fn validate_names_flush(
    names: &[String],
    record_types: &[String],
    strategy: FlushStrategy,
    view: Option<&str>,
) -> Result<(), String> {
    if view.is_some() && strategy != FlushStrategy::Refresh {
        return Err("`view` requires `strategy = refresh`".into());
    }
    if names.is_empty() {
        return Err("`names` must not be empty".into());
    }
    if record_types.is_empty() {
        return Err("`record_types` must not be empty".into());
    }
    Ok(())
}

/// What the MCP `flush_cache` tool calls into: one implementation per process,
/// joining the XDP map, the authority caches and the in-process resolver.
#[async_trait]
pub trait CacheAdmin: Send + Sync {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError>;

    /// Flush or refresh a validated `names` request. `view` selects the view a
    /// refresh resolves through (an unknown name is `Invalid`); `default` is
    /// valid and omitting it means the same.
    async fn flush_names(
        &self,
        names: &[String],
        record_types: &[String],
        strategy: FlushStrategy,
        view: Option<&str>,
    ) -> Result<CacheFlushOutcome, CacheAdminError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn error(
        names_arg: Option<&[String]>,
        record_types: Option<&[String]>,
        strategy: FlushStrategy,
        view: Option<&str>,
        all: bool,
    ) -> String {
        match plan_flush(names_arg, record_types, strategy, view, all) {
            Ok(_) => panic!("expected a validation error"),
            Err(message) => message,
        }
    }

    #[test]
    fn plan_flush_preserves_every_rejection_message() {
        let one = names(&["a.example.com"]);
        let types = names(&["A"]);
        assert_eq!(
            error(Some(&one), None, FlushStrategy::Refresh, Some("city"), true),
            "`view` cannot be combined with `all`"
        );
        assert_eq!(
            error(Some(&one), None, FlushStrategy::Clear, Some("city"), false),
            "`view` requires `strategy = refresh`"
        );
        assert_eq!(
            error(Some(&one), None, FlushStrategy::Clear, None, true),
            "pass either `names` or `all`, not both"
        );
        assert_eq!(
            error(None, None, FlushStrategy::Clear, None, false),
            "pass `names` or `all`"
        );
        assert_eq!(
            error(None, None, FlushStrategy::Refresh, None, true),
            "`strategy = refresh` requires `names`"
        );
        assert_eq!(
            error(None, Some(&types), FlushStrategy::Clear, None, true),
            "`record_types` cannot be combined with `all`"
        );
        let empty: Vec<String> = Vec::new();
        assert_eq!(
            error(Some(&empty), None, FlushStrategy::Clear, None, false),
            "`names` must not be empty"
        );
        assert_eq!(
            error(Some(&one), Some(&empty), FlushStrategy::Clear, None, false),
            "`record_types` must not be empty"
        );
    }

    #[test]
    fn plan_flush_defaults_record_types_and_keeps_the_view() {
        let one = names(&["a.example.com"]);
        let plan = plan_flush(
            Some(&one),
            None,
            FlushStrategy::Refresh,
            Some("city"),
            false,
        )
        .expect("valid refresh plan");
        assert_eq!(
            plan,
            FlushPlan::Names {
                names: &one,
                record_types: DEFAULT_FLUSH_RECORD_TYPES
                    .iter()
                    .map(|t| t.to_string())
                    .collect(),
                strategy: FlushStrategy::Refresh,
                view: Some("city"),
            }
        );
        assert_eq!(
            plan_flush(None, None, FlushStrategy::Clear, None, true).expect("valid all plan"),
            FlushPlan::All
        );
    }
}
