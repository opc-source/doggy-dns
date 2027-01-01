use super::*;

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
