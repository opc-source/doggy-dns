#![allow(clippy::disallowed_methods)]

mod common;

// These tests require:
// - Linux with kernel >= 5.10
// - sudo / root privileges
// - veth pair support
//
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::rrl::RrlConfig;
    use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
    use doggy_dns_basic::{XdpAttachMode, XdpConfig, XdpRefreshMode};
    use doggy_dns_xdp::XdpManager;
    use doggy_dns_xdp::cache::make_cache_key;
    use doggy_dns_xdp::cache::now_ktime_ns;
    use doggy_dns_xdp::middleware::compute_cache_entry as build_cache_entry;
    use doggy_dns_xdp::pin::versioned_pin_path;
    use doggy_dns_xdp::stats::XdpStatsReader;
    use doggy_dns_xdp::types::{
        CACHE_SHAPE_EDNS, CacheKey, CacheValue, RRL_CATEGORY_POSITIVE, XdpStats,
    };
    use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::{
        DNSClass, Name, RData, Record, RecordType,
        rdata::{A, SOA, opt::EdnsOption},
    };
    use std::net::{Ipv4Addr, UdpSocket};
    use std::str::FromStr;
    use std::time::Duration;

    /// Transaction id the helpers below stamp on cached responses; the query
    /// helper takes its own id so a test can prove the id gets rewritten.
    const CACHED_ID: u16 = 0x1234;

    /// Kernel fixtures build entries with fixed TTLs; this adapter keeps their
    /// signature and leaves the positive cap open so their expiry assertions
    /// stay valid. The production verdict/TTL policy is covered by the core
    /// and middleware tests.
    #[allow(clippy::too_many_arguments)]
    fn fixture_entry(
        qname: &Name,
        qtype: u16,
        qclass: u16,
        response_code: ResponseCode,
        resp_bytes: &[u8],
        min_answer_ttl: Option<u32>,
        negative_ttl: u64,
        now_ns: u64,
    ) -> (CacheKey, CacheValue) {
        fixture_entry_shaped(
            qname,
            qtype,
            qclass,
            0,
            response_code,
            resp_bytes,
            min_answer_ttl,
            negative_ttl,
            now_ns,
        )
    }

    /// The same fixture with an explicit cache shape. An EDNS entry must store
    /// a reply that ends with the echoed 11-byte OPT.
    #[allow(clippy::too_many_arguments)]
    fn fixture_entry_shaped(
        qname: &Name,
        qtype: u16,
        qclass: u16,
        shape: u32,
        response_code: ResponseCode,
        resp_bytes: &[u8],
        min_answer_ttl: Option<u32>,
        negative_ttl: u64,
        now_ns: u64,
    ) -> (CacheKey, CacheValue) {
        build_cache_entry(
            qname,
            qtype,
            qclass,
            shape,
            0,
            response_code == ResponseCode::NXDomain,
            0,
            resp_bytes,
            min_answer_ttl,
            u64::MAX,
            negative_ttl,
            now_ns,
        )
        .expect("cache entry")
    }

    /// A positive entry written into an explicit view. The cache key carries
    /// the view, so a reply cached for one view is never replayed for another.
    #[allow(clippy::too_many_arguments)]
    fn fixture_entry_with_view(
        qname: &Name,
        qtype: u16,
        qclass: u16,
        view_id: u32,
        resp_bytes: &[u8],
        min_answer_ttl: Option<u32>,
        negative_ttl: u64,
        now_ns: u64,
    ) -> (CacheKey, CacheValue) {
        build_cache_entry(
            qname,
            qtype,
            qclass,
            0,
            view_id,
            false,
            0,
            resp_bytes,
            min_answer_ttl,
            u64::MAX,
            negative_ttl,
            now_ns,
        )
        .expect("cache entry")
    }

    /// A positive reply for `name` whose answer section holds one A record for
    /// `ip`, so a replay is distinguishable and has bytes beyond the question
    /// to copy. hickory emits the question in canonical lowercase; a caller
    /// wanting a specific 0x20 case stamps it onto the QNAME wire bytes
    /// afterwards.
    fn positive_response(name: &Name, ip: Ipv4Addr) -> Vec<u8> {
        let mut message = Message::new(CACHED_ID, MessageType::Response, OpCode::Query);
        let mut query = Query::new();
        query.set_name(name.clone());
        query.set_query_type(RecordType::A);
        message.add_query(query);
        message.add_answer(Record::from_rdata(name.clone(), 60, RData::A(A(ip))));
        message.to_vec().expect("serialize reply")
    }

    fn query_for(name: &Name, id: u16) -> Vec<u8> {
        query_for_class(name, id, DNSClass::IN)
    }

    fn query_for_class(name: &Name, id: u16, class: DNSClass) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(name.clone());
        query.set_query_type(RecordType::A);
        query.set_query_class(class);
        message.add_query(query);
        message.to_vec().expect("serialize query")
    }

    fn query_bytes(name: &str) -> Vec<u8> {
        query_for(&Name::from_str(name).expect("valid name"), CACHED_ID)
    }

    /// The same question under another opcode (NOTIFY/UPDATE/STATUS): the cache
    /// key is name/type/class only, so only the kernel's opcode gate keeps it
    /// from replaying a cached QUERY answer.
    fn query_with_opcode(name: &str, id: u16, opcode: OpCode) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, opcode);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("valid name"));
        query.set_query_type(RecordType::A);
        message.add_query(query);
        message.to_vec().expect("serialize query")
    }

    /// The same question with an OPT record, so the additional section is not
    /// empty and the cache must not answer it.
    fn query_bytes_with_edns(name: &str, id: u16) -> Vec<u8> {
        query_bytes_with_edns_payload(name, id, 1232)
    }

    fn query_bytes_with_edns_payload(name: &str, id: u16, payload: u16) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("valid name"));
        query.set_query_type(RecordType::A);
        message.add_query(query);
        let mut edns = Edns::new();
        edns.set_max_payload(payload);
        message.set_edns(edns);
        message.to_vec().expect("serialize EDNS query")
    }

    /// Append root-owned, empty-RDATA additional records to a serialized query
    /// and publish them in ARCOUNT. Only the RR type matters to the kernel
    /// admission gates; the bytes pass through unchanged when it passes.
    fn append_additionals(query: &mut Vec<u8>, records: &[(u16, u16)]) {
        let added = u16::try_from(records.len()).expect("small fixture list");
        let arcount = u16::from_be_bytes([query[10], query[11]]) + added;
        query[10..12].copy_from_slice(&arcount.to_be_bytes());
        for &(rr_type, class) in records {
            query.push(0); // root owner name
            query.extend_from_slice(&rr_type.to_be_bytes());
            query.extend_from_slice(&class.to_be_bytes());
            query.extend_from_slice(&0u32.to_be_bytes()); // TTL
            query.extend_from_slice(&0u16.to_be_bytes()); // empty RDATA
        }
    }

    /// A cached reply shaped like userspace stores one for a clean EDNS request:
    /// the answer carries the echoed OPT (11 bytes, no options) last.
    fn response_bytes_with_opt(name: &str, payload: u16) -> Vec<u8> {
        let mut message = Message::error_msg(CACHED_ID, OpCode::Query, ResponseCode::NoError);
        let mut query = Query::new();
        query.set_name(Name::from_str(name).expect("valid name"));
        query.set_query_type(RecordType::A);
        message.add_query(query);
        let mut edns = Edns::new();
        edns.set_max_payload(payload);
        message.set_edns(edns);
        message.to_vec().expect("serialize EDNS reply")
    }

    fn response_for(name: &Name, code: ResponseCode) -> Vec<u8> {
        let mut message = Message::error_msg(CACHED_ID, OpCode::Query, code);
        let mut query = Query::new();
        query.set_name(name.clone());
        query.set_query_type(RecordType::A);
        message.add_query(query);
        message.to_vec().expect("serialize response")
    }

    fn response_bytes(name: &str, code: ResponseCode) -> Vec<u8> {
        response_for(&Name::from_str(name).expect("valid name"), code)
    }

    /// An NXDOMAIN or NODATA with the zone SOA in the authority section, the
    /// shape userspace stores. `authoritative`/`recursion_available` select the
    /// zone-owner and forward-resolver verdicts; a cache hit has to replay the
    /// chosen AA/RA and the SOA, not rebuild a bare header from the query.
    fn negative_response_with_soa(
        name: &Name,
        response_code: ResponseCode,
        authoritative: bool,
        recursion_available: bool,
    ) -> Vec<u8> {
        let mut message = Message::new(CACHED_ID, MessageType::Response, OpCode::Query);
        message.metadata.authoritative = authoritative;
        message.metadata.recursion_available = recursion_available;
        message.metadata.response_code = response_code;
        let mut query = Query::new();
        query.set_name(name.clone());
        query.set_query_type(RecordType::A);
        message.add_query(query);
        let zone = Name::from_str("example.").expect("zone");
        let admin = Name::from_str("hostmaster.example.").expect("admin");
        message.add_authority(Record::from_rdata(
            zone.clone(),
            60,
            RData::SOA(SOA::new(zone, admin, 1, 3600, 600, 86400, 60)),
        ));
        message.to_vec().expect("serialize response")
    }

    fn nxdomain_response_with_soa(
        name: &Name,
        authoritative: bool,
        recursion_available: bool,
    ) -> Vec<u8> {
        negative_response_with_soa(
            name,
            ResponseCode::NXDomain,
            authoritative,
            recursion_available,
        )
    }

    /// Pin path for one test's maps. Unique per test so the ignored suite can
    /// run in any order without one test unlinking another's map.
    fn pin_path(tag: &str, port: u16) -> String {
        format!("/sys/fs/bpf/doggy-dns-test/{tag}-{port}")
    }

    /// The bpffs file `XdpManager` actually creates for the config path above:
    /// the loader appends the cache format version, so every cleanup here has
    /// to name that same file or the next run inherits this run's map.
    fn pinned_file(config_pin_path: &str) -> String {
        versioned_pin_path(config_pin_path)
    }

    fn config_for(pin_path: &str) -> XdpConfig {
        XdpConfig {
            enabled: true,
            interface: "lo".to_string(),
            cache_size: 1024,
            positive_ttl: 30,
            negative_ttl: 30,
            refresh_mode: XdpRefreshMode::Stale,
            refresh_lease_secs: 2,
            attach_mode: XdpAttachMode::Auto,
            pin_path: pin_path.to_string(),
        }
    }

    /// Pin the calling thread to one CPU for the guard's lifetime.
    ///
    /// The kernel RRL table is per-CPU and the XDP program runs in the
    /// loopback softirq of the sending CPU, so two clients only share one
    /// bucket when both queries are processed on the same CPU. A test that
    /// wants that sharing must not let the scheduler move it between sends.
    struct OneCpu {
        previous: libc::cpu_set_t,
    }

    impl OneCpu {
        fn pin() -> Self {
            let size = std::mem::size_of::<libc::cpu_set_t>();
            // Safety: both sets are initialised before use, and each call
            // writes at most `size` bytes into the set it is given.
            unsafe {
                let mut previous: libc::cpu_set_t = std::mem::zeroed();
                assert_eq!(
                    libc::sched_getaffinity(0, size, &mut previous),
                    0,
                    "read thread affinity: {}",
                    std::io::Error::last_os_error()
                );
                let mut selected: libc::cpu_set_t = std::mem::zeroed();
                let cpu = (0..libc::CPU_SETSIZE as usize)
                    .find(|&cpu| libc::CPU_ISSET(cpu, &previous))
                    .expect("the test process is allowed on at least one CPU");
                libc::CPU_SET(cpu, &mut selected);
                assert_eq!(
                    libc::sched_setaffinity(0, size, &selected),
                    0,
                    "pin thread to CPU {cpu}: {}",
                    std::io::Error::last_os_error()
                );
                Self { previous }
            }
        }
    }

    impl Drop for OneCpu {
        fn drop(&mut self) {
            // Safety: `previous` was filled by `sched_getaffinity` and has not
            // been modified since.
            unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &self.previous);
            }
        }
    }

    /// Receive one datagram, or `None` when nothing arrives before the
    /// timeout. XDP answers land on the sending socket within microseconds;
    /// a query the kernel passes on has no listener here and yields an ICMP
    /// port-unreachable error, which also reports as `None`.
    fn recv_datagram(socket: &UdpSocket) -> Option<Vec<u8>> {
        recv_datagram_with_timeout(socket, Duration::from_secs(2))
    }

    /// The leader assertions must not wait the full 2 s timeout: a 2 s lease
    /// would expire while the test is still waiting for the absence of a reply.
    fn recv_datagram_with_timeout(socket: &UdpSocket, timeout: Duration) -> Option<Vec<u8>> {
        socket
            .set_read_timeout(Some(timeout))
            .expect("set read timeout");
        let mut buf = [0u8; 2048];
        match socket.recv_from(&mut buf) {
            Ok((len, _)) => Some(buf[..len].to_vec()),
            Err(_) => None,
        }
    }

    /// Poll the per-CPU counters until `done` holds or two seconds pass, then
    /// return the last snapshot. The kernel counts on whichever CPU handled
    /// the softirq, which need not be this thread's.
    fn wait_for_stats(stats: &XdpStatsReader, done: impl Fn(&XdpStats) -> bool) -> XdpStats {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = stats.snapshot().expect("read stats map");
            if done(&snapshot) || tokio::time::Instant::now() >= deadline {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Only one XDP program can be bound to `lo` at a time, and ignored tests
    /// run in parallel threads by default: a second attach fails with EBUSY.
    /// These tests therefore serialise on this lock, and waiting for it is
    /// required — skipping instead would let CI pass without ever exercising
    /// the attached program.
    static LO_XDP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// An XDP manager attached to `lo`, holding the attach lock for as long as
    /// the manager lives.
    struct LoXdpGuard {
        manager: XdpManager,
        _shared: std::sync::MutexGuard<'static, ()>,
    }

    /// Block until this thread may attach to `lo`, then load and attach.
    fn attach_lo(config: &XdpConfig, port: u16) -> LoXdpGuard {
        attach_lo_with_acl(config, port, &doggy_dns_basic::acl::AclConfig::default())
    }

    /// [`attach_lo`] with a kernel ACL policy.
    fn attach_lo_with_acl(
        config: &XdpConfig,
        port: u16,
        acl: &doggy_dns_basic::acl::AclConfig,
    ) -> LoXdpGuard {
        attach_lo_with_all(config, port, acl, &ViewCatalog::empty())
    }

    /// [`attach_lo`] with a client-region view catalog.
    fn attach_lo_with_views(config: &XdpConfig, port: u16, views: &ViewCatalog) -> LoXdpGuard {
        attach_lo_with_all(
            config,
            port,
            &doggy_dns_basic::acl::AclConfig::default(),
            views,
        )
    }

    /// Load and attach `lo` with both kernel-side policies.
    fn attach_lo_with_all(
        config: &XdpConfig,
        port: u16,
        acl: &doggy_dns_basic::acl::AclConfig,
        views: &ViewCatalog,
    ) -> LoXdpGuard {
        // A panicking test poisons the lock but still releases it, and this
        // thread re-attaches from scratch, so recover the guard rather than
        // failing on the poison.
        let shared = LO_XDP_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match XdpManager::new(
            config,
            port,
            acl,
            &doggy_dns_basic::rrl::RrlConfig::default(),
            views,
        ) {
            Ok(manager) => LoXdpGuard {
                manager,
                _shared: shared,
            },
            Err(error) => panic!("load and attach XDP on port {port}: {error:#}"),
        }
    }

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

        let reply =
            recv_datagram(&socket).expect("cached IPv6 negative reply not answered in time");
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

        /// Only the length matters here: the kernel copies the bytes without
        /// parsing records, so the tail need not be a valid answer.
        fn synthetic_reply(len: usize) -> Vec<u8> {
            let mut reply = vec![0u8; len];
            reply[..2].copy_from_slice(&CACHED_ID.to_be_bytes());
            reply[2] = 0x81; // QR=1, RD=1
            reply
        }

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

    /// Recompute an IPv6/UDP checksum from a tapped Ethernet frame.
    fn ipv6_checksum_status(frame: &[u8]) -> Option<(u16, u16)> {
        if frame.len() < 62 || u16::from_be_bytes([frame[12], frame[13]]) != 0x86DD {
            return None;
        }
        let ip = &frame[14..54];
        if ip[6] != 17 {
            return None;
        }
        let udp_len = u16::from_be_bytes([frame[58], frame[59]]) as usize;
        if frame.len() < 62 + udp_len - 8 {
            return None;
        }
        let mut datagram = frame[54..54 + udp_len].to_vec();
        let wire = u16::from_be_bytes([datagram[6], datagram[7]]);
        datagram[6] = 0;
        datagram[7] = 0;
        // Pseudo-header: addresses, 32-bit upper-layer length, next header.
        let mut payload = Vec::with_capacity(40 + datagram.len());
        payload.extend_from_slice(&ip[8..24]);
        payload.extend_from_slice(&ip[24..40]);
        payload.extend_from_slice(&(udp_len as u32).to_be_bytes());
        payload.extend_from_slice(&[0, 0, 0, 17]);
        payload.extend_from_slice(&datagram);
        if payload.len() % 2 != 0 {
            payload.push(0);
        }
        let mut sum: u32 = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_be_bytes(*chunk) as u32)
            .sum();
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        let computed = (!sum) as u16;
        Some((wire, if computed == 0 { 0xFFFF } else { computed }))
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
        let reply = recv_datagram(&socket)
            .expect("an expired IPv6 entry inside its lease must be replayed");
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

    /// Run one negative-hit replay case. `authoritative`/`recursion_available`
    /// are the cached verdict's flags; the live query always asks for RD.
    fn negative_replay_case(port: u16, tag: &str, authoritative: bool, recursion_available: bool) {
        let pin = pin_path(tag, port);
        let _ = std::fs::remove_file(pinned_file(&pin));

        let mut attach = attach_lo(&config_for(&pin), port);
        let mut cache = attach.manager.take_cache();

        let name = Name::from_str("nx.example.").expect("name");
        let cached = nxdomain_response_with_soa(&name, authoritative, recursion_available);
        let (key, value) = fixture_entry(
            &name,
            1,
            1,
            ResponseCode::NXDomain,
            &cached,
            Some(60),
            30,
            now_ktime_ns(),
        );
        cache.insert(&key, &value).expect("insert negative entry");

        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        let query_id: u16 = 0x8888;
        let mut query = query_for(&name, query_id);
        // RD is not part of the cache key, so a hit must echo the live query's
        // RD rather than the cached reply's.
        query[2] |= 0x01;
        socket
            .send_to(&query, ("127.0.0.1", port))
            .expect("send query");

        // A negative hit replays the stored reply: the live query's ID, question
        // and RD, plus the cached flags, counts and authority section.
        let reply = recv_datagram(&socket).expect("nxdomain reply not answered in time");
        let mut expected = cached.clone();
        expected[0..2].copy_from_slice(&query_id.to_be_bytes());
        expected[2] |= 0x01;
        assert_eq!(
            reply, expected,
            "an NXDOMAIN hit must replay the stored authority section"
        );

        let message = Message::from_vec(&reply).expect("reply parses");
        assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
        assert_eq!(
            message.metadata.authoritative, authoritative,
            "the replay must keep the cached AA"
        );
        assert_eq!(
            message.metadata.recursion_available, recursion_available,
            "the replay must keep the cached RA"
        );
        assert!(
            message.metadata.recursion_desired,
            "the replay must echo the live query's RD"
        );
        assert_eq!(message.authorities.len(), 1);
        assert_eq!(message.authorities[0].record_type(), RecordType::SOA);

        drop(cache);
        drop(attach);
        let _ = std::fs::remove_file(pinned_file(&pin));
    }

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

    /// Run one CD-overlay case. `cached_cd` seeds the stored reply, `live_cd`
    /// seeds the query; the replay must take the live bit in both directions.
    fn positive_cd_case(port: u16, tag: &str, cached_cd: bool, live_cd: bool) {
        let pin = pin_path(tag, port);
        let _ = std::fs::remove_file(pinned_file(&pin));

        let mut attach = attach_lo(&config_for(&pin), port);
        let mut cache = attach.manager.take_cache();

        let name = Name::from_str("cd.example.").expect("name");
        let mut cached = positive_response(&name, Ipv4Addr::new(203, 0, 113, 9));
        if cached_cd {
            cached[3] |= 0x10;
        }
        assert_eq!(
            cached[3] & 0x10,
            if cached_cd { 0x10 } else { 0 },
            "the cached reply's CD setup"
        );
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
        let query_id: u16 = 0x6666;
        let mut query = query_for(&name, query_id);
        if live_cd {
            query[3] |= 0x10;
        }
        socket
            .send_to(&query, ("127.0.0.1", port))
            .expect("send query");

        // CD is client-owned and, like RD, not part of the cache key.
        let reply = recv_datagram(&socket).expect("positive reply not answered in time");
        let mut expected = cached.clone();
        expected[0..2].copy_from_slice(&query_id.to_be_bytes());
        expected[3] = (expected[3] & !0x10) | (query[3] & 0x10);
        assert_eq!(reply, expected, "the replay must overlay only the live CD");
        assert_eq!(
            reply[3] & 0x10,
            if live_cd { 0x10 } else { 0 },
            "the replay must echo the live query's CD"
        );
        let message = Message::from_vec(&reply).expect("reply parses");
        assert_eq!(message.metadata.checking_disabled, live_cd);
        assert_eq!(message.answers.len(), 1);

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

        /// The kernel copies the cached header words and the tail after the
        /// question, keeping the query's transaction id and question bytes,
        /// so the tail bytes below need not parse as DNS records; only the
        /// length matters to the copy paths.
        fn synthetic_reply(len: usize) -> Vec<u8> {
            let mut reply = vec![0u8; len];
            reply[..2].copy_from_slice(&CACHED_ID.to_be_bytes());
            reply[2] = 0x81; // QR=1, RD=1
            reply
        }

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
    #[ignore] // Requires root, Linux, and XDP support on lo
    fn xdp_stats_reflect_cache_outcomes() {
        let port: u16 = 5533;
        let pin = pin_path("stats", port);
        let _ = std::fs::remove_file(pinned_file(&pin));

        let mut attach = attach_lo(&config_for(&pin), port);
        let mut cache = attach.manager.take_cache();
        assert_eq!(
            cache.max_entries().expect("read map info"),
            1024,
            "DNS_CACHE must use the configured capacity"
        );
        let stats = attach.manager.take_stats();
        let now = now_ktime_ns();

        let hit_name = "hit.example.";
        let (key, value) = fixture_entry(
            &Name::from_str(hit_name).expect("name"),
            1,
            1,
            ResponseCode::NoError,
            &response_bytes(hit_name, ResponseCode::NoError),
            Some(60),
            30,
            now,
        );
        cache.insert(&key, &value).expect("insert positive entry");

        let nx_name = "nx.example.";
        let (key, value) = fixture_entry(
            &Name::from_str(nx_name).expect("name"),
            1,
            1,
            ResponseCode::NXDomain,
            &response_bytes(nx_name, ResponseCode::NXDomain),
            Some(60),
            30,
            now,
        );
        cache.insert(&key, &value).expect("insert negative entry");

        let expired_name = "expired.example.";
        let (key, value) = fixture_entry(
            &Name::from_str(expired_name).expect("name"),
            1,
            1,
            ResponseCode::NoError,
            &response_bytes(expired_name, ResponseCode::NoError),
            Some(1),
            1,
            now.saturating_sub(2_000_000_000),
        );
        cache.insert(&key, &value).expect("insert expired entry");

        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .ok();

        for name in [hit_name, nx_name, expired_name, "miss.example."] {
            socket
                .send_to(&query_bytes(name), ("127.0.0.1", port))
                .expect("send query");
        }

        // Loopback XDP answers within microseconds; poll briefly instead of
        // sleeping a fixed amount so a loaded CI box slows the run down rather
        // than failing it.
        let snapshot = wait_for_stats(&stats, |snapshot| {
            snapshot.hit >= 1
                && snapshot.negative_hit >= 1
                && snapshot.expired >= 1
                && snapshot.miss >= 1
        });
        assert!(snapshot.hit >= 1, "hit counter: {snapshot:?}");
        assert!(
            snapshot.negative_hit >= 1,
            "negative_hit counter: {snapshot:?}"
        );
        assert!(snapshot.expired >= 1, "expired counter: {snapshot:?}");
        assert!(snapshot.miss >= 1, "miss counter: {snapshot:?}");

        drop(cache);
        drop(attach);
        let _ = std::fs::remove_file(pinned_file(&pin));
    }

    #[test]
    #[ignore] // Requires root, Linux, and XDP support on lo.
    fn xdp_duplicated_cache_handles_share_one_map() {
        use doggy_dns_xdp::cache::DnsCacheMap;

        /// Write one real positive entry for `name` through `cache`.
        fn insert_named(cache: &mut DnsCacheMap, name: &str, now: u64) {
            let (key, value) = fixture_entry(
                &Name::from_str(name).expect("name"),
                1,
                1,
                ResponseCode::NoError,
                &response_bytes(name, ResponseCode::NoError),
                Some(60),
                30,
                now,
            );
            cache.insert(&key, &value).expect("insert entry");
        }

        /// Assert that `name` is present when read through `cache`.
        fn assert_held(cache: &mut DnsCacheMap, name: &str) {
            let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1, 0, 0);
            assert!(
                cache.get(&key).expect("lookup entry").is_some(),
                "{name} missing when read back through this handle"
            );
        }

        let port: u16 = 5543;
        let pin = pin_path("dup", port);
        let _ = std::fs::remove_file(pinned_file(&pin));

        let mut attach = attach_lo(&config_for(&pin), port);
        let mut cache = attach.manager.take_cache();
        let now = now_ktime_ns();

        // A duplicate is a second descriptor on the one kernel map, so what is
        // written through it must be visible through the original — in both
        // directions, since either handle is the same map.
        let mut duplicate = cache.try_clone().expect("duplicate the cache handle");
        insert_named(&mut duplicate, "dup-clone.example.", now);
        assert_held(&mut cache, "dup-clone.example.");
        insert_named(&mut cache, "dup-original.example.", now);
        assert_held(&mut duplicate, "dup-original.example.");

        // The shape the middleware uses: each worker duplicates the template
        // itself and writes through its own handle, with no lock between them.
        const WRITERS: usize = 4;
        let names: Vec<String> = (0..WRITERS)
            .map(|index| format!("dup-worker-{index}.example."))
            .collect();
        let template = &cache;
        std::thread::scope(|scope| {
            for name in &names {
                scope.spawn(move || {
                    let mut own = template.try_clone().expect("duplicate the cache handle");
                    insert_named(&mut own, name, now);
                });
            }
        });
        for name in &names {
            assert_held(&mut cache, name);
        }

        drop(duplicate);
        drop(cache);
        drop(attach);
        let _ = std::fs::remove_file(pinned_file(&pin));
    }

    #[test]
    #[ignore] // Requires root, Linux, and XDP support on lo.
    fn xdp_kernel_logs_reach_userspace() {
        // The pipeline proof anchors on a warn-level path that the default
        // level always forwards: a poisoned cache entry whose `resp_len`
        // exceeds the DNS bounds. The kernel logs the mismatch and passes the
        // query instead of answering it.
        use std::sync::atomic::Ordering;
        use tracing::Subscriber;
        use tracing_subscriber::Layer;
        use tracing_subscriber::layer::{Context, SubscriberExt};
        use tracing_subscriber::util::SubscriberInitExt;

        /// Counts the forwarded poisoned-entry records. `TracingLog` routes
        /// every kernel record to the `doggy_dns_xdp::kernel` target and keeps
        /// the eBPF module path in the message body.
        #[derive(Default)]
        struct CountSubscriber {
            poison_warnings: std::sync::atomic::AtomicU32,
        }

        impl CountSubscriber {
            fn observe(&self, message: &str) {
                if message.contains("poisoned cache entry len=600") {
                    self.poison_warnings.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        struct CountLayer(std::sync::Arc<CountSubscriber>);

        impl<S: Subscriber> Layer<S> for CountLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                if event.metadata().target() != "doggy_dns_xdp::kernel" {
                    return;
                }
                struct MessageVisitor(std::sync::Arc<CountSubscriber>);
                impl tracing::field::Visit for MessageVisitor {
                    fn record_debug(
                        &mut self,
                        _field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        self.0.observe(&format!("{value:?}"));
                    }
                }
                event.record(&mut MessageVisitor(self.0.clone()));
            }
        }

        let port: u16 = 5534;
        let pin = pin_path("logs", port);
        let _ = std::fs::remove_file(pinned_file(&pin));

        let mut attach = attach_lo(&config_for(&pin), port);

        // The drain task runs on this thread's current-thread runtime below,
        // and `TracingLog` records the kernel messages through whatever
        // subscriber is the default on this thread, so the counting subscriber
        // must stay installed until the assertion.
        let counter = std::sync::Arc::new(CountSubscriber::default());
        let _subscriber = tracing_subscriber::registry()
            .with(CountLayer(counter.clone()))
            .set_default();
        // A callsite first hit outside a scoped subscriber caches the global
        // (absent) dispatcher's verdict, `never`; installing a scoped default
        // does not re-evaluate it. Rebuild while this thread's subscriber is
        // current so a parallel test cannot have disabled the event before it
        // reaches this collector.
        tracing::callsite::rebuild_interest_cache();

        let mut cache = attach.manager.take_cache();
        let logger = attach
            .manager
            .take_log()
            .expect("AYA_LOGS map missing from the loaded program");

        // Drive the production drain path rather than calling `flush`
        // directly: the current-thread runtime only polls the drain task while
        // the test sleeps, so a forwarded record proves the AsyncFd wiring.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let enter = runtime.enter();
        let _drain = doggy_dns_xdp::kernel_log::spawn_log_flush(logger);

        let poison_name = "poison.example.";
        let (key, mut value) = fixture_entry(
            &Name::from_str(poison_name).expect("name"),
            1,
            1,
            ResponseCode::NoError,
            &response_bytes(poison_name, ResponseCode::NoError),
            Some(60),
            30,
            now_ktime_ns(),
        );
        value.resp_len = 600;
        cache.insert(&key, &value).expect("insert poisoned entry");

        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .ok();
        socket
            .send_to(&query_bytes(poison_name), ("127.0.0.1", port))
            .expect("send poisoned query");

        // Poll until the drain task has forwarded the record: a fixed sleep
        // would either flake under load or slow every run down.
        let warnings = runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while counter.poison_warnings.load(Ordering::Relaxed) == 0 {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            counter.poison_warnings.load(Ordering::Relaxed)
        });
        assert!(
            warnings >= 1,
            "expected at least one kernel-side warn record for the poisoned cache entry, got {warnings}"
        );

        drop(cache);
        drop(enter);
        // The drain task polls forever by design; do not wait for it.
        runtime.shutdown_background();
        let _ = std::fs::remove_file(pinned_file(&pin));
    }

    #[test]
    #[ignore] // Requires root, Linux, and XDP support on lo.
    fn xdp_pinned_cache_survives_a_restart() {
        let port: u16 = 5541;
        let pin = pin_path("reuse", port);
        let on_disk = pinned_file(&pin);
        let _ = std::fs::remove_file(&on_disk);

        let name = "survivor.example.";
        let cached = response_bytes(name, ResponseCode::NoError);

        // First generation: the loader creates and pins the map, one entry is
        // written, then the manager goes away — which detaches the program but
        // leaves the pinned map and its entry in bpffs.
        {
            let mut attach = attach_lo(&config_for(&pin), port);
            let mut cache = attach.manager.take_cache();
            let (key, value) = fixture_entry(
                &Name::from_str(name).expect("name"),
                1,
                1,
                ResponseCode::NoError,
                &cached,
                Some(600),
                30,
                now_ktime_ns(),
            );
            cache.insert(&key, &value).expect("insert survivor entry");
            drop(cache);
        }

        // Second generation on the same path, asking for a different capacity.
        // Reusing the pinned map is the only way this can come up: creating a
        // map at an existing pin path fails with `File exists`.
        let second = XdpConfig {
            cache_size: 2048,
            ..config_for(&pin)
        };
        let mut attach = attach_lo(&second, port);
        let mut cache = attach.manager.take_cache();
        assert_eq!(
            cache.max_entries().expect("read map info"),
            1024,
            "the second start must reuse the pinned map, whose capacity comes \
             from the first config, not the 2048 the second one asks for"
        );
        let survivor_key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1, 0, 0);
        assert!(
            cache
                .get(&survivor_key)
                .expect("lookup surviving entry")
                .is_some(),
            "the entry written before the restart must still be in the map"
        );
        let stats = attach.manager.take_stats();

        // The newly attached program answers from that entry without ever
        // having written it, so the kernel side holds the same map.
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        let query_id: u16 = 0x6666;
        socket
            .send_to(
                &query_for(&Name::from_str(name).expect("name"), query_id),
                ("127.0.0.1", port),
            )
            .expect("send query");
        let reply = recv_datagram(&socket).expect("surviving entry not answered in time");
        let mut expected = cached;
        expected[..2].copy_from_slice(&query_id.to_be_bytes());
        assert_eq!(
            reply, expected,
            "the restarted program must replay the entry its predecessor wrote"
        );

        let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
        assert!(snapshot.hit >= 1, "hit counter: {snapshot:?}");
        assert_eq!(
            snapshot.miss, 0,
            "a freshly created map would have missed this query: {snapshot:?}"
        );

        drop(cache);
        drop(attach);
        let _ = std::fs::remove_file(&on_disk);
    }

    #[test]
    #[ignore] // Requires root, Linux, and XDP support on lo.
    fn xdp_reuse_warns_when_the_pinned_map_does_not_fit() {
        use tracing::Subscriber;
        use tracing_subscriber::Layer;
        use tracing_subscriber::layer::{Context, SubscriberExt};
        use tracing_subscriber::util::SubscriberInitExt;

        /// Collects the text of every `doggy_dns_xdp::program` record so the
        /// assertion can name the mismatch the loader is expected to report.
        #[derive(Default)]
        struct ProseSubscriber {
            records: std::sync::Mutex<Vec<String>>,
        }

        impl ProseSubscriber {
            fn observe(&self, text: &str) {
                self.records
                    .lock()
                    .expect("records lock")
                    .push(text.to_string());
            }

            fn joined(&self) -> String {
                self.records.lock().expect("records lock").join("\n")
            }
        }

        struct CollectLayer(std::sync::Arc<ProseSubscriber>);

        impl<S: Subscriber> Layer<S> for CollectLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                if event.metadata().target() != "doggy_dns_xdp::program" {
                    return;
                }
                struct TextField(std::sync::Arc<ProseSubscriber>);
                impl tracing::field::Visit for TextField {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        // `message` is the event's own text; `details` and
                        // friends are the named fields, and a capacity
                        // mismatch arrives as `details`.
                        self.0.observe(&format!("{}={:?}", field.name(), value));
                    }
                }
                event.record(&mut TextField(self.0.clone()));
            }
        }

        let port: u16 = 5542;
        let pin = pin_path("reuse-warn", port);
        let on_disk = pinned_file(&pin);
        let _ = std::fs::remove_file(&on_disk);

        // First generation pins a map of 1024 entries.
        {
            let attach = attach_lo(&config_for(&pin), port);
            drop(attach);
        }

        // Second generation asks for 2048. The pinned map cannot be resized, so
        // the operator has to be told the configured value did not take effect.
        let second = XdpConfig {
            cache_size: 2048,
            ..config_for(&pin)
        };
        let subscriber = std::sync::Arc::new(ProseSubscriber::default());
        let _default = tracing_subscriber::registry()
            .with(CollectLayer(subscriber.clone()))
            .set_default();
        // See the kernel-log test: a callsite first hit without a subscriber is
        // cached `never` globally, and `set_default` alone does not rebuild it.
        tracing::callsite::rebuild_interest_cache();
        let mut attach = attach_lo(&second, port);
        let cache = attach.manager.take_cache();
        assert_eq!(
            cache.max_entries().expect("read map info"),
            1024,
            "the pinned map's capacity wins"
        );
        let records = subscriber.joined();
        assert!(
            records.contains("capacity 1024 != configured 2048"),
            "expected a warning naming the capacity mismatch, got: {records}"
        );

        drop(cache);
        drop(attach);
        let _ = std::fs::remove_file(&on_disk);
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

    /// One's-complement checksum over an IPv4 header whose check field is zero.
    fn ipv4_header_checksum(header: &[u8]) -> u16 {
        let mut sum = 0u32;
        for pair in header.as_chunks::<2>().0 {
            sum += u16::from_be_bytes(*pair) as u32;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        !(sum as u16)
    }

    /// Hand-build an Ethernet + IPv4 + UDP frame carrying `payload`, with the
    /// IPv4 fragment field set verbatim. The UDP checksum stays zero (optional
    /// for IPv4); the IP header checksum is computed so the stack accepts the
    /// frame when XDP passes it on.
    fn fragmented_udp_frame(
        src_port: u16,
        dst_port: u16,
        ip_id: u16,
        frag_off: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let udp_len = 8 + payload.len();
        let mut frame = vec![0u8; 14 + 20 + udp_len];
        // Ethernet: loopback ignores the addresses; only the type matters.
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        let ip = &mut frame[14..34];
        ip[0] = 0x45; // IPv4, 20-byte header
        ip[2..4].copy_from_slice(&((20 + udp_len) as u16).to_be_bytes());
        ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
        ip[6..8].copy_from_slice(&frag_off.to_be_bytes());
        ip[8] = 64; // TTL
        ip[9] = 17; // UDP
        ip[12..16].copy_from_slice(&[127, 0, 0, 1]);
        ip[16..20].copy_from_slice(&[127, 0, 0, 1]);
        let check = ipv4_header_checksum(ip);
        ip[10..12].copy_from_slice(&check.to_be_bytes());
        let udp = &mut frame[34..];
        udp[0..2].copy_from_slice(&src_port.to_be_bytes());
        udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        udp[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
        udp[8..].copy_from_slice(payload);
        frame
    }

    /// An Ethernet + IPv4 + UDP frame carrying `payload` whose UDP header
    /// publishes `claimed_udp_len` instead of the truthful datagram length.
    fn udp_frame_with_claimed_len(
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
        claimed_udp_len: u16,
    ) -> Vec<u8> {
        let mut frame = fragmented_udp_frame(src_port, dst_port, 0, 0, payload);
        frame[34 + 4..34 + 6].copy_from_slice(&claimed_udp_len.to_be_bytes());
        frame
    }

    /// Inject one raw Ethernet frame on `lo` via AF_PACKET, so the IPv4
    /// fragment field reaches XDP exactly as built (a UDP socket cannot set
    /// it). The frame takes the same loopback receive path as ordinary
    /// traffic, which is where the XDP program runs.
    fn send_frame_on_lo(frame: &[u8], eth_proto: u16) {
        // Safety: a zeroed sockaddr_ll is a valid initialised value, and the
        // pointers below stay live for the duration of each call.
        unsafe {
            let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, eth_proto.to_be() as i32);
            assert!(
                fd >= 0,
                "open AF_PACKET socket: {}",
                std::io::Error::last_os_error()
            );
            let ifindex = libc::if_nametoindex(c"lo".as_ptr());
            assert!(
                ifindex != 0,
                "look up lo: {}",
                std::io::Error::last_os_error()
            );
            let mut addr: libc::sockaddr_ll = std::mem::zeroed();
            addr.sll_family = libc::AF_PACKET as u16;
            addr.sll_protocol = eth_proto.to_be();
            addr.sll_ifindex = ifindex as i32;
            addr.sll_halen = 6;
            let sent = libc::sendto(
                fd,
                frame.as_ptr() as *const libc::c_void,
                frame.len(),
                0,
                &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            );
            libc::close(fd);
            assert_eq!(
                sent,
                frame.len() as isize,
                "inject frame: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    /// Open a non-blocking AF_PACKET tap on `lo` that sees every frame the
    /// interface receives (injected queries and XDP_TX replies alike). It is
    /// needed because loopback does not deliver an XDP_TX reply to an
    /// AF_PACKET-injected query back to a UDP socket: the reply is on the wire
    /// (and counted as a hit) but never reaches `recv_from`. Open the tap
    /// before sending the query; the caller closes the fd with `libc::close`.
    fn open_lo_sniffer() -> libc::c_int {
        // Safety: a zeroed sockaddr_ll is a valid initialised value, and the
        // pointers below stay live for the duration of each call.
        unsafe {
            let fd = libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW,
                (libc::ETH_P_ALL as u16).to_be() as i32,
            );
            assert!(
                fd >= 0,
                "open lo sniffer: {}",
                std::io::Error::last_os_error()
            );
            let ifindex = libc::if_nametoindex(c"lo".as_ptr());
            assert!(
                ifindex != 0,
                "look up lo: {}",
                std::io::Error::last_os_error()
            );
            let mut addr: libc::sockaddr_ll = std::mem::zeroed();
            addr.sll_family = libc::AF_PACKET as u16;
            addr.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
            addr.sll_ifindex = ifindex as i32;
            let bound = libc::bind(
                fd,
                &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            );
            assert_eq!(
                bound,
                0,
                "bind lo sniffer: {}",
                std::io::Error::last_os_error()
            );
            let flags = libc::fcntl(fd, libc::F_GETFL, 0);
            assert!(
                flags >= 0,
                "read sniffer flags: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK),
                0,
                "set sniffer nonblock: {}",
                std::io::Error::last_os_error()
            );
            fd
        }
    }

    /// Receive one tapped frame, or `None` when none is queued right now.
    fn recv_tapped_frame(fd: libc::c_int) -> Option<Vec<u8>> {
        let mut buf = [0u8; 2048];
        // Safety: `buf` is live for the call and `fd` is a valid open socket.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n > 0 {
            Some(buf[..n as usize].to_vec())
        } else {
            None
        }
    }

    /// The DNS payload of a tapped Ethernet + IPv4 + UDP frame, if it is one.
    fn tapped_dns_payload(frame: &[u8], source: u16, dest: u16) -> Option<&[u8]> {
        if frame.len() < 14 + 20 + 8 {
            return None;
        }
        if u16::from_be_bytes([frame[12], frame[13]]) != 0x0800 {
            return None;
        }
        let ip = &frame[14..];
        if ip[9] != 17 {
            return None;
        }
        let ip_hdr_len = (ip[0] & 0x0f) as usize * 4;
        // The XDP reply can carry a few padding bytes past the datagram (the
        // kernel copies in `COPY_CHUNK` pieces), so trim by the IPv4 total
        // length rather than by the end of the tapped frame.
        let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
        let limit = total_len.min(ip.len());
        if limit < ip_hdr_len + 8 {
            return None;
        }
        let udp = &ip[ip_hdr_len..limit];
        if udp[..2] != source.to_be_bytes() || udp[2..4] != dest.to_be_bytes() {
            return None;
        }
        Some(&udp[8..])
    }

    /// The same for an Ethernet + IPv6 + UDP frame: the trailing bytes past the
    /// datagram are Ethernet padding, so trim by the IPv6 payload length.
    fn tapped_dns_payload_v6(frame: &[u8]) -> Option<&[u8]> {
        if frame.len() < 14 + 40 + 8 {
            return None;
        }
        if u16::from_be_bytes([frame[12], frame[13]]) != ETH_P_IPV6 {
            return None;
        }
        let ip = &frame[14..54];
        if ip[6] != 17 {
            return None;
        }
        let payload_len = u16::from_be_bytes([ip[4], ip[5]]) as usize;
        let limit = (54 + payload_len).min(frame.len());
        if limit < 54 + 8 {
            return None;
        }
        Some(&frame[62..limit])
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
        let buckets =
            PerCpuHashMap::<_, RrlKey, [u8; RRL_ROW_LEN]>::try_from(Map::PerCpuHashMap(data))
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

        let mut replies = 0usize;
        while recv_datagram_with_timeout(&socket, Duration::from_millis(100)).is_some() {
            replies += 1;
        }
        let snapshot = wait_for_stats(&stats, |snapshot| {
            snapshot.rrl_dropped + snapshot.rrl_truncated > 0
        });
        assert!(
            replies < 1024,
            "kernel RRL must suppress some of the 1024 hits, got {replies} replies"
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

    const ETH_P_IPV6: u16 = 0x86DD;

    /// An Ethernet/IPv6/UDP frame carrying `dns`. The inbound UDP checksum is
    /// left zero: the fast path never validates it, and the reply is the only
    /// frame whose checksum this test would care about.
    fn ipv6_frame(port: u16, src: [u8; 16], dst: [u8; 16], dns: &[u8]) -> Vec<u8> {
        let mut out = vec![0x02, 0, 0, 0, 0, 0x02, 0x02, 0, 0, 0, 0, 0x01];
        out.extend_from_slice(&ETH_P_IPV6.to_be_bytes());

        out.extend_from_slice(&0x6000_0000u32.to_be_bytes()); // version, class, flow
        out.extend_from_slice(&((8 + dns.len()) as u16).to_be_bytes()); // payload len
        out.push(17); // next header: UDP
        out.push(64); // hop limit
        out.extend_from_slice(&src);
        out.extend_from_slice(&dst);

        out.extend_from_slice(&12345u16.to_be_bytes()); // source port
        out.extend_from_slice(&port.to_be_bytes()); // destination port
        out.extend_from_slice(&((8 + dns.len()) as u16).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // UDP checksum
        out.extend_from_slice(dns);
        out
    }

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
                    || (key == edns_key
                        && usize::from(admission.client_payload) >= edns_reply.len());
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
        let mut outcome = RequestOutcome::success("test".into(), 100, None, Some(30));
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
}
