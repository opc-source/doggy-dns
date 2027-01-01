use super::*;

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
