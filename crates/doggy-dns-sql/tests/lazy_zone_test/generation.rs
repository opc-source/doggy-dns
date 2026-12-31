use super::*;

#[tokio::test]
async fn a_greater_serial_retires_the_previous_generation() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    assert_eq!(handler.epoch(), 1);
    assert_eq!(handler.serial(), 2);
    let stats = handler.stats();
    assert_eq!(stats.entries, 1, "the bump must not clear the cache");
    assert_eq!(stats.retired_entries, 1);
    assert!(stats.retired_bytes > 0);

    source.set_serial(2);
    source.set_failing(true);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the retired answer, got {other}"),
    }
    assert_eq!(handler.stats().retired_hits, 1);
    assert_eq!(
        source.lookups(),
        2,
        "a healthy source gets one refill attempt; the retired answer covers its failure"
    );
}

#[tokio::test]
async fn a_down_source_serves_the_retired_generation_after_a_bump() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the retired answer during an outage, got {other}"),
    }
    assert_eq!(
        source.lookups(),
        1,
        "the retired answer must not hit the source"
    );
    assert_eq!(handler.stats().retired_hits, 1);
}

#[tokio::test]
async fn a_down_source_does_not_serve_a_retired_nxdomain() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    assert!(matches!(
        lookup(&handler, "gone.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    assert!(matches!(
        lookup(&handler, "gone.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        1,
        "a retired negative must not be served or re-fetched"
    );
}

#[tokio::test]
async fn a_down_source_does_not_hit_the_source_on_a_cold_miss() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    health.mark_down();
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 0, "an outage must not attempt the source");
}

#[tokio::test]
async fn a_second_bump_drops_the_older_generation() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    lookup(&handler, "other.example.com.", RecordType::A).await;

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 3, &[]))
            .is_some()
    );
    source.set_serial(3);
    source.set_failing(true);
    health.mark_down();

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "only the two initial fills reached the source"
    );
}

#[tokio::test]
async fn a_down_source_serves_a_retired_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    lookup(&handler, "www.sub.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &["sub.example.com."]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    match lookup(&handler, "www.sub.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. })) => {}
        other => panic!("expected the retired referral during an outage, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn flush_cache_clears_the_retired_generation() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    health.mark_down();

    CachePurge::clear_all(&handler);

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_healthy_source_bounds_the_retired_fallback() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = handler_with(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(5),
            ..LazyZoneConfig::default()
        },
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(7)).await;

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "the healthy source gets one refill attempt"
    );
}

#[tokio::test]
async fn a_serial_rollback_is_rejected() {
    let source = FakeSource::new(5, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 5, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 4, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
    assert_eq!(handler.serial(), 5);
}

#[tokio::test]
async fn an_equal_serial_is_a_noop() {
    let source = FakeSource::new(3, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 3, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 3, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
}

#[tokio::test]
async fn a_wrapping_serial_is_an_increase() {
    let source = FakeSource::new(0xFFFF_FFFF, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 0xFFFF_FFFF, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 0, &[]))
            .is_some()
    );
    assert_eq!(handler.epoch(), 1);
}

#[tokio::test]
async fn a_half_range_serial_is_rejected() {
    // Exactly 2^31 apart: RFC 1982 leaves the ordering undefined, so the old
    // metadata stays like it does for a rollback.
    let source = FakeSource::new(0, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 0, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 0x8000_0000, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
    assert_eq!(handler.serial(), 0);
}
