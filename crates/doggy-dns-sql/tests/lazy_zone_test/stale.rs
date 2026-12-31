use super::*;

#[tokio::test(start_paused = true)]
async fn an_expired_entry_within_max_stale_is_served() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(2)).await;

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected stale answer, got {other}"),
    }
    assert_eq!(source.lookups(), 2, "the expired entry attempted a refresh");
}

#[tokio::test(start_paused = true)]
async fn refresh_timeout_cannot_extend_the_stale_window() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    let name = "www.example.com.";
    lookup(&handler, name, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    // Only one second of stale allowance remains when the 3s lookup starts.
    source.set_blocked(true);
    assert!(matches!(
        lookup(&handler, name, RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 2);
    assert_eq!(handler.stats().rejected_stale, 1);
    assert_eq!(handler.stats().stale_hits, 0);
}

#[tokio::test(start_paused = true)]
async fn healthy_source_refills_over_age_entry_on_first_query() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
    assert_eq!(handler.stats().rejected_stale, 0);
}

#[tokio::test(start_paused = true)]
async fn stale_beyond_max_stale_is_servfail() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "an over-age entry must try the source without stale fallback"
    );
    assert_eq!(handler.stats().rejected_stale, 1);
}

#[tokio::test(start_paused = true)]
async fn a_down_source_serves_stale_beyond_max_stale() {
    let source = FakeSource::new(1, one_second_answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(5),
            ..LazyZoneConfig::default()
        },
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;

    health.mark_down();
    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(7)).await;

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the cached answer during an outage, got {other}"),
    }
    assert_eq!(source.lookups(), 1, "an outage must not attempt the source");
    assert_eq!(handler.stats().rejected_stale, 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_backs_off() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);

    tokio::time::advance(Duration::from_millis(500)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "inside the 1s backoff: no new attempt");

    tokio::time::advance(Duration::from_secs(1)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "after the backoff: one more attempt");
}

#[tokio::test]
async fn concurrent_misses_share_one_source_call() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, "www.example.com.", RecordType::A).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(
            task.await.expect("task"),
            LookupControlFlow::Break(Ok(_))
        ));
    }
    assert_eq!(source.lookups(), 1, "only the leader queried the source");
}

#[tokio::test]
async fn the_inflight_limit_refuses_a_second_miss() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let config = LazyZoneConfig {
        max_inflight_lookups: 1,
        ..LazyZoneConfig::default()
    };
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        config,
    ));

    let first = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move { lookup(&handler, "www.example.com.", RecordType::A).await })
    };
    wait_for(|| source.entered() == 1).await;

    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        handler.stats().rejected_inflight,
        1,
        "the second miss was refused, not queued"
    );

    source.release();
    assert!(matches!(
        first.await.expect("task"),
        LookupControlFlow::Break(Ok(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_near_expiry_hit_refreshes_in_the_background() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    wait_for(|| source.lookups() == 2).await;

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the refreshed entry is still fresh");
}

#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_keeps_the_entry() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    wait_for(|| source.lookups() == 2).await;
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the cached answer, got {other}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_breaks_the_referral_contract_is_refused_and_not_cached() {
    let broken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&broken);
    let source = FakeSource::new(1, move |name, rtype| {
        if flag.load(Ordering::Relaxed) {
            answer(name, rtype)
        } else {
            AuthorityResponse::Referral {
                authorities: vec![Record::from_rdata(
                    Name::from_str("sub.example.com.").expect("valid cut"),
                    1,
                    RData::NS(NS(Name::from_str("ns1.sub.example.com.").expect("valid ns"))),
                )]
                .into(),
                additionals: vec![a_record_ttl("ns1.sub.example.com.", 1)].into(),
            }
        }
    });
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    broken.store(true, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(2)).await;

    for expected in [2, 3] {
        assert!(matches!(
            lookup(&handler, "a.sub.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(
            source.lookups(),
            expected,
            "the bad answer must not be cached"
        );
    }
}

#[tokio::test]
async fn concurrent_referral_misses_all_answer() {
    let source = FakeSource::new(1, |_, _| referral());
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for qname in [
        "a.sub.example.com.",
        "b.sub.example.com.",
        "c.sub.example.com.",
    ] {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, qname, RecordType::A).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(
            task.await.expect("task"),
            LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
        ));
    }
    assert_eq!(source.lookups(), 1, "followers reuse the leader's referral");
}
