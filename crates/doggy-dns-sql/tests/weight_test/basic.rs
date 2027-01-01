use super::*;

#[tokio::test]
async fn sql_keeps_all_candidates_and_original_ttl() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
            (0, Ipv4Addr::new(192, 0, 2, 3)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let lazy = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("www.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&lazy, &fast] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 3, "all candidates survive to userspace");
        assert_eq!(weights, &[0, 5, 0]);
        assert!(
            answers.iter().all(|record| record.ttl == 60),
            "the service keeps the stored rrset TTL"
        );
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(index, 1);
        assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 2));
    }
}

#[tokio::test]
async fn lazy_cache_hits_keep_every_candidate() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "www.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "www.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (1, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let authority = build_authority(&db.url()).await;
    for _ in 0..2 {
        let LookupControlFlow::Break(Ok(response)) = authority
            .lookup(
                &lower("www.example.com."),
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await
        else {
            panic!("expected a weighted answer");
        };
        let (answers, start, weights) = weighted_tail(&response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2, "cache hits do not freeze one record");
        assert_eq!(weights, &[0, 1]);
    }
}

#[tokio::test]
async fn switch_off_returns_all_and_all_zero_answers_nodata() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "plain.example.com.", false).await;
    weighted_a(
        &mut conn,
        zone_id,
        "plain.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    weighted_name(&mut conn, zone_id, "drained.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "drained.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (0, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let plain = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let AuthorityResponse::Answer { answers, .. } = &plain else {
        panic!("switch off must return a plain answer, got {plain:?}");
    };
    assert_eq!(answers.len(), 2);
    let plain_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("plain.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let AuthorityResponse::Answer { answers, .. } = &plain_fast else {
        panic!("switch off snapshot answer, got {plain_fast:?}");
    };
    assert_eq!(answers.len(), 2);

    let drained = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let drained_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("drained.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&drained, &drained_fast] {
        assert!(
            matches!(
                response,
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }
            ),
            "all-zero weights answer NODATA, got {response:?}"
        );
    }
}

#[tokio::test]
async fn aaaa_shares_the_owner_name_switch() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "dual.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "dual.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (5, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    let v6 = |last: u16| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last);
    insert_rrset_weighted(
        &mut conn,
        zone_id,
        "default",
        "dual.example.com.",
        RecordType::AAAA,
        60,
        &[(0, RData::AAAA(AAAA(v6(1)))), (7, RData::AAAA(AAAA(v6(2))))],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("dual.example.com.");
    let lazy_a = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::A)
        .await
        .expect("lazy A lookup")
        .response;
    let fast_a = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::A,
        )
        .await
        .expect("snapshot A answer");
    for response in [&lazy_a, &fast_a] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2);
        assert_eq!(weights, &[0, 5]);
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(index, 1);
        assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 2));
    }
    let lazy_aaaa = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::AAAA)
        .await
        .expect("lazy AAAA lookup")
        .response;
    let fast_aaaa = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::AAAA,
        )
        .await
        .expect("snapshot AAAA answer");
    for response in [&lazy_aaaa, &fast_aaaa] {
        let (answers, start, weights) = weighted_tail(response);
        assert_eq!(start, 0);
        assert_eq!(answers.len(), 2);
        assert_eq!(weights, &[0, 7]);
        assert!(
            answers
                .iter()
                .all(|record| record.record_type() == RecordType::AAAA)
        );
        let index =
            pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
        assert_eq!(aaaa_ip(&answers[index]), v6(2));
    }
}

#[tokio::test]
async fn apex_any_ignores_weight_switch_and_keeps_all_records() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "example.com.", false).await;
    set_name_weighted(&mut conn, zone_id, "default", "example.com.", true).await;
    weighted_a(
        &mut conn,
        zone_id,
        "example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 31)),
            (0, Ipv4Addr::new(192, 0, 2, 32)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let full = source(&db.url(), FULL_ANY);
    let snapshot = snapshot_of(&full).await;
    let origin = lower("example.com.");
    let lazy_any = full
        .lookup(&origin, DEFAULT_VIEW_ID, &origin, RecordType::ANY)
        .await
        .expect("lazy apex ANY")
        .response;
    let fast_any = snapshot
        .answer(&FULL_ANY, DEFAULT_VIEW_ID, &origin, RecordType::ANY)
        .await
        .expect("snapshot apex ANY");
    assert_eq!(
        format!("{lazy_any:?}"),
        format!("{fast_any:?}"),
        "apex full ANY parity"
    );
    for response in [&lazy_any, &fast_any] {
        let AuthorityResponse::Answer { answers, .. } = response else {
            panic!("apex full ANY must stay a plain answer, got {response:?}");
        };
        assert_eq!(answers.len(), 3, "SOA plus both zero-weight A records");
        assert_eq!(answers[0].record_type(), RecordType::SOA);
        assert_eq!(answers[1].record_type(), RecordType::A);
        assert_eq!(answers[2].record_type(), RecordType::A);
    }

    let minimal = source(&db.url(), SqlSourceConfig::default());
    let lazy_min = minimal
        .lookup(&origin, DEFAULT_VIEW_ID, &origin, RecordType::ANY)
        .await
        .expect("lazy minimal apex ANY")
        .response;
    let fast_min = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &origin,
            RecordType::ANY,
        )
        .await
        .expect("snapshot minimal apex ANY");
    assert_eq!(format!("{lazy_min:?}"), format!("{fast_min:?}"));
    for response in [&lazy_min, &fast_min] {
        let AuthorityResponse::Answer { answers, .. } = response else {
            panic!("minimal apex ANY must stay a plain answer, got {response:?}");
        };
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].record_type(), RecordType::HINFO);
    }
}
