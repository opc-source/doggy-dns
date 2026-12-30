#![cfg(feature = "nacos")]

use super::*;
use doggy_dns_basic::remote::LKG_FILE_NAME;
use doggy_dns_testutil::TempDir;
use nacos_sdk::api::config::{ConfigService, ConfigServiceBuilder};
use nacos_sdk::api::props::{CacheKind, ClientProps};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::net::TcpListener;

fn bootstrap(dir: &Path, addr: &str, id: &str) -> PathBuf {
    let path = dir.join("bootstrap.toml");
    let port = dns_port();
    let cache = dir.join("cache");
    fs::write(
        &path,
        format!(
            r#"
[config]
source = "nacos"
[config.nacos]
server_addr = "{addr}"
namespace = "public"
group = "DNS"
data_id = "{id}"
cache_dir = "{}"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["readyz","mcp"]
"#,
            cache.display()
        ),
    )
    .unwrap();
    path
}

fn runtime(name: &str, upstream: std::net::SocketAddr) -> String {
    format!("[[plugins]]\nname='{name}'\nkind='forward'\nupstream=['{upstream}']\n")
}

fn cached(dir: &Path) -> Option<String> {
    let path = fs::read_dir(dir.join("cache"))
        .ok()?
        .next()?
        .ok()?
        .path()
        .join(LKG_FILE_NAME);
    let bytes = fs::read(&path).ok()?;
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let text = String::from_utf8(bytes).ok()?;
    Some(text.splitn(6, '\n').nth(5)?.to_owned())
}

async fn wait_cached(dir: &Path, content: &str) {
    tokio::time::timeout(Duration::from_secs(12), async {
        while !cached(dir).is_some_and(|c| c == content) {
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("accepted runtime persisted");
}

async fn rejected(path: &Path, expected: &str) {
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
            .arg(path)
            .env("NACOS_CLIENT_CACHE_KIND", "none")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap_or_else(|_| panic!("startup must fail with {expected}"))
    .unwrap();
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(!stderr.contains("private-test-secret"));
    assert!(
        stderr.contains(expected),
        "expected {expected}, got {stderr}"
    );
}

#[tokio::test]
async fn startup_logs_sdk_connection_attempts_before_failing() {
    let dir = TempDir::new().unwrap();
    let path = bootstrap(dir.path(), "127.0.0.1:1", "sdk-logs.toml");
    let sdk = dir.path().join("sdk");
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
            .arg(&path)
            .env("NACOS_CLIENT_CACHE_DIR", &sdk)
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("startup must finish")
    .unwrap();
    assert!(!output.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("nacos_sdk::"), "missing SDK logs:\n{text}");
    assert!(
        text.contains("connect failed"),
        "missing SDK attempt:\n{text}"
    );
    assert!(
        text.contains("Nacos unavailable"),
        "missing final error:\n{text}"
    );
}

// Only relay TCP on the SDK's gRPC port. Aborting the relay also closes all
// open streams without taking down the Nacos server shared with naming tests.
fn relay(
    listener: TcpListener,
    target: std::net::SocketAddr,
    peak: Arc<AtomicUsize>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut streams = tokio::task::JoinSet::new();
        loop {
            let (mut incoming, _) = listener.accept().await.unwrap();
            while streams.try_join_next().is_some() {}
            peak.fetch_max(streams.len() + 1, Ordering::Relaxed);
            streams.spawn(async move {
                let mut upstream = tokio::net::TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut incoming, &mut upstream).await;
            });
        }
    })
}

async fn publish(service: &ConfigService, id: &str, text: &str) {
    assert!(
        service
            .publish_config(id, "DNS", text, Some("text".into()))
            .await
            .unwrap()
    );
    // Nacos briefly reports a write conflict or missing file while dumping.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !service
            .get_config(id, "DNS")
            .await
            .is_ok_and(|resp| resp.content() == text)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("published config becomes visible");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a disposable Nacos server with gRPC enabled"]
async fn live_configuration_subscription() {
    let addr = std::env::var("DOGGY_NACOS_ADDR").unwrap();
    let mut target: std::net::SocketAddr = addr.parse().unwrap();
    target.set_port(target.port().checked_add(1000).unwrap());
    let props = ClientProps::new()
        .env_first(false)
        .server_addr(addr)
        .namespace("")
        .cache_kind(CacheKind::None);
    let service = ConfigServiceBuilder::new(props).build().await.unwrap();
    let dir = TempDir::new().unwrap();
    let id = format!("doggy-{}.toml", std::process::id());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    let base = format!("127.0.0.1:{}", proxy.port() - 1000);
    let peak = Arc::new(AtomicUsize::new(0));
    let server = relay(listener, target, peak.clone());
    let path = bootstrap(dir.path(), &base, &id);
    let original = fs::read(&path).unwrap();
    let upstream = spawn_mock_upstream().await;
    let first = runtime("first", upstream);
    let second = runtime("second", upstream);
    publish(&service, &id, &first).await;
    let sdk = dir.path().join("sdk");
    let (child, lines, _) =
        start_binary_with_env(&path, &[("NACOS_CLIENT_CACHE_DIR", sdk.as_os_str())]);
    let (dns, port) = await_ports(&lines);
    wait_cached(dir.path(), &first).await;
    publish(&service, &id, &second).await;
    wait_cached(dir.path(), &second).await;
    let session = initialize_session(port).await;
    let plugins = call_tool(
        port,
        session.as_deref(),
        "list_plugins",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(plugins["plugins"][0]["name"], "second");
    let status = call_tool(
        port,
        session.as_deref(),
        "get_reload_status",
        serde_json::json!({}),
    )
    .await;
    let before = status["lastRemoteSuccess"]
        .as_u64()
        .expect("startup remote reload recorded");
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(
        Command::new("kill")
            .args(["-HUP", &child.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let status = call_tool(
                port,
                session.as_deref(),
                "get_reload_status",
                serde_json::json!({}),
            )
            .await;
            if status["lastRemoteSuccess"]
                .as_u64()
                .is_some_and(|at| at > before)
            {
                assert_eq!(status["lastResult"], "unchanged");
                assert_eq!(status["loadedFrom"], "nacos");
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("SIGHUP re-reads the Nacos source");
    let second = format!("{second}# comment only\n");
    publish(&service, &id, &second).await;
    wait_cached(dir.path(), &second).await;
    publish(&service, &id, &format!("[server]\nport=53\n{first}")).await;
    tokio::time::timeout(Duration::from_secs(12), async {
        while !lines
            .try_iter()
            .any(|l| l.contains("configuration reload rejected"))
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("reject remote bootstrap fields");
    assert_eq!(udp_query(dns, "warm.example.com.").answers.len(), 1);
    assert_eq!(fs::read(&path).unwrap(), original);
    let saved = cached(dir.path()).unwrap();
    assert_eq!(saved, second);
    assert_eq!(
        peak.load(Ordering::Relaxed),
        1,
        "reads and subscription share one gRPC connection"
    );
    drop(child);
    // A malformed live document falls back even with an empty SDK cache.
    publish(&service, &id, "invalid = [private-test-secret").await;
    let (child, lines, _) =
        start_binary_with_env(&path, &[("NACOS_CLIENT_CACHE_KIND", "none".as_ref())]);
    let (dns, _) = await_ports(&lines);
    assert_eq!(udp_query(dns, "fallback.example.com.").answers.len(), 1);
    assert_eq!(cached(dir.path()).unwrap(), saved);
    drop(child);
    let empty = TempDir::new().unwrap();
    rejected(
        &bootstrap(empty.path(), &base, &id),
        "invalid Nacos runtime configuration",
    )
    .await;
    assert!(service.remove_config(&id, "DNS").await.unwrap());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            service.get_config(&id, "DNS").await,
            Err(nacos_sdk::api::error::Error::ConfigNotFound(_))
        ) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("deletion visible through ConfigService");
    // Deletion is a read failure like any other: an existing LKG keeps serving.
    let (child, lines, _) =
        start_binary_with_env(&path, &[("NACOS_CLIENT_CACHE_KIND", "none".as_ref())]);
    let (dns, port) = await_ports(&lines);
    let session = initialize_session(port).await;
    let status = call_tool(
        port,
        session.as_deref(),
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    let signal = &status["signals"]["config"];
    assert_eq!(signal["lkgActive"], true, "{signal}");
    assert_eq!(signal["available"], false, "{signal}");
    assert_eq!(signal["rejected"], false, "{signal}");
    assert_eq!(udp_query(dns, "deleted.example.com.").answers.len(), 1);
    drop(child);

    server.abort();
    let _ = server.await;
    // The SDK persisted the rejected document. Validate it on offline restart.
    let (child, lines, _) =
        start_binary_with_env(&path, &[("NACOS_CLIENT_CACHE_DIR", sdk.as_os_str())]);
    let (dns, port) = await_ports(&lines);
    let session = initialize_session(port).await;
    let status = call_tool(
        port,
        session.as_deref(),
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    let signal = &status["signals"]["config"];
    assert_eq!(signal["lkgActive"], true, "{signal}");
    assert_eq!(signal["rejected"], true, "{signal}");
    assert_eq!(signal["available"], true, "{signal}");
    assert_eq!(udp_query(dns, "offline.example.com.").answers.len(), 1);
    assert_eq!(cached(dir.path()).unwrap(), saved);
    drop(child);
    // Keep the bootstrap LKG identity while the SDK reconnects via a new address.
    let alternate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let override_addr = format!(
        "127.0.0.1:{}",
        alternate.local_addr().unwrap().port() - 1000
    );
    let (child, lines, _) = start_binary_with_env(
        &path,
        &[
            ("NACOS_CLIENT_CACHE_KIND", "none".as_ref()),
            ("NACOS_CLIENT_SERVER_ADDRESS", override_addr.as_ref()),
        ],
    );
    let (pending, _) = tokio::time::timeout(Duration::from_secs(5), alternate.accept())
        .await
        .expect("SDK connects during startup")
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-HUP", &child.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    await_ports(&lines);
    drop(pending);
    assert_eq!(cached(dir.path()).unwrap(), saved);
    publish(&service, &id, &first).await;
    let server = relay(alternate, target, peak);
    wait_cached(dir.path(), &first).await;
    drop(child);
    server.abort();
    let _ = server.await;
    assert!(service.remove_config(&id, "DNS").await.unwrap());
    let other = bootstrap(dir.path(), &base, "another.toml");
    rejected(&other, "Nacos unavailable").await;
}
