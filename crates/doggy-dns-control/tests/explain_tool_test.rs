#![allow(clippy::disallowed_methods)]

mod common;

use common::{FakeExplain, forward_plugins, test_live, test_state};
use doggy_dns_control::explain_control::{
    AclOutcome, CacheOutcome, ExplainAdmin, ExplainAdminError, ExplainOutcome, ExplainRequest,
    NacosOutcome, QueryOutcome, ResultOutcome, RouteDetailOutcome, RouteOutcome,
    UnsupportedOutcome, XdpOutcome,
};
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

    let error = server.explain_query(args("bad", false)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

/// Returns one unsupported (non-SQL) kind payload so serialization of each
/// `route.<kind>` object can be checked through the tool.
struct KindExplain {
    kind: &'static str,
}

#[async_trait::async_trait]
impl ExplainAdmin for KindExplain {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        let detail = match self.kind {
            "native" => RouteDetailOutcome::Native {
                native: UnsupportedOutcome {
                    cache_inspectable: false,
                    reason: "plugin_not_inspectable",
                },
            },
            "forward" => RouteDetailOutcome::Forward {
                forward: UnsupportedOutcome {
                    cache_inspectable: false,
                    reason: "plugin_not_inspectable",
                },
            },
            "recursive" => RouteDetailOutcome::Recursive {
                recursive: UnsupportedOutcome {
                    cache_inspectable: false,
                    reason: "plugin_not_inspectable",
                },
            },
            _ => panic!("unsupported kind fixture"),
        };
        Ok(ExplainOutcome {
            query: QueryOutcome {
                name: "api.example.com.".into(),
                record_type: request.record_type,
                client_ip: request.client_ip,
            },
            view: "default".into(),
            acl: AclOutcome {
                decision: "allow",
                action: None,
            },
            xdp: XdpOutcome { enabled: false },
            route: Some(RouteOutcome {
                plugin: format!("{}[0]", self.kind),
                kind: self.kind,
                matched_zone: None,
                authoritative: Some(true),
                detail,
            }),
            resolution: None,
            reason: None,
        })
    }
}

#[tokio::test]
async fn explain_query_serializes_each_unsupported_kind_nested() {
    for kind in ["native", "forward", "recursive"] {
        let state = test_state(forward_plugins(), CONFIG_TEXT)
            .with_explain_control(Arc::new(KindExplain { kind }));
        let server = DoggyMcpServer::new(Arc::new(state), test_live());
        let json = first_text_json(
            &server
                .explain_query(args("api.example.com.", false))
                .await
                .expect("tool succeeds"),
        );
        assert_eq!(json["route"]["kind"], kind);
        assert_eq!(json["route"]["plugin"], format!("{kind}[0]"));
        assert_eq!(json["route"][kind]["cache_inspectable"], false);
        assert_eq!(json["route"][kind]["reason"], "plugin_not_inspectable");
        assert!(json["reason"].is_null());
        let route = json["route"].as_object().expect("route object");
        for other in ["native", "forward", "recursive", "nacos", "sql"] {
            if other != kind {
                assert!(
                    !route.contains_key(other),
                    "{kind} route leaked a `{other}` payload key"
                );
            }
        }
    }
}

struct DenyExplain;

#[async_trait::async_trait]
impl ExplainAdmin for DenyExplain {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        Ok(ExplainOutcome {
            query: QueryOutcome {
                name: request.name,
                record_type: request.record_type,
                client_ip: request.client_ip,
            },
            view: "default".into(),
            acl: AclOutcome {
                decision: "deny",
                action: Some("drop"),
            },
            xdp: XdpOutcome { enabled: true },
            route: None,
            resolution: None,
            reason: None,
        })
    }
}

#[tokio::test]
async fn explain_query_acl_denial_shape_has_null_route_and_reason() {
    let state =
        test_state(forward_plugins(), CONFIG_TEXT).with_explain_control(Arc::new(DenyExplain));
    let server = DoggyMcpServer::new(Arc::new(state), test_live());
    let json = first_text_json(
        &server
            .explain_query(args("api.example.com.", false))
            .await
            .expect("tool succeeds"),
    );
    assert_eq!(json["acl"]["decision"], "deny");
    assert_eq!(json["acl"]["action"], "drop");
    assert!(json["route"].is_null());
    assert!(json["resolution"].is_null());
    assert!(json["reason"].is_null());
}

#[tokio::test]
async fn explain_query_without_adapter_is_internal_error() {
    let state = test_state(forward_plugins(), CONFIG_TEXT);
    let server = DoggyMcpServer::new(Arc::new(state), test_live());
    let error = server
        .explain_query(args("api.example.com.", false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
}

#[test]
fn explain_query_args_accept_type_key_and_default_resolve() {
    let parsed = serde_json::from_value::<ExplainQueryArgs>(serde_json::json!({
        "name": "api.example.com.",
        "type": "A",
        "client_ip": "10.0.1.20",
    }))
    .expect("documented arguments parse");
    assert_eq!(parsed.name, "api.example.com.");
    assert_eq!(parsed.record_type, "A");
    assert_eq!(parsed.client_ip, "10.0.1.20");
    assert!(!parsed.resolve);

    // `record_type` is not the wire key: only `type` is accepted.
    let error = serde_json::from_value::<ExplainQueryArgs>(serde_json::json!({
        "name": "api.example.com.",
        "record_type": "A",
        "client_ip": "10.0.1.20",
    }))
    .expect_err("record_type is not the wire key");
    assert!(error.to_string().contains("record_type"), "{error}");
}

#[test]
fn explain_query_args_reject_unknown_missing_and_non_bool() {
    let error = serde_json::from_value::<ExplainQueryArgs>(serde_json::json!({
        "name": "api.example.com.",
        "type": "A",
        "client_ip": "10.0.1.20",
        "resolvee": true,
    }))
    .expect_err("unknown fields are rejected");
    assert!(error.to_string().contains("resolvee"), "{error}");

    let error = serde_json::from_value::<ExplainQueryArgs>(serde_json::json!({
        "name": "api.example.com.",
        "type": "A",
        "resolve": false,
    }))
    .expect_err("missing client_ip is rejected");
    assert!(error.to_string().contains("client_ip"), "{error}");

    let error = serde_json::from_value::<ExplainQueryArgs>(serde_json::json!({
        "name": "api.example.com.",
        "type": "A",
        "client_ip": "10.0.1.20",
        "resolve": "yes",
    }))
    .expect_err("non-boolean resolve is rejected");
    assert!(error.to_string().contains("boolean"), "{error}");
}

/// Returns a Nacos detail payload so its nested shape can be checked through
/// the tool without a live Nacos registry.
struct NacosExplainFixture;

#[async_trait::async_trait]
impl ExplainAdmin for NacosExplainFixture {
    async fn explain(&self, request: ExplainRequest) -> Result<ExplainOutcome, ExplainAdminError> {
        Ok(ExplainOutcome {
            query: QueryOutcome {
                name: "api.example.com.".into(),
                record_type: request.record_type,
                client_ip: request.client_ip,
            },
            view: "default".into(),
            acl: AclOutcome {
                decision: "allow",
                action: None,
            },
            xdp: XdpOutcome { enabled: false },
            route: Some(RouteOutcome {
                plugin: "nacos[0]".into(),
                kind: "nacos",
                matched_zone: Some("example.com.".into()),
                authoritative: Some(true),
                detail: RouteDetailOutcome::Nacos {
                    nacos: NacosOutcome {
                        cache: Some(CacheOutcome {
                            state: "hit",
                            remaining_ttl_secs: None,
                        }),
                        result: Some(ResultOutcome {
                            status: "NOERROR".into(),
                            aa: 1,
                            ra: 0,
                        }),
                        weighted: Some(true),
                    },
                },
            }),
            resolution: None,
            reason: None,
        })
    }
}

#[tokio::test]
async fn explain_query_serializes_nacos_detail_nested() {
    let state = test_state(forward_plugins(), CONFIG_TEXT)
        .with_explain_control(Arc::new(NacosExplainFixture));
    let server = DoggyMcpServer::new(Arc::new(state), test_live());
    let json = first_text_json(
        &server
            .explain_query(args("api.example.com.", false))
            .await
            .expect("tool succeeds"),
    );
    assert_eq!(json["route"]["kind"], "nacos");
    assert_eq!(json["route"]["nacos"]["cache"]["state"], "hit");
    assert!(json["route"]["nacos"]["cache"]["remaining_ttl_secs"].is_null());
    assert_eq!(json["route"]["nacos"]["result"]["status"], "NOERROR");
    assert_eq!(json["route"]["nacos"]["result"]["aa"], 1);
    assert_eq!(json["route"]["nacos"]["result"]["ra"], 0);
    assert_eq!(json["route"]["nacos"]["weighted"], true);
    assert!(json["route"].get("sql").is_none());
    assert!(json["reason"].is_null());
}
