use super::*;

#[tokio::test]
async fn snapshot_reports_the_shared_source_health() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let _zone = insert_zone(&mut conn, "example.com.", 1).await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    assert!(!authority.snapshot().source_down);
    health.mark_down();
    assert!(authority.snapshot().source_down);
    health.mark_up();
    assert!(!authority.snapshot().source_down);
}

#[tokio::test]
async fn a_late_database_is_installed_by_the_refresh_round() {
    // No database file yet: the lazy pool lets the authority start with its
    // zones configured but unloaded, which is the state a start-up outage
    // leaves behind.
    let path = absent_path();
    let authority = build(&url_of(&path), &["example.com."], LazyZoneConfig::default()).await;
    assert!(
        authority.snapshot().zones.is_empty(),
        "no zone could be loaded"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    // The database appears, schema and all, on another connection.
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
        .expect("refresh installs the zone");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the refresh round loads a zone the database did not have at startup"
    );
    assert!(
        !authority.snapshot().source_down,
        "a successful metadata read brings the source back up"
    );

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn is_authoritative_is_true() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(authority.is_authoritative());
}

#[tokio::test]
async fn an_overlay_default_authority_is_not_authoritative() {
    let authority = build_with_default(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    assert!(!authority.is_authoritative());
}

#[tokio::test]
async fn an_overlay_default_with_no_loaded_handler_is_provisional() {
    let authority = build_with_default(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;

    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        query(&authority, "other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

/// Both configured zones have no metadata, so both answer from the plugin-level
/// default: authoritative breaks on the failure, overlay keeps it provisional.
#[tokio::test]
async fn missing_metadata_follows_the_default_authoritative() {
    let authoritative = build(
        &missing_db_url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
    )
    .await;
    for name in ["www.example.com.", "www.example.org."] {
        assert!(matches!(
            query(&authoritative, name, RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }

    let overlay = build_with_default(
        &missing_db_url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    for name in ["www.example.com.", "www.example.org."] {
        assert!(matches!(
            query(&overlay, name, RecordType::A).await,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
}

/// One plugin, two zones, two modes: the DB column decides per zone, so the
/// authoritative zone answers an unknown name with a negative and the overlay
/// zone leaves it to the next handler.
#[tokio::test]
async fn a_mixed_plugin_applies_each_zone_mode_from_the_database() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let owner = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        owner,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let overlay = insert_zone(&mut conn, "example.org.", 1).await;
    set_authoritative(&mut conn, overlay, false).await;
    insert_a(
        &mut conn,
        overlay,
        "www.example.org.",
        Ipv4Addr::new(2, 2, 2, 2),
    )
    .await;
    // The plugin default is authoritative; only the DB column can make the
    // second zone an overlay.
    let authority = build(
        &db.url(),
        &["example.com.", "example.org."],
        LazyZoneConfig::default(),
    )
    .await;
    assert!(
        authority.is_authoritative(),
        "the plugin default is authoritative"
    );

    let modes: Vec<bool> = authority
        .snapshot()
        .zones
        .iter()
        .map(|zone| zone.stats.authoritative())
        .collect();
    assert_eq!(modes, vec![true, false], "stats carry each zone's DB mode");
    // The AA bit of a *failed* lookup is the owning zone's, not the plugin
    // default: a mixed plugin must not report the overlay zone as authoritative.
    assert!(
        authority.is_authoritative_for(&LowerName::from(
            Name::from_str("www.example.com.").expect("owner name")
        )),
        "the authoritative zone's error carries AA"
    );
    assert!(
        !authority.is_authoritative_for(&LowerName::from(
            Name::from_str("www.example.org.").expect("overlay name")
        )),
        "the overlay zone's error does not carry AA"
    );

    // Positive answers are answers in both modes.
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1)
    );
    assert!(matches!(
        query(&authority, "www.example.org.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));

    // The unknown names split by mode: the authoritative zone owns its
    // negative, the overlay leaves it for the next plugin.
    assert_eq!(
        response_code(query(&authority, "absent.example.com.", RecordType::A).await),
        ResponseCode::NXDomain
    );
    assert!(matches!(
        query(&authority, "absent.example.org.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn a_zone_added_to_the_database_is_served_after_the_next_refresh() {
    // Without a pre-filter, the database's `zones` table is the whole served
    // set: a row added while the daemon runs joins it on the next round.
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let one = insert_zone(&mut conn, "one.test.", 1).await;
    insert_a(&mut conn, one, "www.one.test.", Ipv4Addr::new(1, 1, 1, 1)).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    assert_eq!(authority.snapshot().zones.len(), 1);
    assert!(matches!(
        query(&authority, "www.two.test.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    // Warm the first zone's cache so the reshard rebuild is observable.
    query(&authority, "www.one.test.", RecordType::A).await;
    query(&authority, "www.one.test.", RecordType::A).await;
    assert!(stats_of(&authority, "one.test.").hits > 0);

    let two = insert_zone(&mut conn, "two.test.", 1).await;
    insert_a(&mut conn, two, "www.two.test.", Ipv4Addr::new(2, 2, 2, 2)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh installs the new zone");
    assert_eq!(
        stats_of(&authority, "one.test.").hits,
        0,
        "a new lazy zone re-splits the budgets and rebuilds every lazy handler"
    );

    assert_eq!(
        a_address(query(&authority, "www.two.test.", RecordType::A).await),
        Ipv4Addr::new(2, 2, 2, 2),
        "the new row is served after one metadata round"
    );
    assert_eq!(
        a_address(query(&authority, "www.one.test.", RecordType::A).await),
        Ipv4Addr::new(1, 1, 1, 1),
        "the existing zone keeps answering"
    );
    assert_eq!(authority.snapshot().zones.len(), 2);
}

/// A configured zone whose `zones` row disappears stops answering as soon as a
/// refresh round sees it, instead of serving a decommissioned zone.
#[tokio::test]
async fn a_decommissioned_zone_is_dropped_on_the_next_refresh() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(authority.snapshot().zones.len(), 1);

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round commits");

    assert!(
        authority.snapshot().zones.is_empty(),
        "the handler is removed"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    // The tombstone is not permanent: recreating the row re-installs a handler.
    // The serial does not need to move: no handler exists to compare against.
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(3, 3, 3, 3),
    )
    .await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round installs the recreated zone");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(3, 3, 3, 3),
        "a recreated row ends the tombstone"
    );
}

/// The collector's view: a loaded zone carries its age, and a zone whose row
/// vanished stays counted as configured while leaving the loaded list.
#[tokio::test]
async fn the_snapshot_reports_configured_loaded_and_metadata_age() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    let snapshot = authority.snapshot();
    assert_eq!(snapshot.configured, 1);
    assert_eq!(snapshot.refresh_failures, 0);
    assert!(
        snapshot.poll_age.is_none(),
        "no poll task has run in this test"
    );
    assert_eq!(snapshot.zones.len(), 1);
    assert_eq!(snapshot.zones[0].origin, lower("example.com."));
    assert_eq!(snapshot.zones[0].stats.serial(), 1);
    assert!(snapshot.zones[0].metadata_age < Duration::from_secs(5));

    sqlx::query("DELETE FROM zones WHERE name = ?1")
        .bind("example.com.")
        .execute(&mut conn)
        .await
        .expect("delete zone");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the round commits");

    let snapshot = authority.snapshot();
    assert_eq!(snapshot.configured, 1, "the zone is still configured");
    assert!(snapshot.zones.is_empty());
}

/// An overlay still breaks on a referral: it owns the delegations it hands
/// out, even though its own negatives fall through to a later resolver.
#[tokio::test]
async fn an_overlay_zone_still_breaks_on_a_referral() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_authoritative(&mut conn, zone, false).await;
    insert_name(&mut conn, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut conn,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns.child.example.com.").expect("ns")
        ))],
    )
    .await;
    conn.close().await.expect("close");
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    match query(&authority, "host.child.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { authorities, .. })) => {
            assert!(
                authorities
                    .iter()
                    .any(|record| record.record_type() == RecordType::NS)
            );
        }
        other => panic!("an overlay must still hand out its delegation, got {other}"),
    }
}

/// The database mode wins over the plugin default once the metadata loads.
#[tokio::test]
async fn a_loaded_zone_ignores_the_plugin_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_authoritative(&mut conn, zone, false).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(1, 1, 1, 1),
    )
    .await;
    let authority = build_with_default(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await;

    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(matches!(
        query(&authority, "absent.example.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

/// The control plane reports the serial the zone is answering under, so a
/// lookup's stats carry the metadata serial alongside the counters.
#[tokio::test]
async fn stats_include_the_serial() {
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
    assert_eq!(authority.snapshot().zones[0].stats.serial(), 1);
}

#[tokio::test]
async fn refresh_metadata_advances_the_epoch_and_reads_the_new_data() {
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

    a_address(query(&authority, "www.example.com.", RecordType::A).await);
    assert_eq!(epoch(&authority, "example.com."), 0);

    set_serial(&mut conn, "example.com.", 2).await;
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");

    assert_eq!(epoch(&authority, "example.com."), 1, "the epoch advanced");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9),
        "the advanced epoch hides the old entry"
    );

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("second refresh");
    assert_eq!(
        epoch(&authority, "example.com."),
        1,
        "an unchanged serial does not advance the epoch"
    );
}

#[tokio::test]
async fn the_refresh_task_follows_data_version_and_stops_with_the_authority() {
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
    a_address(query(&authority, "www.example.com.", RecordType::A).await);

    let task = authority.spawn_refresh(Duration::from_millis(10));
    set_serial(&mut conn, "example.com.", 2).await;
    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(9, 9, 9, 9)).await;

    wait_for(|| epoch(&authority, "example.com.") == 1).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(9, 9, 9, 9)
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}

/// A successful poll stamps its age, and a metadata round that fails is
/// counted instead of vanishing into a log line.
#[tokio::test]
async fn the_refresh_task_stamps_the_poll_and_counts_failed_rounds() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let task = authority.spawn_refresh(Duration::from_millis(10));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while authority.snapshot().poll_age.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first poll never answered"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Break the metadata read: the next round fails and must be counted.
    sqlx::query("DROP TABLE names")
        .execute(&mut conn)
        .await
        .expect("drop names");
    while authority.snapshot().refresh_failures == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a failed round was never counted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !authority.snapshot().source_down,
        "a zone-local metadata error must not take the whole plugin down"
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}

/// A build held back by its backoff must not consume `data_version`: the poll
/// keeps retrying and the build lands once the backoff expires, without
/// another write to move the version.
#[tokio::test]
async fn a_backoff_deferred_build_is_retried_without_a_new_write() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    // A flip whose first build meets an unreadable table fails the round.
    sqlx::query("ALTER TABLE records RENAME TO records_offline")
        .execute(&mut conn)
        .await
        .expect("take records offline");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;

    let task = authority.spawn_refresh(Duration::from_millis(10));
    wait_for(|| authority.snapshot().refresh_failures >= 1).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed flip leaves the lazy handler answering"
    );

    sqlx::query("ALTER TABLE records_offline RENAME TO records")
        .execute(&mut conn)
        .await
        .expect("restore records");

    // Jump past the 30-second build backoff with the clock paused, so the
    // poll's next round retries the build without any further write.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();

    wait_for(|| zone_stats(&authority, "example.com.").mode() == LoadMode::Snapshot).await;
    assert_eq!(
        snapshot_stats_of(&authority, "example.com.").serial,
        2,
        "the retried flip built the new serial"
    );

    drop(authority);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the refresh task ends once the authority is dropped")
        .expect("the refresh task does not panic");
}
