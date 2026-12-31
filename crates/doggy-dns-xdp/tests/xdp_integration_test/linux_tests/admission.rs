use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn non_query_opcode_bypasses_the_cache() {
    let port: u16 = 5547;
    let pin = pin_path("opcode", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "opcode.example.";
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

    let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    // Control: the standard QUERY opcode is a cache hit.
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send plain query");
    assert_eq!(
        recv_datagram(&socket).expect("plain query must hit the cache"),
        cached,
        "plain query must be served from the cache"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "plain hit counter: {snapshot:?}");

    // NOTIFY carries the same name/type/class, so only the opcode gate can
    // keep it from replaying the cached QUERY answer.
    let notify = query_with_opcode(name, 0x9998, OpCode::Notify);
    socket
        .send_to(&notify, ("127.0.0.1", port))
        .expect("send NOTIFY");
    assert_eq!(
        recv_datagram(&listener).expect("a NOTIFY query was not passed to userspace"),
        notify,
        "the passed query must be untouched"
    );
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit, 1,
        "a non-QUERY opcode must not be answered from the cache: {snapshot:?}"
    );
    assert_eq!(
        snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        0,
        "a non-QUERY opcode must not touch the cache counters: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn non_in_class_bypasses_the_cache() {
    let port: u16 = 5546;
    let pin = pin_path("class", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "class.example.";
    // An entry an older build could have written for a CHAOS query: the
    // class is part of the key, so only a non-IN query reaches it. The
    // kernel must now pass that query to userspace instead of replaying.
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        u16::from(DNSClass::CH),
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert CH entry");

    let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query = query_for_class(&Name::from_str(name).expect("name"), 0xABCD, DNSClass::CH);
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send CH query");
    assert_eq!(
        recv_datagram(&listener).expect("non-IN query was not passed to userspace"),
        query,
        "the passed query must be untouched"
    );
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit + snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        0,
        "a non-IN query must not touch the cache counters: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// TSIG and an extra additional record are not a plain query or one clean
/// OPT: the cache must pass them to userspace without touching an entry.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn tsig_and_extra_additional_bypass_the_cache() {
    let port: u16 = 5571;
    let pin = pin_path("admission-extra", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "admission.example.";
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

    let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
    listener
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set timeout");
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    // Control: the same name as a plain QUERY hits the cache.
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send plain query");
    assert_eq!(
        recv_datagram(&socket).expect("plain query must hit the cache"),
        cached,
        "plain control must be served from the cache"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "plain control hit: {snapshot:?}");

    // TSIG (type 250) as the only additional record, and one clean OPT plus
    // an extra A record (ARCOUNT=2).
    let mut tsig = query_bytes(name);
    append_additionals(&mut tsig, &[(250, 255)]);
    let mut extra = query_bytes_with_edns(name, 0x9999);
    append_additionals(&mut extra, &[(1, 1)]);

    for (label, query) in [("TSIG", tsig), ("extra additional", extra)] {
        socket
            .send_to(&query, ("127.0.0.1", port))
            .expect("send bypassing query");
        let mut buf = [0u8; 2048];
        let (len, _) = listener
            .recv_from(&mut buf)
            .unwrap_or_else(|error| panic!("{label} query must reach userspace: {error}"));
        assert_eq!(&buf[..len], query.as_slice(), "{label}");
    }

    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit, 1,
        "only the plain control may hit the cache: {snapshot:?}"
    );
    assert_eq!(
        snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        0,
        "TSIG and an extra additional must not touch the cache: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_non_dns_passthrough() {
    let port: u16 = 5530;
    let other_port: u16 = 5539;
    let pin = pin_path("passthrough", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();

    // XDP runs before the stack, so these sockets only ever see datagrams
    // the program passed on.
    let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
    let other = UdpSocket::bind(("127.0.0.1", other_port)).expect("bind other port");
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    // A query the cache does not hold is a miss: passed on untouched and
    // counted once.
    let miss = query_bytes("unseen.example.");
    sender
        .send_to(&miss, ("127.0.0.1", port))
        .expect("send miss");
    assert_eq!(
        recv_datagram(&listener).expect("missed query was not passed on"),
        miss
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.miss >= 1);
    assert_eq!(snapshot.miss, 1, "miss counter: {snapshot:?}");

    // Traffic to any other port never reaches the DNS parser.
    let elsewhere = query_bytes("elsewhere.example.");
    sender
        .send_to(&elsewhere, ("127.0.0.1", other_port))
        .expect("send to other port");
    assert_eq!(
        recv_datagram(&other).expect("non-DNS-port packet was not passed on"),
        elsewhere
    );
    let snapshot = stats.snapshot().expect("read stats map");
    assert_eq!(
        snapshot.hit + snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        1,
        "only the miss may be counted: {snapshot:?}"
    );

    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cached_reply_edge_lengths() {
    let port: u16 = 5535;
    let pin = pin_path("edges", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let root = Name::root();
    let seventeen = Name::from_str("seventeen.example.").expect("name");
    let aligned = Name::from_str("aligned.example.").expect("name");
    // 1. A root query's DNS message is 17 bytes, so fewer than eight bytes
    //    follow the QNAME start: the kernel takes its byte-at-a-time
    //    fallback instead of the 8-byte block scan, and the reply is
    //    exactly MIN_CACHED_LEN (17), the shortest the copy admits.
    // 2. A named question longer than the minimum, with a reply that ends
    //    exactly at the question: the no-tail path, header words only.
    // 3. A tail of exactly one copy chunk after the question, so `lead`
    //    is zero and no leading chunk is written before the loop.
    let mut cases: Vec<(&Name, Vec<u8>)> = vec![
        (&root, response_for(&root, ResponseCode::NoError)),
        (&seventeen, response_for(&seventeen, ResponseCode::NoError)),
        (&aligned, {
            let mut reply = response_for(&aligned, ResponseCode::NoError);
            reply.extend_from_slice(&[0xA5; 16]);
            reply
        }),
    ];
    // 3. Tails of every copy shape after a real question: shorter than a
    //    chunk (written whole by the leading-chunk copy), exactly one
    //    chunk, and chunk-plus-lead with and without alignment.
    let tail_name = Name::from_str("tail.example.").expect("name");
    let question_only = response_for(&tail_name, ResponseCode::NoError);
    for tail_len in [1usize, 15, 16, 17, 31, 32] {
        let mut reply = question_only.clone();
        reply.extend_from_slice(&vec![0xA5; tail_len]);
        cases.push((&tail_name, reply));
    }

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    for (index, (name, reply)) in cases.iter().enumerate() {
        let (key, value) = fixture_entry(
            name,
            1,
            1,
            ResponseCode::NoError,
            reply,
            Some(60),
            30,
            now_ktime_ns(),
        );
        cache.insert(&key, &value).expect("insert edge entry");

        let query_id = 0x9000 + index as u16;
        let query = query_for(name, query_id);
        socket
            .send_to(&query, ("127.0.0.1", port))
            .expect("send query");
        let answered = recv_datagram(&socket).expect("edge-length reply not answered in time");

        // The replay keeps the query's id and question bytes; everything
        // else comes from the cached reply. RD/CD are covered by their
        // dedicated cases. A reply shorter than the question only carries
        // the question's leading bytes.
        let mut expected = reply.clone();
        expected[..2].copy_from_slice(&query_id.to_be_bytes());
        expected[2] = (expected[2] & !0x01) | (query[2] & 0x01);
        let question_end = query.len().min(reply.len());
        expected[12..question_end].copy_from_slice(&query[12..question_end]);
        assert_eq!(
            answered,
            expected,
            "{name} ({} reply bytes) came back wrong",
            reply.len()
        );
    }

    let expected_hits = cases.len() as u64;
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= expected_hits);
    assert_eq!(snapshot.hit, expected_hits, "hit counter: {snapshot:?}");

    // A cached reply shorter than the query's own question can only be
    // another name's entry under a hash collision. Replaying it would leave
    // QDCOUNT=1 above a truncated question, so the kernel must pass the
    // query and leave the hit counter alone.
    let short_name = Name::from_str("short.example.").expect("name");
    let (key, value) = fixture_entry(
        &short_name,
        1,
        1,
        ResponseCode::NoError,
        &synthetic_reply(17),
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert short entry");
    socket
        .send_to(&query_for(&short_name, 0x9FFF), ("127.0.0.1", port))
        .expect("send short-reply query");
    assert!(
        recv_datagram(&socket).is_none(),
        "a cached reply shorter than the question must not be replayed"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit > expected_hits);
    assert_eq!(
        snapshot.hit, expected_hits,
        "short reply counted a hit: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn fragmented_query_passes() {
    let port: u16 = 5544;
    let pin = pin_path("frag", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    // Hold a cacheable answer for the payload's question, so a program
    // that parses past the fragment check would answer (and count a hit)
    // instead of passing.
    let name = "fragmented.example.";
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
    let src_port = socket.local_addr().expect("sender addr").port();
    let payload = query_bytes(name);

    // A first fragment (MF set, offset 0) and a non-first fragment
    // (offset 8 bytes). Distinct IP ids keep the kernel's reassembly
    // queues separate so the frames can never complete a datagram.
    for (ip_id, frag_off) in [(0x0F01u16, 0x2000u16), (0x0F02, 0x0001)] {
        let frame = fragmented_udp_frame(src_port, port, ip_id, frag_off, &payload);
        send_frame_on_lo(&frame, libc::ETH_P_IP as u16);
        assert!(
            recv_datagram(&socket).is_none(),
            "fragment field {frag_off:#06x} must not be answered with XDP_TX"
        );
    }

    // Positive control: DF alone (no MF, offset 0) is a complete,
    // unfragmented datagram and must still be answered. The fragment
    // mask is 0x3FFF (MF + offset); an over-broad 0x7FFF would also
    // catch DF and pass this frame, leaving the hit counter at zero.
    // Loopback never delivers the XDP_TX reply to an injected query back
    // to a UDP socket, so tap the wire for it instead of `recv_datagram`:
    // the reply is a response (QR=1), the injected query a query (QR=0).
    let sniffer = open_lo_sniffer();
    let frame = fragmented_udp_frame(src_port, port, 0x0F03, 0x4000, &payload);
    send_frame_on_lo(&frame, libc::ETH_P_IP as u16);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let reply = loop {
        if tokio::time::Instant::now() >= deadline {
            break None;
        }
        let Some(tapped) = recv_tapped_frame(sniffer) else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        // Other loopback DNS traffic can also carry QR=1.
        if let Some(dns) = tapped_dns_payload(&tapped, port, src_port)
            && dns.len() >= 12
            && dns[2] & 0x80 != 0
        {
            break Some(dns.to_vec());
        }
    };
    // Safety: `sniffer` is a valid open fd returned by `open_lo_sniffer`.
    unsafe { libc::close(sniffer) };
    let reply = reply.expect("DF-set query must produce an XDP_TX reply on the wire");
    // The query and the cached reply share the helpers' txid and canonical
    // question case, so the replayed answer equals the cached bytes.
    assert_eq!(reply, cached, "DF-set query must get the cached reply");

    // The receive timeouts above give the kernel ample time to run XDP
    // and update the per-CPU counters: the two fragments leave every
    // counter untouched, and only the DF-set query counts one hit.
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "hit counter: {snapshot:?}");
    assert_eq!(
        snapshot.negative_hit + snapshot.miss + snapshot.expired + snapshot.drop,
        0,
        "fragments must pass without touching the other cache counters: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// Differential check between the kernel parser/verdict and the host model
/// (`doggy_dns_xdp_abi::admission`) over the boundary corpus: both must
/// admit the same packets with the same key (hits), or bypass the same
/// malformed/unsupported packets. Userspace and the host model are diffed
/// by `admission_diff_test.rs`; together the two cover wire -> key parity.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_admission_matches_the_host_model() {
    let port: u16 = 5596;
    let pin = pin_path("admission-diff", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "admit.example.";
    let plain_reply = positive_response(
        &Name::from_str(name).expect("name"),
        Ipv4Addr::new(192, 0, 2, 50),
    );
    let edns_reply = response_bytes_with_opt(name, 1232);
    let now = now_ktime_ns();
    let name_parsed = Name::from_str(name).expect("name");
    let (plain_key, plain_value) = fixture_entry(
        &name_parsed,
        1,
        1,
        ResponseCode::NoError,
        &plain_reply,
        Some(60),
        30,
        now,
    );
    let (edns_key, edns_value) = fixture_entry_shaped(
        &name_parsed,
        1,
        1,
        CACHE_SHAPE_EDNS,
        ResponseCode::NoError,
        &edns_reply,
        Some(60),
        30,
        now,
    );
    cache
        .insert(&plain_key, &plain_value)
        .expect("insert plain");
    cache.insert(&edns_key, &edns_value).expect("insert edns");

    let make_query = |qtype: RecordType, qclass: DNSClass, id: u16| -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("name"));
        query.set_query_type(qtype);
        query.set_query_class(qclass);
        message.add_query(query);
        message.to_vec().expect("serialize query")
    };

    let plain_query = query_bytes(name);
    let mut malformed_label = plain_query.clone();
    malformed_label[12] = 0x0f; // first label claims 15 bytes
    let mut pointer = plain_query.clone();
    pointer[12] = 0xC0;
    pointer[13] = 0x0C;
    let mut ancount = plain_query.clone();
    ancount[6..8].copy_from_slice(&1u16.to_be_bytes());
    let mut nscount = plain_query.clone();
    nscount[8..10].copy_from_slice(&1u16.to_be_bytes());
    let mut arcount = plain_query.clone();
    arcount[10..12].copy_from_slice(&2u16.to_be_bytes());
    let mut qr = plain_query.clone();
    qr[2] |= 0x80;
    let mut notify = plain_query.clone();
    notify[2] = (notify[2] & 0x87) | (2 << 3);
    let mut qd_zero = plain_query.clone();
    qd_zero[4..6].copy_from_slice(&0u16.to_be_bytes());
    let mut qd_two = plain_query.clone();
    qd_two[4..6].copy_from_slice(&2u16.to_be_bytes());
    let mut do_query = Message::new(0x1005, MessageType::Query, OpCode::Query);
    let mut do_q = Query::new();
    do_q.set_name(name_parsed.clone());
    do_q.set_query_type(RecordType::A);
    do_query.add_query(do_q);
    let mut do_edns = Edns::new();
    do_edns.set_max_payload(1232);
    do_edns.set_dnssec_ok(true);
    do_query.set_edns(do_edns);
    let do_query = do_query.to_vec().expect("serialize DO query");
    let mut option_query = Message::new(0x1006, MessageType::Query, OpCode::Query);
    let mut option_q = Query::new();
    option_q.set_name(name_parsed.clone());
    option_q.set_query_type(RecordType::A);
    option_query.add_query(option_q);
    let mut option_edns = Edns::new();
    option_edns.set_max_payload(1232);
    option_edns
        .options_mut()
        .insert(EdnsOption::Unknown(65001, vec![1, 2, 3]));
    option_query.set_edns(option_edns);
    let option_query = option_query.to_vec().expect("serialize option query");
    let mut malformed_opt = query_bytes_with_edns(name, 0x1007);
    let opt_len = malformed_opt.len();
    malformed_opt[opt_len - 2] = 0;
    malformed_opt[opt_len - 1] = 6;
    malformed_opt.extend_from_slice(&[0xfd, 0xe9, 0, 0, 0, 0]);
    let mut trailing = plain_query.clone();
    trailing.push(0);
    let mut edns_trailing = query_bytes_with_edns(name, 0x1008);
    edns_trailing.push(0);

    let mut cases: Vec<(String, Vec<u8>)> = vec![
        ("plain hit", plain_query.clone()),
        ("clean edns hit", query_bytes_with_edns(name, 0x1001)),
        (
            "widened edns hit",
            query_bytes_with_edns_payload(name, 0x1002, 1400),
        ),
        ("trailing plain hit", trailing),
        ("trailing edns hit", edns_trailing),
        (
            "aaaa miss",
            make_query(RecordType::AAAA, DNSClass::IN, 0x1003),
        ),
        (
            "ch class bypass",
            make_query(RecordType::A, DNSClass::CH, 0x1004),
        ),
        (
            "ixfr bypass",
            make_query(RecordType::IXFR, DNSClass::IN, 0x1009),
        ),
        (
            "axfr bypass",
            make_query(RecordType::AXFR, DNSClass::IN, 0x100a),
        ),
        ("do=1 bypass", do_query),
        ("edns option bypass", option_query),
        ("malformed opt bypass", malformed_opt),
        ("malformed label bypass", malformed_label),
        ("compression pointer bypass", pointer),
        ("ancount bypass", ancount),
        ("nscount bypass", nscount),
        ("arcount 2 bypass", arcount),
        ("qr=1 bypass", qr),
        ("notify opcode bypass", notify),
        ("qdcount=0 bypass", qd_zero),
        ("qdcount=2 bypass", qd_two),
        ("truncated bypass", plain_query[..10].to_vec()),
    ]
    .into_iter()
    .map(|(label, wire)| (label.to_string(), wire))
    .collect();

    // Seeded wire mutations over both shapes catch parser drift the
    // hand-picked boundary cases miss: truncation, header flag/count
    // edits, question type/class changes and OPT field changes.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    for index in 0..96u16 {
        seed = seed
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814Fu64);
        let mut wire = if index % 2 == 0 {
            plain_query.clone()
        } else {
            query_bytes_with_edns(name, 0x3000 + index)
        };
        match (seed >> 33) % 8 {
            0 => {
                let keep = usize::try_from((seed >> 17) % (wire.len() as u64)).unwrap_or(0);
                wire.truncate(keep);
            }
            1 => wire.push((seed & 0xFF) as u8),
            2 => wire[2] ^= 1 << (seed % 8),
            3 => wire[10..12].copy_from_slice(&((seed % 4) as u16).to_be_bytes()),
            4 => {
                let len = wire.len();
                let pos = 12
                    + (usize::try_from((seed >> 8) % 5).unwrap_or(0)
                        % len.saturating_sub(12).max(1));
                if pos < len {
                    wire[pos] = wire[pos].wrapping_add(1);
                }
            }
            5 => {
                // Same QNAME in both shapes, so the plain question's
                // QTYPE/QCLASS offsets also address the EDNS question.
                let qtype_at = plain_query.len() - 8;
                if qtype_at + 4 <= wire.len() {
                    match seed % 3 {
                        0 => wire[qtype_at..qtype_at + 2].copy_from_slice(&[0, 28]),
                        1 => wire[qtype_at + 2..qtype_at + 4].copy_from_slice(&[0, 3]),
                        _ => wire[qtype_at..qtype_at + 2].copy_from_slice(&[0, 251]),
                    }
                }
            }
            6 => {
                let len = wire.len();
                if len >= 4 {
                    wire[len - 2] = (seed % 3) as u8;
                }
            }
            _ => {
                let len = wire.len();
                if len >= 2 {
                    wire[len - 1] = (seed & 0x7F) as u8;
                }
            }
        }
        cases.push((format!("corpus-{index}"), wire));
    }

    // The shared mutation generator, exercised three ways (kernel/model/
    // userspace) over the same stored plain and EDNS keys.
    let mut common_rng = crate::common::Rng(0x0DDB_1A5E_5BAD_5EED);
    for index in 0..64u16 {
        let base = if index % 2 == 0 {
            plain_query.clone()
        } else {
            query_bytes_with_edns(name, 0x2000 + index)
        };
        cases.push((
            format!("shared-fuzz-{index}"),
            crate::common::mutate(&mut common_rng, &base),
        ));
    }

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let mut expected_hits = 0u64;
    let mut expected_misses = 0u64;
    for (label, wire) in &cases {
        use doggy_dns_xdp_abi::admission::cache_key;

        let admission = crate::common::check(label, wire, 0);
        let expected_hit = admission.is_some_and(|admission| {
            let key = cache_key(&admission, 0);
            let fits_stored_reply = key == plain_key
                || (key == edns_key && usize::from(admission.client_payload) >= edns_reply.len());
            if fits_stored_reply {
                expected_hits += 1;
                true
            } else if key == plain_key || key == edns_key {
                // Admission matches a stored shape, but the client's EDNS
                // payload cannot hold the reply, so the kernel passes it up.
                false
            } else {
                expected_misses += 1;
                false
            }
        });

        socket
            .send_to(wire, ("127.0.0.1", port))
            .unwrap_or_else(|error| panic!("{label}: send failed: {error}"));
        if expected_hit {
            let reply = recv_datagram_with_timeout(&socket, Duration::from_millis(500))
                .unwrap_or_else(|| panic!("{label}: expected a kernel cache hit"));
            assert_eq!(
                &reply[..2],
                &wire[..2],
                "{label}: a hit keeps the live transaction id"
            );
        } else {
            assert!(
                recv_datagram_with_timeout(&socket, Duration::from_millis(100)).is_none(),
                "{label}: expected the kernel to pass the packet to userspace"
            );
        }
    }

    let snapshot = wait_for_stats(&stats, |snapshot| {
        snapshot.hit >= expected_hits && snapshot.miss >= expected_misses
    });
    assert_eq!(snapshot.hit, expected_hits, "{snapshot:?}");
    assert_eq!(snapshot.miss, expected_misses, "{snapshot:?}");
    assert_eq!(snapshot.expired, 0, "{snapshot:?}");
    assert_eq!(snapshot.acl_refused, 0, "{snapshot:?}");
    assert_eq!(snapshot.acl_dropped, 0, "{snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
