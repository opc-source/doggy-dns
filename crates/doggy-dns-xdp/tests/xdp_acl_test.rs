#![allow(clippy::disallowed_methods)]

// Kernel ACL tests. Require Linux, root, and XDP support on lo:
// sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
    use doggy_dns_xdp::cache::{DnsCacheMap, make_cache_key, now_ktime_ns};
    use doggy_dns_xdp::types::CacheValue;
    use doggy_dns_xdp_abi::AclRuntimeConfig;
    use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::Name;
    use std::net::UdpSocket;
    use std::str::FromStr;
    use std::time::Duration;

    #[path = "helpers.rs"]
    mod helpers;
    use helpers::*;

    fn policy(default: AclDefault, allow: &[&str], deny: &[&str], action: AclAction) -> AclConfig {
        AclConfig {
            enabled: true,
            default,
            allow: allow.iter().map(|rule| (*rule).to_string()).collect(),
            deny: deny.iter().map(|rule| (*rule).to_string()).collect(),
            action,
        }
    }

    fn insert_cached(cache: &mut DnsCacheMap, name: &str) {
        let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1, 0, 0);
        let value = CacheValue::new_positive(
            &response_bytes(name, ResponseCode::NoError),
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

    #[test]
    #[ignore]
    fn acl_bypass_state_routes_to_userspace() {
        let port: u16 = 5707;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-bypass-{port}");
        cleanup(&pin);
        let open = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &open);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "bypass.example.");

        // Steady enabled policy: the cache answers.
        let hit = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("bypass.example.", 0x5560),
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
        let query_bytes = query_named("bypass.example.", 0x5561);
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
        let v6_query = query_named("bypass.example.", 0x5563);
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
            &query_named("bypass.example.", 0x5562),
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

    // ------------------------------------------------------------------------
    // Raw-frame helpers: a normal socket cannot lie about the UDP length.
    // ------------------------------------------------------------------------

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
        while tokio::time::Instant::now() < deadline {
            let Some(frame) = recv_tapped_frame(fd) else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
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
        let acl = AclConfig {
            enabled: false,
            default: AclDefault::Allow,
            allow: Vec::new(),
            deny: Vec::new(),
            action: AclAction::Refuse,
        };
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "disabled.example.");

        // With no policy to enforce the ACL stage dispatches on the Ethernet
        // type alone; both families must still reach the cache.
        let v4 = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("disabled.example.", 0x5580),
        )
        .expect("ACL disabled must still hit the IPv4 cache");
        let mut expected_v4 = response_bytes("disabled.example.", ResponseCode::NoError);
        expected_v4[..2].copy_from_slice(&0x5580u16.to_be_bytes());
        assert_eq!(
            v4, expected_v4,
            "the idle ACL IPv4 hit must replay the cached reply"
        );

        let v6 = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query_named("disabled.example.", 0x5581),
        )
        .expect("ACL disabled must still hit the IPv6 cache");
        let mut expected_v6 = response_bytes("disabled.example.", ResponseCode::NoError);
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "cached.example.");

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query_named("cached.example.", 0x5555),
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
                    .send_to(&query_named("cached.example.", id), ("127.0.0.1", port))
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Drop);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let stats = manager.take_stats();

        let reply = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query_named("drop.example.", 0x5556),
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Drop);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let stats = manager.take_stats();

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query_named("drop6.example.", 0x5561),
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
        let acl = policy(
            AclDefault::Allow,
            &["127.0.0.0/8"],
            &["127.0.0.2/32"],
            AclAction::Refuse,
        );
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "allow.example.");

        let denied = send_from(
            "127.0.0.2:0",
            &format!("127.0.0.1:{port}"),
            &query_named("allow.example.", 0x5557),
        )
        .expect("deny must win over allow");
        assert_refused(&denied);

        let allowed = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("allow.example.", 0x5558),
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
        let open = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &open);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "flip.example.");

        let first = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("flip.example.", 0x5559),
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
            &query_named("flip.example.", 0x555A),
        )
        .expect("closed policy refuses even a cached name");
        assert_refused(&second);

        acl_maps
            .apply(&open.compile().expect("policy compiles"))
            .expect("apply open policy");
        let third = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("flip.example.", 0x555B),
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let _guard = attach_lo_with_acl(&config_for(&pin), port, &acl);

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
        let acl = policy(AclDefault::Allow, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let stats = manager.take_stats();
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "v6allow.example.");

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query_named("v6allow.example.", 0x555E),
        )
        .expect("an allowed IPv6 query should hit the v6 cache");
        let mut expected = response_bytes("v6allow.example.", ResponseCode::NoError);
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
        // Allow everything, then deny the only source address we can use:
        // deny must win, exactly as it does on the IPv4 tries.
        let deny = policy(
            AclDefault::Allow,
            &["::/0"],
            &["::1/128"],
            AclAction::Refuse,
        );
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &deny);
        let mut cache = manager.take_cache();
        insert_cached(&mut cache, "v6cidr.example.");

        let refused = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query_named("v6cidr.example.", 0x555F),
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
            &query_named("v6cidr.example.", 0x5560),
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let mut manager = attach_lo_with_acl(&config_for(&pin), port, &acl);
        let mut cache = manager.take_cache();
        // The ACL runs before the cache: a v6 entry must not answer a denied
        // client.
        insert_cached(&mut cache, "v6acl.example.");

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query_named("v6acl.example.", 0x555D),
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
        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let manager = attach_lo_with_acl(&config_for(&pin), port, &acl);

        // The control proves the kernel refusal path is live, so "no reply"
        // below cannot be a program that failed to load.
        let control = send_from(
            "127.0.0.1:0",
            &format!("127.0.0.1:{port}"),
            &query_named("overclaim.example.", 0x5570),
        )
        .expect("a well-formed query from a denied client is refused in kernel");
        assert_refused(&control);

        let fd = open_lo_sniffer();
        // A truthful length is refused, which pins the shape the overclaimed
        // frames must not produce.
        let truthful = overclaim_query();
        send_frame_on_lo(
            &udp_frame_with_claimed_len(12345, port, &truthful, (8 + truthful.len()) as u16),
            ETH_P_IP,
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
        send_frame_on_lo(
            &udp_frame_with_claimed_len(12345, port, &bare_query_header(), 8 + 192),
            ETH_P_IP,
        );
        assert_lengths_fit(&collect_replies(fd, 500));

        // Above the plain-query cap entirely.
        send_frame_on_lo(
            &udp_frame_with_claimed_len(12345, port, &bare_query_header(), 1500),
            ETH_P_IP,
        );
        assert_lengths_fit(&collect_replies(fd, 500));

        // Safety: `fd` came from `open_lo_sniffer` and is not used again.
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
