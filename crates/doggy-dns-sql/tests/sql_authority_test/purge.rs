use super::*;

#[tokio::test]
async fn clear_all_drops_every_cached_answer() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the answer is served from the cache"
    );

    CachePurge::clear_all(authority.as_ref());

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9),
        "the next query reads the database again"
    );
}

#[tokio::test]
async fn clear_name_purges_only_the_named_records() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    insert_a(
        &mut conn,
        zone,
        "api.example.com.",
        Ipv4Addr::new(3, 3, 3, 3),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    a_address(query(&authority, "www.example.com.", RecordType::A).await);
    a_address(query(&authority, "api.example.com.", RecordType::A).await);
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    set_a(&mut conn, "api.example.com.", Ipv4Addr::new(8, 8, 8, 8)).await;

    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("www.example.com.").expect("name"),
        &[RecordType::A],
    );

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9)
    );
    assert_eq!(
        a_address(query(&authority, "api.example.com.", RecordType::A).await),
        Ipv4Addr::new(3, 3, 3, 3),
        "the other name keeps its entry"
    );
}

#[tokio::test]
async fn clear_name_routes_to_the_owning_zone() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let parent = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        parent,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    // The parent holds the delegation, so the child must own the purge scope.
    insert_name(&mut conn, parent, "sub.example.com.", true).await;
    insert_rrset(
        &mut conn,
        parent,
        "sub.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns1.sub.example.com.").expect("ns target")
        ))],
    )
    .await;
    let child = insert_zone(&mut conn, "sub.example.com.", 1).await;
    insert_a(
        &mut conn,
        child,
        "a.sub.example.com.",
        Ipv4Addr::new(2, 2, 2, 2),
    )
    .await;
    let authority = build(
        &db.url(),
        &["example.com.", "sub.example.com."],
        LazyZoneConfig::default(),
    )
    .await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert_eq!(
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2)
    );
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    set_a(&mut conn, "a.sub.example.com.", Ipv4Addr::new(8, 8, 8, 8)).await;
    let parent_misses = stats_of(&authority, "example.com.").misses;

    CachePurge::clear_name(
        authority.as_ref(),
        &Name::from_str("a.sub.example.com.").expect("name"),
        &[RecordType::A],
    );

    assert_eq!(
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(8, 8, 8, 8),
        "the owning zone re-fetches the purged name"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the other zone keeps its cached answer"
    );
    let parent_stats = stats_of(&authority, "example.com.");
    assert_eq!(
        parent_stats.misses, parent_misses,
        "the parent cache was not purged"
    );
    assert_eq!(
        parent_stats.entries, 1,
        "the parent entry survived the purge"
    );
}
