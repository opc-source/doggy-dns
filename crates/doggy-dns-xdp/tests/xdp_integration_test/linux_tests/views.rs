use super::*;

/// The IPv6 refusal's UDP checksum must cover the final frame.
///
/// `lo` sets `CHECKSUM_UNNECESSARY` on transmit, so a socket never
/// validates a reply's UDP checksum — the existing `acl_refuses_ipv6` case
/// would pass with any value in the field. Only a frame-level check pins
/// this, and it is what a change from recomputing the checksum to patching
/// the query's own would have to keep passing: a frame that arrives with a
/// partial (offload) checksum cannot be patched incrementally.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_acl_refusal_ipv6_checksum() {
    let port: u16 = 5559;
    let pin = pin_path("csum6-refusal", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let acl = doggy_dns_basic::acl::AclConfig {
        enabled: true,
        default: doggy_dns_basic::acl::AclDefault::Deny,
        allow: Vec::new(),
        deny: Vec::new(),
        action: doggy_dns_basic::acl::AclAction::Refuse,
    };
    let mut attach = attach_lo_with_acl(&config_for(&pin), port, &acl);
    let stats = attach.manager.take_stats();

    let name = Name::from_str("refusal6.example.").expect("name");
    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let client_port = socket.local_addr().expect("sender addr").port();
    let sniffer = open_lo_sniffer();
    socket
        .send_to(&query_for(&name, 0x5F5F), ("::1", port))
        .expect("send query");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut tapped = None;
    while tokio::time::Instant::now() < deadline {
        let Some(frame) = recv_tapped_frame(sniffer) else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        if frame.len() < 62 || u16::from_be_bytes([frame[12], frame[13]]) != 0x86DD {
            continue;
        }
        let sport = u16::from_be_bytes([frame[54], frame[55]]);
        let dport = u16::from_be_bytes([frame[56], frame[57]]);
        if sport == port && dport == client_port {
            tapped = Some(frame);
            break;
        }
    }
    // Safety: `sniffer` is a valid open fd returned by `open_lo_sniffer`.
    unsafe { libc::close(sniffer) };
    let frame = tapped.expect("the IPv6 refusal was not seen on the wire");

    let (wire, computed) = ipv6_checksum_status(&frame).expect("checksum a reply frame");
    assert_eq!(
        wire, computed,
        "the IPv6 refusal's UDP checksum must cover the final frame"
    );
    assert_eq!(
        frame[62 + 3] & 0x0F,
        5,
        "the reply must be REFUSED, which is what the patch was built for"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.acl_refused >= 1);
    assert_eq!(
        snapshot.acl_refused, 1,
        "the refusal is counted once: {snapshot:?}"
    );

    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// The cache key carries the view the source address selects: clients that
/// match different views replay their own entry for the same question, over
/// both families and including the kernel's IPv4-mapped normalization.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_selects_the_view_from_the_source_address() {
    let port: u16 = 5599;
    let pin = pin_path("views", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let views = ViewCatalog::compile(&[
        ViewConfig {
            name: "metro".into(),
            match_clients: vec!["127.0.1.0/24".into()],
        },
        ViewConfig {
            name: "city".into(),
            match_clients: vec!["127.0.1.2/32".into()],
        },
        // The IPv6 branch of the kernel view lookup: only this view's rule
        // can match a `::1` source.
        ViewConfig {
            name: "loop".into(),
            match_clients: vec!["::1/128".into()],
        },
    ])
    .expect("compile view catalog");
    let metro = views.id("metro").expect("metro view id");
    let city = views.id("city").expect("city view id");
    let loopback = views.id("loop").expect("loop view id");
    let mut attach = attach_lo_with_views(&config_for(&pin), port, &views);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("vip.example.").expect("name");
    let default_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 1));
    let metro_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 2));
    let city_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 3));
    let loop_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 4));
    let now = now_ktime_ns();
    for (view, reply) in [
        (0, &default_reply),
        (metro, &metro_reply),
        (city, &city_reply),
        (loopback, &loop_reply),
    ] {
        let (key, value) = fixture_entry_with_view(&name, 1, 1, view, reply, Some(60), 30, now);
        cache.insert(&key, &value).expect("insert view entry");
    }

    // 127.0.0.1 matches no rule, so it selects the default view.
    let default_socket = UdpSocket::bind("127.0.0.1:0").expect("bind default source");
    default_socket
        .send_to(&query_for(&name, 0x1111), ("127.0.0.1", port))
        .expect("send default query");
    let reply = recv_datagram(&default_socket).expect("default reply");
    let mut expected = default_reply;
    expected[..2].copy_from_slice(&0x1111u16.to_be_bytes());
    assert_eq!(reply, expected);

    // 127.0.1.2 matches both `metro/24` and `city/32`; the longest prefix
    // must win.
    let city_socket = UdpSocket::bind("127.0.1.2:0").expect("bind city source");
    city_socket
        .send_to(&query_for(&name, 0x2222), ("127.0.0.1", port))
        .expect("send city query");
    let reply = recv_datagram(&city_socket).expect("city reply");
    let mut expected = city_reply.clone();
    expected[..2].copy_from_slice(&0x2222u16.to_be_bytes());
    assert_eq!(reply, expected);

    // 127.0.1.3 matches only `metro/24`, so the kernel's LPM order must
    // fall back from the narrower `city/32` rule to the wider one.
    let metro_socket = UdpSocket::bind("127.0.1.3:0").expect("bind metro source");
    metro_socket
        .send_to(&query_for(&name, 0x3333), ("127.0.0.1", port))
        .expect("send metro query");
    let reply = recv_datagram(&metro_socket).expect("metro reply");
    let mut expected = metro_reply;
    expected[..2].copy_from_slice(&0x3333u16.to_be_bytes());
    assert_eq!(reply, expected);

    // `::1` matches `loop/128`, so the IPv6 branch of the kernel lookup keys
    // the hit under that view; a lookup that missed it would replay default.
    let loop_socket = UdpSocket::bind("[::1]:0").expect("bind loop source");
    loop_socket
        .send_to(&query_for(&name, 0x5555), ("::1", port))
        .expect("send loop query");
    let reply = recv_datagram(&loop_socket).expect("loop reply");
    let mut expected = loop_reply;
    expected[..2].copy_from_slice(&0x5555u16.to_be_bytes());
    assert_eq!(
        reply, expected,
        "a `::1` client must replay the `loop` view's entry"
    );

    // A view with no entry for the name must miss: the packet goes to
    // userspace instead of replaying `default`'s reply. `fallback` holds
    // only a default entry, and the metro source selects `metro`.
    let fallback_name = Name::from_str("fallback.example.").expect("name");
    let fallback_reply = positive_response(&fallback_name, Ipv4Addr::new(192, 0, 2, 9));
    let (key, value) =
        fixture_entry_with_view(&fallback_name, 1, 1, 0, &fallback_reply, Some(60), 30, now);
    cache
        .insert(&key, &value)
        .expect("insert default-only entry");
    let miss_socket = UdpSocket::bind("127.0.1.3:0").expect("bind metro source");
    miss_socket
        .send_to(&query_for(&fallback_name, 0x6666), ("127.0.0.1", port))
        .expect("send miss query");
    assert!(
        recv_datagram_with_timeout(&miss_socket, Duration::from_millis(300)).is_none(),
        "a view with no entry must miss instead of replaying default"
    );

    // An IPv4-mapped IPv6 source must be normalized to its IPv4 form before
    // the view lookup, so it selects `city` rather than default or `loop`.
    // A dual-stack socket cannot present such a source (Linux converts the
    // frame to plain IPv4), so the frame is injected; loopback does not
    // deliver an XDP_TX reply to an injected query, so tap the wire.
    let mapped_src: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 127, 0, 1, 2];
    let dst: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let query_id: u16 = 0x4444;
    let sniffer = open_lo_sniffer();
    send_frame_on_lo(
        &ipv6_frame(port, mapped_src, dst, &query_for(&name, query_id)),
        libc::ETH_P_IPV6 as u16,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut tapped = None;
    while tokio::time::Instant::now() < deadline {
        let Some(frame) = recv_tapped_frame(sniffer) else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        if frame.len() < 62 || u16::from_be_bytes([frame[12], frame[13]]) != ETH_P_IPV6 {
            continue;
        }
        // The reply swapped the addresses and ports back, so it leaves the
        // server port for the injected frame's own source port.
        let sport = u16::from_be_bytes([frame[54], frame[55]]);
        let dport = u16::from_be_bytes([frame[56], frame[57]]);
        if sport != port || dport != 12345 {
            continue;
        }
        if let Some(dns) = tapped_dns_payload_v6(&frame)
            && dns.len() >= 12
            && dns[2] & 0x80 != 0
        {
            tapped = Some(dns.to_vec());
            break;
        }
    }
    // Safety: `sniffer` is a valid open fd returned by `open_lo_sniffer`.
    unsafe { libc::close(sniffer) };
    let reply = tapped.expect("the IPv4-mapped query's reply was not seen on the wire");
    let mut expected = city_reply;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    assert_eq!(
        reply, expected,
        "`::ffff:127.0.1.2` normalizes to 127.0.1.2, so it must replay the city entry"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_view_reload_replaces_rules_without_falling_back_to_default() {
    let port: u16 = 5596;
    let pin = pin_path("views-reload", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let views = ViewCatalog::compile(&[
        ViewConfig {
            name: "metro".into(),
            match_clients: vec!["127.0.1.0/24".into()],
        },
        ViewConfig {
            name: "city".into(),
            match_clients: vec!["127.0.1.2/32".into()],
        },
    ])
    .expect("compile initial view catalog");
    let metro = views.id("metro").expect("metro view id");
    let city = views.id("city").expect("city view id");
    let next = ViewCatalog::compile(&[
        ViewConfig {
            name: "capital".into(),
            match_clients: vec!["127.0.1.0/24".into()],
        },
        ViewConfig {
            name: "city".into(),
            match_clients: vec!["127.0.1.9/32".into()],
        },
    ])
    .expect("compile replacement view catalog");
    let capital = next.id("capital").expect("capital view id");
    assert_eq!(
        next.id("city"),
        Some(city),
        "view ids follow the name, not the rule"
    );

    let mut attach = attach_lo_with_views(&config_for(&pin), port, &views);
    let mut cache = attach.manager.take_cache();
    let mut kernel_views = attach.manager.take_views();

    let name = Name::from_str("reload-view.example.").expect("name");
    let default_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 11));
    let metro_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 12));
    let city_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 13));
    let capital_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 14));
    let now = now_ktime_ns();
    for (view, reply) in [
        (0, &default_reply),
        (metro, &metro_reply),
        (city, &city_reply),
        (capital, &capital_reply),
    ] {
        let (key, value) = fixture_entry_with_view(&name, 1, 1, view, reply, Some(60), 30, now);
        cache.insert(&key, &value).expect("insert view entry");
    }

    kernel_views
        .apply(&next)
        .expect("replace the kernel view tries");

    let ask = |source: &str, id: u16, reply: &[u8]| {
        let socket = UdpSocket::bind((source, 0)).expect("bind source");
        socket
            .send_to(&query_for(&name, id), ("127.0.0.1", port))
            .expect("send query");
        let mut expected = reply.to_vec();
        expected[..2].copy_from_slice(&id.to_be_bytes());
        let actual = recv_datagram(&socket).expect("view reply");
        assert_eq!(
            actual, expected,
            "source {source} must replay the view selected by the reloaded rules"
        );
    };
    ask("127.0.0.1", 0x8101, &default_reply);
    ask("127.0.1.3", 0x8102, &capital_reply);
    ask("127.0.1.2", 0x8103, &capital_reply);
    ask("127.0.1.9", 0x8104, &city_reply);

    drop(kernel_views);
    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// A runtime ACL rebuild replaces only the ACL maps; the two view tries are
/// seeded once at attach, so a `set_acl` in between must not change which
/// entry a source's view selects. A cleared or reordered trie would miss
/// the cache and pass the query to userspace (no listener here), so a
/// replay is the proof it survived.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn acl_rebuild_keeps_the_view_tries() {
    let port: u16 = 5598;
    let pin = pin_path("acl-views", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let views = ViewCatalog::compile(&[
        ViewConfig {
            name: "metro".into(),
            match_clients: vec!["127.0.1.0/24".into()],
        },
        ViewConfig {
            name: "city".into(),
            match_clients: vec!["127.0.1.2/32".into()],
        },
    ])
    .expect("compile view catalog");
    let metro = views.id("metro").expect("metro view id");
    let city = views.id("city").expect("city view id");
    let mut attach = attach_lo_with_views(&config_for(&pin), port, &views);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("acl-view.example.").expect("name");
    let metro_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 21));
    let city_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 22));
    let now = now_ktime_ns();
    for (view, reply) in [(metro, &metro_reply), (city, &city_reply)] {
        let (key, value) = fixture_entry_with_view(&name, 1, 1, view, reply, Some(60), 30, now);
        cache.insert(&key, &value).expect("insert view entry");
    }

    let metro_socket = UdpSocket::bind("127.0.1.3:0").expect("bind metro source");
    metro_socket
        .send_to(&query_for(&name, 0x7777), ("127.0.0.1", port))
        .expect("send metro query");
    let reply = recv_datagram(&metro_socket).expect("metro reply before the rebuild");
    let mut expected = metro_reply.clone();
    expected[..2].copy_from_slice(&0x7777u16.to_be_bytes());
    assert_eq!(reply, expected);

    let mut acl = attach.manager.take_acl();
    let policy = doggy_dns_basic::acl::AclConfig {
        enabled: true,
        default: doggy_dns_basic::acl::AclDefault::Allow,
        allow: Vec::new(),
        deny: Vec::new(),
        action: doggy_dns_basic::acl::AclAction::Refuse,
    };
    acl.apply(&policy.compile().expect("ACL policy compiles"))
        .expect("rebuild the kernel ACL");

    metro_socket
        .send_to(&query_for(&name, 0x7778), ("127.0.0.1", port))
        .expect("send metro query");
    let reply = recv_datagram(&metro_socket).expect("metro reply after the rebuild");
    let mut expected = metro_reply;
    expected[..2].copy_from_slice(&0x7778u16.to_be_bytes());
    assert_eq!(
        reply, expected,
        "a rebuilt ACL must not disturb the metro view entry"
    );

    let city_socket = UdpSocket::bind("127.0.1.2:0").expect("bind city source");
    city_socket
        .send_to(&query_for(&name, 0x7779), ("127.0.0.1", port))
        .expect("send city query");
    let reply = recv_datagram(&city_socket).expect("city reply after the rebuild");
    let mut expected = city_reply;
    expected[..2].copy_from_slice(&0x7779u16.to_be_bytes());
    assert_eq!(
        reply, expected,
        "the longest-prefix order must survive the rebuild"
    );

    drop(acl);
    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// The runtime config's view switch flips view selection while the
/// program stays attached: enabled selects from `VIEW_V4`/`VIEW_V6`;
/// disabled skips the LPM lookup and keys every source under `default`;
/// enabling again restores per-source view keys.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_set_views_enabled_toggles_view_selection() {
    let port: u16 = 5597;
    let pin = pin_path("views-toggle", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let views = ViewCatalog::compile(&[ViewConfig {
        name: "city".into(),
        match_clients: vec!["127.0.1.2/32".into()],
    }])
    .expect("compile view catalog");
    let city = views.id("city").expect("city view id");
    let mut attach = attach_lo_with_views(&config_for(&pin), port, &views);
    let mut cache = attach.manager.take_cache();
    let mut runtime = attach.manager.take_runtime_config();

    let name = Name::from_str("view-toggle.example.").expect("name");
    let default_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 31));
    let city_reply = positive_response(&name, Ipv4Addr::new(192, 0, 2, 32));
    let now = now_ktime_ns();
    for (view, reply) in [(0, &default_reply), (city, &city_reply)] {
        let (key, value) = fixture_entry_with_view(&name, 1, 1, view, reply, Some(60), 30, now);
        cache.insert(&key, &value).expect("insert view entry");
    }

    let city_socket = UdpSocket::bind("127.0.1.2:0").expect("bind city source");
    let ask = |id: u16| {
        city_socket
            .send_to(&query_for(&name, id), ("127.0.0.1", port))
            .expect("send view query");
        recv_datagram(&city_socket)
    };
    let mut expected = city_reply.clone();
    expected[..2].copy_from_slice(&0x7001u16.to_be_bytes());
    assert_eq!(
        ask(0x7001).expect("viewed hit"),
        expected,
        "with views enabled the city source replays its own view"
    );

    runtime
        .set_views_enabled(false)
        .expect("disable view lookup");
    let mut expected = default_reply.clone();
    expected[..2].copy_from_slice(&0x7002u16.to_be_bytes());
    assert_eq!(
        ask(0x7002).expect("default hit with views disabled"),
        expected,
        "disabling views must key the city source as the default view"
    );

    runtime
        .set_views_enabled(true)
        .expect("re-enable view lookup");
    let mut expected = city_reply;
    expected[..2].copy_from_slice(&0x7003u16.to_be_bytes());
    assert_eq!(
        ask(0x7003).expect("viewed hit after re-enable"),
        expected,
        "re-enabling views must restore per-source view selection"
    );

    drop(runtime);
    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Linux, bpffs and CAP_BPF.
fn xdp_uncacheable_refresh_retires_only_its_expired_view() {
    use doggy_dns_plugin::{Middleware, RequestOutcome, RrlCategory};
    use doggy_dns_testutil::dns_request;
    use doggy_dns_xdp::middleware::XdpCacheMiddleware;

    let port = 5788;
    let pin = pin_path("retire", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let config = XdpConfig {
        refresh_mode: XdpRefreshMode::Stale,
        ..config_for(&pin)
    };
    let mut attach = attach_lo(&config, port);
    let mut cache = attach.manager.take_cache();
    let writer = XdpCacheMiddleware::new(cache.try_clone().expect("cache handle"), &config);
    let name = "retire.example.";
    let request = dns_request(1, name, RecordType::A, None);
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(1),
        30,
        0,
    );
    let other = CacheKey { view_id: 9, ..key };
    cache.insert(&key, &value).expect("expired answer");
    cache.insert(&other, &value).expect("other view");
    writer.after_request(&request, 0, &RequestOutcome::error(ResponseCode::ServFail));
    assert!(cache.get(&key).expect("read").is_some());
    let mut outcome = RequestOutcome::success(Some("test".into()), 100, None, Some(30));
    outcome.xdp_rrl_category = Some(RrlCategory::Positive);
    writer.after_request(&request, 0, &outcome);
    assert!(cache.get(&key).expect("read").is_none());
    assert!(cache.get(&other).expect("read").is_some());
    value.expires_at = now_ktime_ns() + 60_000_000_000;
    cache.insert(&key, &value).expect("fresh answer");
    writer.after_request(&request, 0, &outcome);
    assert!(cache.get(&key).expect("read").is_some());
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Linux, bpffs and CAP_BPF.
fn xdp_weighted_bypass_retires_only_its_expired_view() {
    use doggy_dns_plugin::{Middleware, RequestOutcome, RrlCategory, XdpAdmission};
    use doggy_dns_testutil::dns_request;
    use doggy_dns_xdp::middleware::XdpCacheMiddleware;

    let port = 5789;
    let pin = pin_path("weighted-retire", port);
    let _ = std::fs::remove_file(pinned_file(&pin));
    let config = XdpConfig {
        refresh_mode: XdpRefreshMode::Stale,
        ..config_for(&pin)
    };
    let mut attach = attach_lo(&config, port);
    let mut cache = attach.manager.take_cache();
    let writer = XdpCacheMiddleware::new(cache.try_clone().expect("cache handle"), &config);
    let name = "weighted-retire.example.";
    let request = dns_request(1, name, RecordType::A, None);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(1),
        30,
        0,
    );
    let other = CacheKey { view_id: 9, ..key };
    cache.insert(&key, &value).expect("expired answer");
    cache.insert(&other, &value).expect("other view");

    // A weighted answer bypasses insertion (Rejected, no payload), but a
    // stale-mode reply still retires the expired entry for the request.
    let mut outcome = RequestOutcome::success(Some("sql".into()), 1, None, Some(30));
    outcome.xdp_rrl_category = Some(RrlCategory::Positive);
    outcome.xdp_admission = Some(XdpAdmission::Rejected);
    writer.after_request(&request, 0, &outcome);
    assert!(cache.get(&key).expect("read").is_none());
    assert!(cache.get(&other).expect("read").is_some());
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
