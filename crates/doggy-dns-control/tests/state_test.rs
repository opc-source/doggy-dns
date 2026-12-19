#![allow(clippy::disallowed_methods)]

mod common;

use chrono::Utc;
use doggy_dns_basic::PluginConfig;
use doggy_dns_control::live::{LiveState, RecursiveSignal};
use doggy_dns_control::state::McpState;

/// Sorted keys of a `details` object. Comparing the whole set pins the emitted
/// contract: an added, dropped or renamed key fails even if every asserted
/// value still reads back.
fn detail_keys(details: &serde_json::Value) -> Vec<&str> {
    let mut keys: Vec<&str> = details
        .as_object()
        .expect("details is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

#[test]
fn instance_id_contains_host_and_pid() {
    let state = McpState::from_parts(
        "dns-node-1".into(),
        4242,
        "0.1.0".into(),
        Utc::now(),
        "0.0.0.0:15353".into(),
        vec!["udp".into(), "tcp".into()],
        Vec::new(),
        "",
        common::FakeLogs::new("info"),
        common::FakeCaches::new(),
        common::FakeAcl::new(),
        common::FakeRrl::new(),
    );
    assert_eq!(state.instance_id, "dns-node-1-4242");
    assert_eq!(state.host, "dns-node-1");
    assert_eq!(state.pid, 4242);
}

#[test]
fn state_preserves_protocols_and_listen_addr() {
    let state = McpState::from_parts(
        "test-host".into(),
        1234,
        "0.2.0".into(),
        Utc::now(),
        "127.0.0.1:5353".into(),
        vec!["udp".into(), "tcp".into(), "dot".into(), "doh".into()],
        Vec::new(),
        "",
        common::FakeLogs::new("info"),
        common::FakeCaches::new(),
        common::FakeAcl::new(),
        common::FakeRrl::new(),
    );
    assert_eq!(state.version, "0.2.0");
    assert_eq!(state.listen_addr, "127.0.0.1:5353");
    assert_eq!(state.protocols.len(), 4);
    assert_eq!(state.protocols[2], "dot");
}

#[test]
fn snapshots_from_applies_kind_defaults_and_order() {
    let toml_str = r#"
[[plugins]]
name = "services"
kind = "nacos"
enabled = false
server_addr = "registry.internal:8848"
namespace = "production"
group = "DNS"
nameservers = ["ns1.example.com."]
zones = ["Nacos.Local."]
authoritative = false

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["8.8.8.8:53"]
max_ttl = 600

[[plugins]]
name = "system"
kind = "native"
authoritative = false

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite://user:secret@host/db"
zones = ["example.com."]
negative_cache_ttl_secs = 30

[[plugins]]
name = "iterative"
kind = "recursive"
roots = "/usr/share/dns/root.hints"
zones = ["Recursive.Local."]
authoritative = false
"#;
    #[derive(serde::Deserialize)]
    struct Wrapper {
        plugins: Vec<PluginConfig>,
    }
    let parsed: Wrapper = toml::from_str(toml_str).unwrap();
    let snapshots = doggy_dns_control::snapshots_from(&parsed.plugins);

    assert_eq!(snapshots.len(), 5);
    assert_eq!(snapshots[0].name, "services");
    assert_eq!(snapshots[0].order, 0);
    assert_eq!(snapshots[0].kind, "nacos");
    assert!(!snapshots[0].enabled);
    assert_eq!(
        detail_keys(&snapshots[0].details),
        [
            "authoritative",
            "group",
            "maxTtl",
            "nameservers",
            "namespace",
            "serverAddr",
            "zones"
        ],
        "nacos details keys"
    );
    assert_eq!(snapshots[0].details["authoritative"], false);
    assert_eq!(snapshots[0].details["serverAddr"], "registry.internal:8848");
    assert_eq!(snapshots[0].details["namespace"], "production");
    assert_eq!(snapshots[0].details["group"], "DNS");
    assert_eq!(
        snapshots[0].details["zones"][0], "nacos.local.",
        "the snapshot reports canonical zones"
    );
    assert_eq!(snapshots[0].details["nameservers"][0], "ns1.example.com.");
    assert_eq!(
        snapshots[0].details["maxTtl"], 6,
        "an omitted max_ttl reports the Nacos default"
    );

    assert_eq!(snapshots[1].kind, "forward");
    assert_eq!(
        detail_keys(&snapshots[1].details),
        [
            "authoritative",
            "cacheSize",
            "maxTtl",
            "minTtl",
            "upstream",
            "zones"
        ],
        "forward details keys"
    );
    assert_eq!(snapshots[1].details["authoritative"], true);
    assert_eq!(snapshots[1].details["upstream"][0], "8.8.8.8:53");
    assert_eq!(snapshots[1].details["cacheSize"], 65536);
    assert_eq!(snapshots[1].details["maxTtl"], 600);
    assert_eq!(snapshots[1].details["minTtl"], 10);

    assert_eq!(snapshots[2].order, 2);
    assert_eq!(snapshots[2].kind, "native");
    assert_eq!(
        detail_keys(&snapshots[2].details),
        ["authoritative", "cacheSize", "maxTtl", "minTtl", "zones"],
        "native details keys"
    );
    assert_eq!(
        snapshots[2].details["authoritative"], false,
        "the configured resolver mode is reported"
    );
    assert_eq!(snapshots[2].details["cacheSize"], 65536);
    assert_eq!(snapshots[2].details["minTtl"], 10);
    assert_eq!(snapshots[2].details["maxTtl"], 300);

    assert_eq!(snapshots[3].order, 3);
    assert_eq!(snapshots[3].kind, "sql");
    assert_eq!(
        detail_keys(&snapshots[3].details),
        [
            "authoritative",
            "cacheSize",
            "maxCacheBytes",
            "maxConnections",
            "maxInflightLookups",
            "maxStaleSecs",
            "metadataRefreshIntervalSecs",
            "minCacheTtlSecs",
            "negativeCacheTtlSecs",
            "queryTimeoutSecs",
            "zones",
        ],
        "sql details keys"
    );
    assert_eq!(snapshots[3].details["authoritative"], true);
    assert_eq!(snapshots[3].details["zones"][0], "example.com.");
    assert_eq!(snapshots[3].details["negativeCacheTtlSecs"], 30);
    assert_eq!(snapshots[3].details["maxConnections"], 4);
    assert_eq!(snapshots[3].details["queryTimeoutSecs"], 3);
    assert!(
        snapshots[3].details.get("databaseUrl").is_none(),
        "the DSN can carry a password and is deliberately omitted: {}",
        snapshots[3].details
    );

    assert_eq!(snapshots[4].order, 4);
    assert_eq!(snapshots[4].kind, "recursive");
    assert_eq!(
        detail_keys(&snapshots[4].details),
        [
            "authoritative",
            "cacheSize",
            "caseRandomization",
            "maxInflightLookups",
            "maxTtl",
            "minTtl",
            "roots",
            "workerThreads",
            "zones",
        ],
        "recursive details keys"
    );
    assert_eq!(snapshots[4].details["roots"], "/usr/share/dns/root.hints");
    assert_eq!(
        snapshots[4].details["zones"][0], "recursive.local.",
        "the snapshot reports canonical zones"
    );
    assert_eq!(
        snapshots[4].details["authoritative"], false,
        "the configured resolver mode is reported"
    );
    assert_eq!(snapshots[4].details["cacheSize"], 65536);
    assert_eq!(snapshots[4].details["minTtl"], 10);
    assert_eq!(snapshots[4].details["maxTtl"], 300);
    assert_eq!(snapshots[4].details["caseRandomization"], true);
    assert_eq!(snapshots[4].details["maxInflightLookups"], 1024);
    assert_eq!(
        snapshots[4].details["workerThreads"],
        serde_json::Value::Null,
        "an unset worker_threads shares the DNS runtime"
    );
}

#[test]
fn a_recursive_signal_renders_under_its_name() {
    let mut state = LiveState::new();
    state.register_recursive("recursive[0]", || RecursiveSignal {
        pool: "shared".to_string(),
        worker_threads: None,
        primed: true,
        last_error: None,
        last_success_age_secs: Some(3),
    });
    let snapshot = state.snapshot();
    let signal = &snapshot["signals"]["recursive[0]"];
    assert_eq!(
        detail_keys(signal),
        [
            "lastError",
            "lastSuccessAgeSecs",
            "pool",
            "primed",
            "workerThreads",
        ],
        "recursive signal keys"
    );
    assert_eq!(signal["pool"], "shared");
    assert_eq!(signal["primed"], true);
    assert_eq!(signal["lastSuccessAgeSecs"], 3);
    assert_eq!(
        signal["workerThreads"],
        serde_json::Value::Null,
        "a shared-pool recursion has no dedicated thread count"
    );
    assert_eq!(
        signal["lastError"],
        serde_json::Value::Null,
        "an unprimed-but-healthy recursion reports no error"
    );
}

#[test]
fn enabled_protocols_reflect_tls_and_https() {
    #[derive(serde::Deserialize)]
    struct Wrapper {
        server: doggy_dns_basic::ServerConfig,
    }
    fn protos(tls: bool, https: bool) -> Vec<String> {
        let toml_str = format!(
            r#"
[server]
listen_addr = "0.0.0.0"
port = 15353
[server.tls]
enabled = {tls}
cert_path = "/tmp/c.pem"
key_path = "/tmp/c.key"
[server.https]
enabled = {https}
cert_path = "/tmp/c.pem"
key_path = "/tmp/c.key"
"#
        );
        let parsed: Wrapper = toml::from_str(&toml_str).unwrap();
        let config = doggy_dns_basic::DoggyDnsConfig {
            server: parsed.server,
            acl: Default::default(),
            rrl: Default::default(),
            middleware: Default::default(),
            plugins: Vec::new(),
            views: Vec::new(),
            delivery: Default::default(),
            response: Default::default(),
            observability: Default::default(),
            xdp: Default::default(),
            control: Default::default(),
        };
        McpState::enabled_protocols(&config)
    }

    assert_eq!(protos(false, false), vec!["udp", "tcp"]);
    assert_eq!(protos(true, false), vec!["udp", "tcp", "dot"]);
    assert_eq!(protos(false, true), vec!["udp", "tcp", "doh"]);
    assert_eq!(protos(true, true), vec!["udp", "tcp", "dot", "doh"]);
}
