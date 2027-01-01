use super::*;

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
