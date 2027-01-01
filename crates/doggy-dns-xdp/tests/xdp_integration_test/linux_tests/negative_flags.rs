use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_negative_replays_soa() {
    negative_replay_case(5532, "nx", true, false);
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_resolver_negative_replays_soa() {
    negative_replay_case(5545, "nxr", false, true);
}

/// A NODATA is a NoError reply cached as a negative entry; a kernel hit
/// has to replay the NoError+SOA payload and count as `negative_hit`.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_hit_nodata_replays_soa() {
    let port: u16 = 5548;
    let pin = pin_path("nodata-hit", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();
    let name = Name::from_str("nodata.example.").expect("name");
    let cached = negative_response_with_soa(&name, ResponseCode::NoError, true, false);
    let (key, value) = build_cache_entry(
        &name,
        1,
        1,
        0,
        0,
        true,
        0,
        &cached,
        None,
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert NODATA entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query_id: u16 = 0x7777;
    let mut query = query_for(&name, query_id);
    query[2] |= 0x01; // RD
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query");

    let reply = recv_datagram(&socket).expect("NODATA reply not answered in time");
    let mut expected = cached.clone();
    expected[0..2].copy_from_slice(&query_id.to_be_bytes());
    expected[2] |= 0x01;
    assert_eq!(reply, expected, "a NODATA hit must replay the stored SOA");

    let message = Message::from_vec(&reply).expect("reply parses");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert!(message.metadata.authoritative);
    assert!(!message.metadata.recursion_available);
    assert!(message.metadata.recursion_desired);
    assert_eq!(message.authorities.len(), 1);
    assert_eq!(message.authorities[0].record_type(), RecordType::SOA);

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.negative_hit >= 1);
    assert!(
        snapshot.negative_hit >= 1,
        "a NODATA hit must count as negative_hit: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn positive_hit_echoes_live_rd() {
    let port: u16 = 5544;
    let pin = pin_path("rd", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("rd.example.").expect("name");
    let mut cached = Message::new(CACHED_ID, MessageType::Response, OpCode::Query);
    cached.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(RecordType::A);
    cached.add_query(query);
    cached.add_answer(Record::from_rdata(
        name.clone(),
        60,
        RData::A(A(Ipv4Addr::new(203, 0, 113, 9))),
    ));
    let cached = cached.to_vec().expect("serialize response");
    assert_eq!(cached[2] & 0x01, 1, "the cached reply must carry RD");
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
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query_id: u16 = 0x7777;
    let query = query_for(&name, query_id);
    assert_eq!(query[2] & 0x01, 0, "the live query must not ask for RD");
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query");

    // RD is not part of the cache key, so a hit must echo the live query's
    // RD rather than the bit the cached reply was built with.
    let reply = recv_datagram(&socket).expect("positive reply not answered in time");
    assert_eq!(reply[0..2], query_id.to_be_bytes());
    assert_eq!(
        reply[2] & 0x01,
        0,
        "the replay must echo the live query's RD"
    );
    let message = Message::from_vec(&reply).expect("reply parses");
    assert_eq!(message.metadata.response_code, ResponseCode::NoError);
    assert_eq!(message.answers.len(), 1);
    assert_eq!(message.answers[0].record_type(), RecordType::A);

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn positive_hit_echoes_live_cd() {
    positive_cd_case(5546, "cd0", false, true);
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn positive_hit_clears_cached_cd() {
    positive_cd_case(5547, "cd1", true, false);
}

/// A hit keeps the live query's 0x20 case even though the cached bytes
/// were emitted in canonical lowercase.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn positive_hit_preserves_query_case() {
    let port: u16 = 5543;
    let pin = pin_path("case", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    // The cache writer's question uses one case of the name. hickory
    // emits names in canonical (lowercase) form, so the exact 0x20 case
    // is stamped onto the question's QNAME wire bytes after serialising;
    // the key hashes lowercased bytes and is unaffected.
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

    // ...and the querying client (DNS 0x20) uses another case of the same
    // name. The key hashes lowercased wire bytes, so this is a cache hit.
    let query_id: u16 = 0x5A5A;
    let mut query = query_for(&writer_name, query_id);
    let query_case = b"\x04tEsT\x07eXaMpLe\x00";
    query[12..12 + query_case.len()].copy_from_slice(query_case);
    // The query carries only a question section, so everything after the
    // header is the question, and hash equality means the cached reply's
    // question has exactly the same wire length.
    let question_len = query.len() - 12;
    assert_ne!(
        &cached[12..12 + question_len],
        &query[12..],
        "test setup: the two cases must actually differ"
    );

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query");
    let reply = recv_datagram(&socket).expect("cached reply not answered in time");

    assert_eq!(
        &reply[..2],
        &query_id.to_be_bytes(),
        "transaction id must be the query's"
    );
    assert_eq!(
        &reply[12..12 + question_len],
        &query[12..],
        "question must echo the query's own case: got {:?}, want {:?}",
        String::from_utf8_lossy(&reply[12..12 + question_len]),
        String::from_utf8_lossy(&query[12..])
    );
    let mut expected = cached;
    expected[..2].copy_from_slice(&query_id.to_be_bytes());
    expected[12..12 + question_len].copy_from_slice(&query[12..]);
    assert_eq!(
        reply, expected,
        "header words and answer records must still match the cached reply"
    );

    // Exactly one query was sent on this test's private stats map.
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "hit counter: {snapshot:?}");

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
