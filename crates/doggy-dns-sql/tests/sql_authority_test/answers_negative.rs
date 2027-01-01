use super::*;

/// The handler inherits the source's `ANY` policy: the default minimal HINFO
/// comes back through `AuthorityHandler::lookup`, not just the raw source.
#[tokio::test]
async fn the_authority_answers_any_with_the_minimal_hinfo() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    conn.close().await.expect("close");
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    match query(&authority, "www.example.com.", RecordType::ANY).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].record_type(), RecordType::HINFO);
        }
        other => panic!("expected the minimal ANY answer, got {other}"),
    }
}

#[tokio::test]
async fn the_negative_ttl_cap_bounds_a_cached_negative() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    // The source keeps its own cap unset, so only the handler's clamp can
    // shorten the 60-second negative TTL this zone carries. A cap of zero makes
    // the entry unusable without waiting out a real TTL.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(0),
        max_stale: Duration::ZERO,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["example.com."], config).await;

    assert_eq!(
        response_code(query(&authority, "absent.example.com.", RecordType::A).await),
        ResponseCode::NXDomain
    );

    // Without the clamp the entry would still be fresh and answer NXDOMAIN.
    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    assert!(matches!(
        query(&authority, "absent.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn the_negative_ttl_cap_reaches_the_ds_at_a_cut() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.sub.example.com.").expect("ns target")
        ))],
    )
    .await;
    // The zone's own negative TTL is 60 (SOA MINIMUM and SOA TTL both 60), so
    // only the cap can shorten the clipped SOA the cut's DS NODATA carries.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(5),
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["example.com."], config).await;

    match query(&authority, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => {
            assert_eq!(soa.ttl, 5, "the wire SOA TTL matches the cached entry");
        }
        other => panic!("expected NODATA, got {other}"),
    }
}
