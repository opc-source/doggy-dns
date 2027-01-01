use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_stale_ipv6_entry_elects_one_leader_then_serves_stale() {
    let port: u16 = 5560;
    let pin = pin_path("stale-leader6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let config = XdpConfig {
        refresh_lease_secs: 30,
        ..config_for(&pin)
    };
    let mut attach = attach_lo(&config, port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "stale6.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(1),
        30,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    cache.insert(&key, &value).expect("insert expired entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    socket
        .send_to(&query_bytes(name), ("::1", port))
        .expect("send leader query");
    assert!(
        recv_datagram_with_timeout(&socket, Duration::from_millis(300)).is_none(),
        "the IPv6 refresh leader must pass to userspace"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.expired >= 1);
    assert!(snapshot.expired >= 1, "IPv6 leader counter: {snapshot:?}");

    let stored = cache.get(&key).expect("read entry").expect("entry");
    assert!(
        stored.refresh_until_secs > 0,
        "the leader must set a lease: {stored:?}"
    );

    socket
        .send_to(&query_bytes(name), ("::1", port))
        .expect("send stale query");
    assert_eq!(
        recv_datagram(&socket).expect("a query inside the lease must replay"),
        cached,
        "the stale IPv6 replay must keep the cached bytes"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.stale_hit >= 1);
    assert!(
        snapshot.hit >= 1,
        "hit must count the stale replay: {snapshot:?}"
    );
    assert!(
        snapshot.stale_hit >= 1,
        "stale_hit must count the replay: {snapshot:?}"
    );

    let now_secs = (now_ktime_ns() / 1_000_000_000) as u32;
    value.refresh_until_secs = now_secs.saturating_sub(1);
    cache.insert(&key, &value).expect("rewrite lease");
    socket
        .send_to(&query_bytes(name), ("::1", port))
        .expect("send next leader query");
    assert!(
        recv_datagram_with_timeout(&socket, Duration::from_millis(300)).is_none(),
        "an expired lease must elect a new IPv6 leader"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.expired >= 2);
    assert!(
        snapshot.expired >= 2,
        "the expired IPv6 lease must count a second leader: {snapshot:?}"
    );
    let stored = cache.get(&key).expect("read entry").expect("entry");
    assert!(
        stored.refresh_until_secs > now_secs,
        "the second IPv6 leader must move the lease forward: {stored:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_stale_ipv6_entry_with_future_lease_is_replayed() {
    let port: u16 = 5552;
    let pin = pin_path("stale6", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "stale6.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(1),
        30,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    value.refresh_until_secs = (now_ktime_ns() / 1_000_000_000) as u32 + 60;
    cache.insert(&key, &value).expect("insert expired entry");

    let socket = UdpSocket::bind("[::1]:0").expect("bind sender");
    socket
        .send_to(
            &query_for(&Name::from_str(name).expect("name"), CACHED_ID),
            ("::1", port),
        )
        .expect("send query");
    let reply =
        recv_datagram(&socket).expect("an expired IPv6 entry inside its lease must be replayed");
    assert_eq!(
        reply, cached,
        "the stale IPv6 replay must keep the cached bytes"
    );

    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.stale_hit >= 1);
    assert!(
        snapshot.hit >= 1,
        "hit must still count stale replays: {snapshot:?}"
    );
    assert!(
        snapshot.stale_hit >= 1,
        "stale_hit must count the replay: {snapshot:?}"
    );
    assert_eq!(
        snapshot.expired, 0,
        "a valid lease must not elect a leader: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_cache_ttl_expiry() {
    let port: u16 = 5536;
    let pin = pin_path("expired", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    // The historical behaviour: with stale refresh off, an expired entry
    // is passed to userspace instead of being replayed.
    let config = XdpConfig {
        refresh_mode: XdpRefreshMode::Off,
        ..config_for(&pin)
    };
    let mut attach = attach_lo(&config, port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "expired.example.";
    let (key, value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(1),
        1,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    cache.insert(&key, &value).expect("insert expired entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send query");

    // An expired entry is passed to userspace, and nothing listens on this
    // port in the test, so the query must go unanswered rather than being
    // served stale.
    assert!(
        recv_datagram(&socket).is_none(),
        "expired entry must not be answered from the cache"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.expired >= 1);
    assert!(snapshot.expired >= 1, "expired counter: {snapshot:?}");
    let stored = cache.get(&key).expect("read entry").expect("entry");
    assert_eq!(
        stored.refresh_until_secs, 0,
        "off mode must not elect a refresh leader: {stored:?}"
    );
    assert_eq!(
        snapshot.stale_hit, 0,
        "off mode must never count a stale hit: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_stale_entry_elects_one_leader_then_serves_stale() {
    let port: u16 = 5549;
    let pin = pin_path("stale-refresh", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    // Longer than the test's own waits; the 2 s production default is covered
    // by the config tests.
    let config = XdpConfig {
        refresh_lease_secs: 30,
        ..config_for(&pin)
    };
    let mut attach = attach_lo(&config, port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "stale.example.";
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(1),
        30,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    cache.insert(&key, &value).expect("insert expired entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send leader query");

    // Nothing listens on the port: the elected leader is passed to
    // userspace, so this query goes unanswered rather than being replayed.
    assert!(
        recv_datagram_with_timeout(&socket, Duration::from_millis(300)).is_none(),
        "the refresh leader must pass to userspace"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.expired >= 1);
    assert!(snapshot.expired >= 1, "leader counter: {snapshot:?}");

    // The leader moved the lease forward; a query inside it replays the
    // stale entry instead of passing.
    let stored = cache.get(&key).expect("read entry").expect("entry");
    assert!(
        stored.refresh_until_secs > 0,
        "the leader must set a lease: {stored:?}"
    );
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send stale query");
    assert!(
        recv_datagram(&socket).is_some(),
        "a query inside the lease must replay the stale entry"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.stale_hit >= 1);
    assert!(
        snapshot.hit >= 1,
        "hit must still count stale replays: {snapshot:?}"
    );
    assert!(
        snapshot.stale_hit >= 1,
        "stale_hit must count the replay: {snapshot:?}"
    );

    // Expiring the lease elects the next leader without waiting 2 s.
    let now_secs = (now_ktime_ns() / 1_000_000_000) as u32;
    value.refresh_until_secs = now_secs.saturating_sub(1);
    cache.insert(&key, &value).expect("rewrite lease");
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send next leader query");
    assert!(
        recv_datagram_with_timeout(&socket, Duration::from_millis(300)).is_none(),
        "an expired lease must elect a new leader"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.expired >= 2);
    assert!(
        snapshot.expired >= 2,
        "the expired lease must count a second leader: {snapshot:?}"
    );
    let stored = cache.get(&key).expect("read entry").expect("entry");
    assert!(
        stored.refresh_until_secs > now_secs,
        "the second leader must move the lease forward: {stored:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_stale_entry_with_future_lease_is_replayed() {
    let port: u16 = 5550;
    let pin = pin_path("stale-lease", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "lease.example.";
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NoError,
        &response_bytes(name, ResponseCode::NoError),
        Some(1),
        30,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    value.refresh_until_secs = (now_ktime_ns() / 1_000_000_000) as u32 + 60;
    cache.insert(&key, &value).expect("insert expired entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send query");
    assert!(
        recv_datagram(&socket).is_some(),
        "an expired entry inside its lease must be replayed"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.stale_hit >= 1);
    assert!(
        snapshot.hit >= 1,
        "hit must still count stale replays: {snapshot:?}"
    );
    assert!(
        snapshot.stale_hit >= 1,
        "stale_hit must count the replay: {snapshot:?}"
    );
    assert_eq!(
        snapshot.expired, 0,
        "a valid lease must not elect a leader: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_stale_negative_replays_and_counts_stale_hit() {
    let port: u16 = 5551;
    let pin = pin_path("stale-negative", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();
    let stats = attach.manager.take_stats();

    let name = "stale-nx.example.";
    let (key, mut value) = fixture_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        ResponseCode::NXDomain,
        &nxdomain_response_with_soa(&Name::from_str(name).expect("name"), true, false),
        None,
        1,
        now_ktime_ns().saturating_sub(2_000_000_000),
    );
    value.refresh_until_secs = (now_ktime_ns() / 1_000_000_000) as u32 + 60;
    cache.insert(&key, &value).expect("insert expired negative");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    socket
        .send_to(&query_bytes(name), ("127.0.0.1", port))
        .expect("send query");
    assert!(
        recv_datagram(&socket).is_some(),
        "an expired negative inside its lease must be replayed"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.stale_hit >= 1);
    assert!(
        snapshot.negative_hit >= 1,
        "negative_hit must still count the stale negative: {snapshot:?}"
    );
    assert!(
        snapshot.stale_hit >= 1,
        "stale_hit must count the stale negative: {snapshot:?}"
    );

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
