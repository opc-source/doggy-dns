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

/// Both listeners pick an ephemeral port; the control plane logs the address it
/// actually bound, and it only starts once every DNS socket is listening.
fn config(port: u16) -> String {
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]
log_format = "text"

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["healthz"]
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
    format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 0
worker_threads = 1
shutdown_timeout = 2

[middleware]
log_format = "text"

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["mcp"]

[[plugins]]
kind = "forward"
upstream = ["{upstream}"]
"#
    )
}

/// A loopback upstream: answers every name except `broken.example.com` with a
/// single A record, so the smoke test can assert a populated `records[]`; the
/// broken name answers SERVFAIL.
async fn spawn_mock_upstream() -> std::net::SocketAddr {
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
            let broken = query
                .name()
                .to_string()
                .eq_ignore_ascii_case("broken.example.com.");
            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_available = true;
            response.metadata.response_code = if broken {
                ResponseCode::ServFail
            } else {
                ResponseCode::NoError
            };
            response.add_query(query.clone());
            if !broken {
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
    addr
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(config_path)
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
    let (config_path, _config_guard) = write_config("runtime-smoke", 0);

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
        control_port.unwrap_or_else(|| panic!("control plane never listened; output:\n{seen}"));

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
    let port = await_control_port(&lines_rx);
    let session = initialize_session(port).await;
    let session = session.as_deref();

    let forward = format!("forward[{upstream}]");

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

/// The refresh fan-out cap and the empty-name rejection, over the real
/// transport: the cap counts de-duplicated pairs, and an empty string must not
/// reach hickory (which would parse it as the root).
#[tokio::test]
async fn flush_cache_enforces_the_refresh_cap_and_empty_names() {
    let upstream = spawn_mock_upstream().await;
    let (config_path, _config_guard) =
        write_config_text("flush-cap", &flush_cache_config(upstream));

    let (_guard, lines_rx, _readers) = start_binary(&config_path);
    let port = await_control_port(&lines_rx);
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

/// Drain the child's output until the control plane logs the port it bound.
fn await_control_port(lines: &mpsc::Receiver<String>) -> u16 {
    let mut seen = String::new();
    for _ in 0..300 {
        match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                seen.push_str(&line);
                if let Some(port) = control_port_from_log(&line) {
                    return port;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    panic!("control plane never listened; output:\n{seen}");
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
    serde_json::from_str(text).expect("tool result is JSON")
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
