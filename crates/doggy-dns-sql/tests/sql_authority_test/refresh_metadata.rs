use super::*;

#[tokio::test]
async fn refresh_replaces_parent_data_before_the_delegation_poll() {
    let db = TempDb::new().await;
    let authority = refresh_new_delegation(&db, Arc::new(SourceHealth::default())).await;
    let host = "ns.child.example.com.";
    let hits = stats_of(&authority, "example.com.").hits;
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert_eq!(stats_of(&authority, "example.com.").hits, hits + 1);
    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("child.example.com.").expect("cut"),
        &[RecordType::NS],
    );
    assert_eq!(stats_of(&authority, "example.com.").entries, 0);
}

#[tokio::test]
async fn retired_cut_survives_the_metadata_poll() {
    let db = TempDb::new().await;
    let health = Arc::new(SourceHealth::default());
    let authority = refresh_new_delegation(&db, Arc::clone(&health)).await;
    let mut conn = writer(&db.url()).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("metadata");
    assert_eq!(stats_of(&authority, "example.com.").retired_entries, 1);
    health.mark_down();
    for host in ["ns.child.example.com.", "other.child.example.com."] {
        assert!(matches!(
            query(&authority, host, RecordType::A).await,
            LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
        ));
    }
    assert_eq!(stats_of(&authority, "example.com.").retired_hits, 2);
    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("child.example.com.").expect("cut"),
        &[RecordType::NS],
    );
    assert_eq!(stats_of(&authority, "example.com.").entries, 0);
    assert!(matches!(
        query(&authority, "ns.child.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn later_lookup_cannot_serve_a_known_rollback() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 7).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let host = "www.example.com.";
    let mut tx = conn.begin().await.expect("begin");
    insert_a(&mut tx, zone, host, Ipv4Addr::new(192, 0, 2, 4)).await;
    set_serial(&mut tx, "example.com.", 9).await;
    tx.commit().await.expect("commit");
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    // Simulate reading a lagging replica before the metadata poll.
    let mut tx = conn.begin().await.expect("begin rollback");
    for table in ["records", "rrsets", "names"] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(&mut *tx)
            .await
            .expect("empty fixture");
    }
    set_serial(&mut tx, "example.com.", 8).await;
    tx.commit().await.expect("commit rollback");
    for later in [
        query(&authority, host, RecordType::AAAA).await,
        doggy_dns_sql::refresh_lookup(query(&authority, host, RecordType::A)).await,
    ] {
        assert!(matches!(
            later,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));

    set_serial(&mut conn, "example.com.", 10).await;
    for ty in [RecordType::AAAA, RecordType::A] {
        assert_eq!(
            response_code(query(&authority, host, ty).await),
            ResponseCode::NXDomain
        );
    }
}
