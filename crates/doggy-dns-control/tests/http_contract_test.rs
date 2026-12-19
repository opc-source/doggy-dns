#![allow(clippy::disallowed_methods)]

mod common;

use common::{
    FakeAcl, FakeLogs, forward_plugins, test_live, test_state, test_state_with_acl,
    test_state_with_logs,
};
use doggy_dns_control::ControlConfig;
use doggy_dns_control::transport;
use std::sync::Arc;

fn initialize_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {
                "name": "test-client",
                "version": "0.1.0"
            }
        }
    })
}

fn tools_list_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    })
}

async fn post_mcp(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    body: &serde_json::Value,
) -> reqwest::Response {
    let client = reqwest::Client::new();
    let mut req = client
        .post(format!("http://{addr}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body.to_string());
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    req.send().await.unwrap()
}

async fn post_mcp_with_session(
    addr: std::net::SocketAddr,
    session_id: &str,
    body: &serde_json::Value,
) -> reqwest::Response {
    let client = reqwest::Client::new();
    client
        .post(format!("http://{addr}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", session_id)
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn get_path(addr: std::net::SocketAddr, path: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .send()
        .await
        .unwrap()
}

/// Call one tool over the wire and return the whole JSON-RPC body, so a
/// rejected call's error object can be read instead of its result text.
async fn call_tool_response(
    addr: std::net::SocketAddr,
    session_id: Option<&str>,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let resp = match session_id {
        Some(sid) => post_mcp_with_session(addr, sid, &body).await,
        None => post_mcp(addr, None, &body).await,
    };
    assert_eq!(resp.status(), 200);
    parse_sse_or_json(&resp.text().await.unwrap())
}

/// Call one tool over the wire and return the JSON text its result carries.
async fn call_tool(
    addr: std::net::SocketAddr,
    session_id: Option<&str>,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let json = call_tool_response(addr, session_id, name, arguments).await;
    let text = json["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn lists_tools_and_calls_status() {
    let state = Arc::new(test_state(forward_plugins(), ""));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 200);
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());

    let tools_req = tools_list_request();
    let resp = if let Some(ref sid) = session_id {
        post_mcp_with_session(handle.addr, sid, &tools_req).await
    } else {
        post_mcp(handle.addr, None, &tools_req).await
    };
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    let json: serde_json::Value = parse_sse_or_json(&body);
    let tools = json["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);

    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"get_status"));
    assert!(names.contains(&"list_plugins"));
    assert!(names.contains(&"get_config"));
    assert!(names.contains(&"get_runtime_status"));
    assert!(names.contains(&"set_log_level"));
    assert!(names.contains(&"flush_cache"));
    assert!(names.contains(&"set_acl"));
    assert!(names.contains(&"set_rrl"));
    assert!(names.contains(&"explain_query"));
    assert!(names.contains(&"reload_config"));
    assert!(names.contains(&"get_reload_status"));

    for tool in tools {
        let annotations = tool["annotations"].as_object().unwrap();
        let mutating = matches!(
            tool["name"].as_str(),
            Some(
                "explain_query"
                    | "set_log_level"
                    | "flush_cache"
                    | "set_acl"
                    | "set_rrl"
                    | "reload_config"
            )
        );
        assert_eq!(annotations["readOnlyHint"], !mutating);
        assert_eq!(annotations["destructiveHint"], false);
    }

    handle.cancel.cancel();
}

#[tokio::test]
async fn set_log_level_accepts_the_documented_json_arguments() {
    let state = Arc::new(test_state_with_logs(
        forward_plugins(),
        "",
        FakeLogs::new("info"),
    ));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 200);
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());

    // Omitting `reset` proves it is an optional boolean on the wire.
    let reported = call_tool(
        handle.addr,
        session_id.as_deref(),
        "set_log_level",
        serde_json::json!({ "directives": "doggy_dns_nacos=debug" }),
    )
    .await;
    assert_eq!(reported["stdout"], "doggy_dns_nacos=debug");
    assert!(reported["otlp"].is_null());

    let reported = call_tool(
        handle.addr,
        session_id.as_deref(),
        "set_log_level",
        serde_json::json!({ "reset": true }),
    )
    .await;
    assert_eq!(reported["stdout"], "info");

    handle.cancel.cancel();
}

#[tokio::test]
async fn set_acl_accepts_the_documented_json_arguments() {
    let state = Arc::new(test_state_with_acl(forward_plugins(), "", FakeAcl::new()));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 200);
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());

    // The snake_case enum spellings the schema advertises are what a client
    // sends; omitting `reset` proves it is an optional boolean on the wire.
    let policy = serde_json::json!({
        "enabled": true,
        "default": "deny",
        "allow": ["10.0.0.0/8"],
        "deny": [],
        "action": "refuse"
    });
    let reported = call_tool(
        handle.addr,
        session_id.as_deref(),
        "set_acl",
        serde_json::json!({ "policy": policy }),
    )
    .await;
    assert_eq!(reported["policy"]["enabled"], true);
    assert_eq!(reported["policy"]["default"], "deny");
    assert_eq!(reported["policy"]["action"], "refuse");
    assert_eq!(
        reported["policy"]["allow"],
        serde_json::json!(["10.0.0.0/8"])
    );

    let status = call_tool(
        handle.addr,
        session_id.as_deref(),
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(status["acl"]["policy"]["allow"], policy["allow"]);
    assert_eq!(status["acl"]["policy"]["default"], "deny");
    assert_eq!(status["acl"]["denied"], 0);

    let reported = call_tool(
        handle.addr,
        session_id.as_deref(),
        "set_acl",
        serde_json::json!({ "reset": true }),
    )
    .await;
    assert_eq!(reported["policy"]["enabled"], false);

    handle.cancel.cancel();
}

/// The tool's own argument refusals reach the client as JSON-RPC invalid
/// params: neither member, both members, and a policy the adapter cannot
/// compile.
#[tokio::test]
async fn set_acl_reports_argument_refusals_as_invalid_params() {
    let state = Arc::new(test_state_with_acl(forward_plugins(), "", FakeAcl::new()));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 200);
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());

    for arguments in [
        serde_json::json!({}),
        serde_json::json!({ "policy": { "enabled": true }, "reset": true }),
        serde_json::json!({ "policy": { "allow": ["bad-cidr"] } }),
        serde_json::json!({ "policy": { "deny": ["10.0.0.0/99"] } }),
    ] {
        let json = call_tool_response(
            handle.addr,
            session_id.as_deref(),
            "set_acl",
            arguments.clone(),
        )
        .await;
        assert_eq!(json["error"]["code"], -32602, "arguments: {arguments}");
    }

    handle.cancel.cancel();
}

/// A policy member outside the schema's enum never reaches the tool: rmcp turns
/// an argument deserialization failure into an error-flagged tool result.
#[tokio::test]
async fn set_acl_rejects_an_unknown_enum_spelling() {
    let state = Arc::new(test_state_with_acl(forward_plugins(), "", FakeAcl::new()));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 200);
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());

    let json = call_tool_response(
        handle.addr,
        session_id.as_deref(),
        "set_acl",
        serde_json::json!({ "policy": { "enabled": true, "action": "bogus" } }),
    )
    .await;
    assert_eq!(json["result"]["isError"], true, "body: {json}");
    let text = json["result"]["content"][0]["text"].as_str().unwrap();
    // The wording and the `failed to deserialize parameters` prefix belong to
    // rmcp; what must survive a bump is that the rejection names the value the
    // caller sent, so a typo is diagnosable from the reply alone.
    assert!(
        text.contains("bogus"),
        "the error must name the rejected value, got: {text}"
    );

    handle.cancel.cancel();
}

#[tokio::test]
async fn rejects_missing_or_wrong_token() {
    let state = Arc::new(test_state(forward_plugins(), ""));
    let cfg = ControlConfig {
        port: 0,
        token: Some("s3cret".into()),
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 401);

    let resp = post_mcp(handle.addr, Some("wrong"), &initialize_request()).await;
    assert_eq!(resp.status(), 401);

    let resp = post_mcp(handle.addr, Some("s3cret"), &initialize_request()).await;
    assert_eq!(resp.status(), 200);

    handle.cancel.cancel();
}

#[tokio::test]
async fn initialize_returns_doggy_dns_control_server_info() {
    let state = Arc::new(test_state(forward_plugins(), ""));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    let body = resp.text().await.unwrap();
    let json: serde_json::Value = parse_sse_or_json(&body);
    let server_info = &json["result"]["serverInfo"];
    assert_eq!(server_info["name"], "doggy-dns-control");

    handle.cancel.cancel();
}

#[tokio::test]
async fn health_endpoints_bypass_the_mcp_token() {
    let state = Arc::new(test_state(forward_plugins(), ""));
    let cfg = ControlConfig {
        port: 0,
        token: Some("s3cret".into()),
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = get_path(handle.addr, "/healthz").await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(json["status"], "ok");

    // /readyz is a report, not a verdict: always 200, signals in the body.
    let resp = get_path(handle.addr, "/readyz").await;
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(json["signals"]["nacos[0]"]["subscribedServices"], 3);
    // The probe answers "is this instance serving?", not what it refuses.
    assert!(json.get("acl").is_none(), "/readyz carries no acl block");

    handle.cancel.cancel();
}

#[tokio::test]
async fn endpoints_subset_hides_unselected_routes() {
    let state = Arc::new(test_state(forward_plugins(), ""));
    let cfg = ControlConfig {
        port: 0,
        token: None,
        endpoints: vec!["healthz".into()],
        ..Default::default()
    };
    let handle = transport::start(state, test_live(), cfg).await.unwrap();

    let resp = get_path(handle.addr, "/healthz").await;
    assert_eq!(resp.status(), 200);

    let resp = get_path(handle.addr, "/readyz").await;
    assert_eq!(resp.status(), 404);

    let resp = post_mcp(handle.addr, None, &initialize_request()).await;
    assert_eq!(resp.status(), 404);

    handle.cancel.cancel();
}

fn parse_sse_or_json(body: &str) -> serde_json::Value {
    if let Ok(json) = serde_json::from_str(body) {
        return json;
    }
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(json) = serde_json::from_str(data.trim())
        {
            return json;
        }
    }
    panic!("could not parse response as JSON or SSE: {body}")
}
