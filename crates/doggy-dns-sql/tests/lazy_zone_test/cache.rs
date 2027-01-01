use super::*;

#[tokio::test]
async fn a_repeated_query_hits_the_cache() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn different_qtypes_are_different_entries() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 2);
}

/// A and AAAA race their cold misses for a shared NXDOMAIN. Both read from the
/// source with no observed entry; the second commit must still be accepted
/// instead of turning a follower's retry into SERVFAIL.
#[tokio::test(start_paused = true)]
async fn concurrent_cold_nxdomain_misses_both_answer() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    source.set_blocked(true);
    // A zero negative TTL makes the first shared NXDOMAIN unusable in
    // `shared_answer`, so a superseded leader sends its follower through the
    // retry path rather than straight to the cached shared negative.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(0),
        ..LazyZoneConfig::default()
    };
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        config,
    ));
    let query = |record_type| {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move { lookup(&handler, "missing.example.com.", record_type).await })
    };
    let a_leader = query(RecordType::A);
    wait_for(|| source.entered() == 1).await;
    let a_follower = query(RecordType::A);
    wait_for(|| handler.stats().misses == 2).await;
    source.set_blocked(false);
    let aaaa = lookup(&handler, "missing.example.com.", RecordType::AAAA).await;
    source.release();

    for result in [
        aaaa,
        a_leader.await.expect("task"),
        a_follower.await.expect("task"),
    ] {
        match result {
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
                assert_eq!(response_code, ResponseCode::NXDomain)
            }
            other => panic!("expected NXDOMAIN for every concurrent cold miss, got {other}"),
        }
    }
}

#[tokio::test]
async fn nxdomain_is_shared_across_qtypes() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let handler = default_handler(&source);
    lookup(&handler, "missing.example.com.", RecordType::A).await;
    lookup(&handler, "missing.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn weighted_cache_round_trip_and_shared_nxdomain_fallback() {
    let weighted = name("www.example.com.");
    let source = FakeSource::new(1, move |owner, record_type| {
        if owner == &weighted && record_type == RecordType::A {
            let owner = Name::from(weighted.clone());
            let target = Name::from_str("target.example.com.").expect("cname target");
            AuthorityResponse::Weighted {
                answers: vec![
                    Record::from_rdata(
                        owner.clone(),
                        60,
                        RData::CNAME(hickory_proto::rr::rdata::CNAME(target)),
                    ),
                    a_record("www.example.com."),
                    Record::from_rdata(owner, 60, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
                ]
                .into(),
                additionals: Vec::new().into(),
                start: 1,
                weights: vec![0, 5].into(),
                overlay: false,
            }
        } else {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        }
    });
    let handler = default_handler(&source);
    for _ in 0..2 {
        match lookup(&handler, "www.example.com.", RecordType::A).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
                answers,
                start,
                weights,
                overlay,
                ..
            })) => {
                assert_eq!(
                    answers.len(),
                    3,
                    "cache keeps the chain and both candidates"
                );
                assert_eq!(start, 1);
                assert_eq!(weights.as_ref(), &[0, 5]);
                assert!(!overlay);
            }
            other => panic!("expected the cached weighted answer, got {other}"),
        }
    }
    assert_eq!(
        source.lookups(),
        1,
        "the second lookup round-trips from cache"
    );
    for record_type in [RecordType::A, RecordType::AAAA] {
        match lookup(&handler, "missing.example.com.", record_type).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
                assert_eq!(response_code, ResponseCode::NXDomain);
            }
            other => panic!("expected the shared NXDOMAIN fallback, got {other}"),
        }
    }
    assert_eq!(
        source.lookups(),
        2,
        "the shared NXDOMAIN slot answers the second qtype"
    );
}

#[tokio::test]
async fn nodata_is_per_type() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    lookup(&handler, "www.example.com.", RecordType::TXT).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test(start_paused = true)]
async fn ttl_zero_uses_the_min_cache_ttl() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 0)].into(),
        additionals: Vec::new().into(),
    });
    let config = LazyZoneConfig {
        min_cache_ttl: Duration::from_secs(10),
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);

    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1, "the 10s floor keeps the entry alive");

    tokio::time::advance(Duration::from_secs(6)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the floor expires after 10s");
}

#[tokio::test]
async fn the_entry_cap_evicts_the_least_recently_used() {
    let source = FakeSource::new(1, answer);
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "c.example.com.", RecordType::A).await;
    // LRU keeps `a` (touched second) and evicts `b`; FIFO would have evicted `a`.
    lookup(&handler, "a.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "a was not evicted when c arrived");
}

#[tokio::test]
async fn the_byte_budget_is_enforced() {
    let source = FakeSource::new(1, answer);
    let config = LazyZoneConfig {
        max_cache_bytes: 1,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "an entry over the byte budget is evicted"
    );
}

#[tokio::test]
async fn a_referral_is_cached_by_cut_not_by_qname() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    lookup(&handler, "b.sub.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn ds_nodata_at_a_cut_is_cached() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn ds_nodata_at_a_cut_clamps_the_soa_ttl() {
    // Record TTL 60, SOA MINIMUM 30: the carried SOA must be clamped to the
    // negative TTL the entry also expires at.
    let apex = Name::from_str("example.com.").expect("valid zone");
    let soa = SOA::new(
        apex.clone(),
        Name::from_str("hostmaster.example.com.").expect("valid admin"),
        1,
        3600,
        600,
        86400,
        30,
    );
    let zone_metadata = ZoneMetadata::new(
        apex,
        60,
        soa,
        Arc::new(
            [(
                "default".to_string(),
                [name("sub.example.com.")].into_iter().collect(),
            )]
            .into_iter()
            .collect(),
        ),
        true,
        LoadMode::Lazy,
    );
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(source, zone_metadata, LazyZoneConfig::default());

    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => {
            assert_eq!(soa.ttl, 30);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn an_error_negative_is_not_cached() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::ServFail,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let handler = default_handler(&source);

    for expected in [1, 2] {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(source.lookups(), expected, "an error must not be cached");
    }
}

#[tokio::test]
async fn clear_all_drops_every_entry() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    CachePurge::clear_all(&handler);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn clear_name_drops_only_that_name() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "only a was dropped");
}

#[tokio::test]
async fn clear_name_under_a_cut_drops_the_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.sub.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn stats_count_hits_and_misses() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;

    let stats = handler.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
}

#[tokio::test]
async fn stats_count_cut_paths() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    // Cold referral miss, then a referral hit.
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    lookup(&handler, "b.sub.example.com.", RecordType::A).await;
    let stats = handler.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);

    // DS at the cut: first synthesized (miss), then served from cache (hit).
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    let stats = handler.stats();
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.hits, 2);
    assert_eq!(source.lookups(), 1, "DS at a cut never reaches the source");
}
