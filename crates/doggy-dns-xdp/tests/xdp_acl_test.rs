#![allow(clippy::disallowed_methods)]

// Kernel ACL tests. Require Linux, root, and XDP support on lo:
// sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::acl::{AclAction, AclConfig, AclDefault};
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
        XdpManager::new(config, port, acl).expect("load and attach XDP")
    }

    fn query(name: &str, id: u16) -> Vec<u8> {
        let mut message = Message::new(id, MessageType::Query, OpCode::Query);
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
        let key = make_cache_key(&Name::from_str(name).expect("name"), 1, 1);
        let value = CacheValue::new_positive(&cached_reply(name), now_ktime_ns() + 30_000_000_000);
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
    fn acl_refuses_ipv6() {
        let port: u16 = 5706;
        let pin = format!("/sys/fs/bpf/doggy-dns-test/acl-v6-{port}");
        cleanup(&pin);
        let lock = LO_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let acl = policy(AclDefault::Deny, &[], &[], AclAction::Refuse);
        let _manager = attach(&config_for(&pin), port, &acl, &lock);

        let reply = send_from(
            "[::1]:0",
            &format!("[::1]:{port}"),
            &query("v6acl.example.", 0x555D),
        )
        .expect("IPv6 refusal should be answered in kernel");
        assert_refused(&reply);

        cleanup(&pin);
    }
}
