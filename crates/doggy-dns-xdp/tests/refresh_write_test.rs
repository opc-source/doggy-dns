#![allow(clippy::disallowed_methods)]

// Requires Linux + root (bpffs pin).
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test refresh_write_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_basic::XdpConfig;
    use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, resolve_in_process};
    use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
    use doggy_dns_plugin::authority_chain::AuthorityChain;
    use doggy_dns_plugin::builtin::forward::ForwardAuthority;
    use doggy_dns_testutil::{
        MockZoneHandler, authoritative_authority, external_authority, external_negative_soa,
        test_soa,
    };
    use doggy_dns_xdp::cache::{DnsCacheMap, make_cache_key, now_ktime_ns};
    use doggy_dns_xdp::middleware::{XdpCacheMiddleware, compute_cache_entry};
    use doggy_dns_xdp::types::FLAG_NEGATIVE;
    use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
    use hickory_proto::rr::rdata::A;
    use hickory_proto::rr::{Name, RData, Record, RecordType};
    use hickory_server::zone_handler::{LookupControlFlow, LookupError, ZoneType};
    use std::net::{Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::UdpSocket;

    const MAP_ENTRIES: u32 = 256;

    struct Fixture {
        cache: DnsCacheMap,
        pin: PathBuf,
        _ebpf: aya::Ebpf,
    }

    fn setup(tag: &str) -> Fixture {
        let pin = PathBuf::from(format!(
            "/sys/fs/bpf/doggy-dns-refresh-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&pin);
        let elf_bytes = include_bytes!(env!("XDP_EBPF_ELF"));
        let mut ebpf = aya::EbpfLoader::new()
            .map_max_entries("DNS_CACHE", MAP_ENTRIES)
            .map_pin_path("DNS_CACHE", pin.clone())
            .load(elf_bytes)
            .expect("load the eBPF ELF (needs root)");
        let map = ebpf.take_map("DNS_CACHE").expect("DNS_CACHE map");
        let cache = DnsCacheMap::from_map(map).expect("wrap DNS_CACHE");
        Fixture {
            cache,
            pin,
            _ebpf: ebpf,
        }
    }

    async fn spawn_mock() -> SocketAddr {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind mock upstream");
        let addr = socket.local_addr().expect("mock upstream addr");
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, src)) = socket.recv_from(&mut buf).await {
                let Ok(request) = Message::from_vec(&buf[..n]) else {
                    continue;
                };
                let Some(query) = request.queries.first().cloned() else {
                    continue;
                };
                let mut response =
                    Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
                response.metadata.recursion_available = true;
                response.add_query(query.clone());
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    30,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 9))),
                ));
                let _ = socket
                    .send_to(&response.to_vec().expect("encode mock response"), src)
                    .await;
            }
        });
        addr
    }

    /// Concurrent writers on different worker descriptors must never leave a
    /// torn value: readers only ever observe one complete tagged payload.
    #[test]
    #[ignore] // Requires root, Linux, bpffs.
    fn concurrent_inserts_never_tear_a_live_value() {
        let f = setup("concurrent-write");
        let key = make_cache_key(
            &Name::from_str("race.example.com.").expect("name"),
            1,
            1,
            0,
            0,
        );
        let mut writer_a = f.cache.try_clone().expect("clone writer A");
        let mut writer_b = f.cache.try_clone().expect("clone writer B");
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_done = Arc::clone(&done);
        let mut reader = f.cache.try_clone().expect("clone reader");

        let reader_thread = std::thread::spawn(move || {
            while !reader_done.load(std::sync::atomic::Ordering::Relaxed) {
                let Some(value) = reader.get(&key).expect("read entry") else {
                    continue;
                };
                let fill = value.expires_at as u8;
                assert!(
                    value.resp_data[..value.resp_len as usize]
                        .iter()
                        .all(|&byte| byte == fill),
                    "observed a torn value (fill {fill:#x}, len {})",
                    value.resp_len
                );
            }
        });

        let writer_a_thread = std::thread::spawn(move || {
            for _ in 0..2_000 {
                let bytes = [0xAAu8; 64];
                let value =
                    doggy_dns_xdp::types::CacheValue::new_positive(&bytes, 0xAAAA, 0, false)
                        .expect("fits cache");
                writer_a.insert(&key, &value).expect("insert A");
            }
        });
        let writer_b_thread = std::thread::spawn(move || {
            for _ in 0..2_000 {
                let bytes = [0xBBu8; 64];
                let value =
                    doggy_dns_xdp::types::CacheValue::new_positive(&bytes, 0xBBBB, 0, false)
                        .expect("fits cache");
                writer_b.insert(&key, &value).expect("insert B");
            }
        });

        writer_a_thread.join().expect("writer A");
        writer_b_thread.join().expect("writer B");
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        reader_thread.join().expect("reader");
        let _ = std::fs::remove_file(&f.pin);
    }

    /// The refresh strategy's core promise: an in-process resolution through
    /// the full handler pipeline overwrites a live XDP entry. Userspace never
    /// reads the map on the request path, so the stale entry below must be
    /// replaced by the fresh answer, not replayed or left to its TTL.
    #[tokio::test]
    #[ignore] // Requires root, Linux, bpffs.
    async fn refresh_rewrites_the_xdp_entry() {
        let mut f = setup("rewrite");
        let name = Name::from_str("rewrite.example.com.").expect("name");

        let (key, stale) = compute_cache_entry(
            &name,
            1,
            1,
            0,
            0,
            false,
            0,
            &[0u8; 12],
            Some(300),
            300,
            30,
            now_ktime_ns(),
        )
        .expect("cache entry");
        f.cache.insert(&key, &stale).expect("insert stale entry");

        let upstream = spawn_mock().await;
        let forward = ForwardAuthority::forward_new(
            vec![upstream],
            128,
            Duration::from_secs(30),
            Duration::from_secs(60),
        )
        .await
        .expect("forward authority");
        let zone_handler: Arc<dyn AuthorityHandler> =
            Arc::new(ZoneAuthority::external(Arc::new(forward)));
        let chain = AuthorityChain::new(vec![("forward".to_string(), zone_handler)]);
        let mut reader = f.cache.try_clone().expect("dup map handle");
        let middleware = XdpCacheMiddleware::new(f.cache, &Default::default());
        let handler = DoggyDnsHandler::new(
            vec![Arc::new(middleware)],
            Arc::new(chain),
            true,
            AnswerRotation::new(false),
        );

        let resolution = resolve_in_process(&handler, &name, RecordType::A, None).await;
        assert_eq!(resolution.rcode, ResponseCode::NoError);
        assert_eq!(resolution.answers.len(), 1);

        let entry = reader
            .get(&key)
            .expect("get")
            .expect("the entry must still exist");
        assert_ne!(
            entry.resp_len, stale.resp_len,
            "the stale payload must be replaced"
        );
        let message = Message::from_vec(&entry.resp_data[..entry.resp_len as usize])
            .expect("cached payload is a DNS message");
        assert_eq!(message.answers.len(), 1);
        assert_eq!(message.answers[0].data.to_string(), "192.0.2.9");
        assert!(entry.expires_at > now_ktime_ns());
        let _ = std::fs::remove_file(&f.pin);
    }

    /// The entry deadline is capped by `positive_ttl`; the replay itself keeps
    /// the TTLs the reply was recorded with, exactly like `negative_ttl`.
    #[tokio::test]
    #[ignore] // Requires root, Linux, bpffs.
    async fn handler_pipeline_caps_positive_ttl() {
        let f = setup("clamp");
        let name = Name::from_str("clamp.example.com.").expect("name");

        let upstream = spawn_mock().await;
        let forward = ForwardAuthority::forward_new(
            vec![upstream],
            128,
            Duration::from_secs(30),
            Duration::from_secs(60),
        )
        .await
        .expect("forward authority");
        let zone_handler: Arc<dyn AuthorityHandler> =
            Arc::new(ZoneAuthority::external(Arc::new(forward)));
        let chain = AuthorityChain::new(vec![("forward".to_string(), zone_handler)]);
        let mut reader = f.cache.try_clone().expect("dup map handle");
        let config = XdpConfig {
            positive_ttl: 5,
            ..Default::default()
        };
        let middleware = XdpCacheMiddleware::new(f.cache, &config);
        let handler = DoggyDnsHandler::new(
            vec![Arc::new(middleware)],
            Arc::new(chain),
            true,
            AnswerRotation::new(false),
        );

        let resolution = resolve_in_process(&handler, &name, RecordType::A, None).await;
        assert_eq!(resolution.rcode, ResponseCode::NoError);

        let key = make_cache_key(&name, 1, 1, 0, 0);
        let entry = reader.get(&key).expect("get").expect("entry");
        let remaining = entry.expires_at.saturating_sub(now_ktime_ns());
        assert!(
            remaining > 0 && remaining <= 5 * 1_000_000_000,
            "entry lifetime must be capped at 5 s, remaining {remaining} ns"
        );

        let message = Message::from_vec(&entry.resp_data[..entry.resp_len as usize])
            .expect("cached payload is a DNS message");
        assert!(
            message.answers[0].ttl > 5,
            "the stored reply keeps its recorded TTL, got {}",
            message.answers[0].ttl
        );
        let _ = std::fs::remove_file(&f.pin);
    }

    /// A NODATA is structurally a `NoError` with no answers, so the cache value
    /// alone cannot tell it apart from an empty positive reply. The outcome's
    /// `negative` bit is what marks the entry, and a kernel hit must count it as
    /// `negative_hit`.
    #[tokio::test]
    #[ignore] // Requires root, Linux, bpffs.
    async fn handler_pipeline_flags_nodata_as_negative() {
        let f = setup("nodata");
        let authority = authoritative_authority(
            MockZoneHandler::new(ZoneType::Primary, "test.", |_, _, _, _| {
                LookupControlFlow::Continue(Err(LookupError::NameExists))
            }),
            test_soa("test.", 60),
            30,
        );
        let chain = AuthorityChain::new(vec![("authority".to_string(), authority)]);
        let mut reader = f.cache.try_clone().expect("dup map handle");
        let config = XdpConfig {
            negative_ttl: 5,
            ..Default::default()
        };
        let middleware = XdpCacheMiddleware::new(f.cache, &config);
        let handler = DoggyDnsHandler::new(
            vec![Arc::new(middleware)],
            Arc::new(chain),
            true,
            AnswerRotation::new(false),
        );

        let name = Name::from_str("nodata.test.").expect("name");
        let resolution = resolve_in_process(&handler, &name, RecordType::AAAA, None).await;
        assert_eq!(resolution.rcode, ResponseCode::NoError);
        assert!(resolution.answers.is_empty());

        let key = make_cache_key(&name, 28, 1, 0, 0); // AAAA, IN
        let entry = reader.get(&key).expect("get").expect("NODATA entry");
        assert_eq!(
            entry.flags & FLAG_NEGATIVE,
            FLAG_NEGATIVE,
            "a NODATA entry must be flagged negative"
        );
        let remaining = entry.expires_at.saturating_sub(now_ktime_ns());
        assert!(
            remaining > 0 && remaining <= 5 * 1_000_000_000,
            "NODATA uses negative_ttl, remaining {remaining} ns"
        );
        let _ = std::fs::remove_file(&f.pin);
    }

    /// The resolver path reaches the same flag through `send_lookup_error`
    /// rather than the authoritative `Negative` variant.
    #[tokio::test]
    #[ignore] // Requires root, Linux, bpffs.
    async fn resolver_nodata_is_flagged_negative() {
        let f = setup("resolver-nodata");
        let chain = AuthorityChain::new(vec![(
            "forward".to_string(),
            external_authority(external_negative_soa(ResponseCode::NoError)),
        )]);
        let mut reader = f.cache.try_clone().expect("dup map handle");
        let config = XdpConfig {
            negative_ttl: 5,
            ..Default::default()
        };
        let middleware = XdpCacheMiddleware::new(f.cache, &config);
        let handler = DoggyDnsHandler::new(
            vec![Arc::new(middleware)],
            Arc::new(chain),
            true,
            AnswerRotation::new(false),
        );

        let name = Name::from_str("no-data.test.").expect("name");
        let resolution = resolve_in_process(&handler, &name, RecordType::AAAA, None).await;
        assert_eq!(resolution.rcode, ResponseCode::NoError);
        assert!(resolution.answers.is_empty());

        let key = make_cache_key(&name, 28, 1, 0, 0); // AAAA, IN
        let entry = reader.get(&key).expect("get").expect("NODATA entry");
        assert_eq!(
            entry.flags & FLAG_NEGATIVE,
            FLAG_NEGATIVE,
            "a resolver NODATA entry must be flagged negative"
        );
        let remaining = entry.expires_at.saturating_sub(now_ktime_ns());
        assert!(
            remaining > 0 && remaining <= 5 * 1_000_000_000,
            "NODATA uses negative_ttl, remaining {remaining} ns"
        );
        let _ = std::fs::remove_file(&f.pin);
    }
}
