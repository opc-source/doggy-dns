use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn clean_edns_queries_hit_the_cache_and_echo_the_live_payload() {
    let port: u16 = 5545;
    let pin = pin_path("edns", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "edns.example.";
    let plain_reply = response_bytes(name, ResponseCode::NoError);
    let edns_reply = response_bytes_with_opt(name, 1232);
    // The two shapes are separate keys for the same question.
    let (plain_key, plain_value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &plain_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    let (edns_key, edns_value) = fixture_entry_shaped(
        &Name::from_str(name).expect("name"),
        1,
        1,
        CACHE_SHAPE_EDNS,
        ResponseCode::NoError,
        &edns_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache
        .insert(&plain_key, &plain_value)
        .expect("insert plain entry");
    cache
        .insert(&edns_key, &edns_value)
        .expect("insert EDNS entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    // Control: the plain shape still replays its own entry unchanged.
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send plain query");
    assert_eq!(
        recv_datagram(&socket).expect("plain query must hit the cache"),
        plain_reply,
        "plain query must be served from the plain entry"
    );

    // A clean OPT is cacheable. The reply keeps the live transaction id,
    // replays the stored payload and echoes the client's payload size.
    let edns_query = query_bytes_with_edns(name, 0x9999);
    socket
        .send_to(&edns_query, ("127.0.0.1", port))
        .expect("send EDNS query");
    let reply = recv_datagram(&socket).expect("clean EDNS query must hit the cache");
    assert_eq!(&reply[..2], &0x9999u16.to_be_bytes(), "live id is kept");
    assert_eq!(&reply[2..], &edns_reply[2..], "stored reply is replayed");
    assert_eq!(&reply[10..12], &1u16.to_be_bytes(), "ARCOUNT is 1");
    assert_eq!(
        &reply[reply.len() - 8..reply.len() - 6],
        &1232u16.to_be_bytes(),
        "the OPT CLASS echoes the client payload"
    );

    // A different advertised size is patched per hit, not taken from the
    // entry the first client wrote.
    let widened = query_bytes_with_edns_payload(name, 0x9998, 1400);
    socket
        .send_to(&widened, ("127.0.0.1", port))
        .expect("send EDNS query with a larger payload");
    let reply = recv_datagram(&socket).expect("clean EDNS query must hit the cache");
    assert_eq!(
        &reply[reply.len() - 8..reply.len() - 6],
        &1400u16.to_be_bytes(),
        "the live payload is patched into the stored OPT"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 3);
    assert_eq!(snapshot.hit, 3, "plain plus two EDNS hits: {snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// The IPv6 stage runs the same replay and OPT patch before its checksum
/// tail call. The checksum itself is proven against a tapped frame by
/// `xdp_cache_hit_ipv6_checksum`; loopback does not reliably drop a bad
/// UDP checksum, so this asserts the replay bytes.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn clean_edns_ipv6_hit_echoes_the_live_payload() {
    let port: u16 = 5566;
    let pin = pin_path("edns6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "edns6.example.";
    let edns_reply = response_bytes_with_opt(name, 1232);
    let (key, value) = fixture_entry_shaped(
        &Name::from_str(name).expect("name"),
        1,
        1,
        CACHE_SHAPE_EDNS,
        ResponseCode::NoError,
        &edns_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert EDNS entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    socket
        .send_to(&query_bytes_with_edns(name, 0x9994), ("::1", port))
        .expect("send IPv6 EDNS query");
    let reply = recv_datagram(&socket).expect("IPv6 EDNS query must hit the cache");
    assert_eq!(&reply[..2], &0x9994u16.to_be_bytes(), "live id is kept");
    assert_eq!(&reply[2..], &edns_reply[2..], "stored reply is replayed");
    assert_eq!(&reply[10..12], &1u16.to_be_bytes(), "ARCOUNT is 1");
    assert_eq!(
        &reply[reply.len() - 8..reply.len() - 6],
        &1232u16.to_be_bytes(),
        "the OPT CLASS echoes the client payload"
    );

    socket
        .send_to(
            &query_bytes_with_edns_payload(name, 0x9993, 1400),
            ("::1", port),
        )
        .expect("send IPv6 EDNS query with a larger payload");
    let reply = recv_datagram(&socket).expect("IPv6 EDNS query must hit the cache");
    assert_eq!(
        &reply[reply.len() - 8..reply.len() - 6],
        &1400u16.to_be_bytes(),
        "the live payload is patched into the stored OPT"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 2);
    assert_eq!(snapshot.hit, 2, "two IPv6 EDNS hits: {snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// DO=1, an EDNS option and a non-zero version all stay on the userspace
/// path: each of those replies is client- or version-specific.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn unclean_edns_queries_bypass_the_cache() {
    let port: u16 = 5565;
    let pin = pin_path("edns-unclean", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "edns.example.";
    let edns_reply = response_bytes_with_opt(name, 1232);
    let (key, value) = fixture_entry_shaped(
        &Name::from_str(name).expect("name"),
        1,
        1,
        CACHE_SHAPE_EDNS,
        ResponseCode::NoError,
        &edns_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert EDNS entry");

    let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    let mut queries = Vec::new();
    let mut do_query = Message::new(0x9997, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("name"));
    query.set_query_type(RecordType::A);
    do_query.add_query(query);
    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.set_dnssec_ok(true);
    do_query.set_edns(edns);
    queries.push(do_query.to_vec().expect("DO query"));

    let mut option_query = Message::new(0x9996, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("name"));
    query.set_query_type(RecordType::A);
    option_query.add_query(query);
    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.options_mut()
        .insert(EdnsOption::Unknown(65001, vec![1, 2, 3]));
    option_query.set_edns(edns);
    queries.push(option_query.to_vec().expect("option query"));

    let mut version_query = Message::new(0x9995, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("name"));
    query.set_query_type(RecordType::A);
    version_query.add_query(query);
    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.set_version(1);
    version_query.set_edns(edns);
    queries.push(version_query.to_vec().expect("version query"));

    for query in queries {
        socket
            .send_to(&query, ("127.0.0.1", port))
            .expect("send unclean EDNS query");
        assert_eq!(
            recv_datagram(&listener).expect("unclean EDNS query must reach userspace"),
            query,
            "the passed query must be untouched"
        );
    }
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit + snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        0,
        "unclean EDNS queries must not touch the cache: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// Cache admission uses the UDP header's claimed DNS length. A claim that
/// excludes the header, question or clean OPT, or one that extends past the
/// frame, is malformed and must pass to userspace without a cache hit.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn cache_admission_honors_the_claimed_udp_length() {
    let port: u16 = 5572;
    let pin = pin_path("admission-len", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "length.example.";
    let plain_reply = response_bytes(name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &plain_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert plain entry");
    let edns_reply = response_bytes_with_opt(name, 1232);
    let (edns_key, edns_value) = fixture_entry_shaped(
        &Name::from_str(name).expect("name"),
        1,
        1,
        CACHE_SHAPE_EDNS,
        ResponseCode::NoError,
        &edns_reply,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache
        .insert(&edns_key, &edns_value)
        .expect("insert EDNS entry");

    // Control: normal sockets hit the cache for both shapes.
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let plain_query = query_bytes(name);
    socket
        .send_to(&plain_query, ("127.0.0.1", port))
        .expect("send plain query");
    assert_eq!(
        recv_datagram(&socket).expect("plain query must hit the cache"),
        plain_reply,
        "plain control must be served from the cache"
    );
    let edns_query = query_bytes_with_edns(name, 0x9999);
    socket
        .send_to(&edns_query, ("127.0.0.1", port))
        .expect("send EDNS query");
    let edns_live = recv_datagram(&socket).expect("EDNS query must hit the cache");
    assert_eq!(&edns_live[..2], &0x9999u16.to_be_bytes());
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 2);
    assert_eq!(snapshot.hit, 2, "both controls hit: {snapshot:?}");
    let baseline = snapshot;

    let src_port = socket.local_addr().expect("sender addr").port();
    // Header + question length of the plain query; the EDNS query adds the
    // 11-byte OPT past it.
    let plain_len = plain_query.len() as u16;
    let cases = [
        (
            "claim shorter than the header",
            udp_frame_with_claimed_len(src_port, port, &plain_query, 8 + 8),
        ),
        (
            "claim excludes the question",
            udp_frame_with_claimed_len(src_port, port, &plain_query, 8 + 12),
        ),
        (
            "claim excludes the clean OPT",
            udp_frame_with_claimed_len(src_port, port, &edns_query, 8 + plain_len),
        ),
        (
            "claim extends past the frame",
            udp_frame_with_claimed_len(src_port, port, &plain_query, 8 + plain_len + 64),
        ),
    ];
    for (label, frame) in cases {
        send_frame_on_lo(&frame, libc::ETH_P_IP as u16);
        // Give the injected frame time to traverse XDP before checking.
        std::thread::sleep(Duration::from_millis(100));
        let snapshot = stats.snapshot().expect("read stats map");
        assert_eq!(
            snapshot.hit, baseline.hit,
            "{label} must not hit the cache: {snapshot:?}"
        );
        assert_eq!(
            snapshot.negative_hit, baseline.negative_hit,
            "{label} must not count a negative hit: {snapshot:?}"
        );
        assert_eq!(
            snapshot.miss, baseline.miss,
            "{label} must not count a miss: {snapshot:?}"
        );
    }

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
