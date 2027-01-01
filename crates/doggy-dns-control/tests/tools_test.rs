#![allow(clippy::disallowed_methods)]

mod common;

use chrono::Utc;
use common::{
    FakeAcl, FakeCaches, FakeLogs, FakeRrl, forward_plugins, test_live, test_state,
    test_state_with_acl, test_state_with_caches, test_state_with_logs, test_state_with_rrl,
};
use doggy_dns_control::server::{
    DoggyMcpServer, FlushCacheArgs, LogLevelArgs, SetAclArgs, SetRrlArgs,
};
use doggy_dns_control::state::McpState;
use doggy_dns_control::{
    AclAction, AclAdmin, AclAdminError, AclDefault, AclPolicy, AclState, CacheAdmin,
    CacheAdminError, CacheFlushOutcome, FlushStrategy, LogLevelAdmin, LogLevelAdminError,
    LogLevelState, RrlAdmin, RrlPolicy,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ErrorCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The raw config the fixture reports; `get_config` reads it back.
const CONFIG_TEXT: &str = "[server]\nlisten_addr = \"0.0.0.0\"\nport = 15353\n";

fn first_text_json(result: &rmcp::model::CallToolResult) -> serde_json::Value {
    let text = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
        .expect("expected text content");
    serde_json::from_str(text).expect("expected valid JSON")
}

#[tokio::test]
async fn get_status_returns_identity_and_uptime() {
    let server = DoggyMcpServer::new(
        Arc::new(test_state(forward_plugins(), CONFIG_TEXT)),
        test_live(),
    );
    let result = server.get_status().await.unwrap();
    let json = first_text_json(&result);
    assert_eq!(json["instanceId"], "dns-node-1-4242");
    assert_eq!(json["host"], "dns-node-1");
    assert_eq!(json["version"], "0.1.0");
    assert_eq!(json["pid"], 4242);
    assert_eq!(json["listenAddr"], "0.0.0.0:15353");
    assert_eq!(json["protocols"][0], "udp");
    assert_eq!(json["protocols"][1], "tcp");
    assert_eq!(json["status"], "running");
    assert!(json["uptimeSeconds"].as_u64().is_some());
    assert!(json["startedAt"].as_str().is_some());
}

#[tokio::test]
async fn list_plugins_returns_snapshots() {
    let server = DoggyMcpServer::new(
        Arc::new(test_state(forward_plugins(), CONFIG_TEXT)),
        test_live(),
    );
    let result = server.list_plugins().await.unwrap();
    let json = first_text_json(&result);
    let plugins = json["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["kind"], "forward");
    assert_eq!(plugins[0]["order"], 0);
    assert!(plugins[0]["enabled"].as_bool().unwrap());
}

#[tokio::test]
async fn get_config_redacts_sensitive_keys() {
    let raw = r#"
[server]
listen_addr = "127.0.0.1"
port = 53

[observability.basic_auth]
username = "admin"
password = "hunter2"
"#;
    let state = McpState::from_parts(
        "h".into(),
        1,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:53".into(),
        vec!["udp".into()],
        Vec::new(),
        raw,
        FakeLogs::new("info"),
        FakeCaches::new(),
        FakeAcl::new(),
        FakeRrl::new(),
    );
    let server = DoggyMcpServer::new(Arc::new(state), test_live());
    let result = server.get_config().await.unwrap();
    let json = first_text_json(&result);

    assert_eq!(json["format"], "toml");
    let content = json["content"].as_str().unwrap();
    assert!(content.contains("admin"));
    assert!(!content.contains("hunter2"));
    assert!(content.contains("***"));
    assert!(!json["redactedKeys"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn get_config_returns_parse_error_for_malformed_content() {
    let state = McpState::from_parts(
        "h".into(),
        1,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:53".into(),
        vec![],
        Vec::new(),
        "this is = = not valid toml",
        FakeLogs::new("info"),
        FakeCaches::new(),
        FakeAcl::new(),
        FakeRrl::new(),
    );
    let server = DoggyMcpServer::new(Arc::new(state), test_live());
    let result = server.get_config().await.unwrap();
    let json = first_text_json(&result);
    assert_eq!(json["error"]["code"], "config_parse_error");
}

#[tokio::test]
async fn tools_declare_annotations() {
    let server = DoggyMcpServer::new(
        Arc::new(test_state(forward_plugins(), CONFIG_TEXT)),
        test_live(),
    );
    let tools = server.tool_declarations();
    assert_eq!(tools.len(), 11);

    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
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

    for tool in &tools {
        let annotations = tool.annotations.as_ref().unwrap();
        let mutating = matches!(
            tool.name.as_ref(),
            "set_log_level"
                | "flush_cache"
                | "set_acl"
                | "set_rrl"
                | "explain_query"
                | "reload_config"
        );
        assert_eq!(
            annotations.read_only_hint,
            Some(!mutating),
            "unexpected read_only_hint on {}",
            tool.name
        );
        assert_eq!(annotations.destructive_hint, Some(false));
        assert_eq!(annotations.idempotent_hint, Some(true));
        assert_eq!(annotations.open_world_hint, Some(false));
    }
}

#[tokio::test]
async fn get_runtime_status_returns_registered_signals() {
    let server = DoggyMcpServer::new(
        Arc::new(test_state(forward_plugins(), CONFIG_TEXT)),
        test_live(),
    );
    let result = server.get_runtime_status().await.unwrap();
    let json = first_text_json(&result);
    assert_eq!(json["signals"]["nacos[0]"]["subscribedServices"], 3);
}

fn server_with_logs(logs: Arc<dyn LogLevelAdmin>) -> DoggyMcpServer {
    let state = test_state_with_logs(forward_plugins(), CONFIG_TEXT, logs);
    DoggyMcpServer::new(Arc::new(state), test_live())
}

fn log_level_args(directives: Option<&str>, reset: bool) -> Parameters<LogLevelArgs> {
    Parameters(LogLevelArgs {
        directives: directives.map(str::to_string),
        reset,
    })
}

#[tokio::test]
async fn get_runtime_status_reports_log_directives() {
    let server = server_with_logs(FakeLogs::new("info"));
    let json = first_text_json(&server.get_runtime_status().await.unwrap());
    assert_eq!(json["logs"]["stdout"], "info");
    assert!(json["logs"]["otlp"].is_null());
}

#[tokio::test]
async fn set_log_level_changes_the_filter() {
    let server = server_with_logs(FakeLogs::new("info"));

    let json = first_text_json(
        &server
            .set_log_level(log_level_args(Some("doggy_dns_nacos=debug"), false))
            .await
            .unwrap(),
    );
    assert_eq!(json["stdout"], "doggy_dns_nacos=debug");
    assert!(json["otlp"].is_null());
}

#[tokio::test]
async fn set_log_level_resets_to_the_startup_filter() {
    let server = server_with_logs(FakeLogs::new("warn"));
    server
        .set_log_level(log_level_args(Some("debug"), false))
        .await
        .unwrap();

    let json = first_text_json(
        &server
            .set_log_level(log_level_args(None, true))
            .await
            .unwrap(),
    );
    assert_eq!(json["stdout"], "warn");
}

#[tokio::test]
async fn set_log_level_rejects_bad_and_ambiguous_input() {
    let server = server_with_logs(FakeLogs::new("info"));

    let error = server
        .set_log_level(log_level_args(Some("bogus"), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server
        .set_log_level(log_level_args(Some("debug"), true))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server
        .set_log_level(log_level_args(None, false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

/// A log control whose outputs are all disabled; `set_log_level` must refuse it.
struct NoOutputs;

impl LogLevelAdmin for NoOutputs {
    fn current(&self) -> LogLevelState {
        LogLevelState {
            stdout: None,
            otlp: None,
        }
    }

    fn set(&self, _directives: &str) -> Result<LogLevelState, LogLevelAdminError> {
        Ok(self.current())
    }

    fn reset(&self) -> Result<LogLevelState, LogLevelAdminError> {
        Ok(self.current())
    }
}

#[tokio::test]
async fn set_log_level_errors_when_no_output_is_enabled() {
    let server = server_with_logs(Arc::new(NoOutputs));
    let error = server
        .set_log_level(log_level_args(Some("debug"), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
}

struct TrackingNoOutputs(Arc<AtomicUsize>);

impl LogLevelAdmin for TrackingNoOutputs {
    fn current(&self) -> LogLevelState {
        LogLevelState {
            stdout: None,
            otlp: None,
        }
    }

    fn set(&self, _directives: &str) -> Result<LogLevelState, LogLevelAdminError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(self.current())
    }

    fn reset(&self) -> Result<LogLevelState, LogLevelAdminError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(self.current())
    }
}

#[tokio::test]
async fn set_log_level_refuses_no_outputs_before_changing_them() {
    let calls = Arc::new(AtomicUsize::new(0));
    let control: Arc<dyn LogLevelAdmin> = Arc::new(TrackingNoOutputs(Arc::clone(&calls)));
    let server = server_with_logs(control);
    let error = server
        .set_log_level(log_level_args(Some("debug"), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "a refused call must not mutate the log control or record an override"
    );
}

fn flush_args(
    names: Option<&[&str]>,
    all: bool,
    record_types: Option<&[&str]>,
    strategy: FlushStrategy,
) -> Parameters<FlushCacheArgs> {
    flush_args_with_view(names, all, record_types, strategy, None)
}

fn flush_args_with_view(
    names: Option<&[&str]>,
    all: bool,
    record_types: Option<&[&str]>,
    strategy: FlushStrategy,
    view: Option<&str>,
) -> Parameters<FlushCacheArgs> {
    Parameters(FlushCacheArgs {
        names: names.map(|names| names.iter().map(|s| s.to_string()).collect()),
        all,
        record_types: record_types.map(|types| types.iter().map(|s| s.to_string()).collect()),
        strategy,
        view: view.map(str::to_string),
    })
}

fn server_with_caches(caches: Arc<dyn CacheAdmin>) -> DoggyMcpServer {
    DoggyMcpServer::new(
        Arc::new(test_state_with_caches(
            forward_plugins(),
            CONFIG_TEXT,
            caches,
        )),
        test_live(),
    )
}

/// A typo'd argument is rejected instead of silently refreshing `default`:
/// `flush_cache` accepts the same strict shape as `set_acl` and `set_rrl`.
#[test]
fn flush_cache_rejects_unknown_arguments() {
    let error = serde_json::from_value::<FlushCacheArgs>(serde_json::json!({
        "names": ["a.example.com"],
        "strategy": "refresh",
        "veiw": "city",
    }))
    .unwrap_err();
    assert!(error.to_string().contains("veiw"), "{error}");
}

#[tokio::test]
async fn flush_cache_clear_uses_default_types() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(
                Some(&["a.example.com"]),
                false,
                None,
                FlushStrategy::Clear,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(json["strategy"], "clear");
    assert_eq!(json["record_types"], serde_json::json!(["A", "AAAA"]));
    assert_eq!(json["xdp"]["entries_removed"], 0);
    assert_eq!(json["resolvers"], serde_json::json!(["fake"]));
    assert_eq!(json["refreshed"], serde_json::json!([]));

    let calls = caches.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].names, vec!["a.example.com".to_string()]);
    assert_eq!(calls[0].strategy, FlushStrategy::Clear);
}

#[tokio::test]
async fn flush_cache_refresh_echoes_per_type_results() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(
                Some(&["a.example.com"]),
                false,
                Some(&["A", "AAAA"]),
                FlushStrategy::Refresh,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(json["strategy"], "refresh");
    assert_eq!(json["record_types"], serde_json::json!(["A", "AAAA"]));
    // Refresh deletes nothing, so the XDP counter is absent, not zero.
    assert!(json["xdp"].is_null());
    assert_eq!(json["refreshed"].as_array().unwrap().len(), 2);
    assert_eq!(json["refreshed"][0]["record_type"], "A");
    assert_eq!(json["refreshed"][1]["record_type"], "AAAA");
    assert_eq!(json["refreshed"][0]["status"], "NOERROR");
    assert_eq!(json["refreshed"][0]["answers"], 1);
    assert_eq!(
        json["refreshed"][0]["records"],
        serde_json::json!([{
            "name": "a.example.com",
            "record_type": "A",
            "ttl": 30,
            "data": "192.0.2.9",
        }])
    );
}

#[tokio::test]
async fn flush_cache_refresh_passes_the_view() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args_with_view(
                Some(&["a.example.com"]),
                false,
                Some(&["A"]),
                FlushStrategy::Refresh,
                Some("city"),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(json["view"], "city");
    assert_eq!(
        caches.calls.lock().unwrap()[0].view.as_deref(),
        Some("city")
    );
}

/// `default` is the reserved view, not an unknown name: the tool passes it
/// through like any declared view rather than rejecting it.
///
/// Note: this fake does not validate view names (it cannot see the handler
/// catalog); the binary smoke test covers the real adapter's validation.
#[tokio::test]
async fn flush_cache_refresh_accepts_the_default_view() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args_with_view(
                Some(&["a.example.com"]),
                false,
                None,
                FlushStrategy::Refresh,
                Some("default"),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(json["view"], "default");
    assert_eq!(
        caches.calls.lock().unwrap()[0].view.as_deref(),
        Some("default")
    );
}

#[tokio::test]
async fn flush_cache_clear_omits_the_view() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(
                Some(&["a.example.com"]),
                false,
                None,
                FlushStrategy::Clear,
            ))
            .await
            .unwrap(),
    );
    assert!(json.get("view").is_none(), "{json}");
}

#[tokio::test]
async fn flush_cache_all_routes_to_flush_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let json = first_text_json(
        &server
            .flush_cache(flush_args(None, true, None, FlushStrategy::Clear))
            .await
            .unwrap(),
    );
    assert_eq!(json["record_types"], serde_json::json!([]));
    assert_eq!(*caches.all_calls.lock().unwrap(), 1);
    assert!(caches.calls.lock().unwrap().is_empty());
}

/// A rejected call answers invalid params and reaches neither admin entry point.
async fn assert_rejected(
    server: &DoggyMcpServer,
    caches: &FakeCaches,
    args: Parameters<FlushCacheArgs>,
) {
    let error = server.flush_cache(args).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(caches.calls.lock().unwrap().is_empty());
    assert_eq!(*caches.all_calls.lock().unwrap(), 0);
}

// One test per rejection rule, so a failure names the rule that broke.

#[tokio::test]
async fn flush_cache_rejects_names_together_with_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(Some(&["a.example.com"]), true, None, FlushStrategy::Clear),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_neither_names_nor_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(None, false, None, FlushStrategy::Clear),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_refresh_with_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(None, true, None, FlushStrategy::Refresh),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_record_types_with_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(None, true, Some(&["A"]), FlushStrategy::Clear),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_empty_names() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(Some(&[]), false, None, FlushStrategy::Clear),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_empty_record_types() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    assert_rejected(
        &server,
        &caches,
        flush_args(
            Some(&["a.example.com"]),
            false,
            Some(&[]),
            FlushStrategy::Clear,
        ),
    )
    .await;
}

#[tokio::test]
async fn flush_cache_rejects_view_with_clear() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let error = server
        .flush_cache(flush_args_with_view(
            Some(&["a.example.com"]),
            false,
            None,
            FlushStrategy::Clear,
            Some("city"),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("requires `strategy = refresh`"),
        "{error:?}"
    );
    assert!(caches.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn flush_cache_rejects_view_with_all() {
    let caches = FakeCaches::new();
    let server = server_with_caches(caches.clone());
    let error = server
        .flush_cache(flush_args_with_view(
            None,
            true,
            None,
            FlushStrategy::Refresh,
            Some("city"),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("cannot be combined with `all`"),
        "{error:?}"
    );
    assert!(caches.calls.lock().unwrap().is_empty());
    assert_eq!(*caches.all_calls.lock().unwrap(), 0);
}

/// A cache admin that refuses both entry points, one per error variant.
struct RejectingCaches;

#[async_trait::async_trait]
impl CacheAdmin for RejectingCaches {
    async fn flush_all(&self) -> Result<CacheFlushOutcome, CacheAdminError> {
        Err(CacheAdminError::Internal(
            "no cache layer is configured".to_string(),
        ))
    }

    async fn flush_names(
        &self,
        _names: &[String],
        _record_types: &[String],
        _strategy: FlushStrategy,
        _view: Option<&str>,
    ) -> Result<CacheFlushOutcome, CacheAdminError> {
        Err(CacheAdminError::Invalid("invalid name `?`".to_string()))
    }
}

#[tokio::test]
async fn flush_cache_maps_adapter_errors() {
    let server = server_with_caches(Arc::new(RejectingCaches));

    let error = server
        .flush_cache(flush_args(None, true, None, FlushStrategy::Clear))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);

    let error = server
        .flush_cache(flush_args(
            Some(&["a.example.com"]),
            false,
            None,
            FlushStrategy::Clear,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

fn server_with_acl(acl: Arc<dyn AclAdmin>) -> DoggyMcpServer {
    let state = test_state_with_acl(forward_plugins(), CONFIG_TEXT, acl);
    DoggyMcpServer::new(Arc::new(state), test_live())
}

fn acl_policy(allow: &[&str]) -> AclPolicy {
    AclPolicy {
        enabled: true,
        default: AclDefault::Deny,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: Vec::new(),
        action: AclAction::Refuse,
    }
}

fn acl_args(policy: Option<AclPolicy>, reset: bool) -> Parameters<SetAclArgs> {
    Parameters(SetAclArgs { policy, reset })
}

#[tokio::test]
async fn set_acl_changes_the_policy() {
    let server = server_with_acl(FakeAcl::new());
    let json = first_text_json(
        &server
            .set_acl(acl_args(Some(acl_policy(&["10.0.0.0/8"])), false))
            .await
            .unwrap(),
    );
    assert_eq!(json["policy"]["enabled"], true);
    assert_eq!(json["policy"]["allow"][0], "10.0.0.0/8");
    assert_eq!(json["policy"]["deny"], serde_json::json!([]));
    // The two enums travel snake_case on the wire.
    assert_eq!(json["policy"]["default"], "deny");
    assert_eq!(json["policy"]["action"], "refuse");
    assert_eq!(json["denied"], 0);
    assert_eq!(json["dropped"], 0);
}

#[tokio::test]
async fn set_acl_resets_to_the_startup_policy() {
    let server = server_with_acl(FakeAcl::new());
    server
        .set_acl(acl_args(Some(acl_policy(&["10.0.0.0/8"])), false))
        .await
        .unwrap();

    let json = first_text_json(&server.set_acl(acl_args(None, true)).await.unwrap());
    assert_eq!(json["policy"]["enabled"], false);
    assert!(json["policy"]["allow"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn set_acl_rejects_bad_and_ambiguous_input() {
    let server = server_with_acl(FakeAcl::new());

    let error = server
        .set_acl(acl_args(Some(acl_policy(&[])), true))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server.set_acl(acl_args(None, false)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server
        .set_acl(acl_args(Some(acl_policy(&["bad-cidr"])), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

#[tokio::test]
async fn get_runtime_status_reports_acl() {
    let server = server_with_acl(FakeAcl::new());
    let json = first_text_json(&server.get_runtime_status().await.unwrap());
    assert_eq!(json["acl"]["policy"]["enabled"], false);
    assert_eq!(json["acl"]["policy"]["default"], "deny");
    assert_eq!(json["acl"]["policy"]["action"], "refuse");
    assert_eq!(json["acl"]["denied"], 0);
    assert_eq!(json["acl"]["dropped"], 0);
}

/// An admin that fails `reset` for its own reasons. The binary's adapter cannot
/// (the startup policy is compiled at boot), so this is the only way to pin the
/// `Internal` half of the error mapping.
struct InternalFailAcl;

impl AclAdmin for InternalFailAcl {
    fn current(&self) -> AclState {
        AclState {
            policy: AclPolicy::default(),
            denied: 0,
            dropped: 0,
        }
    }

    fn set(&self, policy: AclPolicy) -> Result<AclState, AclAdminError> {
        Ok(AclState {
            policy,
            denied: 0,
            dropped: 0,
        })
    }

    fn reset(&self) -> Result<AclState, AclAdminError> {
        Err(AclAdminError::Internal("startup policy unavailable".into()))
    }
}

#[tokio::test]
async fn set_acl_maps_an_internal_failure_to_internal_error() {
    let server = server_with_acl(Arc::new(InternalFailAcl));
    let error = server.set_acl(acl_args(None, true)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
}

/// A partial `policy` is a full replacement whose omitted fields take the
/// compiled-in defaults, `enabled` included: `{"policy":{"allow":[...]}}` does
/// not add a rule to the running policy, it installs a *disabled* policy with
/// that one allow entry. Pinned rather than changed: callers are told to send
/// the whole object.
#[test]
fn partial_policy_defaults_to_disabled_and_empty() {
    let policy: AclPolicy = serde_json::from_value(serde_json::json!({ "allow": ["10.0.0.0/8"] }))
        .expect("a partial policy deserialises");

    assert!(!policy.enabled, "an omitted `enabled` defaults to false");
    assert_eq!(policy.default, AclDefault::Deny);
    assert_eq!(policy.deny, Vec::<String>::new());
    assert_eq!(policy.action, AclAction::Refuse);
    assert_eq!(policy.allow, vec!["10.0.0.0/8".to_string()]);
}

/// A misspelled policy key must fail the deserialisation instead of being
/// silently dropped, which would apply a weaker policy and still report
/// success.
#[test]
fn acl_policy_rejects_an_unknown_field() {
    let error = serde_json::from_value::<AclPolicy>(serde_json::json!({
        "enabled": true,
        "denny": ["10.0.0.0/8"],
    }))
    .expect_err("a typo'd `deny` must not deserialise");

    let message = error.to_string();
    assert!(
        message.contains("unknown field `denny`"),
        "error should name the unknown field, got: {message}"
    );
}

/// The same holds one level up: a typo'd argument name never reaches `set_acl`.
#[test]
fn set_acl_args_rejects_an_unknown_field() {
    let error = serde_json::from_value::<SetAclArgs>(serde_json::json!({ "polciy": {} }))
        .expect_err("a typo'd `policy` must not deserialise");

    let message = error.to_string();
    assert!(
        message.contains("unknown field `polciy`"),
        "error should name the unknown field, got: {message}"
    );
}

/// A typo'd argument to `set_log_level` must not silently become a reset.
#[test]
fn set_log_level_args_rejects_an_unknown_field() {
    let error = serde_json::from_value::<LogLevelArgs>(serde_json::json!({
        "directive": "debug",
        "reset": true,
    }))
    .expect_err("a typo'd `directives` must not deserialise");

    let message = error.to_string();
    assert!(
        message.contains("unknown field `directive`"),
        "error should name the unknown field, got: {message}"
    );
}

fn server_with_rrl(rrl: Arc<dyn RrlAdmin>) -> DoggyMcpServer {
    let state = test_state_with_rrl(forward_plugins(), CONFIG_TEXT, rrl);
    DoggyMcpServer::new(Arc::new(state), test_live())
}

fn rrl_policy() -> RrlPolicy {
    RrlPolicy {
        enabled: true,
        positive_per_second: 9,
        window_secs: 30,
        slip: 3,
        log_only: true,
        exempt_clients: vec!["10.0.0.0/8".to_string()],
        ..RrlPolicy::default()
    }
}

fn rrl_args(policy: Option<RrlPolicy>, reset: bool) -> Parameters<SetRrlArgs> {
    Parameters(SetRrlArgs { policy, reset })
}

#[tokio::test]
async fn set_rrl_changes_the_policy() {
    let server = server_with_rrl(FakeRrl::new());
    let json = first_text_json(
        &server
            .set_rrl(rrl_args(Some(rrl_policy()), false))
            .await
            .unwrap(),
    );
    assert_eq!(json["policy"]["enabled"], true);
    assert_eq!(json["policy"]["positive_per_second"], 9);
    assert_eq!(json["policy"]["window_secs"], 30);
    assert_eq!(json["policy"]["slip"], 3);
    assert_eq!(json["policy"]["log_only"], true);
    assert_eq!(json["policy"]["exempt_clients"][0], "10.0.0.0/8");
    assert_eq!(json["overLimit"], 0);
    assert_eq!(json["dropped"], 0);
}

#[tokio::test]
async fn set_rrl_resets_to_the_startup_policy() {
    let server = server_with_rrl(FakeRrl::new());
    server
        .set_rrl(rrl_args(Some(rrl_policy()), false))
        .await
        .unwrap();

    let json = first_text_json(&server.set_rrl(rrl_args(None, true)).await.unwrap());
    assert_eq!(json["policy"]["enabled"], false);
    assert!(
        json["policy"]["exempt_clients"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn set_rrl_rejects_bad_and_ambiguous_input() {
    let server = server_with_rrl(FakeRrl::new());

    let error = server
        .set_rrl(rrl_args(Some(rrl_policy()), true))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let error = server.set_rrl(rrl_args(None, false)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let mut bad_prefix = rrl_policy();
    bad_prefix.ipv4_prefix_len = 33;
    let error = server
        .set_rrl(rrl_args(Some(bad_prefix), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let mut bad_window = rrl_policy();
    bad_window.window_secs = 0;
    let error = server
        .set_rrl(rrl_args(Some(bad_window), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);

    let mut bad_cidr = rrl_policy();
    bad_cidr.exempt_clients = vec!["bad-cidr".to_string()];
    let error = server
        .set_rrl(rrl_args(Some(bad_cidr), false))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
}

#[tokio::test]
async fn get_runtime_status_reports_rrl() {
    let server = server_with_rrl(FakeRrl::new());
    let json = first_text_json(&server.get_runtime_status().await.unwrap());
    assert_eq!(json["rrl"]["policy"]["enabled"], false);
    assert_eq!(json["rrl"]["policy"]["positive_per_second"], 5);
    assert_eq!(json["rrl"]["overLimit"], 0);
    assert_eq!(json["rrl"]["dropped"], 0);
    assert_eq!(json["rrl"]["truncated"], 0);
    assert_eq!(json["rrl"]["logged"], 0);
}

#[test]
fn server_info_version_matches_crate_version() {
    let version = env!("CARGO_PKG_VERSION");
    let source = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/server.rs"));
    assert!(
        source.contains(&format!("version = \"{version}\"")),
        "the rmcp tool_handler literal in server.rs must match CARGO_PKG_VERSION ({version})"
    );
}
