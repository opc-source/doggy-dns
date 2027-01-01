use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_positive() {
    let port: u16 = 5531;
    let pin = pin_path("hit", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    let name = "positive.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    // A different id from the one the cached reply carries: the kernel
    // must patch it and leave every other byte alone.
    let query_id: u16 = 0x7777;
    socket
        .send_to(
            &query_for(&Name::from_str(name).expect("name"), query_id),
            ("127.0.0.1", port),
        )
        .expect("send query");

    let reply = recv_datagram(&socket).expect("cached reply not answered in time");
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    assert_eq!(
        reply, expected,
        "cached reply must be copied verbatim with only the transaction id patched"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_positive() {
    let port: u16 = 5532;
    let pin = pin_path("hit6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = "positive6.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let query_id: u16 = 0x7788;
    socket
        .send_to(
            &query_for(&Name::from_str(name).expect("name"), query_id),
            ("::1", port),
        )
        .expect("send query");

    // This asserts the payload byte for byte; `xdp_cache_hit_ipv6_checksum`
    // verifies the checksum against a tapped raw frame (loopback does not
    // reliably drop a bad UDP checksum).
    let reply = recv_datagram(&socket).expect("cached IPv6 reply not answered in time");
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    assert_eq!(
        reply, expected,
        "IPv6 hit must replay the cached reply with only the transaction id patched"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "IPv6 hit counter: {snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_negative() {
    let port: u16 = 5537;
    let pin = pin_path("neg6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = "nxdomain6.example.";
    let cached = nxdomain_response_with_soa(&Name::from_str(name).expect("name"), true, false);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NXDomain,
        &cached,
        None,
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert negative entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let query_id: u16 = 0x7789;
    socket
        .send_to(
            &query_for(&Name::from_str(name).expect("name"), query_id),
            ("::1", port),
        )
        .expect("send query");

    let reply = recv_datagram(&socket).expect("cached IPv6 negative reply not answered in time");
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    assert_eq!(
        reply, expected,
        "IPv6 negative hit must replay the stored AA/RA and SOA"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.negative_hit >= 1);
    assert_eq!(
        snapshot.negative_hit, 1,
        "IPv6 negative hit counter: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_preserves_query_case() {
    let port: u16 = 5553;
    let pin = pin_path("case6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    // Same shape as the IPv4 case test: the cached reply carries one 0x20
    // case and the query another, and the replay must keep the query's
    // bytes. Checksum correctness is verified by
    // `xdp_cache_hit_ipv6_checksum`.
    let writer_name = Name::from_str("test.example.").expect("name");
    let mut cached = positive_response(&writer_name, Ipv4Addr::new(203, 0, 113, 9));
    let writer_case = b"\x04TeSt\x07ExAmPlE\x00";
    cached[12..12 + writer_case.len()].copy_from_slice(writer_case);
    let (key, value) = fixture_entry(
        &writer_name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert positive entry");

    let query_id: u16 = 0x5B5B;
    let mut query = query_for(&writer_name, query_id);
    let query_case = b"\x04tEsT\x07eXaMpLe\x00";
    query[12..12 + query_case.len()].copy_from_slice(query_case);
    let question_len = query.len() - 12;

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    socket.send_to(&query, ("::1", port)).expect("send query");
    let reply = recv_datagram(&socket).expect("cached reply not answered in time");

    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    expected[12..12 + question_len].copy_from_slice(&query[12..]);
    assert_eq!(
        reply, expected,
        "IPv6 hit must keep the query's question case and checksum it"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_long_reply() {
    let port: u16 = 5557;
    let pin = pin_path("max6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    // 256 bytes exercises the full 16-byte copy and checksum chunks many
    // times over. Growth past roughly 320 bytes depends on the device's
    // tailroom (generic XDP on lo tops out there); the program passes the
    // query to userspace when adjust_tail cannot grow the frame.
    let name = Name::from_str("big6.example.").expect("name");
    let cached = synthetic_reply(256);
    let (key, value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert long entry");

    let query_id: u16 = 0x5C5C;
    let query = query_for(&name, query_id);
    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    socket.send_to(&query, ("::1", port)).expect("send query");
    let reply = recv_datagram(&socket).expect("256-byte IPv6 reply not answered in time");

    let question_len = query.len() - 12;
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    // The live query's RD bit replaces the cached one.
    expected[2] = (expected[2] & !0x01) | (query[2] & 0x01);
    expected[12..12 + question_len].copy_from_slice(&query[12..]);
    assert_eq!(
        reply, expected,
        "a long cached reply must survive the IPv6 path"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "long-reply IPv6 hit counter: {snapshot:?}");

    // A poisoned entry whose resp_len claims more than the cache value can
    // hold must be passed to userspace, never replayed.
    let mut poisoned = value;
    poisoned.resp_len = 513;
    cache
        .insert(&key, &poisoned)
        .expect("insert poisoned-length entry");
    socket
        .send_to(&query_for(&name, 0x5D5D), ("::1", port))
        .expect("send poisoned query");
    assert!(
        recv_datagram(&socket).is_none(),
        "an out-of-range cached length must not be replayed"
    );
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit, 1,
        "a poisoned length must not count a hit: {snapshot:?}"
    );

    // A reply shorter than this query's own question can only be another
    // name's entry under a hash collision; pass it as well.
    let short = synthetic_reply(17);
    let (short_key, short_value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NoError,
        &short,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache
        .insert(&short_key, &short_value)
        .expect("insert short entry");
    socket
        .send_to(&query_for(&name, 0x5D5E), ("::1", port))
        .expect("send short query");
    assert!(
        recv_datagram(&socket).is_none(),
        "a reply shorter than the question must not be replayed"
    );
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit, 1,
        "a short reply must not count a hit: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn cache_gates_bypass_ipv6() {
    let port: u16 = 5554;
    let pin = pin_path("gates6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = "gates6.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let in_name = Name::from_str(name).expect("name");
    let (in_key, in_value) = fixture_entry(
        &in_name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&in_key, &in_value).expect("insert IN entry");
    // A CH entry makes the class gate observable: without the gate the CH
    // query would hit this entry instead of reaching userspace.
    let (ch_key, ch_value) = fixture_entry(
        &in_name,
        1,
        3,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&ch_key, &ch_value).expect("insert CH entry");

    let listener = UdpSocket::bind(("::1", port)).expect("bind dns port");
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set timeout");
    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");

    socket
        .send_to(&query_bytes(name), ("::1", port))
        .expect("send plain query");
    assert_eq!(
        recv_datagram(&socket).expect("plain query must hit the cache"),
        cached,
        "plain IPv6 query must be served from the cache"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "plain IPv6 hit counter: {snapshot:?}");

    // The clean OPT is cache-eligible but its shape has no entry here, so it
    // misses and is passed; the other two are rejected before the lookup.
    let bypassed = [
        ("clean EDNS (miss)", query_bytes_with_edns(name, 0x9999)),
        (
            "non-QUERY opcode",
            query_with_opcode(name, 0x9998, OpCode::Notify),
        ),
        (
            "non-IN class",
            query_for_class(&in_name, 0x9997, DNSClass::CH),
        ),
    ];
    for (label, query) in bypassed {
        socket
            .send_to(&query, ("::1", port))
            .expect("send bypassing query");
        let mut buf = [0u8; 2048];
        let (len, _) = listener
            .recv_from(&mut buf)
            .expect("a bypassing IPv6 query was not passed to userspace");
        assert_eq!(&buf[..len], query.as_slice(), "{label}");
    }
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit, 1,
        "only the plain IPv6 query may hit the cache: {snapshot:?}"
    );
    assert_eq!(
        snapshot.miss, 1,
        "the clean EDNS query is a shape-specific miss: {snapshot:?}"
    );
    assert_eq!(
        snapshot.negative_hit + snapshot.expired + snapshot.drop,
        0,
        "only the EDNS miss counter may move: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_checksum() {
    let port: u16 = 5558;
    let pin = pin_path("csum6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("checksum6.example.").expect("name");
    let cached = positive_response(&name, Ipv4Addr::new(203, 0, 113, 9));
    let (key, value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert entry");

    // The sniffer opens before the send so it cannot miss the reply.
    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let client_port = socket.local_addr().expect("sender addr").port();
    let sniffer = open_lo_sniffer();
    let query_id: u16 = 0x5E5E;
    let query = query_for(&name, query_id);
    socket.send_to(&query, ("::1", port)).expect("send query");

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
    let frame = tapped.expect("the IPv6 XDP_TX reply was not seen on the wire");

    let udp_len = u16::from_be_bytes([frame[58], frame[59]]) as usize;
    assert_eq!(
        u16::from_be_bytes([frame[18], frame[19]]) as usize,
        udp_len,
        "the IPv6 payload length must match the UDP length"
    );
    assert_eq!(
        frame.len(),
        14 + 40 + udp_len,
        "the replayed frame must be trimmed to its exact IPv6 payload length"
    );
    let (wire, computed) = ipv6_checksum_status(&frame).expect("checksum a reply frame");
    assert_eq!(
        wire, computed,
        "the replayed IPv6 UDP checksum must cover the final frame"
    );

    let dns = &frame[62..62 + udp_len - 8];
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    // The live query's client bits replace the cached ones.
    expected[2] = (expected[2] & !0x01) | (query[2] & 0x01);
    expected[3] = (expected[3] & !0x10) | (query[3] & 0x10);
    assert_eq!(
        dns,
        expected.as_slice(),
        "the checksum must cover these bytes"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "checksum hit counter: {snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv6_short_tail_is_trimmed() {
    let port: u16 = 5575;
    let pin = pin_path("trim6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("tail6.example.").expect("name");
    let cached = response_for(&name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let client_port = socket.local_addr().expect("sender addr").port();
    let sniffer = open_lo_sniffer();
    let query_id: u16 = 0x5E60;
    let query = query_for(&name, query_id);
    socket.send_to(&query, ("::1", port)).expect("send query");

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
    let frame = tapped.expect("the short-tailed IPv6 reply was not seen on the wire");

    let udp_len = u16::from_be_bytes([frame[58], frame[59]]) as usize;
    assert_eq!(
        frame.len(),
        14 + 40 + udp_len,
        "the short reply must not leave copy-chunk padding on the frame"
    );
    assert_eq!(
        udp_len,
        8 + cached.len(),
        "the UDP length must cover exactly the stored reply"
    );
    let (wire, computed) = ipv6_checksum_status(&frame).expect("checksum a reply frame");
    assert_eq!(wire, computed, "the trimmed frame checksum must stay valid");

    let dns = &frame[62..62 + cached.len()];
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    expected[2] = (expected[2] & !0x01) | (query[2] & 0x01);
    expected[3] = (expected[3] & !0x10) | (query[3] & 0x10);
    assert_eq!(
        dns,
        expected.as_slice(),
        "the trimmed reply bytes must match"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_ipv4_then_ipv6_shares_entry() {
    let port: u16 = 5559;
    let pin = pin_path("shared", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = "shared.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert entry");

    let v4 = UdpSocket::bind("127.0.0.1:0").expect("bind v4 sender");
    v4.send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send v4 query");
    assert_eq!(
        recv_datagram(&v4).expect("the IPv4 stage must hit the entry"),
        cached,
        "the IPv4 stage must serve the shared entry"
    );

    let v6 = UdpSocket::bind("[::1]:0").expect("bind v6 sender");
    v6.send_to(&query_bytes(name), ("::1", port))
        .expect("send v6 query");
    assert_eq!(
        recv_datagram(&v6).expect("the IPv6 stage must hit the entry"),
        cached,
        "the IPv6 stage must serve the same entry"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 2);
    assert_eq!(snapshot.hit, 2, "shared-entry hit counter: {snapshot:?}");
    assert_eq!(snapshot.miss, 0, "the shared entry must never miss");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn ipv6_miss_passes_to_userspace() {
    let port: u16 = 5538;
    let pin = pin_path("miss6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let _cache = attach.manager.take_cache();

    let listener = UdpSocket::bind(("::1", port)).expect("bind dns port");
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set timeout");
    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    let query = query_bytes("miss6.example.");
    socket.send_to(&query, ("::1", port)).expect("send query");

    let mut buf = [0u8; 2048];
    let (len, _) = listener
        .recv_from(&mut buf)
        .expect("IPv6 miss must reach userspace, not be dropped");
    assert_eq!(&buf[..len], query.as_slice());

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.miss >= 1);
    assert_eq!(snapshot.miss, 1, "IPv6 miss counter: {snapshot:?}");

    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
