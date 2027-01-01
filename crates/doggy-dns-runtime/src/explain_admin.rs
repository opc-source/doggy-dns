//! Binary adapter over the DNS handler for the `explain_query` MCP tool.

use crate::admin_parse::{parse_name, parse_record_type};
use async_trait::async_trait;
use doggy_dns_control::explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    NacosOutcome, QueryOutcome, ResolutionOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome,
    SqlOutcome, UnsupportedOutcome, XdpOutcome,
};
use doggy_dns_core::handler::{
    DoggyDnsHandler, ExplainCache, ExplainNacos, ExplainOutcome as CoreExplainOutcome,
    ExplainResult, ExplainRouteDetail, ExplainSql,
};
use hickory_server::proto::rr::{LowerName, Name, RecordType};
use std::net::IpAddr;
use std::sync::Arc;

pub(crate) fn build_explain_admin(
    handler: Arc<DoggyDnsHandler>,
    dns_handle: tokio::runtime::Handle,
) -> Arc<dyn ExplainAdmin> {
    Arc::new(QueryExplainer {
        handler,
        dns_handle,
    })
}

struct QueryExplainer {
    handler: Arc<DoggyDnsHandler>,
    /// Admin resolutions run on the DNS workers, never on the single-threaded
    /// management runtime that serves the control plane and reload loop.
    dns_handle: tokio::runtime::Handle,
}

fn parse_request(
    request: &ExplainRequest,
) -> Result<(Name, RecordType, IpAddr), ExplainAdminError> {
    let name = parse_name(&request.name).map_err(ExplainAdminError::Invalid)?;
    let record_type =
        parse_record_type(&request.record_type).map_err(ExplainAdminError::Invalid)?;
    if matches!(record_type, RecordType::AXFR | RecordType::IXFR) {
        return Err(ExplainAdminError::Invalid(format!(
            "record type `{}` is not supported by explain_query",
            request.record_type
        )));
    }
    let client_ip = request.client_ip.parse::<IpAddr>().map_err(|error| {
        ExplainAdminError::Invalid(format!(
            "invalid client_ip `{}`: {error}",
            request.client_ip
        ))
    })?;
    Ok((name, record_type, client_ip))
}

#[async_trait]
impl ExplainAdmin for QueryExplainer {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        let (name, record_type, client_ip) = parse_request(&request)?;
        let lower = LowerName::from(name);
        let outcome = if request.resolve {
            let handler = Arc::clone(&self.handler);
            self.dns_handle
                .spawn(async move {
                    doggy_dns_sql::refresh_lookup(handler.explain_query(
                        &lower,
                        record_type,
                        client_ip,
                        true,
                    ))
                    .await
                })
                .await
                .map_err(|error| {
                    ExplainAdminError::Internal(format!("explain resolution task failed: {error}"))
                })?
        } else {
            self.handler
                .explain_query(&lower, record_type, client_ip, false)
                .await
        };
        Ok(map_outcome(outcome))
    }
}

fn map_cache(cache: ExplainCache) -> CacheOutcome {
    CacheOutcome {
        state: cache.state,
        remaining_ttl_secs: cache.remaining_ttl_secs,
    }
}

fn map_result(result: ExplainResult) -> ResultOutcome {
    ResultOutcome {
        status: result.status,
        aa: u8::from(result.aa),
        ra: u8::from(result.ra),
    }
}

fn map_sql(sql: ExplainSql) -> SqlOutcome {
    SqlOutcome {
        mode: sql.mode,
        cache: sql.cache.map(map_cache),
        soa_serial: sql.soa_serial,
        result: sql.result.map(map_result),
    }
}

fn map_nacos(nacos: ExplainNacos) -> NacosOutcome {
    NacosOutcome {
        cache: nacos.cache.map(map_cache),
        result: nacos.result.map(map_result),
        weighted: nacos.weighted,
    }
}

fn map_outcome(outcome: CoreExplainOutcome) -> ExplainOutcome {
    // Only inspectable details own reasons that describe the top-level
    // outcome; a non-inspectable route's reason (currently only
    // `plugin_not_inspectable`) stays nested in its `<kind>` payload.
    let route_reason = outcome.route.as_ref().and_then(|route| {
        if matches!(
            &route.detail,
            ExplainRouteDetail::Sql(_) | ExplainRouteDetail::Nacos(_)
        ) {
            route
                .reason
                .filter(|reason| *reason != "plugin_not_inspectable")
        } else {
            None
        }
    });
    let route = outcome.route.map(|route| {
        let reason = route.reason;
        let detail = match route.detail {
            ExplainRouteDetail::Sql(sql) => RouteDetailOutcome::Sql { sql: map_sql(sql) },
            ExplainRouteDetail::Nacos(nacos) => RouteDetailOutcome::Nacos {
                nacos: map_nacos(nacos),
            },
            ExplainRouteDetail::Unsupported => {
                let unsupported = UnsupportedOutcome {
                    cache_inspectable: false,
                    reason: reason.unwrap_or("plugin_not_inspectable"),
                };
                match route.kind {
                    "native" => RouteDetailOutcome::Native {
                        native: unsupported,
                    },
                    "forward" => RouteDetailOutcome::Forward {
                        forward: unsupported,
                    },
                    "recursive" => RouteDetailOutcome::Recursive {
                        recursive: unsupported,
                    },
                    _ => RouteDetailOutcome::Unknown {
                        unknown: unsupported,
                    },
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

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use super::*;
    use doggy_dns_core::handler::{ExplainAcl, ExplainNacos, ExplainQuery, ExplainRoute};
    use doggy_dns_plugin::authority_chain::AuthorityChain;
    use doggy_dns_plugin::{AuthorityHandler, AuthorityResponse};
    use hickory_server::server::RequestInfo;
    use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
    use std::str::FromStr;
    use std::sync::Mutex;
    use tokio::runtime::RuntimeFlavor;

    struct RuntimeCapture {
        flavor: Mutex<Option<RuntimeFlavor>>,
    }

    #[async_trait]
    impl AuthorityHandler for RuntimeCapture {
        async fn lookup(
            &self,
            _name: &LowerName,
            _record_type: RecordType,
            _request_info: Option<&RequestInfo<'_>>,
            _options: LookupOptions,
            _view: u32,
        ) -> LookupControlFlow<AuthorityResponse, LookupError> {
            *self.flavor.lock().expect("capture lock") = tokio::runtime::Handle::try_current()
                .ok()
                .map(|handle| handle.runtime_flavor());
            LookupControlFlow::Skip
        }

        fn is_authoritative(&self) -> bool {
            false
        }
    }

    #[test]
    fn resolve_runs_on_the_dns_runtime_not_the_management_runtime() {
        let dns = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("dns runtime");
        let management = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("management runtime");
        let capture = Arc::new(RuntimeCapture {
            flavor: Mutex::new(None),
        });
        let chain = AuthorityChain::new(vec![(
            "capture".to_string(),
            Arc::clone(&capture) as Arc<dyn AuthorityHandler>,
        )]);
        let handler = Arc::new(DoggyDnsHandler::new(
            Vec::new(),
            Arc::new(chain),
            false,
            doggy_dns_core::handler::AnswerRotation::new(false),
        ));
        let admin = build_explain_admin(handler, dns.handle().clone());
        let mut request = request("api.example.com.", "A", "10.0.0.1");
        request.resolve = true;
        management
            .block_on(admin.explain(request))
            .expect("explain outcome");
        assert_eq!(
            *capture.flavor.lock().expect("capture lock"),
            Some(RuntimeFlavor::MultiThread),
            "resolve=true must run on the DNS worker runtime, not the management runtime"
        );
    }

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

    fn core_outcome(
        kind: &'static str,
        detail: ExplainRouteDetail,
        route_reason: Option<&'static str>,
        top_reason: Option<&'static str>,
    ) -> CoreExplainOutcome {
        CoreExplainOutcome {
            query: ExplainQuery {
                name: LowerName::from(Name::from_str("api.example.com.").expect("name")),
                record_type: RecordType::A,
                client_ip: "10.0.1.20".parse().expect("ip"),
            },
            view: "default".into(),
            acl: ExplainAcl {
                decision: "allow",
                action: None,
            },
            xdp_enabled: false,
            route: Some(ExplainRoute {
                plugin: format!("{kind}[0]"),
                kind,
                matched_zone: None,
                authoritative: Some(true),
                detail,
                reason: route_reason,
            }),
            resolution: None,
            reason: top_reason,
        }
    }

    fn empty_sql() -> ExplainRouteDetail {
        ExplainRouteDetail::Sql(ExplainSql {
            mode: None,
            cache: None,
            soa_serial: None,
            result: None,
        })
    }

    #[test]
    fn map_outcome_promotes_only_sql_route_reasons() {
        let mapped = map_outcome(core_outcome("sql", empty_sql(), Some("cache_miss"), None));
        assert_eq!(mapped.reason, Some("cache_miss"));
        assert!(matches!(
            mapped.route.as_ref().map(|route| &route.detail),
            Some(RouteDetailOutcome::Sql { .. })
        ));

        // A SQL detail's own reason yields to an explicit top-level reason.
        let mapped = map_outcome(core_outcome(
            "sql",
            empty_sql(),
            Some("cache_miss"),
            Some("no_matching_plugin"),
        ));
        assert_eq!(mapped.reason, Some("no_matching_plugin"));

        // A SQL route cannot leak a nested-only reason to the top level.
        let mapped = map_outcome(core_outcome(
            "sql",
            empty_sql(),
            Some("plugin_not_inspectable"),
            None,
        ));
        assert_eq!(mapped.reason, None);
    }

    #[test]
    fn map_outcome_keeps_non_sql_reasons_nested() {
        let mapped = map_outcome(core_outcome(
            "forward",
            ExplainRouteDetail::Unsupported,
            Some("plugin_not_inspectable"),
            None,
        ));
        assert_eq!(mapped.reason, None);
        match mapped.route.expect("route").detail {
            RouteDetailOutcome::Forward { forward } => {
                assert!(!forward.cache_inspectable);
                assert_eq!(forward.reason, "plugin_not_inspectable");
            }
            _ => panic!("expected forward payload"),
        }

        // A future non-inspectable reason must not leak to the top level
        // either.
        let mapped = map_outcome(core_outcome(
            "native",
            ExplainRouteDetail::Unsupported,
            Some("future_reason"),
            None,
        ));
        assert_eq!(mapped.reason, None);
        match mapped.route.expect("route").detail {
            RouteDetailOutcome::Native { native } => {
                assert_eq!(native.reason, "future_reason");
            }
            _ => panic!("expected native payload"),
        }
    }

    #[test]
    fn map_outcome_promotes_nacos_route_reasons_and_maps_detail() {
        let mapped = map_outcome(core_outcome(
            "nacos",
            ExplainRouteDetail::Nacos(ExplainNacos {
                cache: Some(ExplainCache {
                    state: "hit",
                    remaining_ttl_secs: None,
                }),
                result: Some(ExplainResult {
                    status: "NOERROR".into(),
                    aa: true,
                    ra: false,
                }),
                weighted: Some(true),
            }),
            Some("cache_miss"),
            None,
        ));
        assert_eq!(mapped.reason, Some("cache_miss"));
        match mapped.route.expect("route").detail {
            RouteDetailOutcome::Nacos { nacos } => {
                assert_eq!(nacos.cache.expect("cache").state, "hit");
                let result = nacos.result.expect("result");
                assert_eq!(result.status, "NOERROR");
                assert_eq!(result.aa, 1);
                assert_eq!(result.ra, 0);
                assert_eq!(nacos.weighted, Some(true));
            }
            _ => panic!("expected nacos payload"),
        }
    }

    #[test]
    fn map_outcome_unknown_kind_emits_unknown_payload() {
        let mapped = map_outcome(core_outcome(
            "unknown",
            ExplainRouteDetail::Unsupported,
            None,
            None,
        ));
        let json = serde_json::to_value(&mapped).expect("serialize");
        assert_eq!(json["route"]["kind"], "unknown");
        assert_eq!(json["route"]["unknown"]["cache_inspectable"], false);
        assert_eq!(json["route"]["unknown"]["reason"], "plugin_not_inspectable");
        assert!(json["route"].get("native").is_none());
        assert!(json["reason"].is_null());
    }
}
