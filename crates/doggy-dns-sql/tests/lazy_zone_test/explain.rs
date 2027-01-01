use super::*;

#[tokio::test]
async fn explain_miss_is_read_only() {
    let source = FakeSource::new(7, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert_eq!(explain.reason, Some("cache_miss"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(7));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn explain_hit_reports_result_without_counting_or_promoting_lru() {
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let source = FakeSource::new(3, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 3, &[]),
        config,
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "a.example.com.", RecordType::A).await;
    let _ = lookup(&handler, "b.example.com.", RecordType::A).await;
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            assert_eq!(sql.soa_serial, Some(3));
            let result = sql.result.as_ref().expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(source.lookups(), 2);

    // A non-promoting peek leaves `a` as the LRU entry, so inserting `c`
    // evicts `a`; a promoting `get` would have evicted `b` instead.
    let _ = lookup(&handler, "c.example.com.", RecordType::A).await;
    let again = handler
        .explain_read_only(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match again.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "miss"),
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_overlay_negative_reports_skip_reason() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "www.example.com.", RecordType::AAAA).await;

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::AAAA, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match explain.detail {
        ExplainDetail::Sql(sql) => assert!(sql.result.is_none()),
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    assert_eq!(explain.reason, Some("overlay_negative_skip"));
}

#[tokio::test(start_paused = true)]
async fn explain_stale_reports_state_and_reason_without_refreshing() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    let _ = lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(61)).await;
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert_eq!(explain.reason, Some("cache_stale"));
    let sql = sql_detail(&explain);
    assert_eq!(sql.mode, Some("lazy"));
    assert_eq!(sql.soa_serial, Some(1));
    let cache = sql.cache.expect("cache");
    assert_eq!(cache.state, "stale");
    assert_eq!(cache.remaining_ttl_secs, None);
    assert!(sql.result.is_none());

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
    assert_eq!(
        source.lookups(),
        1,
        "explain must not refresh a stale entry"
    );
}

#[tokio::test]
async fn refresh_lookup_bypasses_a_cached_hit_and_refills_from_source() {
    let updated = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&updated);
    let source = FakeSource::new(1, move |q, _| {
        let ip = if flag.load(Ordering::Relaxed) {
            Ipv4Addr::new(198, 51, 100, 9)
        } else {
            Ipv4Addr::new(192, 0, 2, 1)
        };
        AuthorityResponse::Answer {
            answers: vec![Record::from_rdata(
                Name::from_str(&q.to_string()).expect("valid owner"),
                60,
                RData::A(A(ip)),
            )]
            .into(),
            additionals: Vec::new().into(),
        }
    });
    let handler = default_handler(&source);

    let cached = |control: LookupControlFlow<AuthorityResponse>| match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            match answers.first().map(|record| &record.data) {
                Some(RData::A(A(ip))) => *ip,
                _ => panic!("expected one A record"),
            }
        }
        other => panic!("expected an answer, got {other}"),
    };
    assert_eq!(
        cached(lookup(&handler, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    assert_eq!(source.lookups(), 1);

    updated.store(true, Ordering::Relaxed);
    source.set_serial(2);
    assert_eq!(
        cached(
            doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::A))
                .await
        ),
        Ipv4Addr::new(198, 51, 100, 9),
        "the admin refresh must bypass the cached hit"
    );
    assert_eq!(source.lookups(), 2);

    // The refilled entry is what an ordinary query sees afterwards.
    assert_eq!(
        cached(lookup(&handler, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(198, 51, 100, 9)
    );
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn explain_delegation_and_ds_at_cut_match_real_lookup() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    // A query below the cut caches the referral under the cut's NS question;
    // explain reports the same hit and referral AA/RA.
    match lookup(&handler, "www.sub.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. })) => {}
        other => panic!("expected a referral, got {other}"),
    }
    let explain = handler
        .explain_read_only(
            &name("www.sub.example.com."),
            RecordType::A,
            DEFAULT_VIEW_ID,
        )
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "hit");
    let result = sql.result.as_ref().expect("referral result");
    assert_eq!(result.status, "NOERROR");
    assert!(!result.aa);
    assert!(!result.ra);
    assert_eq!(
        source.requests(),
        vec![(name("sub.example.com."), RecordType::NS)]
    );

    // DS at the cut: the live lookup synthesizes NODATA from metadata and never
    // reads the source; explain reports the same result as a miss.
    let ds_source = FakeSource::new(1, |_, _| referral());
    let ds_handler = handler_with(
        Arc::clone(&ds_source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    let explain = ds_handler
        .explain_read_only(&name("sub.example.com."), RecordType::DS, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "miss");
    let result = sql.result.as_ref().expect("synthesized result");
    assert_eq!(result.status, "NODATA");
    assert!(result.aa);
    assert!(!result.ra);
    match lookup(&ds_handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(ds_source.lookups(), 0);
}

#[tokio::test(start_paused = true)]
async fn explain_expired_ds_at_cut_reports_miss_with_synthesized_nodata() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        Arc::clone(&source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    let _ = lookup(&handler, "sub.example.com.", RecordType::DS).await;
    tokio::time::advance(Duration::from_secs(61)).await;

    let explain = handler
        .explain_read_only(&name("sub.example.com."), RecordType::DS, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    let cache = sql.cache.expect("cache");
    assert_eq!(cache.state, "miss");
    assert_eq!(cache.remaining_ttl_secs, None);
    let result = sql.result.as_ref().expect("synthesized result");
    assert_eq!(result.status, "NODATA");
    assert!(result.aa);
    assert!(!result.ra);

    // The live lookup also ignores the expired entry and synthesizes fresh.
    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn explain_overlay_positive_reports_aa0_ra1() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "www.example.com.", RecordType::A).await;

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "hit");
    let result = sql.result.as_ref().expect("overlay result");
    assert_eq!(result.status, "NOERROR");
    assert!(!result.aa);
    assert!(result.ra);
}
