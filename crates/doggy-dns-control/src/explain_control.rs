//! Read-only query diagnosis contract behind the MCP `explain_query` tool.
//!
//! The serialized shape is nested snake_case: the common fields sit on the
//! top-level [`ExplainOutcome`] and each plugin kind puts its own payload
//! under a `route.<kind>` object (for example `route.sql` or `route.forward`).

use async_trait::async_trait;
use serde::Serialize;

/// Raw, already-validated-by-schema `explain_query` input. Name, type and IP
/// are validated by the adapter and reported as `invalid_params` when bad.
#[derive(Debug, Clone)]
pub struct ExplainRequest {
    pub name: String,
    pub record_type: String,
    pub client_ip: String,
    pub resolve: bool,
}

/// Why `explain_query` could not produce an outcome; shares the admin error
/// shape (`Invalid` → `invalid_params`, `Internal` → `internal_error`).
pub use crate::admin::AdminError as ExplainAdminError;

/// Top-level `explain_query` body. `reason` is a top-level classification for
/// a `null` route or SQL/Nacos detail; it stays `null` for an ACL denial and
/// never carries the nested `plugin_not_inspectable`.
#[derive(Debug, Serialize)]
pub struct ExplainOutcome {
    pub query: QueryOutcome,
    /// Selected view name (`default` when no rule matches).
    pub view: String,
    pub acl: AclOutcome,
    pub xdp: XdpOutcome,
    /// First matching chain entry, or `null` for an ACL denial or no match.
    pub route: Option<RouteOutcome>,
    /// `resolve = true` resolution result; `null` for a read-only call.
    pub resolution: Option<ResolutionOutcome>,
    /// Top-level reason for a missing route or SQL/Nacos detail, `null`
    /// otherwise.
    pub reason: Option<&'static str>,
}

/// The normalized query being explained. `type` is the wire key for the DNS
/// record type.
#[derive(Debug, Serialize)]
pub struct QueryOutcome {
    pub name: String,
    #[serde(rename = "type")]
    pub record_type: String,
    pub client_ip: String,
}

/// Read-only ACL verdict. `action` is `refuse` or `drop` only when denied.
#[derive(Debug, Serialize)]
pub struct AclOutcome {
    pub decision: &'static str,
    pub action: Option<&'static str>,
}

/// Whether the XDP fast path was enabled at startup; the kernel map is never
/// inspected.
#[derive(Debug, Serialize)]
pub struct XdpOutcome {
    pub enabled: bool,
}

/// One chain entry's routing diagnosis. `detail` is flattened so the
/// payload key matches `kind`.
#[derive(Debug, Serialize)]
pub struct RouteOutcome {
    pub plugin: String,
    pub kind: &'static str,
    pub matched_zone: Option<String>,
    pub authoritative: Option<bool>,
    #[serde(flatten)]
    pub detail: RouteDetailOutcome,
}

/// Plugin-kind payloads, serialized untagged so the key equals the kind.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum RouteDetailOutcome {
    Sql {
        sql: SqlOutcome,
    },
    Native {
        native: UnsupportedOutcome,
    },
    Forward {
        forward: UnsupportedOutcome,
    },
    Recursive {
        recursive: UnsupportedOutcome,
    },
    Nacos {
        nacos: NacosOutcome,
    },
    /// Fallback for a kind without a dedicated variant; `unknown` matches the
    /// core's `kind = "unknown"` rather than mislabelling the payload as
    /// `native`.
    Unknown {
        unknown: UnsupportedOutcome,
    },
}

/// SQL diagnostic payload; fields stay `null` when the zone is not loaded or
/// the served zone set is unknown.
#[derive(Debug, Serialize)]
pub struct SqlOutcome {
    pub mode: Option<&'static str>,
    pub cache: Option<CacheOutcome>,
    pub soa_serial: Option<u32>,
    pub result: Option<ResultOutcome>,
}

/// Nacos authority payload; fields stay `null` when read-only evidence cannot
/// determine them.
#[derive(Debug, Serialize)]
pub struct NacosOutcome {
    pub cache: Option<CacheOutcome>,
    pub result: Option<ResultOutcome>,
    pub weighted: Option<bool>,
}

/// SQL lazy and Nacos cache state. `remaining_ttl_secs` is whole seconds until
/// expiry rounded down, present only for SQL lazy `state = "hit"`; `stale`,
/// `miss` and Nacos entries carry `null`, and snapshot zones emit no `cache`
/// object at all.
#[derive(Debug, Serialize)]
pub struct CacheOutcome {
    pub state: &'static str,
    pub remaining_ttl_secs: Option<u64>,
}

/// Read-only status determined from SQL or Nacos authority state. `aa` and
/// `ra` are 0/1 flags following `AuthorityResponse`: an authoritative owner
/// answers `aa = 1, ra = 0`; an overlay positive `aa = 0, ra = 1`; a referral
/// both 0.
#[derive(Debug, Serialize)]
pub struct ResultOutcome {
    pub status: String,
    pub aa: u8,
    pub ra: u8,
}

/// Non-SQL payload: routing is known, cache state is not inspectable.
#[derive(Debug, Serialize)]
pub struct UnsupportedOutcome {
    pub cache_inspectable: bool,
    pub reason: &'static str,
}

/// Result of the optional active resolution. `aa`/`ra` are 0/1 flags of the
/// emitted reply, and `answered_by` is the answering chain label (or `null`
/// when every entry skipped).
#[derive(Debug, Serialize)]
pub struct ResolutionOutcome {
    pub status: String,
    pub aa: u8,
    pub ra: u8,
    pub answered_by: Option<String>,
    pub answers: u16,
}

/// Adapter seam the binary implements over the DNS handler.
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
