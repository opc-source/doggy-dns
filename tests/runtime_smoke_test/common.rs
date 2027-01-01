use super::*;

pub(crate) fn dns_port() -> u16 {
    doggy_dns_testutil::dns_test_port(std::net::Ipv4Addr::LOCALHOST)
}

pub(crate) fn config(port: u16) -> String {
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
pub(crate) fn forward_mode_config(
    upstream: std::net::SocketAddr,
    authoritative: Option<bool>,
) -> String {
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
pub(crate) fn forward_zone_config(upstream: std::net::SocketAddr) -> String {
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

pub(crate) fn temp_config_path(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "doggy-dns-{label}-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Write the fixture to a per-test temp path and remove it on drop.
pub(crate) fn write_config(label: &str, port: u16) -> (PathBuf, RemoveFileOnDrop) {
    write_config_text(label, &config(port))
}

/// The same, for a fixture that is not the plain DNS-only config.
pub(crate) fn write_config_text(label: &str, contents: &str) -> (PathBuf, RemoveFileOnDrop) {
    let path = temp_config_path(label);
    std::fs::write(&path, contents).expect("write smoke-test config");
    (path.clone(), RemoveFileOnDrop(path))
}

/// The `flush_cache` fixture: MCP only and token-less, plus one forward plugin
/// pointed at the test's loopback upstream.
pub(crate) fn flush_cache_config(upstream: std::net::SocketAddr) -> String {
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
pub(crate) fn reload_config(port: u16, plugins: &str, extra: &str) -> String {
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
pub(crate) fn acl_config() -> String {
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
pub(crate) fn acl_enforcement_config(upstream: std::net::SocketAddr) -> String {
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

pub(crate) fn query_bytes(name: &str) -> Vec<u8> {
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
pub(crate) fn udp_query(port: u16, name: &str) -> Message {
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
pub(crate) fn assert_policy(state: &serde_json::Value, expected: &serde_json::Value, label: &str) {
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
pub(crate) async fn spawn_mock_upstream() -> std::net::SocketAddr {
    counted_mock_upstream().await.0
}

/// Loopback upstream returning two address records in a fixed order, so the
/// answer-rotation cursor is observable.
pub(crate) async fn dual_answer_mock_upstream() -> std::net::SocketAddr {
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

pub(crate) async fn counted_mock_upstream() -> (std::net::SocketAddr, std::sync::Arc<AtomicUsize>) {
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

pub(crate) struct KillOnDrop(pub(crate) Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) struct RemoveFileOnDrop(pub(crate) PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Spawn the binary and start draining its output. The reader threads end on
/// EOF, which happens once the child exits and both pipes close.
pub(crate) fn start_binary(
    config_path: &Path,
) -> (KillOnDrop, mpsc::Receiver<String>, Vec<JoinHandle<()>>) {
    start_binary_with_env(config_path, &[])
}

pub(crate) fn start_binary_with_env(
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
pub(crate) fn collect_output(
    readers: Vec<JoinHandle<()>>,
    lines: &mpsc::Receiver<String>,
) -> String {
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
pub(crate) fn wait_for_exit(child: &mut Child) -> Option<std::process::ExitStatus> {
    for _ in 0..600 {
        if let Some(exit) = child.try_wait().expect("try_wait") {
            return Some(exit);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// The ephemeral control listener starts once all DNS sockets are bound.
pub(crate) fn await_ports(lines: &mpsc::Receiver<String>) -> (u16, u16) {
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

pub(crate) fn initialize_request() -> serde_json::Value {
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

pub(crate) async fn post_mcp(
    port: u16,
    session: Option<&str>,
    body: &serde_json::Value,
) -> reqwest::Response {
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

pub(crate) fn parse_sse_or_json(body: &str) -> serde_json::Value {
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
pub(crate) async fn initialize_session(port: u16) -> Option<String> {
    let response = post_mcp(port, None, &initialize_request()).await;
    assert_eq!(response.status(), 200, "initialize failed");
    response
        .headers()
        .get("mcp-session-id")
        .map(|value| value.to_str().expect("session id header").to_string())
}

/// One `tools/call`, returning the whole JSON-RPC envelope so a rejection can
/// be inspected as readily as a result.
pub(crate) async fn tools_call(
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
pub(crate) async fn call_tool(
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

pub(crate) fn control_port_from_log(line: &str) -> Option<u16> {
    if !line.contains("control plane listening") {
        return None;
    }
    let addr = line.split_once("addr=")?.1.split_whitespace().next()?;
    addr.rsplit_once(':')?.1.parse().ok()
}

pub(crate) fn get_healthz(port: u16) -> String {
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
pub(crate) fn thread_names(pid: u32) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        let comm = std::fs::read_to_string(entry?.path().join("comm"))?;
        names.push(comm.trim_end().to_string());
    }
    Ok(names)
}

pub(crate) fn reload_file(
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

pub(crate) fn get_readyz(port: u16) -> serde_json::Value {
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

pub(crate) fn replace_config(path: &Path, text: &str) {
    let (replacement, _guard) = write_config_text("mcp-reload-replacement", text);
    std::fs::rename(replacement, path).expect("atomically replace config");
}
