use super::*;

#[tokio::test]
async fn skips_names_outside_the_zone() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn same_serial_view_metadata_keeps_the_zone_mode() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    handler.apply_view_metadata(overlay_metadata("example.com.", 1, &[]));
    assert!(
        handler.is_authoritative(),
        "a view-only metadata refresh must not flip authoritative to overlay without a serial bump"
    );
}

#[tokio::test]
async fn answers_from_the_source() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an answer, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn answers_nodata_from_the_source() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "www.example.com.", RecordType::AAAA).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn names_below_a_cut_get_a_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.sub.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert_eq!(
        source.requests(),
        vec![(name("sub.example.com."), RecordType::NS)]
    );
}

#[tokio::test]
async fn ds_at_a_cut_is_authoritative_nodata_without_the_source() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn a_stale_serial_is_not_served() {
    let source = FakeSource::new(6, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn a_failing_source_answers_servfail() {
    let source = Arc::new(FailingSource);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}
