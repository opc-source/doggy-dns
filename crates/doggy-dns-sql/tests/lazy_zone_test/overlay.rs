use super::*;

#[tokio::test]
async fn overlay_positive_returns_overlay_not_answer() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());
    assert!(!handler.is_authoritative());
    assert!(!handler.stats().authoritative);

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an overlay answer, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn overlay_negative_falls_through() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    // `answer` returns NODATA for anything but A.
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Skip
    ));
}

/// An overlay caches its negatives, but only as a fall-through marker: a
/// repeated lookup skips again without asking the source, and the cached
/// negative never reaches a client.
#[tokio::test]
async fn overlay_negative_hits_do_not_reach_clients() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    // `answer` returns NODATA for anything but A.
    for _ in 0..2 {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::AAAA).await,
            LookupControlFlow::Skip
        ));
    }
    assert_eq!(
        source.lookups(),
        1,
        "the second lookup read the cached fall-through marker"
    );
}

/// The leader stores its negative, so a follower that wakes after it must read
/// that entry and skip like the leader instead of answering `SERVFAIL`.
#[tokio::test]
async fn overlay_negatives_are_shared_by_singleflight() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        zone_metadata,
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for _ in 0..2 {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, "www.example.com.", RecordType::AAAA).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(task.await.expect("task"), LookupControlFlow::Skip));
    }
    assert_eq!(
        source.lookups(),
        1,
        "the follower reused the leader's negative marker"
    );
}

/// Negative caching is internal: a cached positive still breaks as `Overlay`
/// on every hit.
#[tokio::test]
async fn overlay_positive_hits_stay_overlay() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    for _ in 0..2 {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
        ));
    }
    assert_eq!(source.lookups(), 1, "the positive entry is cached");
}

#[tokio::test]
async fn overlay_source_failure_is_provisional() {
    let handler = LazyZoneHandler::new(
        name("example.com."),
        Arc::new(FailingSource),
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn overlay_referral_still_breaks() {
    let zone_metadata = overlay_metadata("example.com.", 1, &["sub.example.com."]);
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    assert!(matches!(
        lookup(&handler, "www.sub.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}

/// The mode travels with the metadata: a serial bump that flips the column
/// changes the classification on the next lookup, config untouched.
#[tokio::test]
async fn applying_metadata_flips_the_mode_on_the_next_lookup() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    assert!(handler.is_authoritative());

    assert!(
        handler
            .apply_metadata(overlay_metadata("example.com.", 2, &[]))
            .is_some()
    );
    assert!(!handler.is_authoritative());
    assert!(!handler.stats().authoritative);
    source.set_serial(2);

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. })) => {}
        other => panic!("expected an overlay answer after the flip, got {other}"),
    }
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn authoritative_negative_is_still_a_break() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    assert!(handler.is_authoritative());

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
    ));
}
