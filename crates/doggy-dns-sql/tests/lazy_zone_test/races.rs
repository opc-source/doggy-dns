use super::*;

/// A writer's commit moves the source serial before the poll moves the cached
/// metadata. The read is newer than the metadata, so it must answer instead of
/// opening a SERVFAIL window on every cache miss.
#[tokio::test]
async fn a_newer_read_is_answered_instead_of_a_servfail_window() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);

    source.set_serial(2);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("a newer read must answer, got {other}"),
    }
    assert_eq!(
        handler.serial(),
        1,
        "metadata catches up on the poll, not inline"
    );

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1, "the accepted answer was cached");
}

/// A read behind the cached serial is a rollback: it must not be served, and a
/// miss after it answers SERVFAIL until the writer moves the serial forward.
#[tokio::test]
async fn a_rolled_back_serial_is_servfail() {
    let source = FakeSource::new(5, answer);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 5, &[]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    source.set_serial(4);
    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 3, "two attempts, then SERVFAIL");
}

/// RFC 1982 leaves exactly 2^31 unorderable, so the lookup path must treat it
/// like a rollback: retry once, then SERVFAIL. `apply_metadata` covers the
/// refresh path; this pins `fetch_checked`.
#[tokio::test]
async fn a_half_range_serial_on_the_lookup_path_is_servfail() {
    let source = FakeSource::new(0, answer);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 0, &[]),
        LazyZoneConfig::default(),
    );

    source.set_serial(0x8000_0000);
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "exactly 2^31 apart is ordered neither way"
    );
}

/// Dropping a singleflight leader must remove its entry, so the next query for
/// the same key starts a fresh fetch instead of waiting on a dead channel.
#[tokio::test]
async fn a_cancelled_leader_does_not_wedge_the_key() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    source.set_blocked(true);

    let mut pending = Box::pin(lookup(&handler, "www.example.com.", RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() > 0) => {}
        _ = &mut pending => panic!("the lookup must block on the source"),
    }
    drop(pending);

    source.set_blocked(false);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("a fresh lookup must not inherit the dropped flight, got {other}"),
    }
}

/// `flush_cache` bumps the epoch, so a fetch that started before it answers but
/// does not re-insert the entry the purge just dropped.
#[tokio::test]
async fn a_purge_is_not_undone_by_an_in_flight_lookup() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    source.set_blocked(true);

    let mut pending = Box::pin(lookup(&handler, "www.example.com.", RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() > 0) => {}
        _ = &mut pending => panic!("the lookup must block on the source"),
    }

    CachePurge::clear_all(&handler);
    source.set_blocked(false);
    source.release();
    match pending.await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("the in-flight lookup still answers, got {other}"),
    }

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "the purged key must not have been re-inserted"
    );
}

#[tokio::test]
async fn chained_negatives_are_cached_per_query_type() {
    let source = chained_source(ResponseCode::NXDomain);
    let handler = default_handler(&source);
    for qtype in [
        RecordType::A,
        RecordType::A,
        RecordType::AAAA,
        RecordType::AAAA,
    ] {
        match lookup(&handler, "alias.example.com.", qtype).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                ..
            })) => {
                assert_eq!(response_code, ResponseCode::NXDomain);
                assert_eq!(answers[0].record_type(), RecordType::CNAME);
            }
            _ => panic!("expected chained negative"),
        }
    }
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn chained_error_is_not_cached() {
    let source = chained_source(ResponseCode::ServFail);
    let handler = default_handler(&source);
    for expected in [1, 2] {
        assert!(matches!(
            lookup(&handler, "alias.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(source.lookups(), expected);
    }
}

#[tokio::test]
async fn small_cache_follower() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_cache_bytes: 1,
            ..Default::default()
        },
    );
    let (a, b, _) = tokio::join!(
        lookup(&handler, "www.example.com.", RecordType::A),
        lookup(&handler, "www.example.com.", RecordType::A),
        async {
            tokio::task::yield_now().await;
            source.release()
        }
    );
    assert_eq!(source.lookups(), 1);
    for item in [a, b] {
        assert!(matches!(
            item,
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        ));
    }
}

#[tokio::test]
async fn uncacheable_answer_preserves_other_names() {
    let source = FakeSource::new(1, |owner, qtype| {
        if owner == &name("large.example.com.") {
            let records = (1..=32)
                .map(|i| {
                    Record::from_rdata(
                        Name::from(owner.clone()),
                        60,
                        RData::A(A(Ipv4Addr::new(192, 0, 2, i))),
                    )
                })
                .collect::<Vec<_>>();
            AuthorityResponse::Answer {
                answers: records.into(),
                additionals: [].into(),
            }
        } else {
            answer(owner, qtype)
        }
    });
    let config = LazyZoneConfig {
        max_cache_bytes: 1024,
        ..Default::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "small.example.com.", RecordType::A).await;
    assert_eq!(handler.stats().entries, 1);
    lookup(&handler, "large.example.com.", RecordType::A).await;
    lookup(&handler, "small.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "a single oversize answer evicted the small entry"
    );
}

#[tokio::test(start_paused = true)]
async fn queued_refresh_cannot_install_parent_data_under_a_new_delegation() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    let name = "ns.child.example.com.";
    lookup(&handler, name, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, name, RecordType::A).await;
    // The refresh is queued on this runtime, but has not read the source.
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &["child.example.com."]));
    tokio::task::yield_now().await;
    assert_eq!(source.lookups(), 1);
    assert_eq!(handler.stats().entries, handler.stats().retired_entries);
}

#[tokio::test(start_paused = true)]
async fn an_inflight_refresh_cannot_remove_a_retired_answer() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    let owner = "www.example.com.";
    lookup(&handler, owner, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    source.set_blocked(true);
    lookup(&handler, owner, RecordType::A).await;
    wait_for(|| source.entered() == 1).await;
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &[]));
    source.release();
    wait_for(|| handler.stats().refreshes == 1).await;
    assert_eq!(handler.stats().retired_entries, 1);
    source.set_failing(true);
    lookup(&handler, owner, RecordType::A).await;
    assert_eq!(handler.stats().retired_hits, 1);
}

#[tokio::test]
async fn a_new_epoch_does_not_join_a_previous_lookup() {
    for (purge, delegated) in [(false, false), (true, false), (false, true), (true, true)] {
        let cuts: &[&str] = if delegated {
            &["sub.example.com."]
        } else {
            &[]
        };
        let source = FakeSource::new(1, move |name, ty| {
            if delegated {
                referral()
            } else {
                answer(name, ty)
            }
        });
        let handler = handler_with(
            source.clone(),
            metadata("example.com.", 1, cuts),
            LazyZoneConfig::default(),
        );
        let owner = "www.sub.example.com.";
        source.set_blocked(true);
        let mut old = Box::pin(lookup(&handler, owner, RecordType::A));
        tokio::select! {
            () = wait_for(|| source.entered() > 0) => {}
            _ = &mut old => panic!("the first lookup must block"),
        }
        if purge {
            CachePurge::clear_all(&handler);
        } else {
            source.set_serial(2);
            handler.apply_metadata(metadata("example.com.", 2, cuts));
        }
        source.set_blocked(false);
        let fresh = lookup(&handler, owner, RecordType::A);
        let finish = async {
            source.release();
            old.await
        };
        let (later, earlier) = tokio::join!(biased; fresh, finish);
        for result in [later, earlier, lookup(&handler, owner, RecordType::A).await] {
            assert!(matches!(
                (delegated, result),
                (
                    false,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
                ) | (
                    true,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
                )
            ));
        }
        assert_eq!(source.lookups(), 2, "one fetch per epoch, purge={purge}");
    }
}

#[tokio::test(start_paused = true)]
async fn late_refresh_cannot_replace_or_back_off_a_newer_nxdomain() {
    for timeout in [false, true] {
        let source = FakeSource::new(1, |name, ty| {
            if ty == RecordType::A {
                return answer(name, ty);
            }
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 3)),
            }
        });
        let handler = default_handler(&source);
        let owner = "missing.example.com.";
        lookup(&handler, owner, RecordType::AAAA).await;
        tokio::time::advance(Duration::from_millis(2500)).await;
        // A and AAAA refresh independently but share the same NXDOMAIN key.
        source.set_blocked(true);
        lookup(&handler, owner, RecordType::A).await;
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        lookup(&handler, owner, RecordType::AAAA).await;
        wait_for(|| handler.stats().refreshes == 1).await;
        if timeout {
            tokio::time::advance(Duration::from_secs(3)).await;
            wait_for(|| handler.stats().failures == 1).await;
        } else {
            source.release();
            wait_for(|| handler.stats().refreshes == 2).await;
        }
        let result = lookup(&handler, owner, RecordType::AAAA).await;
        assert!(matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
        ));
        assert_eq!(source.lookups(), if timeout { 4 } else { 3 });
    }
}

#[tokio::test]
async fn admin_refresh_waits_for_the_zone_permit() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..LazyZoneConfig::default()
        },
    );
    let (a, aaaa, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::A)),
        doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 1).await;
            source.release();
        }
    );
    assert!(matches!(a, LookupControlFlow::Break(Ok(_))));
    assert!(matches!(aaaa, LookupControlFlow::Break(Ok(_))));
    assert_eq!(handler.stats().rejected_inflight, 0);
}

#[tokio::test(start_paused = true)]
async fn client_miss_does_not_wait_for_queued_admin_refresh() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..Default::default()
        },
    );
    let first = lookup(&handler, "busy.example.com.", RecordType::A);
    let second =
        doggy_dns_sql::refresh_lookup(lookup(&handler, "queued.example.com.", RecordType::A));
    let client = async {
        assert_eq!(source.entered(), 1);
        let result = lookup(&handler, "queued.example.com.", RecordType::A).await;
        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(handler.stats().rejected_inflight, 1);
    };
    tokio::select! {
        biased;
        _ = first => panic!("first query should still hold the permit"),
        _ = second => panic!("admin should be queued"),
        _ = client => {}
        _ = tokio::time::sleep(Duration::from_millis(100)) => panic!("client waited for admin"),
    }
}

#[tokio::test(start_paused = true)]
async fn admin_refresh_replaces_shared_nxdomain_with_both_types() {
    let absent = Arc::new(AtomicBool::new(true));
    let missing = absent.clone();
    let source = FakeSource::new(1, move |q, t| {
        if missing.load(Ordering::Relaxed) {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        } else {
            answer(q, t)
        }
    });
    let handler = default_handler(&source);
    let owner = "new.example.com.";
    lookup(&handler, owner, RecordType::A).await;
    absent.store(false, Ordering::Relaxed);
    source.set_serial(2);
    source.set_blocked(true);
    let (a, b, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::A)),
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 2).await;
            source.release();
        }
    );
    assert!(matches!(
        a,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert!(matches!(
        b,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
    assert_eq!(source.lookups(), 3);
    lookup(&handler, owner, RecordType::A).await;
    lookup(&handler, owner, RecordType::AAAA).await;
    assert_eq!(source.lookups(), 3, "both refreshed entries should be warm");
}

#[tokio::test(start_paused = true)]
async fn client_and_admin_share_an_admitted_refresh() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..Default::default()
        },
    );
    let query = || lookup(&handler, "www.example.com.", RecordType::A);
    let (admin, client, ()) = tokio::join!(
        biased;
        doggy_dns_sql::refresh_lookup(query()),
        query(),
        async {
            assert_eq!(source.entered(), 1);
            source.release();
        }
    );
    assert!(matches!(admin, LookupControlFlow::Break(Ok(_))));
    assert!(matches!(client, LookupControlFlow::Break(Ok(_))));
    assert_eq!(source.lookups(), 1);
    assert_eq!(handler.stats().rejected_inflight, 0);
}

#[tokio::test(start_paused = true)]
async fn refresh_replaces_nodata_hidden_by_shared_nxdomain() {
    for concurrent in [false, true] {
        let exists = Arc::new(AtomicBool::new(false));
        let present = exists.clone();
        let source = FakeSource::new(1, move |q, t| {
            if present.load(Ordering::Relaxed) {
                answer(q, t)
            } else {
                AuthorityResponse::Negative {
                    response_code: if t == RecordType::TXT {
                        ResponseCode::NXDomain
                    } else {
                        ResponseCode::NoError
                    },
                    soa: Arc::new(soa("example.com.", 60)),
                }
            }
        });
        let handler = default_handler(&source);
        let owner = "new.example.com.";
        let query = |t| lookup(&handler, owner, t);
        for (serial, ty, expected) in [
            (1, RecordType::A, ResponseCode::NoError),
            (2, RecordType::TXT, ResponseCode::NXDomain),
        ] {
            source.set_serial(serial);
            let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) =
                query(ty).await
            else {
                panic!("expected a negative for {ty}");
            };
            assert_eq!(response_code, expected);
        }
        exists.store(true, Ordering::Relaxed);
        source.set_serial(3);
        let refresh = |ty| doggy_dns_sql::refresh_lookup(query(ty));
        let refreshed = if concurrent {
            source.set_blocked(true);
            let (aaaa, a, ()) = tokio::join!(
                biased;
                refresh(RecordType::AAAA),
                refresh(RecordType::A),
                async {
                    wait_for(|| source.entered() == 2).await;
                    source.release();
                }
            );
            assert!(matches!(
                aaaa,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }))
            ));
            a
        } else {
            refresh(RecordType::A).await
        };
        for result in [refreshed, query(RecordType::A).await] {
            assert!(
                matches!(
                    result,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
                ),
                "concurrent={concurrent}: {result}"
            );
        }
        assert_eq!(source.lookups(), 3 + usize::from(concurrent));
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_race_outage_confirmed_while_refilling_an_over_age_entry() {
    let health = Arc::new(SourceHealth::default());
    let source = FakeSource::new(1, one_second_answer);
    let handler = handler_with_health(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(1),
            query_timeout: Duration::from_secs(3),
            ..Default::default()
        },
        health.clone(),
    );
    let query = || lookup(&handler, "www.example.com.", RecordType::A);
    query().await;
    tokio::time::advance(Duration::from_secs(3)).await;
    source.set_blocked(true);
    let (pending, ()) = tokio::join!(
        biased;
        query(),
        async {
            assert_eq!(source.entered(), 1);
            health.mark_down();
            tokio::time::advance(Duration::from_secs(4)).await;
        }
    );
    for response in [pending, query().await] {
        assert!(
            matches!(
                response,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ),
            "the source was already down at fallback: {response}"
        );
    }
    assert_eq!(handler.stats().rejected_stale, 0);
    assert_eq!(handler.stats().outage_stale_hits, 2);
}
