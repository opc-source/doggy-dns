use super::*;

fn subscribe(ledger: &SubscriptionLedger, service: &str, last_used: i64, confirmed: bool) {
    ledger.lock().subscribed.insert(
        service.to_string(),
        SubscriptionEntry {
            last_used,
            confirmed,
        },
    );
}

#[tokio::test]
async fn subscription_ledger_is_bounded() {
    assert_eq!(
        SubscriptionLedger::default().lock().limit,
        PLUGIN_DEFAULT_MAX_SUBSCRIPTIONS
    );
    let ledger = SubscriptionLedger::with_limit(8);
    let mut armed = 0usize;
    for index in 0..16 {
        let name = format!("svc-{index}");
        if ledger.arm(&name, || async { Ok::<(), &'static str>(()) }) {
            armed += 1;
        }
    }
    assert_eq!(armed, 8);
    assert!(!ledger.arm("overflow", || async { Ok::<(), &'static str>(()) }));
    assert_eq!(ledger.lock().occupied(), 8);
}

#[test]
fn idle_eviction_can_be_bounded_per_sweep() {
    let ledger = SubscriptionLedger::with_limit(8);
    for index in 0..5 {
        subscribe(&ledger, &format!("svc-{index}"), 10, false);
    }
    let first = ledger.take_idle(100, 50, 2);
    assert_eq!(first.len(), 2);
    assert_eq!(ledger.lock().occupied(), 5);
    let second = ledger.take_idle(100, 50, 10);
    assert_eq!(second.len(), 3);
    assert_eq!(
        ledger.lock().occupied(),
        5,
        "retiring names keep their slots"
    );
}

#[test]
fn idle_subscriptions_are_removed_and_retired() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "old", 10, false);
    subscribe(&ledger, "fresh", 100, false);
    subscribe(&ledger, "edge", 50, false);

    let expired = ledger.take_idle(100, 50, usize::MAX);
    assert!(expired.contains(&"old".to_string()));
    assert!(expired.contains(&"edge".to_string()));
    assert!(!expired.contains(&"fresh".to_string()));
    assert!(!ledger.contains("old"));
    assert!(ledger.contains("fresh"));
    assert!(ledger.is_retiring("old"));
    assert!(ledger.is_retiring("edge"));

    // A retiring name cannot be re-armed until its unsubscribe finishes.
    assert!(!ledger.arm("old", || async { Ok::<(), &'static str>(()) }));
    drop(ledger.retiring_guard("old".to_string()));
    drop(ledger.retiring_guard("edge".to_string()));
    assert!(!ledger.is_retiring("old"));
}

#[tokio::test]
async fn retiring_subscriptions_still_occupy_the_limit() {
    let ledger = SubscriptionLedger::with_limit(2);
    subscribe(&ledger, "old", 10, true);
    let expired = ledger.take_idle(100, 50, usize::MAX);
    assert_eq!(expired, vec!["old".to_string()]);
    assert!(ledger.is_retiring("old"));

    assert!(ledger.arm("first", || async { Ok::<(), &'static str>(()) }));
    assert!(
        !ledger.arm("second", || async { Ok::<(), &'static str>(()) }),
        "a retiring name still holds its slot until unsubscribe completes"
    );
    assert_eq!(ledger.lock().occupied(), 2);

    drop(ledger.retiring_guard("old".to_string()));
    assert!(ledger.arm("second", || async { Ok::<(), &'static str>(()) }));
}

#[test]
fn retiring_guard_clears_retiring_on_drop() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "old", 10, false);
    subscribe(&ledger, "edge", 10, false);
    let expired = ledger.take_idle(100, 50, usize::MAX);
    assert!(expired.contains(&"old".to_string()));
    let guard = ledger.retiring_guard("old".to_string());
    drop(guard);
    assert!(!ledger.is_retiring("old"));
    assert!(ledger.is_retiring("edge"));
}

#[test]
fn sweep_runs_only_above_a_quarter_of_the_cap() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "svc-0", 10, false);
    subscribe(&ledger, "svc-1", 10, false);
    assert!(!ledger.over_sweep_threshold());
    subscribe(&ledger, "svc-2", 10, false);
    assert!(ledger.over_sweep_threshold());
}

#[test]
fn sweep_threshold_counts_in_flight_slots() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "svc-0", 10, false);
    subscribe(&ledger, "svc-1", 10, false);
    assert!(!ledger.over_sweep_threshold());
    ledger.lock().in_flight.insert("svc-2".to_string(), false);
    assert!(
        ledger.over_sweep_threshold(),
        "in-flight attempts occupy ledger slots"
    );
}

#[test]
fn unconfirmed_subscriptions_need_a_confirmed_answer() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "probe", 10, false);
    assert!(!ledger.is_confirmed("probe"));
    ledger.confirm("probe");
    assert!(ledger.is_confirmed("probe"));
    assert_eq!(
        ledger.take_idle(10_000, 900, usize::MAX),
        vec!["probe".to_string()]
    );
    assert!(!ledger.is_confirmed("probe"));
}

#[test]
fn an_in_flight_confirmation_is_kept_until_the_attempt_ends() {
    let ledger = SubscriptionLedger::with_limit(8);
    ledger.lock().in_flight.insert("probe".to_string(), false);
    ledger.confirm("probe");
    let state = ledger.lock();
    assert!(state.in_flight.get("probe").is_some_and(|pending| *pending));
    assert!(!state.subscribed.contains_key("probe"));
}

#[test]
fn cache_probe_stays_open_while_a_subscription_is_in_flight() {
    let ledger = SubscriptionLedger::with_limit(8);
    ledger.lock().in_flight.insert("order".to_string(), false);
    let allowed = ledger.arm_cache_probe("order", || {
        assert!(
            !ledger.arm("order", || async { Ok::<(), &'static str>(()) }),
            "an in-flight name must not spawn a duplicate attempt"
        );
    });
    assert!(allowed);
    assert!(ledger.is_in_flight("order"));
}

#[test]
fn cache_probe_refuses_a_new_name_when_the_ledger_is_full() {
    let ledger = SubscriptionLedger::with_limit(1);
    subscribe(&ledger, "old", 0, true);
    let allowed = ledger.arm_cache_probe("new", || {
        assert!(!ledger.arm("new", || async { Ok::<(), &'static str>(()) }));
    });
    assert!(!allowed);
    assert!(!ledger.is_in_flight("new"));
}

#[test]
fn cache_probe_refuses_a_retiring_name_without_arming() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "old", 10, true);
    assert_eq!(
        ledger.take_idle(100, 50, usize::MAX),
        vec!["old".to_string()]
    );
    let armed = std::cell::Cell::new(false);
    let allowed = ledger.arm_cache_probe("old", || armed.set(true));
    assert!(!allowed);
    assert!(
        !armed.get(),
        "a retiring name must not arm a new subscription before its unsubscribe finishes"
    );
}

#[tokio::test]
async fn in_flight_confirmation_survives_subscribe_success() {
    let ledger = Arc::new(SubscriptionLedger::with_limit(8));
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    assert!(ledger.arm("probe", || async move {
        let _ = wait.await;
        Ok::<(), &'static str>(())
    }));
    ledger.confirm("probe");
    let _ = release.send(());
    for _ in 0..20 {
        if ledger.contains("probe") {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(ledger.is_confirmed("probe"));
}

#[test]
fn touching_a_subscription_postpones_eviction() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "active", 10, false);
    let _ = ledger.touch_and_is_confirmed("active", 90);
    assert!(ledger.take_idle(120, 60, usize::MAX).is_empty());
    assert!(ledger.contains("active"));
    assert_eq!(
        ledger.take_idle(150, 60, usize::MAX),
        vec!["active".to_string()]
    );
}

#[test]
fn touch_writes_at_most_once_per_sweep_interval() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "active", 10, false);
    let _ = ledger.touch_and_is_confirmed("active", 20);
    assert_eq!(
        ledger
            .lock()
            .subscribed
            .get("active")
            .map(|entry| entry.last_used),
        Some(10)
    );
    let _ = ledger.touch_and_is_confirmed("active", 70);
    assert_eq!(
        ledger
            .lock()
            .subscribed
            .get("active")
            .map(|entry| entry.last_used),
        Some(70)
    );
    let _ = ledger.touch_and_is_confirmed("active", 75);
    assert_eq!(
        ledger
            .lock()
            .subscribed
            .get("active")
            .map(|entry| entry.last_used),
        Some(70)
    );
}

#[test]
fn touch_and_confirmed_answers_from_one_state_read() {
    let ledger = SubscriptionLedger::with_limit(8);
    assert!(!ledger.touch_and_is_confirmed("missing", 100));
    subscribe(&ledger, "probe", 10, false);
    assert!(!ledger.touch_and_is_confirmed("probe", 100));
    assert_eq!(
        ledger
            .lock()
            .subscribed
            .get("probe")
            .map(|entry| entry.last_used),
        Some(100)
    );
    ledger.confirm("probe");
    assert!(ledger.touch_and_is_confirmed("probe", 130));
    assert_eq!(
        ledger
            .lock()
            .subscribed
            .get("probe")
            .map(|entry| entry.last_used),
        Some(100),
        "the touch granularity is unchanged"
    );
}

fn service_instance(ip: &str) -> ServiceInstance {
    ServiceInstance {
        instance_id: None,
        ip: ip.to_string(),
        port: 8080,
        weight: 1.0,
        healthy: true,
        enabled: true,
        ephemeral: true,
        cluster_name: None,
        service_name: None,
        metadata: std::collections::HashMap::new(),
    }
}

#[test]
fn parsed_snapshot_is_reused_only_for_the_same_sdk_allocation() {
    let ledger = SubscriptionLedger::with_limit(8);
    let first = Arc::new(vec![service_instance("10.0.0.1")]);
    assert!(ledger.parsed_answer("svc", &first).is_some());
    assert!(
        !ledger.lock().parsed.contains_key("svc"),
        "unledgered names must not populate the memo"
    );
    subscribe(&ledger, "svc", 10, true);
    let CatalogAnswer::Instances(one) = ledger
        .parsed_answer("svc", &first)
        .expect("usable instance")
    else {
        panic!("expected instances");
    };
    let CatalogAnswer::Instances(two) = ledger
        .parsed_answer("svc", &first)
        .expect("cached snapshot")
    else {
        panic!("expected instances");
    };
    assert!(
        Arc::ptr_eq(&one, &two),
        "same SDK snapshot reuses parsed entries"
    );

    let second = Arc::new(vec![service_instance("10.0.0.2")]);
    let CatalogAnswer::Instances(three) =
        ledger.parsed_answer("svc", &second).expect("new snapshot")
    else {
        panic!("expected instances");
    };
    assert_eq!(three[0].ip.to_string(), "10.0.0.2");
    assert!(
        !Arc::ptr_eq(&one, &three),
        "a push replaces the SDK snapshot and forces a reparse"
    );

    {
        let mut state = ledger.lock();
        state.subscribed.remove("svc");
        state.parsed.remove("svc");
    }
    assert!(ledger.parsed_answer("svc", &first).is_some());
    assert!(
        !ledger.lock().parsed.contains_key("svc"),
        "unledgered reads must not repopulate the memo"
    );
}

#[test]
fn parsed_answer_does_not_memoize_a_retired_name() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "probe", 10, true);
    assert_eq!(
        ledger.take_idle(10_000, 900, usize::MAX),
        vec!["probe".to_string()]
    );
    let instances = Arc::new(vec![service_instance("10.0.0.1")]);
    assert!(ledger.parsed_answer("probe", &instances).is_some());
    assert!(
        !ledger.lock().parsed.contains_key("probe"),
        "a name retired and unledgered by the sweep must not rebuild the memo"
    );
}

#[tokio::test]
async fn failed_subscribe_drops_the_parsed_snapshot() {
    let ledger = Arc::new(SubscriptionLedger::with_limit(8));
    let instances = Arc::new(vec![service_instance("10.0.0.1")]);
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    assert!(ledger.arm("probe", || async move {
        let _ = wait.await;
        Err::<(), &'static str>("boom")
    }));
    assert!(ledger.parsed_answer("probe", &instances).is_some());
    assert!(
        ledger.lock().parsed.contains_key("probe"),
        "an in-flight attempt may use the memo"
    );
    let _ = release.send(());
    for _ in 0..20 {
        if !ledger.is_in_flight("probe") {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(!ledger.contains("probe"));
    assert!(
        !ledger.lock().parsed.contains_key("probe"),
        "a failed or cancelled attempt must drop its derived memo"
    );
}

#[test]
fn sweeping_a_subscription_drops_its_parsed_snapshot() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "probe", 10, true);
    let instances = Arc::new(vec![service_instance("10.0.0.1")]);
    assert!(ledger.parsed_answer("probe", &instances).is_some());
    assert!(ledger.lock().parsed.contains_key("probe"));
    assert_eq!(
        ledger.take_idle(10_000, 900, usize::MAX),
        vec!["probe".to_string()]
    );
    assert!(!ledger.lock().parsed.contains_key("probe"));
}

#[test]
fn arming_an_existing_pending_attempt_keeps_its_confirmation() {
    let ledger = SubscriptionLedger::with_limit(8);
    ledger.lock().in_flight.insert("probe".to_string(), true);
    assert!(!ledger.arm("probe", || async { Ok::<(), &'static str>(()) }));
    assert!(
        ledger
            .lock()
            .in_flight
            .get("probe")
            .is_some_and(|pending| *pending),
        "a duplicate arm must not clear a pending confirmation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_arms_never_exceed_the_limit_or_duplicate_attempts() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ledger = Arc::new(SubscriptionLedger::with_limit(4));
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let armed = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for index in 0..16 {
        let ledger = Arc::clone(&ledger);
        let barrier = Arc::clone(&barrier);
        let armed = Arc::clone(&armed);
        handles.push(tokio::spawn(async move {
            let name = format!("svc-{}", index % 8);
            barrier.wait().await;
            if ledger.arm(&name, || async {
                std::future::pending::<Result<(), &'static str>>().await
            }) {
                armed.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    for handle in handles {
        handle.await.expect("arm task");
    }

    let state = ledger.lock();
    assert_eq!(
        armed.load(Ordering::SeqCst),
        4,
        "one attempt per name fits the limit exactly"
    );
    assert_eq!(state.in_flight.len(), 4);
    assert!(state.subscribed.is_empty());
    assert_eq!(state.occupied(), 4);
}

#[test]
fn peek_parsed_answer_is_read_only_and_keeps_empty_as_unknown() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "svc", 10, true);
    assert!(ledger.peek_parsed_answer("svc").is_none());
    assert!(!ledger.lock().parsed.contains_key("svc"));

    let instances = Arc::new(vec![service_instance("10.0.0.1")]);
    assert!(ledger.parsed_answer("svc", &instances).is_some());
    let CatalogAnswer::Instances(peeked) = ledger.peek_parsed_answer("svc").expect("memo entry")
    else {
        panic!("expected instances");
    };
    assert_eq!(peeked[0].ip.to_string(), "10.0.0.1");
    assert!(ledger.peek_parsed_answer("missing").is_none());

    // A confirmed empty snapshot parses to no usable instance; a lookup maps
    // that to NXDOMAIN, and the read-only peek must report the same.
    let empty = Arc::new(vec![service_instance("not-an-ip")]);
    assert!(ledger.parsed_answer("svc", &empty).is_none());
    assert!(matches!(
        ledger.peek_parsed_answer("svc"),
        Some(CatalogAnswer::Unknown)
    ));
}

#[test]
fn peek_parsed_answer_requires_a_confirmed_ledger_entry() {
    let ledger = SubscriptionLedger::with_limit(8);
    subscribe(&ledger, "unconfirmed", 10, false);
    let empty = Arc::new(Vec::<ServiceInstance>::new());
    assert!(ledger.parsed_answer("unconfirmed", &empty).is_none());
    assert!(
        ledger.peek_parsed_answer("unconfirmed").is_none(),
        "an unconfirmed empty memo has no NXDOMAIN verdict"
    );

    let instances = Arc::new(vec![service_instance("10.0.0.1")]);
    assert!(
        ledger.parsed_answer("unconfirmed", &instances).is_some(),
        "the memo is populated while the ledger entry is unconfirmed"
    );
    assert!(
        ledger.peek_parsed_answer("unconfirmed").is_none(),
        "an unconfirmed positive memo is not cached evidence"
    );

    ledger.confirm("unconfirmed");
    let CatalogAnswer::Instances(peeked) = ledger
        .peek_parsed_answer("unconfirmed")
        .expect("confirmed memo is evidence")
    else {
        panic!("expected instances");
    };
    assert_eq!(peeked[0].ip.to_string(), "10.0.0.1");
}

#[test]
fn idle_sweep_retires_at_most_the_batch_from_a_large_ledger() {
    let ledger = SubscriptionLedger::with_limit(2048);
    for index in 0..512 {
        subscribe(&ledger, &format!("svc-{index}"), 10, false);
    }
    let mut retired = 0usize;
    for _ in 0..128 {
        let batch = ledger.take_idle(1000, 50, 8);
        assert!(
            batch.len() <= 8,
            "one sweep tick must stay within its batch"
        );
        if batch.is_empty() {
            break;
        }
        retired += batch.len();
    }
    assert_eq!(retired, 512, "every idle name is eventually retired");
}
