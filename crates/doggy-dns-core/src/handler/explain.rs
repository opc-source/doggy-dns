//! Read-only query explanation: view, ACL, first matching chain entry and its
//! SQL detail without touching counters, caches or middleware.

use super::{DoggyDnsHandler, resolve_in_process};
use doggy_dns_basic::acl::{AclDecision, normalize_ip};
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail};
use hickory_proto::rr::{LowerName, Name, RecordType};
use std::net::IpAddr;
use std::sync::Arc;

/// The normalized IN/QUERY being explained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainQuery {
    pub name: LowerName,
    pub record_type: RecordType,
    pub client_ip: IpAddr,
}

/// Complete read-only diagnosis, plus an optional active resolution. `reason`
/// classifies a `null` route or SQL detail; it stays `None` for an ACL denial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainOutcome {
    pub query: ExplainQuery,
    /// Selected view name (`default` when no rule matches).
    pub view: String,
    pub acl: ExplainAcl,
    /// Whether the XDP fast path was enabled at startup, never its map state.
    pub xdp_enabled: bool,
    pub route: Option<ExplainRoute>,
    /// `Some` only for `explain_query(..., resolve = true)`.
    pub resolution: Option<ExplainResolution>,
    pub reason: Option<&'static str>,
}

/// Read-only ACL verdict; `action` is `Some("refuse")` or `Some("drop")`
/// when denied and `None` when allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainAcl {
    pub decision: &'static str,
    pub action: Option<&'static str>,
}

/// The first matching chain entry and its read-only detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainRoute {
    pub plugin: String,
    pub kind: &'static str,
    pub matched_zone: Option<String>,
    /// The entry's effective authoritative mode, or `None` when undeterminable.
    pub authoritative: Option<bool>,
    pub detail: ExplainRouteDetail,
    /// Reason nested beside this route (for example `cache_miss` or
    /// `plugin_not_inspectable`).
    pub reason: Option<&'static str>,
}

/// Plugin-specific detail; only SQL zones are inspectable read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplainRouteDetail {
    Sql(ExplainSql),
    Unsupported,
}

/// SQL detail as reported by the plugin probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainSql {
    pub mode: Option<&'static str>,
    pub cache: Option<ExplainCache>,
    pub soa_serial: Option<u32>,
    pub result: Option<ExplainResult>,
}

/// SQL lazy cache state. `remaining_ttl_secs` is whole seconds until expiry
/// rounded down and is only set for `hit`; `stale` and `miss` carry `None`,
/// and snapshots carry no cache object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplainCache {
    pub state: &'static str,
    pub remaining_ttl_secs: Option<u64>,
}

/// Result fixed by read-only state. `aa`/`ra` follow `AuthorityResponse`:
/// authoritative owner answers and negatives are `aa = true, ra = false`,
/// overlay positives `aa = false, ra = true`, referrals both `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainResult {
    pub status: String,
    /// AA bit semantics for the response class.
    pub aa: bool,
    /// RA bit semantics for the response class.
    pub ra: bool,
}

/// Result of the active admin resolution performed for `resolve = true`.
/// `aa`/`ra` are the flags of the emitted reply and `answered_by` is the
/// answering chain label (`None` when every entry skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainResolution {
    pub status: String,
    /// AA flag of the emitted response.
    pub aa: bool,
    /// RA flag of the emitted response.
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
        let (route, reason) = match self
            .authority_chain
            .explain(name, record_type, view_id)
            .await
        {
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
        outcome.resolution = Some(ExplainResolution {
            status: resolution.status().into_owned(),
            aa: resolution.aa,
            ra: resolution.ra,
            answered_by: resolution.answered_by,
            answers: u16::try_from(resolution.answers.len()).unwrap_or(u16::MAX),
        });
        outcome
    }
}
