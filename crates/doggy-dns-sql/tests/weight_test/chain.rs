use super::*;

#[tokio::test]
async fn cname_chain_and_wildcard_carry_start_and_weights() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    weighted_name(&mut conn, zone_id, "*.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "*.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (1, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    weighted_name(&mut conn, zone_id, "target.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "target.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 3)),
            (5, Ipv4Addr::new(192, 0, 2, 4)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let wildcard = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&wildcard);
    assert_eq!(start, 0);
    assert_eq!(answers.len(), 2);
    assert_eq!(weights, &[0, 1]);
    let wildcard_fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &lower("foo.example.com."),
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    let (_, start, weights) = weighted_tail(&wildcard_fast);
    assert_eq!(start, 0);
    assert_eq!(weights, &[0, 1]);

    let alias = source
        .lookup(
            &lower("example.com."),
            DEFAULT_VIEW_ID,
            &lower("alias.example.com."),
            RecordType::A,
        )
        .await
        .expect("lazy lookup")
        .response;
    let (answers, start, weights) = weighted_tail(&alias);
    assert_eq!(start, 1, "CNAME link stays ahead of the weighted tail");
    assert!(matches!(answers[0].data, RData::CNAME(CNAME(_))));
    assert_eq!(answers.len(), 3);
    assert_eq!(weights, &[0, 5]);
    let index =
        pick_weighted_index(answers.len(), start, weights).expect("one positive weight wins");
    assert_eq!(index, start + 1);
    assert_eq!(a_ip(&answers[index]), Ipv4Addr::new(192, 0, 2, 4));
}

#[tokio::test]
async fn cname_chain_with_all_zero_weights_answers_chained_negative() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "alias.example.com.", false).await;
    insert_cname(
        &mut conn,
        zone_id,
        "alias.example.com.",
        "target.example.com.",
    )
    .await;
    weighted_name(&mut conn, zone_id, "target.example.com.").await;
    weighted_a(
        &mut conn,
        zone_id,
        "target.example.com.",
        &[
            (0, Ipv4Addr::new(192, 0, 2, 1)),
            (0, Ipv4Addr::new(192, 0, 2, 2)),
        ],
    )
    .await;
    conn.close().await.expect("close writer");

    let source = source(&db.url(), SqlSourceConfig::default());
    let snapshot = snapshot_of(&source).await;
    let origin = lower("example.com.");
    let query = lower("alias.example.com.");
    let lazy = source
        .lookup(&origin, DEFAULT_VIEW_ID, &query, RecordType::A)
        .await
        .expect("lazy lookup")
        .response;
    let fast = snapshot
        .answer(
            &SqlSourceConfig::default(),
            DEFAULT_VIEW_ID,
            &query,
            RecordType::A,
        )
        .await
        .expect("snapshot answer");
    for response in [&lazy, &fast] {
        let AuthorityResponse::ChainedNegative {
            response_code,
            answers,
            soa,
        } = response
        else {
            panic!(
                "all-zero weights through a CNAME chain must be ChainedNegative, got {response:?}"
            );
        };
        assert_eq!(*response_code, ResponseCode::NoError);
        assert_eq!(answers.len(), 1, "the chain keeps its CNAME link");
        assert_eq!(answers[0].record_type(), RecordType::CNAME);
        assert_eq!(soa.record_type(), RecordType::SOA);
    }
}
