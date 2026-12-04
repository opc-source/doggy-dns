#![allow(clippy::disallowed_methods)]

// Requires Linux + root (bpffs pin).
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test refresh_write_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, resolve_in_process};
    use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
    use doggy_dns_plugin::authority_chain::AuthorityChain;
    use doggy_dns_plugin::builtin::forward::ForwardAuthority;
    use doggy_dns_xdp::cache::{DnsCacheMap, now_ktime_ns};
    use doggy_dns_xdp::middleware::{XdpCacheMiddleware, compute_cache_entry};
    use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
    use hickory_proto::rr::rdata::A;
    use hickory_proto::rr::{Name, RData, Record, RecordType};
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
            ResponseCode::NoError,
            &[0u8; 12],
            Some(300),
            30,
            now_ktime_ns(),
        );
        f.cache.insert(&key, &stale).expect("insert stale entry");

        let upstream = spawn_mock().await;
        let forward = ForwardAuthority::new(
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

        let resolution = resolve_in_process(&handler, &name, RecordType::A).await;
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
}
