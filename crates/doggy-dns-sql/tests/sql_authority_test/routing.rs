use super::*;

#[tokio::test]
async fn the_longest_configured_zone_answers_the_query() {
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
    // The parent holds the delegation, so a handler chosen by the shorter
    // suffix would answer a referral instead of the child's record.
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
        a_address(query(&authority, "a.sub.example.com.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2),
        "the child zone answers its own name"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the parent answers outside the child zone"
    );
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    assert_eq!(authority.snapshot().zones.len(), 2);
}

#[tokio::test]
async fn a_filter_entry_missing_from_the_database_is_ignored() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;

    let authority = try_build(
        &db.url(),
        &["example.com.", "missing.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    .expect("a filter entry without a zone row is ignored, not fatal");

    assert!(matches!(
        query(&authority, "example.com.", RecordType::A).await,
        LookupControlFlow::Break(_)
    ));
    assert!(
        matches!(
            query(&authority, "missing.com.", RecordType::A).await,
            LookupControlFlow::Skip
        ),
        "a filter entry the database does not hold is not claimed"
    );
    assert_eq!(authority.snapshot().zones.len(), 1);
}

#[tokio::test]
async fn a_filter_entry_added_later_is_served_after_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let first = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, first, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(
        &db.url(),
        &["one.test.", "late.test."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(matches!(
        query(&authority, "www.late.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));

    let late = insert_zone(&mut conn, "late.test.", 1).await;
    insert_a(&mut conn, late, "www.late.test.", Ipv4Addr::new(4, 4, 4, 4)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh installs the filtered zone");

    assert_eq!(
        a_address(query(&authority, "www.late.test.", RecordType::A).await),
        Ipv4Addr::new(4, 4, 4, 4),
        "a filter entry that appears in the database is served"
    );
}

#[tokio::test]
async fn batch_additions_split_the_final_lazy_set_without_deleted_origins() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "keep.test.", 1).await;
    insert_zone(&mut conn, "zzz.test.", 1).await;
    let flip = insert_zone(&mut conn, "flip.test.", 1).await;
    set_load_mode(&mut conn, flip, "snapshot").await;
    let authority = build(
        &db.url(),
        &[],
        LazyZoneConfig {
            cache_size: 16,
            ..Default::default()
        },
    )
    .await;

    let mut active = vec![String::from("keep.test."), String::from("flip.test.")];
    for index in 0..6 {
        let origin = format!("add{index}.test.");
        insert_zone(&mut conn, &origin, 1).await;
        active.push(origin);
    }
    set_load_mode(&mut conn, flip, "lazy").await;
    set_serial(&mut conn, "flip.test.", 2).await;
    sqlx::query("DELETE FROM zones WHERE name = 'zzz.test.'")
        .execute(&mut conn)
        .await
        .expect("delete last origin");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh batch");

    for origin in &active {
        for label in ["a", "b", "c"] {
            query(&authority, &format!("{label}.{origin}"), RecordType::A).await;
        }
        assert_eq!(stats_of(&authority, origin).entries, 2, "{origin}");
    }
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("unchanged round");
    for origin in &active {
        assert_eq!(stats_of(&authority, origin).entries, 2, "{origin}");
    }
}

#[tokio::test]
async fn a_mode_flip_reshards_the_remaining_lazy_zones() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    assert!(stats_of(&authority, "one.test.").hits > 0);

    set_load_mode(&mut conn, two, "snapshot").await;
    set_serial(&mut conn, "two.test.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        0,
        "flipping a zone out of lazy re-splits and rebuilds the remaining lazy zones"
    );
    assert_eq!(
        zone_stats(&authority, "two.test.").mode(),
        LoadMode::Snapshot
    );
}

#[tokio::test]
async fn a_deleted_zone_does_not_reshard_the_remaining_lazy_zones() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    insert_zone(&mut conn, "two.test.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    let hits = stats_of(&authority, "one.test.").hits;
    assert!(hits > 0);

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("two.test.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        hits,
        "a deletion leaves the lazy budget and handlers alone"
    );
    assert!(matches!(
        query(&authority, "www.two.test.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn a_provisional_filter_entry_is_dropped_after_the_first_enumeration() {
    // The database is unreachable at startup, so the filter is only a
    // provisional claim. Once the database answers, an entry it does not hold
    // must stop being claimed (Skip), not stay a permanent SERVFAIL tombstone.
    let path = absent_path();
    let authority = build(
        &url_of(&path),
        &["example.com.", "missing.com."],
        LazyZoneConfig::default(),
    )
    .await;
    assert_eq!(authority.snapshot().configured, 2);
    assert!(matches!(
        query(&authority, "www.missing.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    let mut conn = create_database(&path).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first enumeration succeeds");

    assert!(
        matches!(
            query(&authority, "www.missing.com.", RecordType::A).await,
            LookupControlFlow::Skip
        ),
        "a filter entry with no row is ignored, not claimed forever"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert_eq!(authority.snapshot().configured, 1);

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_filterless_unknown_set_answers_servfail_and_never_skips() {
    let path = absent_path();
    let authority = build(&url_of(&path), &[], LazyZoneConfig::default()).await;

    for name in ["www.example.com.", "other.test."] {
        assert!(
            matches!(
                query(&authority, name, RecordType::A).await,
                LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            ),
            "{name} must not leak to a later plugin while the set is unknown"
        );
        assert!(
            authority.is_authoritative_for(&lower(name)),
            "the plugin default classifies the unknown-set SERVFAIL"
        );
    }

    // Once the set is known, out-of-set names skip normally.
    let mut conn = create_database(&path).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first enumeration succeeds");
    assert!(matches!(
        query(&authority, "other.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_unreadable_zone_set_marks_the_source_down() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    assert!(!authority.snapshot().source_down);

    // The per-connection `data_version` probe still answers with the table
    // gone, so nothing else would flag the source; the enumeration must.
    sqlx::query("DROP TABLE zones")
        .execute(&mut conn)
        .await
        .expect("drop zones");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the zone set cannot be read");
    assert!(
        authority.snapshot().source_down,
        "a failed set enumeration is an outage, not a zone-local error"
    );
}

#[tokio::test]
async fn a_snapshot_zone_added_at_runtime_is_built_on_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;

    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    sqlx::query("UPDATE zones SET load_mode = 'snapshot' WHERE name = 'two.test.'")
        .execute(&mut conn)
        .await
        .expect("set snapshot mode");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh builds the new snapshot zone");

    assert_eq!(
        a_address(query(&authority, "www.two.test.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2)
    );
    let snapshot = authority.snapshot();
    let zone = snapshot
        .zones
        .iter()
        .find(|zone| zone.origin == lower("two.test."))
        .expect("the discovered zone is loaded");
    assert!(
        matches!(zone.stats, ZoneStats::Snapshot(_)),
        "the runtime-added row is served in snapshot mode"
    );
}

#[tokio::test]
async fn a_zone_with_dnssec_rrsets_fails_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone_id = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone_id, "www.example.com.", false).await;
    // The guard reads the `rrsets` table alone and refuses the zone before any
    // record is decoded, so no RRSIG RDATA has to be encoded here.
    insert_rrset(
        &mut conn,
        zone_id,
        "www.example.com.",
        RecordType::RRSIG,
        60,
        &[],
    )
    .await;

    let error = match try_build(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    {
        Ok(_) => panic!("a zone containing DNSSEC RRsets must not start"),
        Err(error) => error,
    };

    assert!(
        error.to_string().contains("DNSSEC"),
        "the error names the cause: {error}"
    );
    assert!(
        error.to_string().contains("example.com."),
        "the error names the zone: {error}"
    );
}

#[tokio::test]
async fn an_unreachable_database_starts_empty_and_answers_servfail() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;

    assert!(
        authority.snapshot().zones.is_empty(),
        "no zone could be loaded"
    );
    assert!(
        authority.snapshot().source_down,
        "an unreachable database is already down at startup"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}
