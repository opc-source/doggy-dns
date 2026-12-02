#![allow(clippy::disallowed_methods)]

mod common;

use common::{FakeLogs, forward_plugins, test_live, test_state, test_state_with_logs};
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

/// Call one tool over the wire and return the JSON text its result carries.
async fn call_tool(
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
    let json = parse_sse_or_json(&resp.text().await.unwrap());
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
    assert_eq!(tools.len(), 6);

    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"get_status"));
    assert!(names.contains(&"list_plugins"));
    assert!(names.contains(&"get_config"));
    assert!(names.contains(&"get_runtime_status"));
    assert!(names.contains(&"set_log_level"));
    assert!(names.contains(&"flush_cache"));

    for tool in tools {
        let annotations = tool["annotations"].as_object().unwrap();
        let mutating = matches!(tool["name"].as_str(), Some("set_log_level" | "flush_cache"));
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
    assert_eq!(
        json["signals"]["nacos.nacos.local"]["subscribedServices"],
        3
    );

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
