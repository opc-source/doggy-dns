#![allow(clippy::disallowed_methods)]

// Requires Linux + root (bpffs pin).
// Run with: sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test purge_test -- --ignored --nocapture

#[cfg(target_os = "linux")]
mod linux_tests {
    use doggy_dns_xdp::cache::now_ktime_ns;
    use doggy_dns_xdp::cache::{DnsCacheMap, PurgeFilter, make_cache_key, name_hash};
    use doggy_dns_xdp::middleware::compute_cache_entry;
    use hickory_proto::rr::Name;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::str::FromStr;

    const MAP_ENTRIES: u32 = 256;

    struct Fixture {
        cache: DnsCacheMap,
        pin: PathBuf,
        _ebpf: aya::Ebpf,
    }

    fn setup(tag: &str) -> Fixture {
        let pin = PathBuf::from(format!(
            "/sys/fs/bpf/doggy-dns-purge-{}-{tag}",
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

    fn write(cache: &mut DnsCacheMap, name: &str, qtype: u16) {
        let name = Name::from_str(name).expect("valid name");
        let (key, value) = compute_cache_entry(
            &name,
            qtype,
            1,
            0,
            0,
            false,
            0,
            &[0u8; 12],
            Some(30),
            30,
            30,
            now_ktime_ns(),
        )
        .expect("cache entry");
        cache.insert(&key, &value).expect("insert entry");
    }

    #[test]
    #[ignore] // Requires root, Linux, bpffs.
    fn purge_removes_only_filtered_entries() {
        let mut f = setup("filtered");
        write(&mut f.cache, "a.example.com.", 1);
        write(&mut f.cache, "a.example.com.", 28);
        write(&mut f.cache, "a.example.com.", 15);
        write(&mut f.cache, "b.example.com.", 1);

        let filter = PurgeFilter {
            name_hashes: [name_hash(
                &Name::from_str("a.example.com.").expect("valid name"),
            )]
            .into_iter()
            .collect::<HashSet<_>>(),
            qtypes: [1u16, 28].into_iter().collect(),
        };
        assert_eq!(
            f.cache.purge(Some(&filter)).expect("purge"),
            2,
            "A + AAAA of a"
        );

        let a_a = make_cache_key(&Name::from_str("a.example.com.").expect("n"), 1, 1, 0, 0);
        let a_mx = make_cache_key(&Name::from_str("a.example.com.").expect("n"), 15, 1, 0, 0);
        let b_a = make_cache_key(&Name::from_str("b.example.com.").expect("n"), 1, 1, 0, 0);
        assert!(f.cache.get(&a_a).expect("get").is_none());
        assert!(
            f.cache.get(&a_mx).expect("get").is_some(),
            "unrequested type stays"
        );
        assert!(
            f.cache.get(&b_a).expect("get").is_some(),
            "other name stays"
        );

        assert_eq!(
            f.cache.purge(None).expect("purge all"),
            2,
            "remaining entries"
        );
        assert!(f.cache.get(&b_a).expect("get").is_none());
        let _ = std::fs::remove_file(&f.pin);
    }

    #[test]
    #[ignore]
    fn purge_tolerates_missing_entries() {
        let mut f = setup("repeat");
        write(&mut f.cache, "c.example.com.", 1);
        assert_eq!(f.cache.purge(None).expect("first purge"), 1);
        assert_eq!(f.cache.purge(None).expect("second purge"), 0);
        let _ = std::fs::remove_file(&f.pin);
    }
}
