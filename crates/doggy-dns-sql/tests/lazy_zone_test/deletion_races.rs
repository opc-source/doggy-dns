use super::*;

#[tokio::test(start_paused = true)]
async fn refresh_race_delayed_nxdomain_on_cold_miss() {
    check_delayed_deletion(false).await;
}

#[tokio::test(start_paused = true)]
async fn refresh_race_delayed_nxdomain_over_cached_nodata() {
    check_delayed_deletion(true).await;
}

#[tokio::test(start_paused = true)]
async fn newer_typed_miss_removes_an_older_nxdomain_published_during_the_read() {
    let source = source_recreating_an_address();
    source.set_serial(8);
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    source.set_blocked(true);
    tokio::join!(query(RecordType::A), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        query(RecordType::AAAA).await;
        source.set_serial(9);
        source.release();
    });
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(source.lookups(), 2);
}

#[tokio::test(start_paused = true)]
async fn newer_answer_supersedes_a_concurrent_refresh_of_shared_nxdomain() {
    let source = source_recreating_an_address();
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::AAAA).await;
    source.set_blocked(true);
    let (fresh, ()) = tokio::join!(doggy_dns_sql::refresh_lookup(query(RecordType::A)), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        source.set_serial(8);
        doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)).await;
        source.set_serial(9);
        source.release();
    });
    assert!(matches!(
        fresh,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let result = query(RecordType::A).await;
    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        ),
        "cached A returned {result}"
    );
    assert_eq!(source.lookups(), 3);
}

#[tokio::test(start_paused = true)]
async fn late_deletion_invalidates_the_old_address_after_an_unrelated_read() {
    let (source, handler) = deletion_fixture();
    let query = |owner| lookup(&handler, owner, RecordType::A);
    assert!(matches!(
        query("gone.example.com.").await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    source.serial.store(8, Ordering::SeqCst);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(query("gone.example.com.")),
        async {
            source.started.notified().await;
            source.serial.store(9, Ordering::SeqCst);
            query("other.example.com.").await;
            source.resume.notify_one();
        }
    );
    assert!(matches!(
        deleted,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert_eq!(
        handler.stats().entries,
        2,
        "the deletion and unrelated address are cached independently"
    );
    let before = handler.stats().hits;
    let cached = query("gone.example.com.").await;
    assert_eq!(
        handler.stats().hits,
        before + 1,
        "the cached deletion must be usable"
    );
    assert!(
        matches!(
            cached,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                ..
            }))
        ),
        "the deleted name still answered with the old address"
    );
}

#[tokio::test(start_paused = true)]
async fn deletion_on_a_cold_type_invalidates_all_siblings_despite_an_unrelated_read() {
    let (source, handler) = deletion_fixture();
    let owner = "gone.example.com.";
    assert!(matches!(
        lookup(&handler, owner, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    source.serial.store(8, Ordering::SeqCst);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::AAAA)),
        async {
            source.started.notified().await;
            source.serial.store(9, Ordering::SeqCst);
            lookup(&handler, "other.example.com.", RecordType::A).await;
            source.resume.notify_one();
        }
    );
    for result in [deleted, lookup(&handler, owner, RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "cached positive after deletion: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn newer_deletion_wins_after_a_sibling_consumes_the_shared_negative() {
    let present = Arc::new(AtomicBool::new(false));
    let exists = present.clone();
    let source = FakeSource::new(7, move |owner, ty| {
        if exists.load(Ordering::SeqCst) {
            answer(owner, ty)
        } else {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        }
    });
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::AAAA).await;
    source.set_blocked(true);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            present.store(true, Ordering::SeqCst);
            source.set_serial(8);
            assert!(matches!(
                doggy_dns_sql::refresh_lookup(query(RecordType::A)).await,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ));
            source.set_serial(9);
            present.store(false, Ordering::SeqCst);
            source.release();
        }
    );
    for result in [deleted, query(RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "cached positive after latest NXDOMAIN: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn newer_address_replaces_nxdomain_after_eviction_of_the_original_key() {
    let source = source_recreating_an_address();
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig {
            cache_size: 1,
            ..Default::default()
        },
    );
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::A).await;
    source.set_blocked(true);
    let (fresh, ()) = tokio::join!(doggy_dns_sql::refresh_lookup(query(RecordType::A)), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        source.set_serial(8);
        query(RecordType::AAAA).await;
        source.set_serial(9);
        source.release();
    });
    for result in [fresh, query(RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ),
            "cached older NXDOMAIN: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_replay_a_replaced_or_purged_address() {
    for purge in [false, true] {
        let source = FakeSource::new(7, |owner, ty| {
            if ty == RecordType::A {
                one_second_answer(owner, ty)
            } else {
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    soa: Arc::new(soa("example.com.", 60)),
                }
            }
        });
        let handler = default_handler(&source);
        let owner = "www.example.com.";
        let query = |ty| lookup(&handler, owner, ty);
        query(RecordType::A).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        source.set_blocked(true);
        let (pending, ()) = tokio::join!(query(RecordType::A), async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            if purge {
                CachePurge::clear_name(&handler, &Name::from(name(owner)), &[RecordType::A]);
            } else {
                source.set_serial(8);
                query(RecordType::AAAA).await;
            }
            tokio::time::advance(Duration::from_secs(4)).await;
        });
        if purge {
            assert!(matches!(pending, LookupControlFlow::Break(Err(_))));
        } else {
            assert!(matches!(
                pending,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ));
        }
        assert_eq!(handler.stats().stale_hits, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn cold_timeout_rechecks_a_concurrent_deletion_before_retired_fallback() {
    for retired in [true, false] {
        let source = source_recreating_an_address();
        let handler = default_handler(&source);
        let query = |ty| lookup(&handler, "www.example.com.", ty);
        if retired {
            query(RecordType::A).await;
            handler.apply_metadata(metadata("example.com.", 8, &[]));
        }
        source.set_serial(8);
        source.set_blocked(true);
        let (pending, ()) = tokio::join!(query(RecordType::A), async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            query(RecordType::AAAA).await;
            tokio::time::advance(Duration::from_secs(4)).await;
        });
        assert!(
            matches!(
                pending,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "retired={retired}, retired_hits={}",
            handler.stats().retired_hits
        );
        assert_eq!(handler.stats().retired_hits, 0);
    }
}

#[tokio::test]
async fn late_non_referral_cannot_purge_the_new_epoch() {
    let source = FakeSource::new(1, answer);
    let cut = "sub.example.com.";
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[cut]),
        LazyZoneConfig::default(),
    );
    source.set_blocked(true);
    let mut old = Box::pin(lookup(&handler, cut, RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() == 1) => {}
        _ = &mut old => panic!("old delegation lookup must block"),
    }
    source.set_blocked(false);
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &[]));
    lookup(&handler, cut, RecordType::A).await;
    source.release();
    assert!(matches!(
        old.await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    lookup(&handler, cut, RecordType::A).await;
    assert_eq!(source.lookups(), 2, "new A must remain cached");
}

#[tokio::test]
async fn follower_retries_after_a_sibling_publishes_a_newer_serial() {
    let (source, handler) = deletion_fixture();
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    source.serial.store(8, Ordering::SeqCst);
    let mut old = Box::pin(query(RecordType::AAAA));
    tokio::select! {
        () = source.started.notified() => {},
        _ = &mut old => panic!("old should stall"),
    }
    source.serial.store(9, Ordering::SeqCst);
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let (first, second, _) = tokio::join!(
        biased;
        query(RecordType::AAAA),
        query(RecordType::AAAA),
        async {
            source.resume.notify_one();
            old.await
        }
    );
    for result in [first, second, query(RecordType::AAAA).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }))
            ),
            "serial 9 has the name but no AAAA"
        );
    }
}

#[tokio::test]
async fn follower_prefers_a_newer_cached_deletion_to_another_read() {
    for already_sent in [false, true] {
        let (source, handler) = deletion_fixture();
        let query = |ty| lookup(&handler, "gone.example.com.", ty);
        source.serial.store(8, Ordering::SeqCst);
        let mut old = Box::pin(query(RecordType::A));
        tokio::select! {
            () = source.started.notified() => {},
            _ = &mut old => panic!("old should stall"),
        }
        let (follower, _) = tokio::join!(
            biased;
            query(RecordType::A),
            async {
                if already_sent {
                    // Complete the flight, but keep the follower from polling it yet.
                    source.resume.notify_one();
                    old.as_mut().await;
                }
                source.serial.store(9, Ordering::SeqCst);
                doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)).await;
                // A redundant retry would now see a recreated name.
                source.serial.store(10, Ordering::SeqCst);
                if !already_sent {
                    source.resume.notify_one();
                    old.await;
                }
            }
        );
        let LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            soa,
        })) = follower
        else {
            panic!("expected the cached deletion");
        };
        assert!(matches!(&soa.data, RData::SOA(data) if data.serial == 9));
    }
}

#[tokio::test]
async fn failed_follower_retry_cannot_revive_a_retired_address() {
    let (source, handler) = deletion_fixture();
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    handler.apply_metadata(metadata("example.com.", 8, &[]));
    source.serial.store(8, Ordering::SeqCst);
    let mut old = Box::pin(query(RecordType::A));
    tokio::select! {
        () = source.started.notified() => {},
        _ = &mut old => panic!("old should stall"),
    }
    source.serial.store(9, Ordering::SeqCst);
    query(RecordType::AAAA).await;
    // The retry encounters a rollback below the routing serial.
    source.serial.store(7, Ordering::SeqCst);
    let (follower, _) = tokio::join!(
        biased;
        query(RecordType::A),
        async {
            source.resume.notify_one();
            old.await
        }
    );
    assert!(matches!(
        follower,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(handler.stats().retired_hits, 0);
}
