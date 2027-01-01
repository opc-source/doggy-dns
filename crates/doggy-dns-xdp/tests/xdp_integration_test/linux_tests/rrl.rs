use super::*;

#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_limits_cache_hits() {
    let port: u16 = 5548;
    let pin = pin_path("rrl", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    use aya::maps::{Map, MapData, PerCpuHashMap, loaded_maps};
    use doggy_dns_xdp::types::{RRL_ROW_LEN, RrlKey};

    // Only inspect the map created by this attachment.
    let bucket_ids = || {
        loaded_maps().filter_map(|info| {
            let info = info.ok()?;
            (info.name_as_str() == Some("RRL_BUCKETS")).then(|| info.id())
        })
    };
    let existing: Vec<_> = bucket_ids().collect();
    let mut attach = attach_lo(&config_for(&pin), port);
    let id = bucket_ids()
        .find(|id| !existing.contains(id))
        .expect("new RRL_BUCKETS");
    let data = MapData::from_id(id).expect("open RRL_BUCKETS");
    // Opaque eBPF Prefix value. Only the keys matter here.
    let buckets = PerCpuHashMap::<_, RrlKey, [u8; RRL_ROW_LEN]>::try_from(Map::PerCpuHashMap(data))
        .expect("open per-CPU prefix table");
    let stats = attach.manager.take_stats();
    let mut rrl = attach.manager.take_rrl();
    let compiled = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 15,
        slip: 2,
        ..RrlConfig::default()
    }
    .compile()
    .expect("rrl config compiles");

    let mut cache = attach.manager.take_cache();
    let name = "rrl.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = build_cache_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &cached,
        Some(60),
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let qname = Name::from_str(name).expect("name");
    let unlimited = RrlConfig {
        enabled: true,
        positive_per_second: 0,
        ..RrlConfig::default()
    };
    rrl.apply(&unlimited.compile().expect("valid policy"))
        .expect("apply unlimited policy");
    socket
        .send_to(&query_for(&qname, 42), ("127.0.0.1", port))
        .expect("send unlimited query");
    assert_eq!(wait_for_stats(&stats, |s| s.hit > 0).hit, 1);
    assert!(
        buckets.keys().next().is_none(),
        "unlimited hit allocated a prefix"
    );

    rrl.apply(&compiled).expect("apply kernel rrl");
    for id in 0..1024u16 {
        socket
            .send_to(&query_for(&qname, id), ("127.0.0.1", port))
            .expect("send query");
    }

    let mut replies = Vec::new();
    while let Some(reply) = recv_datagram_with_timeout(&socket, Duration::from_millis(100)) {
        replies.push(reply);
    }
    let snapshot = wait_for_stats(&stats, |snapshot| {
        snapshot.rrl_dropped + snapshot.rrl_truncated > 0
    });
    assert!(
        replies.len() < 1024,
        "kernel RRL must suppress some of the 1024 hits, got {} replies",
        replies.len()
    );
    assert!(
        snapshot.rrl_dropped > 0,
        "kernel RRL must drop some hits: {snapshot:?}"
    );
    assert!(
        snapshot.rrl_truncated > 0,
        "kernel RRL must truncate some hits: {snapshot:?}"
    );
    assert_eq!(snapshot.rrl_logged, 0, "log_only is off: {snapshot:?}");
    // A slipped reply is a kernel-built empty `TC=1` answer: the query's
    // question stays, every record section is cleared and the cached
    // RCODE (NoError here) survives.
    let question_only = query_for(&qname, 0);
    let mut truncated = 0usize;
    for reply in &replies {
        if reply.len() < 12 {
            continue;
        }
        let flags = u16::from_be_bytes([reply[2], reply[3]]);
        if flags & 0x0200 == 0 {
            continue;
        }
        truncated += 1;
        assert_ne!(flags & 0x8000, 0, "TC=1 reply is a response: {flags:#06x}");
        assert_eq!(
            flags & 0x000F,
            0,
            "slip keeps the cached NoError RCODE: {flags:#06x}"
        );
        assert_eq!(
            reply.len(),
            question_only.len(),
            "a plain TC=1 reply is header plus the live question"
        );
        assert_eq!(
            &reply[12..],
            &question_only[12..],
            "the TC=1 reply keeps the query's question"
        );
        assert_eq!(
            u16::from_be_bytes([reply[4], reply[5]]),
            1,
            "QDCOUNT stays 1"
        );
        assert_eq!(
            u16::from_be_bytes([reply[6], reply[7]]),
            0,
            "ANCOUNT cleared"
        );
        assert_eq!(
            u16::from_be_bytes([reply[8], reply[9]]),
            0,
            "NSCOUNT cleared"
        );
        assert_eq!(
            u16::from_be_bytes([reply[10], reply[11]]),
            0,
            "ARCOUNT cleared for a plain entry"
        );
    }
    assert!(
        truncated > 0,
        "a slipped hit must arrive as a TC=1 reply, got {} replies without TC",
        replies.len()
    );
    buckets
        .keys()
        .next()
        .expect("limited hit allocated a prefix")
        .expect("read prefix");

    // Disable the positive bucket so only the aggregate limits can drop.
    // A fallback to userspace would produce no kernel drop counter.
    for (all_per_second, bytes_per_second) in [(1, 0), (0, 1)] {
        let policy = RrlConfig {
            enabled: true,
            positive_per_second: 0,
            window_secs: 1,
            all_per_second,
            bytes_per_second,
            slip: 1,
            ..RrlConfig::default()
        };
        rrl.apply(&policy.compile().expect("valid policy"))
            .expect("apply aggregate policy");
        let prior = wait_for_stats(&stats, |_| true);
        for id in 0..256 {
            socket
                .send_to(&query_for(&qname, id), ("127.0.0.1", port))
                .expect("send query");
        }
        let after = wait_for_stats(&stats, |s| s.rrl_dropped > prior.rrl_dropped);
        assert!(after.rrl_dropped > prior.rrl_dropped);
        assert_eq!(after.rrl_truncated, prior.rrl_truncated);
    }

    // Start on a fresh prefix. Each low budget fits exactly one reply
    // per second on the CPU sending the loopback traffic.
    let _cpu = OneCpu::pin();
    // Safety: sysconf has no preconditions for this selector.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
    assert!(cpus > 0);
    let cpus = cpus as u32;
    let sender = UdpSocket::bind("127.0.3.1:0").expect("bind fresh prefix");
    let probe = || {
        sender
            .send_to(&query_for(&qname, 42), ("127.0.0.1", port))
            .expect("probe");
        recv_datagram_with_timeout(&sender, Duration::from_millis(100)).is_some()
    };
    let mut policy = RrlConfig {
        enabled: true,
        positive_per_second: 0,
        all_per_second: cpus,
        window_secs: 4,
        ..Default::default()
    };
    let mut apply = |policy: &RrlConfig| {
        rrl.apply(&policy.compile().expect("valid policy"))
            .expect("update policy");
    };
    apply(&policy);
    for _ in 0..4 {
        assert!(probe());
    }
    policy.bytes_per_second = cpus * cached.len() as u32;
    apply(&policy);
    assert!(!probe(), "a byte change must preserve count debt");
    policy.window_secs = 1;
    apply(&policy);
    assert!(probe(), "the shorter window must discard old deadlines");
    policy.all_per_second = cpus * 10;
    apply(&policy);
    assert!(!probe(), "a count change must preserve byte debt");
    policy.bytes_per_second *= 10;
    apply(&policy);
    assert!(probe(), "a faster byte rate must take effect immediately");
    policy.all_per_second = cpus;
    apply(&policy);
    assert!(probe());
    apply(&policy);
    assert!(
        !probe(),
        "reapplying the same policy must retain the deadline"
    );
    policy.all_per_second *= 10;
    apply(&policy);
    assert!(probe(), "a faster count rate must take effect immediately");
    policy.all_per_second = cpus;
    apply(&policy);
    assert!(probe());
    policy.enabled = false;
    apply(&policy);
    policy.enabled = true;
    apply(&policy);
    assert!(
        buckets.keys().next().is_none(),
        "re-enabling must clear the bucket table"
    );
    assert!(
        probe(),
        "re-enabling without intervening hits must start fresh"
    );

    drop(cache);
    drop(rrl);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// A cache hit that falls back from kernel RRL (the bypass window while a
/// policy is installed) must pass the original query to userspace without
/// replaying the cached reply or allocating a kernel bucket.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_fallback_passes_the_query() {
    let port: u16 = 5574;
    let pin = pin_path("rrl-fallback", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    use aya::maps::{Array, Map, MapData, PerCpuHashMap, loaded_maps};
    use doggy_dns_xdp::types::{RRL_ROW_LEN, RrlKey};
    use doggy_dns_xdp_abi::{RRL_BYPASS, RrlRuntimeConfig};

    let map_ids = |name: &'static str| {
        loaded_maps().filter_map(move |info| {
            let info = info.ok()?;
            (info.name_as_str() == Some(name)).then(|| info.id())
        })
    };
    let existing_config: Vec<_> = map_ids("RRL_CONFIG").collect();
    let existing_buckets: Vec<_> = map_ids("RRL_BUCKETS").collect();
    let mut attach = attach_lo(&config_for(&pin), port);
    let config_id = map_ids("RRL_CONFIG")
        .find(|id| !existing_config.contains(id))
        .expect("new RRL_CONFIG");
    let bucket_id = map_ids("RRL_BUCKETS")
        .find(|id| !existing_buckets.contains(id))
        .expect("new RRL_BUCKETS");
    let mut config = Array::<_, RrlRuntimeConfig>::try_from(Map::Array(
        MapData::from_id(config_id).expect("open RRL_CONFIG"),
    ))
    .expect("open RRL_CONFIG array");
    let buckets = PerCpuHashMap::<_, RrlKey, [u8; RRL_ROW_LEN]>::try_from(Map::PerCpuHashMap(
        MapData::from_id(bucket_id).expect("open RRL_BUCKETS"),
    ))
    .expect("open per-CPU prefix table");
    let stats = attach.manager.take_stats();
    let mut cache = attach.manager.take_cache();

    let name = "rrl-fallback.example.";
    let qname = Name::from_str(name).expect("name");
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = fixture_entry(
        &qname,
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
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");

    // With RRL disabled the cache hit replays from the kernel.
    let first_id: u16 = 0x7141;
    sender
        .send_to(&query_for(&qname, first_id), ("127.0.0.1", port))
        .expect("send baseline query");
    let reply = recv_datagram(&sender).expect("cached reply not answered in time");
    let mut expected = cached;
    expected[..2].copy_from_slice(&first_id.to_be_bytes());
    assert_eq!(
        reply, expected,
        "the cache hit must replay before the RRL bypass"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(snapshot.hit, 1, "baseline hit counter: {snapshot:?}");
    assert!(
        buckets.keys().next().is_none(),
        "disabled RRL must not allocate a prefix"
    );

    // Put RRL in the bypass state used while `XdpRrl::apply` installs a
    // policy: the hit must fall back to userspace without charging.
    let installed = config.get(&0, 0).expect("read RRL_CONFIG");
    let mut bypass = installed;
    bypass.enabled = RRL_BYPASS;
    config.set(0, &bypass, 0).expect("set RRL bypass");

    let second_id: u16 = 0x7142;
    let query = query_for(&qname, second_id);
    let sender_port = sender.local_addr().expect("sender address").port();
    let sniffer = open_lo_sniffer();
    sender
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query during bypass");
    let forwarded =
        recv_datagram(&listener).expect("bypassed cache hit was not passed to userspace");
    let frame_len = 14 + 20 + 8 + query.len();
    let mut tapped_lengths = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    while tokio::time::Instant::now() < deadline {
        while let Some(frame) = recv_tapped_frame(sniffer) {
            if tapped_dns_payload(&frame, sender_port, port) == Some(query.as_slice()) {
                tapped_lengths.push(frame.len());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Safety: `sniffer` is a valid open fd returned by `open_lo_sniffer`.
    unsafe { libc::close(sniffer) };
    assert_eq!(
        forwarded, query,
        "RRL fallback must pass the untouched query with its original length"
    );
    assert!(
        !tapped_lengths.is_empty(),
        "the sniffer must see the query passed to userspace"
    );
    assert!(
        tapped_lengths.iter().all(|&len| len == frame_len),
        "RRL fallback must keep the frame at {frame_len} bytes, got {tapped_lengths:?}"
    );
    assert!(
        recv_datagram_with_timeout(&sender, Duration::from_millis(100)).is_none(),
        "RRL fallback must not replay the cached reply"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
    assert_eq!(
        snapshot.hit, 1,
        "RRL fallback must not count a replayed hit: {snapshot:?}"
    );
    assert_eq!(
        snapshot.rrl_dropped + snapshot.rrl_truncated + snapshot.rrl_logged,
        0,
        "RRL fallback must not charge or act on the hit: {snapshot:?}"
    );
    assert!(
        buckets.keys().next().is_none(),
        "RRL fallback must not allocate a prefix"
    );

    config.set(0, &installed, 0).expect("restore RRL_CONFIG");
    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// A low per-CPU rate must still refill under a stream of hits closer than
/// the old millisecond granularity. The old refill computed
/// `elapsed_ms * rate / 1000` and advanced `last_ns` by whole
/// milliseconds, so a sub-1/s per-CPU rate truncated to zero on every hit
/// and starved; the carried fractional token lets elapsed time earn the
/// next response.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_low_rate_refills_under_a_hit_stream() {
    let cpus = {
        // Safety: `sysconf` has no preconditions for `_SC_NPROCESSORS_CONF`.
        let configured = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_CONF) };
        if configured > 0 {
            configured as u64
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get() as u64)
                .unwrap_or(1)
                .max(1)
        }
    };
    // `rate` is split by CPU count, so `cpus - 1` responses/s gives just
    // under one per CPU; a single CPU cannot produce a sub-1/s per-CPU
    // rate because the configured rate is an integer.
    if cpus < 2 {
        eprintln!("skipping: a single CPU cannot configure a sub-1/s per-CPU rate");
        return;
    }
    let _cpu = OneCpu::pin();
    let rate = (cpus - 1) as u32;
    let rate_milli = (u64::from(rate) * 1000 / cpus).max(1);
    let token_ns = 1_000_000_000u64.saturating_mul(1000) / rate_milli;
    // Run comfortably past one token's earning time so the refill is
    // observed even if a few sends stall.
    let run_for = Duration::from_nanos(token_ns) + Duration::from_millis(800);

    let port: u16 = 5573;
    let pin = pin_path("rrl-low", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut rrl = attach.manager.take_rrl();
    let compiled = RrlConfig {
        enabled: true,
        positive_per_second: rate,
        window_secs: 1,
        slip: 0,
        ..RrlConfig::default()
    }
    .compile()
    .expect("rrl config compiles");
    rrl.apply(&compiled).expect("apply kernel rrl");

    let mut cache = attach.manager.take_cache();
    let name = "rrl-low.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = build_cache_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &cached,
        Some(60),
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query = query_for(&Name::from_str(name).expect("name"), CACHED_ID);
    let deadline = tokio::time::Instant::now() + run_for;
    while tokio::time::Instant::now() < deadline {
        for _ in 0..32 {
            socket
                .send_to(&query, ("127.0.0.1", port))
                .expect("send query");
        }
    }

    let mut replies = 0usize;
    while recv_datagram_with_timeout(&socket, Duration::from_millis(300)).is_some() {
        replies += 1;
    }
    assert!(
        replies >= 2,
        "the initial response and at least one refilled response must arrive, got {replies}"
    );
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.rrl_dropped > 0);
    assert!(
        snapshot.rrl_dropped > 0,
        "the hit stream must reach the rate limit: {snapshot:?}"
    );

    drop(cache);
    drop(rrl);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// An exempt CIDR narrower than the RRL prefix length must still exempt.
///
/// The kernel charges a hit against the prefix-masked client address, so
/// looking the exemption up after masking would miss every exempt entry
/// below the prefix length: a /32 host under the default /24 masks to a /24
/// network address that no /32 trie entry contains. Userspace tests the
/// exemption against the client's own address, and the kernel must agree.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_exempts_a_narrower_cidr_than_the_prefix() {
    let port: u16 = 5555;
    let pin = pin_path("rrl-exempt", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut rrl = attach.manager.take_rrl();
    let compiled = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 15,
        slip: 0,
        // The default /24: the exemption below is narrower than this.
        ipv4_prefix_len: 24,
        // A bare address, which is the common way to exempt one host.
        exempt_clients: vec!["127.0.0.1".to_string()],
        ..RrlConfig::default()
    }
    .compile()
    .expect("rrl config compiles");
    rrl.apply(&compiled).expect("apply kernel rrl");

    let mut cache = attach.manager.take_cache();
    let name = "rrl-exempt.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = build_cache_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &cached,
        Some(60),
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let qname = Name::from_str(name).expect("name");
    const QUERIES: u16 = 1024;
    for id in 0..QUERIES {
        socket
            .send_to(&query_for(&qname, id), ("127.0.0.1", port))
            .expect("send query");
    }

    let mut replies = 0usize;
    while recv_datagram_with_timeout(&socket, Duration::from_millis(100)).is_some() {
        replies += 1;
    }
    let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= u64::from(QUERIES));
    // The kernel counters are the authority. A burst of 1024 replies
    // overflows the sending socket's receive buffer (each datagram costs a
    // full skb of accounting), so the socket sees fewer than were sent.
    assert_eq!(
        snapshot.rrl_dropped + snapshot.rrl_truncated + snapshot.rrl_logged,
        0,
        "an exempt client must not be charged: {snapshot:?}"
    );
    assert_eq!(
        snapshot.hit,
        u64::from(QUERIES),
        "every exempt query must be answered from the cache: {snapshot:?}"
    );
    assert!(
        replies > 0,
        "the exempt client must still receive replies: {snapshot:?}"
    );

    drop(cache);
    drop(rrl);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// A prefix length that is not a whole number of bytes must mask the
/// partial byte, or two clients in one block get separate budgets.
///
/// `ipv4_prefix_len = 20` keeps two whole bytes and the top four bits of
/// the third, so 127.0.0.1 and 127.0.15.254 both mask to 127.0.0.0 while
/// 127.0.16.1 masks to 127.0.16.0. A byte-granular mask (a /24) would give
/// all three their own bucket and let the second one through.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_masks_a_partial_prefix_byte() {
    // Both clients must be charged on one CPU's bucket; see `OneCpu`.
    let _cpu = OneCpu::pin();
    let port: u16 = 5556;
    let pin = pin_path("rrl-partial", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut rrl = attach.manager.take_rrl();
    let compiled = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 15,
        slip: 0,
        ipv4_prefix_len: 20,
        ..RrlConfig::default()
    }
    .compile()
    .expect("rrl config compiles");
    rrl.apply(&compiled).expect("apply kernel rrl");

    let mut cache = attach.manager.take_cache();
    let name = "rrl-partial.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let (key, value) = build_cache_entry(
        &Name::from_str(name).expect("name"),
        1,
        1,
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &cached,
        Some(60),
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert positive entry");
    let qname = Name::from_str(name).expect("name");

    // Exhaust the 127.0.0.0/20 bucket from one address inside it, then let
    // the burst settle so the counters below only move for the next client.
    let first = UdpSocket::bind("127.0.0.1:0").expect("bind first sender");
    for id in 0..256u16 {
        first
            .send_to(&query_for(&qname, id), ("127.0.0.1", port))
            .expect("send query");
    }
    while recv_datagram_with_timeout(&first, Duration::from_millis(200)).is_some() {}
    let drained = wait_for_stats(&stats, |snapshot| snapshot.rrl_dropped > 0);
    assert!(
        drained.rrl_dropped > 0,
        "the first client must exhaust its bucket: {drained:?}"
    );

    // Same /20, different /24: it shares the exhausted bucket and is dropped.
    let before = stats.snapshot().expect("read stats");
    let second = UdpSocket::bind("127.0.15.254:0").expect("bind second sender");
    second
        .send_to(&query_for(&qname, 0x9001), ("127.0.0.1", port))
        .expect("send query");
    let reply = recv_datagram_with_timeout(&second, Duration::from_millis(500));
    let shared = wait_for_stats(&stats, |snapshot| snapshot.rrl_dropped > before.rrl_dropped);
    assert!(
        shared.rrl_dropped > before.rrl_dropped,
        "127.0.15.254 is inside 127.0.0.0/20 and must share the exhausted bucket: {shared:?}"
    );
    assert!(
        reply.is_none(),
        "a dropped hit must not be answered: {reply:?}"
    );

    // A different /20 gets its own bucket, so it is still answered.
    let before = stats.snapshot().expect("read stats");
    let third = UdpSocket::bind("127.0.16.1:0").expect("bind third sender");
    third
        .send_to(&query_for(&qname, 0x9002), ("127.0.0.1", port))
        .expect("send query");
    let separate = wait_for_stats(&stats, |snapshot| snapshot.hit > before.hit);
    assert!(
        separate.hit > before.hit,
        "127.0.16.1 is outside 127.0.0.0/20 and must get its own bucket: {separate:?}"
    );
    assert_eq!(
        separate.rrl_dropped, before.rrl_dropped,
        "and must not be charged: {separate:?}"
    );
    assert!(
        recv_datagram_with_timeout(&third, Duration::from_millis(500)).is_some(),
        "the third client must receive its reply"
    );

    drop(cache);
    drop(rrl);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

// An Ethernet frame with an IPv4-mapped IPv6 source; a normal socket
// cannot present one. Injection itself reuses `send_frame_on_lo`.

/// An IPv4-mapped IPv6 source must be charged as IPv4, so an IPv4
/// exemption still reaches it.
///
/// `Cidr::parse` rejects IPv4-mapped blocks, so the plain IPv4 form is the
/// only way an operator can exempt such a client. Charged as IPv6 it would
/// land in a `/56` bucket the userspace limiter never uses, and the IPv4
/// exemption trie could never match it.
#[test]
#[ignore] // Requires root, Linux, and XDP support on lo.
fn xdp_rrl_exempts_an_ipv4_mapped_ipv6_source() {
    let port: u16 = 5557;
    let pin = pin_path("rrl-mapped", port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let stats = attach.manager.take_stats();
    let mut rrl = attach.manager.take_rrl();
    let compiled = RrlConfig {
        enabled: true,
        positive_per_second: 1,
        nodata_per_second: 1,
        nxdomain_per_second: 1,
        referral_per_second: 1,
        window_secs: 15,
        slip: 0,
        ipv4_prefix_len: 24,
        ipv6_prefix_len: 56,
        exempt_clients: vec!["127.0.0.1".to_string()],
        ..RrlConfig::default()
    }
    .compile()
    .expect("rrl config compiles");
    rrl.apply(&compiled).expect("apply kernel rrl");

    let mut cache = attach.manager.take_cache();
    let name = "rrl-mapped.example.";
    let cached = response_bytes(name, ResponseCode::NoError);
    let qname = Name::from_str(name).expect("name");
    let (key, value) = build_cache_entry(
        &qname,
        1,
        1,
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &cached,
        Some(60),
        u64::MAX,
        30,
        now_ktime_ns(),
    )
    .expect("cache entry");
    cache.insert(&key, &value).expect("insert positive entry");

    // `::ffff:127.0.0.1` — the mapped form of the exempted IPv4 address.
    let src: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 127, 0, 0, 1];
    let dst: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

    const QUERIES: u16 = 256;
    for id in 0..QUERIES {
        send_frame_on_lo(
            &ipv6_frame(port, src, dst, &query_for(&qname, id)),
            libc::ETH_P_IPV6 as u16,
        );
    }

    let snapshot = wait_for_stats(&stats, |snapshot| {
        snapshot.hit + snapshot.rrl_dropped >= u64::from(QUERIES)
    });
    assert_eq!(
        snapshot.rrl_dropped + snapshot.rrl_truncated + snapshot.rrl_logged,
        0,
        "an IPv4-mapped source exempted as IPv4 must not be charged: {snapshot:?}"
    );
    assert_eq!(
        snapshot.hit,
        u64::from(QUERIES),
        "every exempt query must be answered from the cache: {snapshot:?}"
    );

    drop(cache);
    drop(rrl);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}
