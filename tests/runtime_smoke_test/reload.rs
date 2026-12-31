use super::*;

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
