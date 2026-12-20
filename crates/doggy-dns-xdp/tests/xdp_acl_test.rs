#![allow(clippy::disallowed_methods)]

// Kernel ACL tests. Require Linux, root, and XDP support on lo:
// sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
    use doggy_dns_basic::view::ViewCatalog;
    use doggy_dns_basic::{XdpAttachMode, XdpConfig, XdpRefreshMode};
    use doggy_dns_xdp::XdpManager;
    use doggy_dns_xdp::cache::{DnsCacheMap, make_cache_key, now_ktime_ns};
    use doggy_dns_xdp::pin::versioned_pin_path;
    use doggy_dns_xdp::stats::XdpStatsReader;
    use doggy_dns_xdp::types::{CacheValue, XdpStats};
    use doggy_dns_xdp_abi::AclRuntimeConfig;
    use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::Name;
    use std::net::UdpSocket;
    use std::str::FromStr;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Duration;

    static LO_LOCK: Mutex<()> = Mutex::new(());

    fn config_for(pin: &str) -> XdpConfig {
        XdpConfig {
            enabled: true,
            interface: "lo".to_string(),
            cache_size: 1024,
            positive_ttl: 30,
            negative_ttl: 30,
            refresh_mode: XdpRefreshMode::Stale,
            refresh_lease_secs: 2,
            attach_mode: XdpAttachMode::Auto,
            pin_path: pin.to_string(),
        }
    }

    fn policy(default: AclDefault, allow: &[&str], deny: &[&str], action: AclAction) -> AclConfig {
        AclConfig {
            enabled: true,
            default,
            allow: allow.iter().map(|rule| (*rule).to_string()).collect(),
            deny: deny.iter().map(|rule| (*rule).to_string()).collect(),
            action,
        }
    }

    fn attach(
        config: &XdpConfig,
        port: u16,
        acl: &AclConfig,
        _lock: &MutexGuard<'static, ()>,
    ) -> XdpManager {
        XdpManager::new(
            config,
            port,
            acl,
            &doggy_dns_basic::rrl::RrlConfig::default(),
            &ViewCatalog::empty(),
        )
        .expect("load and attach XDP")
    }

    fn query(name: &str, id: u16) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
        let mut question = Query::new();
        question.set_name(Name::from_str(name).expect("name"));
        message.add_query(question);
        message.to_vec().expect("serialize query")
    }

    /// The same question under another opcode. The kernel ACL applies before
    /// the opcode gate, so a denied client gets `REFUSED` with the opcode
    /// echoed, exactly as userspace refuses it before its own opcode check.
    fn query_with_opcode(name: &str, id: u16, opcode: OpCode) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, opcode);
        let mut question = Query::new();
        question.set_name(Name::from_str(name).expect("name"));
        message.add_query(question);
        message.to_vec().expect("serialize query")
    }

    fn cached_reply(name: &str) -> Vec<u8> {
        let mut message = Message::error_msg(0x1234, OpCode::Query, ResponseCode::NoError);
        let mut question = Query::new();
        question.set_name(Name::from_str(name).expect("name"));
        message.add_query(question);
        message.to_vec().expect("serialize reply")
    }

    fn insert_cached(cache: &mut DnsCacheMap, name: &str) {
        let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1, 0, 0);
        let value = CacheValue::new_positive(
            &cached_reply(name),
            now_ktime_ns() + 30_000_000_000,
            0,
            false,
        )
        .expect("fits cache");
        cache.insert(&key, &value).expect("insert entry");
    }

    fn send_from(source: &str, dest: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        let socket = UdpSocket::bind(source).expect("bind sender");
        socket.send_to(bytes, dest).expect("send");
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        let mut buf = [0u8; 2048];
        socket
            .recv_from(&mut buf)
            .ok()
            .map(|(len, _)| buf[..len].to_vec())
    }

    fn assert_refused(reply: &[u8]) {
        let message = Message::from_vec(reply).expect("parse REFUSED");
        assert_eq!(message.metadata.response_code, ResponseCode::Refused);
        assert!(!message.metadata.authoritative, "ACL refusal is AA=0");
        assert!(!message.metadata.recursion_available, "ACL refusal is RA=0");
        assert_eq!(message.queries.len(), 1);
        assert!(message.answers.is_empty());
    }

    fn wait_for_stats(stats: &XdpStatsReader, done: impl Fn(&XdpStats) -> bool) -> XdpStats {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = stats.snapshot().expect("read stats");
            if done(&snapshot) || tokio::time::Instant::now() >= deadline {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    #[ignore]
    fn acl_bypass_state_routes_to_userspace() {
        let port: u16 = 5707;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-bypass-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let open = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &open, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "bypass.example.");

        // Steady enabled policy: the cache answers.
        let hit = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("bypass.example.", 0x5560),
        )
        .expect("steady policy should hit");
        assert_eq!(
            Message::from_vec(&hit)
                .expect("parse")
                .metadata
                .response_code,
            ResponseCode::NoError
        );

        // Filter down while the policy is rebuilt: allowed IPv4 must reach
        // userspace, never the cache.
        let mut acl_maps = manager.take_acl();
        acl_maps
            .write_switch(AclRuntimeConfig {
                enabled: 0,
                default_deny: 0,
                deny_action: 0,
                bypass_cache: 1,
            })
            .expect("take the filter down");
        // A userspace listener proves the packet was passed, not dropped.
        let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let query_bytes = query("bypass.example.", 0x5561);
        let passed = send_from("127.0.0.1:0", &format!("127.0.0.1:{port}"), &query_bytes);
        assert!(
            passed.is_none(),
            "bypass must not replay the cache; userspace decides"
        );
        let mut buf = [0u8; 2048];
        let (len, _) = listener
            .recv_from(&mut buf)
            .expect("bypassed query must reach userspace, not be dropped");
        assert_eq!(&buf[..len], query_bytes.as_slice());
        drop(listener);

        // The same window must route IPv6 to userspace too: with the kernel
        // filter down, a cache hit would skip the userspace policy.
        let v6_listener = UdpSocket::bind(("::1", port)).expect("bind IPv6 dns port");
        v6_listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let v6_query = query("bypass.example.", 0x5563);
        let v6_passed = send_from("[::1]:0", &format!("[::1]:{port}"), &v6_query);
        assert!(
            v6_passed.is_none(),
            "IPv6 bypass must not replay the cache; userspace decides"
        );
        let mut v6_buf = [0u8; 2048];
        let (v6_len, _) = v6_listener
            .recv_from(&mut v6_buf)
            .expect("bypassed IPv6 query must reach userspace, not be dropped");
        assert_eq!(&v6_buf[..v6_len], v6_query.as_slice());
        drop(v6_listener);

        // A normal apply restores the steady state.
        acl_maps
            .apply(&open.compile().expect("policy compiles"))
            .expect("restore policy");
        let again = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("bypass.example.", 0x5562),
        )
        .expect("restored policy should hit");
        assert_eq!(
            Message::from_vec(&again)
                .expect("parse")
                .metadata
                .response_code,
            ResponseCode::NoError
        );

        drop(acl_maps);
        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    fn cleanup(pin: &str) {
        let _ = std::fs::remove_file(versioned_pin_path(pin));
    }

    // ------------------------------------------------------------------------
    // Raw-frame helpers: a normal socket cannot lie about the UDP length.
    // ------------------------------------------------------------------------

    const ETH_P_IP: u16 = 0x0800;
    const ETH_P_ALL: u16 = 0x0003;

    fn loopback_index() -> i32 {
        let name = std::ffi::CString::new("lo").expect("interface name");
        // Safety: `name` is a valid NUL-terminated string for the duration.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        assert!(index != 0, "lo must exist");
        index as i32
    }

    fn raw_socket() -> i32 {
        // Safety: a plain socket/bind pair with a fully initialised address.
        unsafe {
            let fd = libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW,
                i32::from(ETH_P_ALL.to_be()),
            );
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let mut addr: libc::sockaddr_ll = std::mem::zeroed();
            addr.sll_family = libc::AF_PACKET as u16;
            addr.sll_protocol = ETH_P_ALL.to_be();
            addr.sll_ifindex = loopback_index();
            let rc = libc::bind(
                fd,
                (&addr as *const libc::sockaddr_ll).cast(),
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            );
            assert!(rc == 0, "bind: {}", std::io::Error::last_os_error());
            fd
        }
    }

    fn send_frame(fd: i32, bytes: &[u8]) {
        // Safety: `bytes` outlives the call and the address is fully initialised.
        let rc = unsafe {
            let mut addr: libc::sockaddr_ll = std::mem::zeroed();
            addr.sll_family = libc::AF_PACKET as u16;
            addr.sll_protocol = ETH_P_IP.to_be();
            addr.sll_ifindex = loopback_index();
            addr.sll_halen = 6;
            addr.sll_addr[..6].copy_from_slice(&[0x02, 0, 0, 0, 0, 0x02]);
            libc::sendto(
                fd,
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
                (&addr as *const libc::sockaddr_ll).cast(),
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        assert!(rc >= 0, "sendto: {}", std::io::Error::last_os_error());
    }

    /// Every frame seen in `millis` whose DNS header has the response bit set,
    /// with the lengths the IP and UDP headers publish.
    struct Reply {
        frame_len: usize,
        ip_total_len: usize,
        udp_len: usize,
        dns_offset: usize,
    }

    fn collect_replies(fd: i32, millis: u64) -> Vec<Reply> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(millis);
        let mut replies = Vec::new();
        let mut buf = [0u8; 4096];
        while tokio::time::Instant::now() < deadline {
            let tv = libc::timeval {
                tv_sec: 0,
                tv_usec: 50_000,
            };
            // Safety: `tv` outlives the call and `buf` is sized by `buf.len()`.
            let n = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&tv as *const libc::timeval).cast(),
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
                libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0)
            };
            if n < 0 {
                continue;
            }
            let frame = &buf[..n as usize];
            if frame.len() < 14 + 20 + 8 + 12
                || u16::from_be_bytes([frame[12], frame[13]]) != ETH_P_IP
                // IPv4 header protocol: only UDP frames carry a DNS reply. An
                // ICMP port-unreachable quoting the refused query is IPv4 too,
                // and its quoted bytes would otherwise be read as DNS.
                || frame[14 + 9] != 17
            {
                continue;
            }
            let ihl = usize::from(frame[14] & 0x0F) * 4;
            let dns_offset = 14 + ihl + 8;
            if frame.len() < dns_offset + 12 {
                continue;
            }
            if u16::from_be_bytes([frame[dns_offset + 2], frame[dns_offset + 3]]) & 0x8000 == 0 {
                continue;
            }
            let udp_offset = 14 + ihl;
            replies.push(Reply {
                frame_len: frame.len(),
                ip_total_len: usize::from(u16::from_be_bytes([frame[16], frame[17]])),
                udp_len: usize::from(u16::from_be_bytes([
                    frame[udp_offset + 4],
                    frame[udp_offset + 5],
                ])),
                dns_offset,
            });
        }
        replies
    }

    /// An IPv4/UDP frame carrying `dns`, with `claimed_udp_len` written into the
    /// UDP header whatever the frame actually holds.
    fn frame_with_udp_len(port: u16, claimed_udp_len: u16, dns: &[u8]) -> Vec<u8> {
        let mut out = vec![0x02, 0, 0, 0, 0, 0x02, 0x02, 0, 0, 0, 0, 0x01];
        out.extend_from_slice(&ETH_P_IP.to_be_bytes());

        let ip_total_len = (20 + 8 + dns.len()) as u16;
        let mut ip = vec![0x45, 0];
        ip.extend_from_slice(&ip_total_len.to_be_bytes());
        ip.extend_from_slice(&0u16.to_be_bytes()); // id
        ip.extend_from_slice(&0u16.to_be_bytes()); // frag
        ip.extend_from_slice(&[64, 17]); // ttl, protocol
        ip.extend_from_slice(&0u16.to_be_bytes()); // checksum placeholder
        ip.extend_from_slice(&[127, 0, 0, 1]); // saddr
        ip.extend_from_slice(&[127, 0, 0, 1]); // daddr
        let mut sum = 0u32;
        for pair in ip.as_chunks::<2>().0 {
            sum += u32::from(u16::from_be_bytes(*pair));
        }
        sum = (sum & 0xFFFF) + (sum >> 16);
        sum = (sum & 0xFFFF) + (sum >> 16);
        ip[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        out.extend_from_slice(&ip);

        out.extend_from_slice(&12345u16.to_be_bytes()); // source port
        out.extend_from_slice(&port.to_be_bytes()); // destination port
        out.extend_from_slice(&claimed_udp_len.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // UDP checksum
        out.extend_from_slice(dns);
        out
    }

    /// A header-only query: QR=0, QDCOUNT=1, AN=NS=AR=0, RD=1.
    fn bare_query_header() -> Vec<u8> {
        let mut dns = Vec::new();
        dns.extend_from_slice(&0x1234u16.to_be_bytes());
        dns.extend_from_slice(&0x0100u16.to_be_bytes());
        dns.extend_from_slice(&1u16.to_be_bytes());
        dns.extend_from_slice(&0u16.to_be_bytes());
        dns.extend_from_slice(&0u16.to_be_bytes());
        dns.extend_from_slice(&0u16.to_be_bytes());
        dns
    }

    #[test]
    #[ignore]
    fn acl_disabled_serves_cache() {
        let port: u16 = 5711;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-disabled-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = AclConfig {
            enabled: false,
            default: AclDefault::Allow,
            allow: Vec::new(),
            deny: Vec::new(),
            action: AclAction::Refuse,
        };
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "disabled.example.");

        // With no policy to enforce the ACL stage dispatches on the Ethernet
        // type alone; both families must still reach the cache.
        let v4 = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("disabled.example.", 0x5580),
        )
        .expect("ACL disabled must still hit the IPv4 cache");
        let mut expected_v4 = cached_reply("disabled.example.");
        expected_v4[..2].copy_from_slice(&0x5580u16.to_be_bytes());
        assert_eq!(
            v4, expected_v4,
            "the idle ACL IPv4 hit must replay the cached reply"
        );

        let v6 = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("disabled.example.", 0x5581),
        )
        .expect("ACL disabled must still hit the IPv6 cache");
        let mut expected_v6 = cached_reply("disabled.example.");
        expected_v6[..2].copy_from_slice(&0x5581u16.to_be_bytes());
        assert_eq!(
            v6, expected_v6,
            "the idle ACL IPv6 hit must replay the cached reply"
        );

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_refuse_answers_a_cached_name() {
        let port: u16 = 5701;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-refuse-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "cached.example.");

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("cached.example.", 0x5555),
        )
        .expect("kernel should answer REFUSED");
        assert_refused(&reply);
        let snapshot = wait_for_stats(&stats, |s| s.acl_refused >= 1);
        assert!(snapshot.acl_refused >= 1);

        let mut rrl = manager.take_rrl();
        let mut policy = doggy_dns_basic::rrl::RrlConfig {
            enabled: true,
            errors_per_second: 1,
            slip: 1,
            window_secs: 1,
            ..Default::default()
        };
        let socket = UdpSocket::bind("127.0.0.2:0").expect("bind denied client");
        for log_only in [true, false] {
            policy.log_only = log_only;
            rrl.apply(&policy.compile().expect("error policy"))
                .expect("sync error policy");
            for id in 0..64 {
                socket
                    .send_to(&query("cached.example.", id), ("127.0.0.1", port))
                    .expect("send");
            }
            let limited = wait_for_stats(&stats, |s| {
                if log_only {
                    s.rrl_logged > 0
                } else {
                    s.rrl_dropped > 0
                }
            });
            if log_only {
                assert!(limited.rrl_logged > 0);
                assert_eq!(limited.rrl_dropped, 0);
            } else {
                assert!(limited.rrl_dropped > 0);
                assert_eq!(limited.rrl_truncated, 0);
            }
        }
        drop(rrl);
        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_refuses_a_non_query_opcode_from_a_denied_client() {
        let port: u16 = 5732;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-opcode-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        // The name is cached so only the ACL gate can keep a non-QUERY opcode
        // from being served by the cache.
        insert_cached(&mut cache, "notify.example.");

        let notify = query_with_opcode("notify.example.", 0x5571, OpCode::Notify);
        let reply = send_from("127.0.0.2:0", &format!("127.0.0.1:{port}"), &notify)
            .expect("denied non-QUERY opcode must be refused in kernel");
        assert_refused(&reply);
        assert_eq!(&reply[..2], &0x5571u16.to_be_bytes(), "the id is kept");
        let flags = u16::from_be_bytes([reply[2], reply[3]]);
        assert_eq!(
            (flags >> 11) & 0x0F,
            4,
            "the refusal echoes the NOTIFY opcode"
        );
        let snapshot = wait_for_stats(&stats, |snapshot| snapshot.acl_refused >= 1);
        assert!(snapshot.acl_refused >= 1);
        assert_eq!(
            snapshot.hit, 0,
            "the ACL must refuse before the cache is consulted: {snapshot:?}"
        );

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_drop_sends_nothing() {
        let port: u16 = 5702;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-drop-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Drop);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("drop.example.", 0x5556),
        );
        assert!(reply.is_none(), "drop must not answer");
        let snapshot = wait_for_stats(&stats, |s| s.acl_dropped >= 1);
        assert!(snapshot.acl_dropped >= 1);

        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_drop_sends_nothing_ipv6() {
        let port: u16 = 5710;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-drop6-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Drop);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("drop6.example.", 0x5561),
        );
        assert!(reply.is_none(), "drop must not answer IPv6");
        let snapshot = wait_for_stats(&stats, |s| s.acl_dropped >= 1);
        assert!(snapshot.acl_dropped >= 1);

        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_allow_hits_and_deny_wins_over_allow() {
        let port: u16 = 5703;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-allow-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(
            AclDefault::Allow,
            &["127.0.0.0/8"],
            &["127.0.0.2/32"],
            AclAction::Refuse,
        );
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "allow.example.");

        let denied = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query("allow.example.", 0x5557),
        )
        .expect("deny must win over allow");
        assert_refused(&denied);

        let allowed = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("allow.example.", 0x5558),
        )
        .expect("allowed client should hit the cache");
        let message = Message::from_vec(&allowed).expect("parse hit");
        assert_eq!(message.metadata.response_code, ResponseCode::NoError);

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_dynamic_apply_flips_a_cached_name() {
        let port: u16 = 5704;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-dyn-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let open = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &open, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "flip.example.");

        let first = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x5559),
        )
        .expect("open policy should hit");
        assert_eq!(
            Message::from_vec(&first)
                .expect("parse")
                .metadata
                .response_code,
            ResponseCode::NoError
        );

        let mut acl_maps = manager.take_acl();
        let closed = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        acl_maps
            .apply(&closed.compile().expect("policy compiles"))
            .expect("apply closed policy");

        let second = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x555A),
        )
        .expect("closed policy refuses even a cached name");
        assert_refused(&second);

        acl_maps
            .apply(&open.compile().expect("policy compiles"))
            .expect("apply open policy");
        let third = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("flip.example.", 0x555B),
        )
        .expect("open policy hits again");
        assert_eq!(
            Message::from_vec(&third)
                .expect("parse")
                .metadata
                .response_code,
            ResponseCode::NoError
        );

        drop(acl_maps);
        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_edns_query_from_denied_client_reaches_userspace() {
        let port: u16 = 5705;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-edns-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let _manager = attach(&config_for(&pin), port, &acl, &lock);

        let listener = UdpSocket::bind(("127.0.0.1", port)).expect("bind dns port");
        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let mut message = Message::new(0x555C, MessageType::Query, OpCode::Query);
        let mut question = Query::new();
        question.set_name(Name::from_str("edns.example.").expect("name"));
        message.add_query(question);
        let mut edns = Edns::new();
        edns.set_max_payload(1232);
        message.set_edns(edns);
        let bytes = message.to_vec().expect("serialize");

        let socket = UdpSocket::bind("127.0.0.2:0").expect("sender");
        socket
            .send_to(&bytes, ("127.0.0.1", port))
            .expect("send EDNS query");
        let mut buf = [0u8; 2048];
        let (len, _) = listener
            .recv_from(&mut buf)
            .expect("denied EDNS query must reach userspace");
        assert_eq!(&buf[..len], bytes.as_slice());

        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_allowed_ipv6_hits_the_v6_cache() {
        let port: u16 = 5708;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-v6-hit-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "v6allow.example.");

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6allow.example.", 0x555E),
        )
        .expect("an allowed IPv6 query should hit the v6 cache");
        let mut expected = cached_reply("v6allow.example.");
        expected[..2].copy_from_slice(&0x555Eu16.to_be_bytes());
        assert_eq!(
            reply, expected,
            "the allowed IPv6 hit must replay the cached reply"
        );
        let snapshot = wait_for_stats(&stats, |snapshot| snapshot.hit >= 1);
        assert_eq!(snapshot.hit, 1, "IPv6 ACL hit counter: {snapshot:?}");

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_allow_hits_and_deny_wins_for_ipv6() {
        let port: u16 = 5709;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-v6-cidr-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Allow everything, then deny the only source address we can use:
        // deny must win, exactly as it does on the IPv4 tries.
        let deny = policy(
            AclDefault::Allow,
            &["::/0"],
            &["::1/128"],
            AclAction::Refuse,
        );
        let mut manager = attach(&config_for(&pin), port, &deny, &lock);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "v6cidr.example.");

        let refused = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6cidr.example.", 0x555F),
        )
        .expect("deny must win over allow for IPv6");
        assert_refused(&refused);

        // Dropping the deny rule leaves the allow rule, so the same cached
        // name now hits in kernel.
        let mut acl_maps = manager.take_acl();
        let allow = policy(AclDefault::Allow, &["::/0"], &[], AclAction::Refuse);
        acl_maps
            .apply(&allow.compile().expect("allow policy compiles"))
            .expect("apply the allow-only policy");
        let hit = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6cidr.example.", 0x5560),
        )
        .expect("the allowed IPv6 client should hit the cache");
        assert_eq!(
            Message::from_vec(&hit)
                .expect("parse hit")
                .metadata
                .response_code,
            ResponseCode::NoError
        );

        drop(acl_maps);
        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    #[test]
    #[ignore]
    fn acl_refuses_ipv6() {
        let port: u16 = 5706;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-v6-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach(&config_for(&pin), port, &acl, &lock);
        let mut cache = manager.take_cache();
        // The ACL runs before the cache: a v6 entry must not answer a denied
        // client.
        insert_cached(&mut cache, "v6acl.example.");

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6acl.example.", 0x555D),
        )
        .expect("IPv6 refusal should be answered in kernel");
        assert_refused(&reply);

        drop(cache);
        drop(manager);
        cleanup(&pin);
    }

    /// A frame whose UDP length claims more payload than it carries must not
    /// draw a kernel `REFUSED`: the reply keeps the query's payload and
    /// publishes its length, so it would claim bytes past the end of the frame.
    /// The packet goes to userspace instead — an over-long message it refuses
    /// under the same policy, and a frame that under-delivers on its own claim
    /// the IP stack drops before userspace sees it.
    #[test]
    #[ignore]
    fn acl_refuse_needs_the_claimed_length_inside_the_frame() {
        let port: u16 = 5731;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-overclaim-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let manager = attach(&config_for(&pin), port, &acl, &lock);

        // The control proves the kernel refusal path is live, so "no reply"
        // below cannot be a program that failed to load.
        let control = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query("overclaim.example.", 0x5570),
        )
        .expect("a well-formed query from a denied client is refused in kernel");
        assert_refused(&control);

        let fd = raw_socket();
        // A truthful length is refused, which pins the shape the overclaimed
        // frames must not produce.
        let truthful = overclaim_query();
        send_frame(
            fd,
            &frame_with_udp_len(port, (8 + truthful.len()) as u16, &truthful),
        );
        let honest = collect_replies(fd, 500);
        assert!(
            !honest.is_empty(),
            "the truthful frame is refused in kernel"
        );
        assert_lengths_fit(&honest);

        // Below the plain-query cap but above what the frame carries: the cap
        // lets this through, so only the containment check stands between it
        // and a reply publishing 192 payload bytes over a 12-byte message.
        send_frame(fd, &frame_with_udp_len(port, 8 + 192, &bare_query_header()));
        assert_lengths_fit(&collect_replies(fd, 500));

        // Above the plain-query cap entirely.
        send_frame(fd, &frame_with_udp_len(port, 1500, &bare_query_header()));
        assert_lengths_fit(&collect_replies(fd, 500));

        // Safety: `fd` came from `raw_socket` and is not used again.
        unsafe { libc::close(fd) };
        drop(manager);
        cleanup(&pin);
    }

    /// No captured frame may publish a length past its own end.
    fn assert_lengths_fit(replies: &[Reply]) {
        for reply in replies {
            assert!(
                14 + reply.ip_total_len <= reply.frame_len,
                "a refusal published an IP length past the end of a {} byte frame: \
                 ip_total_len={} udp_len={}",
                reply.frame_len,
                reply.ip_total_len,
                reply.udp_len,
            );
            // `dns_offset` already counts the UDP header and `udp_len` counts it
            // too, so the payload ends at `dns_offset + udp_len - UDP_HDR_LEN`.
            assert!(
                reply.dns_offset + reply.udp_len.saturating_sub(8) <= reply.frame_len,
                "a refusal published a UDP length past the end of a {} byte frame: \
                 ip_total_len={} udp_len={}",
                reply.frame_len,
                reply.ip_total_len,
                reply.udp_len,
            );
        }
    }

    /// A header plus a one-label question: 12 + 1 + 3 + 1 + 4 = 21 bytes.
    fn overclaim_query() -> Vec<u8> {
        let mut dns = bare_query_header();
        dns.extend_from_slice(&[3, b'a', b'b', b'c', 0]);
        dns.extend_from_slice(&1u16.to_be_bytes()); // QTYPE A
        dns.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
        dns
    }
}
