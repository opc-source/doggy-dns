#![cfg(unix)]
#![allow(clippy::disallowed_methods)] // tests may unwrap and sleep on a child process

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{RData, Record};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

fn dns_port() -> u16 {
    doggy_dns_testutil::dns_test_port(std::net::Ipv4Addr::LOCALHOST)
}

fn config(port: u16) -> String {
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["healthz"]

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["127.0.0.1:9"]
"#
    )
}

/// A forward-only fixture whose `authoritative` mode is explicit or omitted
/// (the omitted case pins the default).
fn forward_mode_config(upstream: std::net::SocketAddr, authoritative: Option<bool>) -> String {
    let port = dns_port();
    let mode = authoritative
        .map(|value| format!("authoritative = {value}\n"))
        .unwrap_or_default();
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["healthz"]

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["{upstream}"]
{mode}"#
    )
}

/// A forward plugin restricted to one zone: in-zone names are forwarded, every
/// other name is skipped and the empty rest of the chain answers REFUSED.
fn forward_zone_config(upstream: std::net::SocketAddr) -> String {
    let port = dns_port();
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["healthz"]

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["{upstream}"]
zones = ["corp.test."]
"#
    )
}

fn temp_config_path(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "doggy-dns-{label}-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Write the fixture to a per-test temp path and remove it on drop.
fn write_config(label: &str, port: u16) -> (PathBuf, RemoveFileOnDrop) {
    write_config_text(label, &config(port))
}

/// The same, for a fixture that is not the plain DNS-only config.
fn write_config_text(label: &str, contents: &str) -> (PathBuf, RemoveFileOnDrop) {
    let path = temp_config_path(label);
    std::fs::write(&path, contents).expect("write smoke-test config");
    (path.clone(), RemoveFileOnDrop(path))
}

/// The `flush_cache` fixture: MCP only and token-less, plus one forward plugin
/// pointed at the test's loopback upstream.
fn flush_cache_config(upstream: std::net::SocketAddr) -> String {
    let port = dns_port();
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["mcp"]

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["{upstream}"]
"#
    )
}

/// A reload fixture on a caller-chosen DNS port, so every candidate keeps the
/// same listener while the extra sections and plugin list vary.
fn reload_config(port: u16, plugins: &str, extra: &str) -> String {
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["readyz", "mcp"]

{extra}
{plugins}
"#
    )
}

/// The ACL fixture: MCP only and token-less, with a minimal `[acl]` whose
/// startup policy is the disabled/empty default, so `set_acl {"reset": true}`
/// has something distinguishable to restore.
fn acl_config() -> String {
    let port = dns_port();
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["mcp"]

[acl]
enabled = false

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["127.0.0.1:9"]
"#
    )
}

/// The enforced-ACL fixture: a deny-all `[acl]`, MCP only and token-less, and
/// one forward plugin pointed at the test's loopback upstream.
fn acl_enforcement_config(upstream: std::net::SocketAddr) -> String {
    let port = dns_port();
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["mcp"]

[acl]
enabled = true
default = "deny"
allow = []

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["{upstream}"]
"#
    )
}

fn query_bytes(name: &str) -> Vec<u8> {
    let mut message = Message::new(7, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = hickory_proto::op::Query::new();
    query.set_name(hickory_proto::rr::Name::from_ascii(name).expect("valid query name"));
    query.set_query_type(hickory_proto::rr::RecordType::A);
    message.add_query(query);
    message.to_vec().expect("encode query")
}

/// One UDP query from 127.0.0.1 to the child's DNS listener, waiting up to
/// five seconds for the reply.
fn udp_query(port: u16, name: &str) -> Message {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind query socket");
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    socket
        .connect(("127.0.0.1", port))
        .expect("connect query socket");

    socket.send(&query_bytes(name)).expect("send query");

    let mut buf = [0u8; 1500];
    let read = socket.recv(&mut buf).expect("read UDP reply");
    Message::from_vec(&buf[..read]).expect("parse UDP reply")
}

/// Assert the five policy fields of one `AclState` payload (`set_acl`'s reply,
/// or `get_runtime_status`'s `acl`) are exactly `expected`. Field-by-field so a
/// RED run names the field whose mapping direction is wrong.
fn assert_policy(state: &serde_json::Value, expected: &serde_json::Value, label: &str) {
    let policy = state
        .get("policy")
        .unwrap_or_else(|| panic!("{label}: no `policy` object: {state}"));
    for field in ["enabled", "default", "allow", "deny", "action"] {
        assert_eq!(
            policy[field], expected[field],
            "{label}: policy.{field} must survive the round trip: {state}"
        );
    }
    assert_eq!(
        policy.as_object().map(|object| object.len()),
        Some(5),
        "{label}: policy carries exactly the five fields: {state}"
    );
    for counter in ["denied", "dropped"] {
        assert!(
            state[counter].is_u64(),
            "{label}: `{counter}` must be a counter: {state}"
        );
    }
}

/// Loopback upstream with positive, negative, alias and failure fixtures.
async fn spawn_mock_upstream() -> std::net::SocketAddr {
    counted_mock_upstream().await.0
}

/// Loopback upstream returning two address records in a fixed order, so the
/// answer-rotation cursor is observable.
async fn dual_answer_mock_upstream() -> std::net::SocketAddr {
    let socket = tokio::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind dual mock upstream");
    let addr = socket.local_addr().expect("dual mock upstream addr");
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };
            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_available = true;
            response.metadata.response_code = ResponseCode::NoError;
            response.add_query(query.clone());
            for octet in [1, 2] {
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, octet))),
                ));
            }
            let _ = socket
                .send_to(&response.to_vec().expect("encode dual mock response"), src)
                .await;
        }
    });
    addr
}

async fn counted_mock_upstream() -> (std::net::SocketAddr, std::sync::Arc<AtomicUsize>) {
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let served = calls.clone();
    let socket = tokio::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind mock upstream");
    let addr = socket.local_addr().expect("mock upstream addr");
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };
            served.fetch_add(1, Ordering::Relaxed);
            let name = query.name().to_string();
            let broken = name.eq_ignore_ascii_case("broken.example.com.");
            let missing = name.eq_ignore_ascii_case("missing.example.com.");
            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_available = true;
            response.metadata.response_code = if broken {
                ResponseCode::ServFail
            } else if missing {
                ResponseCode::NXDomain
            } else {
                ResponseCode::NoError
            };
            response.add_query(query.clone());
            let alias = match name.as_str() {
                "inline.example.com." => Some("missing.example.com."),
                "alias.example.com." => Some("middle.example.com."),
                "middle.example.com." => Some("missing.example.com."),
                "empty-alias.example.com." => Some("empty.example.com."),
                _ => None,
            };
            if let Some(target) = alias {
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::CNAME(hickory_proto::rr::rdata::CNAME(target.parse().unwrap())),
                ));
            }
            if name == "inline.example.com."
                && query.query_type() == hickory_proto::rr::RecordType::A
            {
                response.metadata.response_code = ResponseCode::NXDomain;
            }
            if response.metadata.response_code == ResponseCode::NXDomain
                || name == "empty.example.com."
            {
                let zone = hickory_proto::rr::Name::from_ascii("example.com.").unwrap();
                response.add_authority(Record::from_rdata(
                    zone.clone(),
                    60,
                    RData::SOA(hickory_proto::rr::rdata::SOA::new(
                        zone.clone(),
                        zone,
                        1,
                        60,
                        60,
                        600,
                        60,
                    )),
                ));
            } else if !broken && alias.is_none() {
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 9))),
                ));
            }
            let _ = socket
                .send_to(&response.to_vec().expect("encode mock response"), src)
                .await;
        }
    });
    (addr, calls)
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct RemoveFileOnDrop(PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Spawn the binary and start draining its output. The reader threads end on
/// EOF, which happens once the child exits and both pipes close.
fn start_binary(config_path: &Path) -> (KillOnDrop, mpsc::Receiver<String>, Vec<JoinHandle<()>>) {
    start_binary_with_env(config_path, &[])
}

fn start_binary_with_env(
    config_path: &Path,
    env: &[(&str, &std::ffi::OsStr)],
) -> (KillOnDrop, mpsc::Receiver<String>, Vec<JoinHandle<()>>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(config_path)
        .envs(env.iter().copied())
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn doggy-dns");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let guard = KillOnDrop(child);

    let (lines_tx, lines_rx) = mpsc::channel::<String>();
    let mut readers = Vec::with_capacity(2);
    for stream in [
        Box::new(stdout) as Box<dyn Read + Send>,
        Box::new(stderr) as Box<dyn Read + Send>,
    ] {
        let lines_tx = lines_tx.clone();
        readers.push(std::thread::spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while let Ok(read) = reader.read_line(&mut line) {
                if read == 0 {
                    break;
                }
                let _ = lines_tx.send(std::mem::take(&mut line));
            }
        }));
    }
    drop(lines_tx);

    (guard, lines_rx, readers)
}

/// Wait for both readers to hit EOF, then drain everything they forwarded.
fn collect_output(readers: Vec<JoinHandle<()>>, lines: &mpsc::Receiver<String>) -> String {
    for reader in readers {
        reader.join().expect("log reader thread");
    }
    let mut output = String::new();
    while let Ok(line) = lines.try_recv() {
        output.push_str(&line);
    }
    output
}

/// Wait up to 30 s for the child to exit.
fn wait_for_exit(child: &mut Child) -> Option<std::process::ExitStatus> {
    for _ in 0..600 {
        if let Some(exit) = child.try_wait().expect("try_wait") {
            return Some(exit);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn dns_and_management_runtime_start_and_stop() {
    let (config_path, _config_guard) = write_config("runtime-smoke", dns_port());

    let (mut guard, lines_rx, readers) = start_binary(&config_path);

    let mut seen = String::new();
    let mut control_port = None;
    for _ in 0..300 {
        match lines_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if let Some(port) = control_port_from_log(&line) {
                    control_port = Some(port);
                    seen.push_str(&line);
                    break;
                }
                seen.push_str(&line);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let control_port =
        control_port.unwrap_or_else(|| panic!("missing UDP or control listener; output:\n{seen}"));

    let response = get_healthz(control_port);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected /healthz response:\n{response}"
    );

    #[cfg(target_os = "linux")]
    {
        let names = thread_names(guard.0.id()).expect("read /proc thread names");
        assert!(
            names.iter().any(|name| name.starts_with("doggy-dns-worke")),
            "no dns worker thread; threads: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("doggy-dns-runti")),
            "the old single-runtime name is still present; threads: {names:?}"
        );
    }

    let kill = Command::new("kill")
        .arg("-TERM")
        .arg(guard.0.id().to_string())
        .status()
        .expect("run kill");
    assert!(kill.success(), "failed to send SIGTERM: {kill}");

    let status = match wait_for_exit(&mut guard.0) {
        Some(status) => status,
        None => panic!("doggy-dns did not exit after SIGTERM; output:\n{seen}"),
    };
    let output = collect_output(readers, &lines_rx);
    assert!(
        status.success(),
        "doggy-dns exited with {status}:\n{output}"
    );
    assert!(
        output.contains("doggy-dns shut down gracefully"),
        "expected a graceful drain after SIGTERM; output:\n{output}"
    );
    assert!(
        !output.contains("forcing exit"),
        "the drain was forced instead of graceful; output:\n{output}"
    );
}

#[test]
fn bind_failure_exits_non_zero() {
    // A plain listener without SO_REUSEPORT blocks the server's TCP bind on
    // every platform (on Linux all sockets on the port must set the option).
    let held = std::net::TcpListener::bind("127.0.0.1:0").expect("hold a tcp port");
    let port = held.local_addr().expect("held address").port();

    let (config_path, _config_guard) = write_config("bind-failure", port);

    let (mut guard, lines_rx, readers) = start_binary(&config_path);

    let status = match wait_for_exit(&mut guard.0) {
        Some(status) => status,
        None => panic!("doggy-dns did not exit after a bind failure"),
    };
    let output = collect_output(readers, &lines_rx);
    assert!(
        !status.success(),
        "expected a non-zero exit after a bind failure:\n{output}"
    );
    assert!(
        output.contains("failed to start the dns server"),
        "expected the startup error in the output:\n{output}"
    );
}

/// The binary's own `flush_cache` adapter end to end: MCP argument parsing, the
/// layer set it reports, per-call aggregation and the refresh fan-out, driven
/// over the transport the tool is actually served on. This build has no XDP
/// layer, so layer *ordering* is not observable here — only that the resolver
/// layer is reported while `xdp` stays `null`.
#[tokio::test]
async fn flush_cache_tool_reports_every_strategy_over_mcp() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) =
        write_config_text("flush-cache", &flush_cache_config(upstream));

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (_, port) = await_ports(&lines_rx);
    let session = initialize_session(port).await;
    let session = session.as_deref();

    let forward = "forward[fallback]";

    let flushed = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({"all": true}),
    )
    .await;
    assert_eq!(flushed["strategy"], "clear", "{flushed}");
    assert_eq!(flushed["record_types"], serde_json::json!([]), "{flushed}");
    assert!(flushed["xdp"].is_null(), "no xdp layer expected: {flushed}");
    assert_eq!(
        flushed["resolvers"],
        serde_json::json!([forward]),
        "{flushed}"
    );
    assert_eq!(flushed["refreshed"], serde_json::json!([]), "{flushed}");

    let cleared = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({"names": ["a.example.com"], "record_types": ["A"]}),
    )
    .await;
    assert_eq!(cleared["strategy"], "clear", "{cleared}");
    assert_eq!(
        cleared["record_types"],
        serde_json::json!(["A"]),
        "{cleared}"
    );
    assert!(cleared["xdp"].is_null(), "no xdp layer expected: {cleared}");
    assert_eq!(cleared["refreshed"], serde_json::json!([]), "{cleared}");

    let refreshed = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["a.example.com"],
            "record_types": ["A"],
            "strategy": "refresh",
        }),
    )
    .await;
    assert_eq!(refreshed["strategy"], "refresh", "{refreshed}");
    assert!(
        refreshed["xdp"].is_null(),
        "refresh deletes nothing: {refreshed}"
    );
    let entries = refreshed["refreshed"]
        .as_array()
        .expect("refreshed is an array");
    assert_eq!(entries.len(), 1, "{refreshed}");
    assert_eq!(entries[0]["name"], "a.example.com.", "{refreshed}");
    assert_eq!(entries[0]["record_type"], "A", "{refreshed}");
    assert_eq!(entries[0]["status"], "NOERROR", "{refreshed}");
    assert_eq!(entries[0]["answers"], 1, "{refreshed}");
    assert_eq!(
        entries[0]["records"],
        serde_json::json!([{
            "name": "a.example.com.",
            "record_type": "A",
            "ttl": 30,
            "data": "192.0.2.9",
        }]),
        "{refreshed}"
    );
    // A refresh reports the view it resolved through; naming none means the
    // reserved default view.
    assert_eq!(refreshed["view"], "default", "{refreshed}");

    // `view = "default"` names that same reserved view, so it is accepted even
    // though the catalog holds no entry for it.
    let default_view = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["a.example.com"],
            "record_types": ["A"],
            "strategy": "refresh",
            "view": "default",
        }),
    )
    .await;
    assert_eq!(default_view["view"], "default", "{default_view}");

    // The adapter checks the name against the declared views.
    let unknown_view = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["a.example.com"],
            "record_types": ["A"],
            "strategy": "refresh",
            "view": "nope",
        }),
    )
    .await;
    assert_eq!(
        unknown_view["error"]["code"],
        serde_json::json!(-32602),
        "an undeclared view must be rejected as invalid params: {unknown_view}"
    );

    // `view` belongs to a refresh; a clear has no view to resolve.
    let view_with_clear = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["a.example.com"],
            "record_types": ["A"],
            "view": "default",
        }),
    )
    .await;
    assert_eq!(
        view_with_clear["error"]["code"],
        serde_json::json!(-32602),
        "`view` without `strategy = refresh` must be rejected: {view_with_clear}"
    );

    let failed = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["broken.example.com"],
            "record_types": ["A"],
            "strategy": "refresh",
        }),
    )
    .await;
    let entries = failed["refreshed"]
        .as_array()
        .expect("refreshed is an array");
    assert_eq!(entries.len(), 1, "{failed}");
    assert_eq!(entries[0]["status"], "SERVFAIL", "{failed}");
    assert_eq!(entries[0]["answers"], 0, "{failed}");
    assert_eq!(entries[0]["records"], serde_json::json!([]), "{failed}");

    let rejected = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({"names": [], "all": false}),
    )
    .await;
    assert_eq!(
        rejected["error"]["code"],
        serde_json::json!(-32602),
        "empty `names` must be rejected as invalid params: {rejected}"
    );

    // The adapter parses names and types itself; a lowercase type is not a
    // hickory `RecordType` and must fail before any cache is touched.
    let bad_type = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({"names": ["a.example.com"], "record_types": ["a"]}),
    )
    .await;
    assert_eq!(
        bad_type["error"]["code"],
        serde_json::json!(-32602),
        "a lowercase record type must be rejected: {bad_type}"
    );

    // The same name written in two cases de-duplicates to one resolution.
    let deduped = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": ["a.example.com", "A.EXAMPLE.COM"],
            "record_types": ["A"],
            "strategy": "refresh",
        }),
    )
    .await;
    let entries = deduped["refreshed"]
        .as_array()
        .expect("refreshed is an array");
    assert_eq!(
        entries.len(),
        1,
        "duplicate names must resolve once: {deduped}"
    );
    assert_eq!(entries[0]["name"], "a.example.com.", "{deduped}");
}

#[tokio::test]
async fn refresh_limits_pending_queries_and_preserves_input_order() {
    use tokio::time::timeout;
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (path, _config) = write_config_text(
        "refresh-window",
        &flush_cache_config(socket.local_addr().unwrap()),
    );
    let (_child, lines, _readers) = start_binary(&path);
    let (_, port) = await_ports(&lines);
    let session = initialize_session(port).await;
    let names: Vec<_> = (0..17).map(|i| format!("n{i}.example.com.")).collect();
    let refresh = call_tool(
        port,
        session.as_deref(),
        "flush_cache",
        serde_json::json!({"names": names, "record_types": ["A"], "strategy": "refresh"}),
    );
    let upstream = async {
        let mut buf = [0; 1500];
        let mut pending = Vec::new();
        for batch in [16, 1] {
            for _ in 0..batch {
                let (n, src) = socket.recv_from(&mut buf).await.unwrap();
                pending.push((Message::from_vec(&buf[..n]).unwrap(), src));
            }
            if batch == 16 {
                // No slot can open until the upstream releases a reply.
                assert!(
                    timeout(Duration::from_millis(100), socket.recv_from(&mut buf))
                        .await
                        .is_err()
                );
            }
            while let Some((mut response, src)) = pending.pop() {
                response.metadata.message_type = MessageType::Response;
                response.metadata.recursion_available = true;
                response.add_answer(Record::from_rdata(
                    response.queries[0].name().clone(),
                    30,
                    RData::A(A::new(192, 0, 2, 9)),
                ));
                socket
                    .send_to(&response.to_vec().unwrap(), src)
                    .await
                    .unwrap();
            }
        }
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(refresh, upstream)
    })
    .await
    .expect("the final pair must run when a slot opens");
    let entries = result["refreshed"].as_array().unwrap();
    assert_eq!(entries.len(), names.len());
    for (entry, name) in entries.iter().zip(names) {
        assert_eq!(entry["name"], name);
        assert_eq!(entry["status"], "NOERROR");
    }
}

/// The refresh fan-out cap and the empty-name rejection, over the real
/// transport: the cap counts de-duplicated pairs, and an empty string must not
/// reach hickory (which would parse it as the root).
#[tokio::test]
async fn flush_cache_enforces_the_refresh_cap_and_empty_names() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) =
        write_config_text("flush-cap", &flush_cache_config(upstream));

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (_, port) = await_ports(&lines_rx);
    let session = initialize_session(port).await;
    let session = session.as_deref();

    let names: Vec<String> = (0..1025).map(|i| format!("n{i}.example.com")).collect();
    let over_cap = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": names,
            "record_types": ["A"],
            "strategy": "refresh",
        }),
    )
    .await;
    assert_eq!(
        over_cap["error"]["code"],
        serde_json::json!(-32602),
        "1025 pairs must exceed the cap: {over_cap}"
    );
    let message = over_cap["error"]["message"]
        .as_str()
        .expect("cap error message");
    assert!(message.contains("1024"), "{over_cap}");

    let over_clear = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": names.clone(),
            "record_types": ["A"],
            "strategy": "clear",
        }),
    )
    .await;
    assert_eq!(
        over_clear["error"]["code"],
        serde_json::json!(-32602),
        "1025 clear names must exceed the same cap: {over_clear}"
    );
    let message = over_clear["error"]["message"]
        .as_str()
        .expect("clear cap error message");
    assert!(message.contains("1024"), "{over_clear}");

    // De-duplication runs before the cap: 1025 copies of one name are one pair.
    let dupes = vec!["a.example.com".to_string(); 1025];
    let deduped = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({
            "names": dupes,
            "record_types": ["A"],
            "strategy": "refresh",
        }),
    )
    .await;
    let entries = deduped["refreshed"]
        .as_array()
        .expect("refreshed is an array");
    assert_eq!(entries.len(), 1, "{deduped}");
    assert_eq!(entries[0]["status"], "NOERROR", "{deduped}");

    let empty = tools_call(
        port,
        session,
        "flush_cache",
        serde_json::json!({"names": [""]}),
    )
    .await;
    assert_eq!(
        empty["error"]["code"],
        serde_json::json!(-32602),
        "an empty name must be rejected, not parsed as the root: {empty}"
    );
}

/// The binary's `CoreAcl` adapter end to end over the transport the tool is
/// served on: `set_acl` -> `Acl::set` -> `Acl::status` -> the tool's reply, the
/// `get_runtime_status` echo, and `reset` back to the startup policy. Both
/// mapping directions are exhaustive matches, so an inverted field (`enabled:
/// !policy.enabled`) or a swapped enum arm (`Allow => Deny`) still compiles;
/// this is the test that pins direction, not just field presence.
#[tokio::test]
async fn set_acl_round_trips_the_policy_through_the_binary() {
    let (config_path, _config_guard) = write_config_text("acl-round-trip", &acl_config());

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (_, port) = await_ports(&lines_rx);
    let session = initialize_session(port).await;
    let session = session.as_deref();

    // Distinctly non-default in every field: enabled while the startup policy
    // is disabled, `deny` while `refuse` is the default action.
    let policy = serde_json::json!({
        "enabled": true,
        "default": "deny",
        "allow": ["10.0.0.0/8"],
        "deny": ["10.9.0.0/16"],
        "action": "drop",
    });

    let set = call_tool(
        port,
        session,
        "set_acl",
        serde_json::json!({ "policy": policy.clone() }),
    )
    .await;
    assert_policy(&set, &policy, "set_acl reply");

    let status = call_tool(port, session, "get_runtime_status", serde_json::json!({})).await;
    assert_policy(&status["acl"], &policy, "get_runtime_status");

    let reset = call_tool(
        port,
        session,
        "set_acl",
        serde_json::json!({ "reset": true }),
    )
    .await;
    assert_policy(
        &reset,
        &serde_json::json!({
            "enabled": false,
            "default": "deny",
            "allow": [],
            "deny": [],
            "action": "refuse",
        }),
        "set_acl reset reply",
    );
}

/// The binary's handler enforces the policy, and `set_acl` lifts it. The MCP
/// round-trip test alone cannot prove this: reverting `main.rs` to
/// `DoggyDnsHandler::new` (the built-in disabled ACL) leaves every gate green
/// while every client is allowed. Here a real UDP query from 127.0.0.1 meets a
/// deny-all listener and must be refused, and the same query must reach the
/// mock upstream once `set_acl` allows loopback.
///
/// Multi-threaded because the mock upstream is a task on this runtime while the
/// test blocks its own thread on the UDP reply; a single-threaded runtime would
/// never poll the upstream and the allowed query would time out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_enforces_the_acl_and_set_acl_opens_it() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) =
        write_config_text("acl-enforcement", &acl_enforcement_config(upstream));

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (port, control_port) = await_ports(&lines_rx);

    let refused = udp_query(port, "acl.example.com.");
    assert_eq!(
        refused.metadata.response_code,
        ResponseCode::Refused,
        "a deny-all ACL must refuse the query"
    );
    assert!(
        !refused.metadata.authoritative,
        "an ACL refusal is not authoritative"
    );
    assert!(
        !refused.metadata.recursion_available,
        "an ACL refusal offers no recursion"
    );
    assert!(refused.answers.is_empty(), "a refusal carries no answers");

    let session = initialize_session(control_port).await;
    let session = session.as_deref();
    let set = call_tool(
        control_port,
        session,
        "set_acl",
        serde_json::json!({
            "policy": {
                "enabled": true,
                "default": "deny",
                "allow": ["127.0.0.0/8"],
                "deny": [],
                "action": "refuse",
            }
        }),
    )
    .await;
    assert_eq!(
        set["denied"],
        serde_json::json!(1),
        "the refused query is counted exactly once: {set}"
    );

    let allowed = udp_query(port, "acl.example.com.");
    assert_eq!(
        allowed.metadata.response_code,
        ResponseCode::NoError,
        "the allowed query must resolve: {allowed:?}"
    );
    assert_eq!(allowed.answers.len(), 1, "{allowed:?}");
    assert_eq!(
        allowed.answers[0].data,
        RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 9)))
    );
}

/// The ephemeral control listener starts once all DNS sockets are bound.
fn await_ports(lines: &mpsc::Receiver<String>) -> (u16, u16) {
    let mut seen = String::new();
    let mut udp = None;
    let mut control = None;
    for _ in 0..300 {
        match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                seen.push_str(&line);
                if let Some((_, addr)) = line.split_once("listening on UDP ") {
                    udp = addr
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                        .map(|a| a.port());
                }
                if let Some(port) = control_port_from_log(&line) {
                    control = Some(port);
                }
                if let (Some(dns), Some(mcp)) = (udp, control) {
                    assert_ne!(dns, 0, "missing bound UDP port");
                    return (dns, mcp);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    panic!("missing UDP or control listener; output:\n{seen}");
}

fn initialize_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "runtime-smoke-test", "version": "0.1.0" }
        }
    })
}

async fn post_mcp(port: u16, session: Option<&str>, body: &serde_json::Value) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body.to_string());
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    request.send().await.expect("send mcp request")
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

/// Complete the initialize handshake and return the session id, if the server
/// handed one out.
async fn initialize_session(port: u16) -> Option<String> {
    let response = post_mcp(port, None, &initialize_request()).await;
    assert_eq!(response.status(), 200, "initialize failed");
    response
        .headers()
        .get("mcp-session-id")
        .map(|value| value.to_str().expect("session id header").to_string())
}

/// One `tools/call`, returning the whole JSON-RPC envelope so a rejection can
/// be inspected as readily as a result.
async fn tools_call(
    port: u16,
    session: Option<&str>,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let response = post_mcp(port, session, &body).await;
    assert_eq!(response.status(), 200, "`{name}` transport failed");
    parse_sse_or_json(&response.text().await.expect("read mcp response"))
}

/// One successful `tools/call`, returning the JSON its result text carries.
async fn call_tool(
    port: u16,
    session: Option<&str>,
    name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    let envelope = tools_call(port, session, name, arguments).await;
    let text = envelope["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("`{name}` returned no text result: {envelope}"));
    serde_json::from_str(text)
        .unwrap_or_else(|error| panic!("tool result is not JSON: {error}: {text}"))
}

fn control_port_from_log(line: &str) -> Option<u16> {
    if !line.contains("control plane listening") {
        return None;
    }
    let addr = line.split_once("addr=")?.1.split_whitespace().next()?;
    addr.rsplit_once(':')?.1.parse().ok()
}

fn get_healthz(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to /healthz");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("send /healthz request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read /healthz response");
    response
}

#[cfg(target_os = "linux")]
fn thread_names(pid: u32) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        let comm = std::fs::read_to_string(entry?.path().join("comm"))?;
        names.push(comm.trim_end().to_string());
    }
    Ok(names)
}

/// The `authoritative` bit must reach `ZoneAuthority`: with no plugin after it,
/// a non-authoritative forward's NXDOMAIN is handed on and the empty chain
/// answers REFUSED (with RA, since a resolver is configured).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_hands_a_non_authoritative_forward_negative_on() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) = write_config_text(
        "forward-non-authoritative",
        &forward_mode_config(upstream, Some(false)),
    );

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (port, _) = await_ports(&lines_rx);

    let response = udp_query(port, "missing.example.com.");
    assert_eq!(
        response.metadata.response_code,
        ResponseCode::Refused,
        "a non-authoritative forward must hand its NXDOMAIN to the empty rest of the chain"
    );
    assert!(!response.metadata.authoritative);
    assert!(
        response.metadata.recursion_available,
        "a configured resolver still advertises RA on the empty-chain REFUSED"
    );
}

/// The configured `zones` list must reach the chain wrapper: an out-of-zone
/// name is skipped, not forwarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_scopes_a_forward_plugin_to_its_zones() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) =
        write_config_text("forward-zones", &forward_zone_config(upstream));

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (port, _) = await_ports(&lines_rx);

    let inside = udp_query(port, "svc.corp.test.");
    assert_eq!(
        inside.metadata.response_code,
        ResponseCode::NoError,
        "an in-zone name is forwarded"
    );
    assert_eq!(inside.answers.len(), 1);

    let outside = udp_query(port, "www.example.com.");
    assert_eq!(
        outside.metadata.response_code,
        ResponseCode::Refused,
        "an out-of-zone name must not reach the forwarder"
    );
    assert!(
        outside.metadata.recursion_available,
        "the chain still contains a resolver, so the empty-chain REFUSED advertises RA"
    );
}

/// The default stays authoritative: the same upstream NXDOMAIN is answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_answers_a_forward_negative_by_default() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) = write_config_text(
        "forward-authoritative",
        &forward_mode_config(upstream, None),
    );

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let (port, _) = await_ports(&lines_rx);

    let response = udp_query(port, "missing.example.com.");
    assert_eq!(response.metadata.response_code, ResponseCode::NXDomain);
    assert!(
        !response.metadata.authoritative,
        "forward does not own the name"
    );
    assert!(response.metadata.recursion_available);
}

/// Only the loopback mock and the temporary DNS process are contacted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forward_cache_udp_accounting() {
    let (upstream, calls) = counted_mock_upstream().await;
    let mut fixture = forward_mode_config(upstream, None)
        .replace("endpoints = [\"healthz\"]", "endpoints = [\"mcp\"]");
    fixture.push_str(
        r#"
[rrl]
enabled = true
positive_per_second = 1
window_secs = 1
slip = 1
"#,
    );
    let (path, _file) = write_config_text("forward-rrl", &fixture);
    let (_guard, lines, _readers) = start_binary(&path);
    let (port, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let start = tokio::time::Instant::now();
    let first = udp_query(port, "www.example.com.");
    let second = udp_query(port, "www.example.com.");
    let elapsed = start.elapsed();
    let status = call_tool(
        control,
        session.as_deref(),
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    let rrl = &status["rrl"];
    assert!(second.metadata.truncation);
    assert!(second.answers.is_empty());
    assert_eq!(rrl["candidates"], 2);
    assert_eq!(rrl["overLimit"], 1);
    assert_eq!(rrl["truncated"], 1);
    assert_eq!(rrl["policy"]["enabled"], true);
    assert_eq!(rrl["policy"]["positive_per_second"], 1);
    assert_eq!(rrl["policy"]["slip"], 1);
    assert_eq!(rrl["policy"]["window_secs"], 1);
    assert_eq!(rrl["policy"]["log_only"], false);
    assert!(elapsed < Duration::from_secs(1));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(first.answers.len(), 1);
    assert_eq!(second.metadata.response_code, ResponseCode::NoError);

    // Retry the truncated query on the very same port over TCP.
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect TCP");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("TCP timeout");
    let query = query_bytes("www.example.com.");
    tcp.write_all(&(query.len() as u16).to_be_bytes())
        .expect("write length");
    tcp.write_all(&query).expect("write query");
    let mut len = [0; 2];
    tcp.read_exact(&mut len).expect("read length");
    let mut reply = vec![0; u16::from_be_bytes(len) as usize];
    tcp.read_exact(&mut reply).expect("read TCP reply");
    let reply = Message::from_vec(&reply).expect("parse TCP reply");
    assert!(!reply.metadata.truncation);
    assert_eq!(reply.answers.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwarded_alias_uses_resolver_negative_soa_and_fallback() {
    let upstream = spawn_mock_upstream().await;
    for owner in [true, false] {
        let (path, _cfg) =
            write_config_text("aliases", &forward_mode_config(upstream, Some(owner)));
        let (_child, lines, _readers) = start_binary(&path);
        let (port, _) = await_ports(&lines);
        for (name, code) in [
            ("alias.example.com.", ResponseCode::NXDomain),
            ("inline.example.com.", ResponseCode::NXDomain),
            ("empty-alias.example.com.", ResponseCode::NoError),
        ] {
            for _ in 0..2 {
                let reply = udp_query(port, name);
                assert!(!reply.metadata.authoritative && reply.metadata.recursion_available);
                if owner {
                    assert_eq!(reply.metadata.response_code, code);
                    assert!(reply.answers.is_empty(), "{reply:?}");
                    assert!(matches!(reply.authorities[0].data, RData::SOA(_)));
                } else {
                    assert_eq!(reply.metadata.response_code, ResponseCode::Refused);
                }
            }
        }
    }
}

#[test]
fn encrypted_listeners_start_with_default_binary_features() {
    let (conf, _conf) = write_config_text(
        "openssl",
        "[req]\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\n[ext]\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    );
    let cert = RemoveFileOnDrop(temp_config_path("cert"));
    let key = RemoveFileOnDrop(temp_config_path("key"));
    assert!(
        Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-keyout"
            ])
            .arg(&key.0)
            .arg("-config")
            .arg(conf)
            .arg("-out")
            .arg(&cert.0)
            .output()
            .expect("openssl req")
            .status
            .success()
    );
    for section in ["tls", "https"] {
        let port = dns_port();
        let mut contents = config(port);
        let encrypted = std::iter::repeat_with(dns_port)
            .find(|p| *p != port)
            .unwrap();
        contents.push_str(&format!(
            r#"
[server.{section}]
enabled = true
port = {encrypted}
cert_path = "{}"
key_path = "{}"
"#,
            cert.0.display(),
            key.0.display()
        ));
        let (path, _cfg) = write_config_text(section, &contents);
        let (_child, lines, _readers) = start_binary(&path);
        await_ports(&lines);
        let out = Command::new("openssl")
            .args([
                "s_client",
                "-connect",
                &format!("127.0.0.1:{encrypted}"),
                "-alpn",
                if section == "https" { "h2" } else { "dot" },
                "-CAfile",
            ])
            .arg(&cert.0)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Verify return code: 0"),
            "{out:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_publishes_dns_and_mcp_together_and_reuses_named_resolvers() {
    let (first, first_calls) = counted_mock_upstream().await;
    let (second, second_calls) = counted_mock_upstream().await;
    let original = flush_cache_config(first);
    let (path, _file) = write_config_text("reload", &original);
    let (child, lines, _readers) = start_binary(&path);
    let (dns, port) = await_ports(&lines);
    let session = initialize_session(port).await;
    let session = session.as_deref();
    let reload = |text: &str, expected: &str| reload_file(&path, &child, &lines, text, expected);
    let query = || assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    query();
    let before = first_calls.load(Ordering::Relaxed);
    assert!(before > 0);
    let (base, fallback) = original.split_once("[[plugins]]").expect("fixture plugin");
    let other = format!("[[plugins]]\nname='other'\nkind='forward'\nupstream=['{second}']\n");
    let reordered = format!("{base}{other}[[plugins]]{fallback}");
    reload(&reordered, "applied");
    query();
    assert!(second_calls.load(Ordering::Relaxed) > 0);
    let list = call_tool(port, session, "list_plugins", serde_json::json!({})).await;
    assert_eq!(list["plugins"][0]["name"], "other");
    let route = call_tool(
        port,
        session,
        "explain_query",
        serde_json::json!({
            "name":"cached.example.com.", "type":"A", "client_ip":"127.0.0.1", "resolve":false
        }),
    )
    .await;
    assert_eq!(route["route"]["plugin"], "forward[other]", "{route}");
    reload(&reordered, "unchanged");
    let active = call_tool(port, session, "get_config", serde_json::json!({})).await;
    assert!(active["content"].as_str().expect("toml").contains("other"));
    reload(&format!("{original}{other}"), "applied");
    query();
    assert_eq!(
        first_calls.load(Ordering::Relaxed),
        before,
        "reordered resolver retained its warm cache"
    );

    reload(
        &reordered.replace("worker_threads = 1", "worker_threads = 2"),
        "rejected",
    );
    reload(
        &reordered.replace("name='other'", "name='fallback'"),
        "rejected",
    );
    reload(
        &reordered.replace(
            "worker_threads = 1",
            "worker_threads = 1\nrotate_answer = false",
        ),
        "rejected",
    );
    reload(
        &format!(
            "{reordered}\n[[plugins]]\nname='registry'\nkind='nacos'\nenabled=false\nserver_addr='127.0.0.1:8848'\nnamespace='public'\n"
        ),
        "rejected",
    );
    reload("invalid = [", "rejected");
    let list = call_tool(port, session, "list_plugins", serde_json::json!({})).await;
    assert_eq!(list["plugins"][0]["name"], "fallback");
    query();
    assert_eq!(first_calls.load(Ordering::Relaxed), before);
    let flushed = call_tool(
        port,
        session,
        "flush_cache",
        serde_json::json!({"all":true}),
    )
    .await;
    assert_eq!(
        flushed["resolvers"],
        serde_json::json!(["forward[fallback]", "forward[other]"])
    );
    reload(
        &original.replace(&first.to_string(), &second.to_string()),
        "applied",
    );
    let before = second_calls.load(Ordering::Relaxed);
    query();
    assert!(second_calls.load(Ordering::Relaxed) > before);
}

fn reload_file(
    path: &Path,
    child: &KillOnDrop,
    lines: &mpsc::Receiver<String>,
    text: &str,
    expected: &str,
) {
    let (replacement, _guard) = write_config_text("candidate", text);
    std::fs::rename(replacement, path).expect("atomically replace config");
    assert!(
        Command::new("kill")
            .args(["-HUP", &child.0.id().to_string()])
            .status()
            .expect("signal test binary")
            .success()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .expect("reload outcome");
        if line.contains("configuration reload") {
            assert!(line.contains(expected), "{line}");
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_does_not_cancel_a_query_using_the_retired_chain() {
    let old = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("old upstream");
    let addr = old.local_addr().expect("address");
    let next = spawn_mock_upstream().await;
    let original = flush_cache_config(addr);
    // Resolving this symlink permanently at startup would miss the replacement.
    let (target, _file) = write_config_text("reload-inflight", &original);
    let path = temp_config_path("reload-link");
    let _link = RemoveFileOnDrop(path.clone());
    std::os::unix::fs::symlink(target, &path).expect("link startup config");
    let (child, lines, _readers) = start_binary(&path);
    let (dns, _) = await_ports(&lines);

    let pending = tokio::task::spawn_blocking(move || udp_query(dns, "pending.example.com."));
    let mut buf = [0; 1500];
    let (len, src) = tokio::time::timeout(Duration::from_secs(5), old.recv_from(&mut buf))
        .await
        .expect("first request reached old resolver")
        .expect("receive");
    let request = Message::from_vec(&buf[..len]).expect("DNS request");
    let changed = original.replace(&addr.to_string(), &next.to_string());
    reload_file(&path, &child, &lines, &changed, "applied");
    assert_eq!(udp_query(dns, "new.example.com.").answers.len(), 1);
    let mut reply = Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
    reply.metadata.recursion_available = true;
    let query = request.queries[0].clone();
    reply.add_answer(Record::from_rdata(
        query.name().clone(),
        30,
        RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 88))),
    ));
    reply.add_query(query);
    old.send_to(&reply.to_vec().expect("response"), src)
        .await
        .expect("release old request");
    let answer = pending.await.expect("old query completed");
    assert_eq!(answer.answers[0].data.to_string(), "192.0.2.88");
    assert_eq!(
        udp_query(dns, "pending.example.com.").answers[0]
            .data
            .to_string(),
        "192.0.2.9"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_reloads_forward_scope_mode_and_lifecycle() {
    let (first, first_calls) = counted_mock_upstream().await;
    let (second, second_calls) = counted_mock_upstream().await;
    let port = dns_port();
    let fallback = |extra: &str| {
        format!(
            "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{first}']\n\
             zones=['example.com.']\n{extra}"
        )
    };
    let tail = format!(
        "[[plugins]]\nname='tail'\nkind='forward'\nupstream=['{second}']\nzones=['example.com.']\n"
    );
    let initial = reload_config(port, &format!("{}{tail}", fallback("")), "");
    let (path, _file) = write_config_text("reload-scope", &initial);
    let (child, lines, _readers) = start_binary(&path);
    let (dns, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let session = session.as_deref();
    let reload = |text: &str, expected: &str| reload_file(&path, &child, &lines, text, expected);

    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    let missing = udp_query(dns, "missing.example.com.");
    assert_eq!(missing.metadata.response_code, ResponseCode::NXDomain);
    assert_eq!(
        second_calls.load(Ordering::Relaxed),
        0,
        "an authoritative resolver's negative is final"
    );
    let first_before_reload = first_calls.load(Ordering::Relaxed);
    assert_eq!(first_before_reload, 2);

    reload(
        &reload_config(
            port,
            &format!("{}{tail}", fallback("authoritative = false\n")),
            "",
        ),
        "applied",
    );
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    assert_eq!(
        first_calls.load(Ordering::Relaxed),
        first_before_reload,
        "changing authoritative must reuse the resolver and its cache"
    );
    let missing = udp_query(dns, "missing.example.com.");
    assert_eq!(missing.metadata.response_code, ResponseCode::NXDomain);
    assert_eq!(
        second_calls.load(Ordering::Relaxed),
        1,
        "overlay negative must reach the next plugin"
    );

    let scoped = format!(
        "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{first}']\n\
         zones=['corp.test.']\n{tail}"
    );
    reload(&reload_config(port, &scoped, ""), "applied");
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    assert_eq!(
        second_calls.load(Ordering::Relaxed),
        2,
        "the zone change moves example.com to the tail resolver"
    );
    assert_eq!(udp_query(dns, "cached.corp.test.").answers.len(), 1);
    assert_eq!(first_calls.load(Ordering::Relaxed), first_before_reload + 1);

    let disabled = format!(
        "[[plugins]]\nname='fallback'\nkind='forward'\nenabled=false\nupstream=['{first}']\n\
         zones=['corp.test.']\n{tail}\
         [[plugins]]\nname='extra'\nkind='forward'\nupstream=['{first}']\nzones=['extra.test.']\n"
    );
    reload(&reload_config(port, &disabled, ""), "applied");
    let list = call_tool(control, session, "list_plugins", serde_json::json!({})).await;
    let plugins = list["plugins"].as_array().expect("plugin list");
    assert_eq!(plugins[0]["name"], "fallback");
    assert_eq!(plugins[0]["enabled"], false);
    assert_eq!(plugins[2]["name"], "extra");
    assert_eq!(plugins[2]["enabled"], true);
    assert_eq!(
        udp_query(dns, "cached.corp.test.").metadata.response_code,
        ResponseCode::Refused
    );
    assert_eq!(udp_query(dns, "new.extra.test.").answers.len(), 1);

    reload(&reload_config(port, &tail, ""), "applied");
    assert_eq!(
        udp_query(dns, "cached.example.com.").answers.len(),
        1,
        "removing a forward plugin keeps the remaining chain serving"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_preserves_acl_rrl_overrides_and_rotation_cursor() {
    let upstream = dual_answer_mock_upstream().await;
    let port = dns_port();
    let plugins =
        format!("[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n");
    let initial = reload_config(port, &plugins, "[response]\nrotate_answers = true\n");
    let (path, _file) = write_config_text("reload-policy", &initial);
    let (child, lines, _readers) = start_binary(&path);
    let (dns, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let session = session.as_deref();

    let first = udp_query(dns, "rot.example.com.");
    assert_eq!(first.answers.len(), 2);
    assert_eq!(
        first.answers[0].data,
        RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 1)))
    );
    assert_eq!(
        first.answers[1].data,
        RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 2)))
    );

    let acl = serde_json::json!({
        "enabled": true,
        "default": "deny",
        "allow": ["127.0.0.0/8"],
        "deny": [],
        "action": "refuse",
    });
    let set = call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({ "policy": acl.clone() }),
    )
    .await;
    assert_policy(&set, &acl, "set_acl before reload");
    let rrl = call_tool(
        control,
        session,
        "set_rrl",
        serde_json::json!({
            "policy": { "enabled": true, "positive_per_second": 7, "log_only": true }
        }),
    )
    .await;
    assert_eq!(rrl["policy"]["enabled"], true, "{rrl}");
    assert_eq!(rrl["policy"]["positive_per_second"], 7, "{rrl}");

    let added =
        format!("{plugins}[[plugins]]\nname='extra'\nkind='forward'\nupstream=['{upstream}']\n");
    reload_file(
        &path,
        &child,
        &lines,
        &reload_config(port, &added, "[response]\nrotate_answers = true\n"),
        "applied",
    );

    let second = udp_query(dns, "rot.example.com.");
    assert_eq!(second.answers.len(), 2);
    assert_eq!(
        second.answers[0].data,
        RData::A(A(std::net::Ipv4Addr::new(192, 0, 2, 2))),
        "the rotation cursor must survive the reload"
    );
    let status = call_tool(
        control,
        session,
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    assert_policy(&status["acl"], &acl, "ACL override after reload");
    assert_eq!(status["rrl"]["policy"]["enabled"], true, "{status}");
    assert_eq!(
        status["rrl"]["policy"]["positive_per_second"], 7,
        "{status}"
    );
    assert_eq!(status["rrl"]["policy"]["log_only"], true, "{status}");

    let reset_acl = call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({"reset": true}),
    )
    .await;
    assert_eq!(reset_acl["policy"]["enabled"], false, "{reset_acl}");
    let reset_rrl = call_tool(
        control,
        session,
        "set_rrl",
        serde_json::json!({"reset": true}),
    )
    .await;
    assert_eq!(reset_rrl["policy"]["enabled"], false, "{reset_rrl}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_unchanged_refreshes_unexpanded_config_without_rebuilding() {
    let (upstream, calls) = counted_mock_upstream().await;
    let port = dns_port();
    let upstream_text = upstream.to_string();
    let placeholder = reload_config(
        port,
        "[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['${RELOAD_UPSTREAM}']\n",
        "",
    );
    let (path, _file) = write_config_text("reload-raw", &placeholder);
    let (child, lines, _readers) = start_binary_with_env(
        &path,
        &[("RELOAD_UPSTREAM", std::ffi::OsStr::new(&upstream_text))],
    );
    let (dns, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let session = session.as_deref();
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    let before = calls.load(Ordering::Relaxed);

    let literal = reload_config(
        port,
        &format!("[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n"),
        "",
    );
    reload_file(&path, &child, &lines, &literal, "unchanged");
    let active = call_tool(control, session, "get_config", serde_json::json!({})).await;
    let content = active["content"].as_str().expect("redacted toml");
    assert!(content.contains(&upstream_text), "{content}");
    assert!(!content.contains("RELOAD_UPSTREAM"), "{content}");
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        before,
        "an unchanged reload must not rebuild the resolver"
    );
}

#[path = "runtime/nacos_config.rs"]
mod nacos_config;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sighup_updates_acl_rrl_baselines_and_keeps_runtime_overrides() {
    let upstream = spawn_mock_upstream().await;
    let port = dns_port();
    let plugins =
        format!("[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n");
    let baseline = "[acl]\nenabled = true\ndefault = 'allow'\ndeny = ['203.0.113.0/24']\naction = 'refuse'\n\
                    [rrl]\nenabled = true\npositive_per_second = 10\nlog_only = true\n";
    let next_baseline = "[acl]\nenabled = true\ndefault = 'deny'\nallow = ['10.0.0.0/8']\naction = 'refuse'\n\
                         [rrl]\nenabled = true\npositive_per_second = 20\nlog_only = true\n";
    let initial = reload_config(port, &plugins, baseline);
    let (path, _file) = write_config_text("reload-policy-baseline", &initial);
    let (child, lines, _readers) = start_binary(&path);
    let (dns, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let session = session.as_deref();

    let acl_override = serde_json::json!({
        "enabled": true,
        "default": "deny",
        "allow": ["127.0.0.0/8"],
        "deny": [],
        "action": "refuse",
    });
    let set = call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({ "policy": acl_override.clone() }),
    )
    .await;
    assert_policy(&set, &acl_override, "set_acl before reload");
    let rrl = call_tool(
        control,
        session,
        "set_rrl",
        serde_json::json!({
            "policy": { "enabled": true, "positive_per_second": 7, "log_only": true }
        }),
    )
    .await;
    assert_eq!(rrl["policy"]["positive_per_second"], 7, "{rrl}");

    reload_file(
        &path,
        &child,
        &lines,
        &reload_config(port, &plugins, next_baseline),
        "applied",
    );
    let status = call_tool(
        control,
        session,
        "get_runtime_status",
        serde_json::json!({}),
    )
    .await;
    assert_policy(&status["acl"], &acl_override, "ACL override after reload");
    assert_eq!(
        status["rrl"]["policy"]["positive_per_second"], 7,
        "RRL override survives reload: {status}"
    );
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);

    let reset_acl = call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({"reset": true}),
    )
    .await;
    assert_policy(
        &reset_acl,
        &serde_json::json!({
            "enabled": true,
            "default": "deny",
            "allow": ["10.0.0.0/8"],
            "deny": [],
            "action": "refuse",
        }),
        "ACL reset uses the reloaded baseline",
    );
    let reset_rrl = call_tool(
        control,
        session,
        "set_rrl",
        serde_json::json!({"reset": true}),
    )
    .await;
    assert_eq!(
        reset_rrl["policy"]["positive_per_second"], 20,
        "RRL reset uses the reloaded baseline: {reset_rrl}"
    );
    assert_eq!(
        udp_query(dns, "cached.example.com.").metadata.response_code,
        ResponseCode::Refused,
        "the reloaded ACL baseline refuses loopback after reset"
    );
}

fn get_readyz(port: u16) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to /readyz");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("send /readyz request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read /readyz");
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .expect("readyz body");
    serde_json::from_str(body).expect("readyz json")
}

fn replace_config(path: &Path, text: &str) {
    let (replacement, _guard) = write_config_text("mcp-reload-replacement", text);
    std::fs::rename(replacement, path).expect("atomically replace config");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_reload_and_status_report_generation_plan_and_overrides() {
    let upstream = spawn_mock_upstream().await;
    let port = dns_port();
    let plugins =
        format!("[[plugins]]\nname='fallback'\nkind='forward'\nupstream=['{upstream}']\n");
    let initial = reload_config(port, &plugins, "");
    let (path, _file) = write_config_text("mcp-reload", &initial);
    let (child, lines, _readers) = start_binary(&path);
    let (dns, control) = await_ports(&lines);
    let session = initialize_session(control).await;
    let session = session.as_deref();

    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["source"], "local", "{status}");
    assert_eq!(status["loadedFrom"], "file", "{status}");
    assert_eq!(status["generation"], 1, "{status}");
    assert_eq!(status["lastResult"], "applied", "{status}");
    assert!(status["lastApplied"].is_u64(), "{status}");
    assert_eq!(status["persisted"], true, "{status}");
    assert_eq!(status["overrides"], serde_json::json!([]), "{status}");

    let unchanged = call_tool(
        control,
        session,
        "reload_config",
        serde_json::json!({"dry_run": true}),
    )
    .await;
    assert_eq!(unchanged["result"], "unchanged", "{unchanged}");
    assert_eq!(unchanged["dryRun"], true, "{unchanged}");

    let next = reload_config(
        port,
        &format!("{plugins}[[plugins]]\nname='other'\nkind='forward'\nupstream=['{upstream}']\n"),
        "[acl]\nenabled = true\ndefault = 'allow'\n",
    );
    replace_config(&path, &next);
    let planned = call_tool(
        control,
        session,
        "reload_config",
        serde_json::json!({"dry_run": true}),
    )
    .await;
    assert_eq!(planned["result"], "planned", "{planned}");
    assert_eq!(planned["generation"], 1, "{planned}");
    let changes = planned["changes"].as_array().expect("changes");
    assert!(
        changes
            .iter()
            .any(|change| change["plugin"] == "other" && change["action"] == "add"),
        "{planned}"
    );
    assert!(
        changes.iter().any(|change| change["plugin"] == "global"
            && change["fields"]
                .as_array()
                .is_some_and(|fields| fields.contains(&serde_json::json!("acl")))),
        "{planned}"
    );
    let list = call_tool(control, session, "list_plugins", serde_json::json!({})).await;
    assert_eq!(list["plugins"].as_array().map(Vec::len), Some(1));

    let stale = tools_call(
        control,
        session,
        "reload_config",
        serde_json::json!({"expected_generation": 99}),
    )
    .await;
    assert_eq!(stale["error"]["code"], -32602, "{stale}");

    let applied = call_tool(
        control,
        session,
        "reload_config",
        serde_json::json!({"expected_generation": 1}),
    )
    .await;
    assert_eq!(applied["result"], "applied", "{applied}");
    assert_eq!(applied["generation"], 2, "{applied}");
    assert!(
        applied["changes"].as_array().is_some_and(|changes| changes
            .iter()
            .any(|change| change["plugin"] == "other" && change["action"] == "add")),
        "non-dry-run reload must return its applied field plan: {applied}"
    );
    let list = call_tool(control, session, "list_plugins", serde_json::json!({})).await;
    assert_eq!(list["plugins"].as_array().map(Vec::len), Some(2));
    assert_eq!(udp_query(dns, "cached.example.com.").answers.len(), 1);

    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["generation"], 2, "{status}");
    assert_eq!(status["lastResult"], "applied", "{status}");
    assert!(status["lastApplied"].is_u64(), "{status}");
    assert_eq!(status["inProgress"], false, "{status}");
    assert_eq!(status["kernelPending"], false, "{status}");
    let ready = get_readyz(control);
    assert_eq!(ready["signals"]["reload"]["generation"], 2, "{ready}");
    assert_eq!(
        ready["signals"]["reload"]["lastResult"], "applied",
        "{ready}"
    );

    let unchanged = call_tool(control, session, "reload_config", serde_json::json!({})).await;
    assert_eq!(unchanged["result"], "unchanged", "{unchanged}");
    assert_eq!(unchanged["generation"], 2, "{unchanged}");
    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["lastResult"], "unchanged", "{status}");
    assert_eq!(status["generation"], 2, "{status}");

    let acl_override = serde_json::json!({
        "enabled": true,
        "default": "allow",
        "allow": [],
        "deny": [],
        "action": "refuse",
    });
    let set = call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({"policy": acl_override}),
    )
    .await;
    assert_eq!(set["policy"]["enabled"], true);
    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["generation"], 3, "{status}");
    assert_eq!(status["overrides"], serde_json::json!(["acl"]), "{status}");
    let config = call_tool(control, session, "get_config", serde_json::json!({})).await;
    assert_eq!(config["overrides"], serde_json::json!(["acl"]), "{config}");
    call_tool(
        control,
        session,
        "set_acl",
        serde_json::json!({"reset": true}),
    )
    .await;
    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["generation"], 4, "{status}");
    assert_eq!(status["overrides"], serde_json::json!([]), "{status}");

    let restart = reload_config(port, &plugins, "");
    let restart = restart.replace(&format!("port = {port}"), "port = 15353");
    replace_config(&path, &restart);
    let dry = call_tool(
        control,
        session,
        "reload_config",
        serde_json::json!({"dry_run": true}),
    )
    .await;
    assert_eq!(dry["result"], "restart_required", "{dry}");
    assert!(
        dry["restartRequired"]
            .as_array()
            .is_some_and(|fields| fields.contains(&serde_json::json!("server.port"))),
        "{dry}"
    );
    let rejected = call_tool(
        control,
        session,
        "reload_config",
        serde_json::json!({"dry_run": false}),
    )
    .await;
    assert_eq!(rejected["result"], "restart_required", "{rejected}");
    assert!(
        rejected["restartRequired"]
            .as_array()
            .is_some_and(|fields| fields.contains(&serde_json::json!("server.port"))),
        "{rejected}"
    );
    let status = call_tool(control, session, "get_reload_status", serde_json::json!({})).await;
    assert_eq!(status["generation"], 4, "{status}");
    drop(child);
}
