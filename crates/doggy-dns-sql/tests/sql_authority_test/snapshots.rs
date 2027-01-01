use super::*;

#[tokio::test]
async fn a_serial_bump_rebuilds_the_snapshot() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    set_a(&mut conn, "www.example.com.", Ipv4Addr::new(192, 0, 2, 2)).await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 2),
        "the rebuilt snapshot serves the committed answer"
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(stats.serial, 2);
    assert_eq!(stats.epoch, 1, "one snapshot generation replaced the first");
    assert_eq!(stats.builds, 2);
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_failed_snapshot_rebuild_keeps_the_old_snapshot() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    sqlx::query("UPDATE records SET rdata = x'00'")
        .execute(&mut conn)
        .await
        .expect("corrupt the record");
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a permanent build error is not a failed round");

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1),
        "the previous snapshot keeps answering"
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        stats.serial, 1,
        "the old snapshot's serial is still current"
    );
    assert_eq!(stats.build_failures, 1);

    // The permanent error backs off by serial too: another round does not
    // re-read and re-fail the zone.
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the retry is held by its backoff");
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(stats.build_failures, 1, "the backoff held the retry");
    conn.close().await.expect("close writer");
}

/// A flip whose snapshot cannot be built stays lazy, but the lazy handler
/// takes the flip's metadata: the zone must not answer under the old serial
/// (and old cuts) until someone bumps again.
#[tokio::test]
async fn a_failed_flip_to_snapshot_keeps_lazy_with_the_new_metadata() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    sqlx::query("UPDATE records SET rdata = x'00'")
        .execute(&mut conn)
        .await
        .expect("corrupt the record");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a permanent build error is not a failed round");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed build leaves the lazy handler answering"
    );
    let stats = stats_of(&authority, "example.com.");
    assert_eq!(
        stats.serial, 2,
        "the flip's metadata reached the surviving lazy handler"
    );
    conn.close().await.expect("close writer");
}

/// A flip whose build fails transiently is retried after the backoff. The
/// surviving lazy handler already carries the flip's serial, so the retry
/// looks like a mode change without a move unless the pending build re-queues it.
#[tokio::test]
async fn a_transiently_failed_flip_is_retried_after_the_backoff() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    // An unreadable table is a transient build error, unlike a corrupt row:
    // the round fails and must be retried, not treated as zone data.
    sqlx::query("ALTER TABLE records RENAME TO records_offline")
        .execute(&mut conn)
        .await
        .expect("take records offline");
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("a transient build error fails the round");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the failed flip leaves the lazy handler answering"
    );

    sqlx::query("ALTER TABLE records_offline RENAME TO records")
        .execute(&mut conn)
        .await
        .expect("restore records");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a build inside its backoff is skipped, not failed");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the backoff still holds the build"
    );

    // Jump past the 30-second build backoff with the clock paused, so the
    // SQLite I/O around it still runs on real time.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the pending flip builds after its backoff");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot,
        "the retried flip replaces the lazy handler"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

/// One zone's transient metadata error must not drop another zone's queued
/// snapshot build: the round fails, but the build still runs.
#[tokio::test]
async fn a_zone_metadata_error_does_not_drop_another_zones_build() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let broken = insert_zone(&mut conn, "broken.test.", 1).await;
    insert_a(
        &mut conn,
        broken,
        "a.broken.test.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let flipped = insert_zone(&mut conn, "flipped.test.", 1).await;
    insert_a(
        &mut conn,
        flipped,
        "a.flipped.test.",
        Ipv4Addr::new(192, 0, 2, 2),
    )
    .await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["broken.test.", "flipped.test."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    corrupt_serial(&mut conn, "broken.test.").await;
    set_load_mode(&mut conn, flipped, "snapshot").await;
    set_serial(&mut conn, "flipped.test.", 2).await;
    health.mark_down();
    assert!(authority.snapshot().source_down);

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the metadata error fails the round");
    assert!(
        !authority.snapshot().source_down,
        "the committed round lifts the flag even with a zone-local error"
    );
    assert_eq!(
        zone_stats(&authority, "flipped.test.").mode(),
        LoadMode::Snapshot,
        "the sibling build still ran"
    );
    assert_eq!(
        a_address(query(&authority, "a.flipped.test.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 2)
    );
    conn.close().await.expect("close writer");
}

/// A zone-local data error is not an outage: even when every zone's metadata
/// errors, the committed round proves the connection worked, so an earlier
/// outage flag lifts.
#[tokio::test]
async fn every_zone_failing_still_proves_the_source_answered() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "broken.test.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "a.broken.test.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let health = Arc::new(SourceHealth::default());
    let authority = build_with_health(
        &db.url(),
        &["broken.test."],
        LazyZoneConfig::default(),
        Arc::clone(&health),
    )
    .await;

    corrupt_serial(&mut conn, "broken.test.").await;
    health.mark_down();
    assert!(authority.snapshot().source_down);

    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the zone-local error fails the round");
    assert!(
        !authority.snapshot().source_down,
        "the committed round proves the source answered"
    );
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_load_mode_flip_on_a_serial_bump_replaces_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy
    );

    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert!(stats.records >= 1);
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    set_load_mode(&mut conn, zone, "lazy").await;
    set_serial(&mut conn, "example.com.", 3).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    let stats = stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy
    );
    assert_eq!(
        stats.entries, 0,
        "a fresh lazy handler starts with no cache"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_snapshot_overlay_skips_negatives_and_marks_positives_overlay() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_authoritative(&mut conn, zone, false).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert!(matches!(
        query(&authority, "missing.example.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
    ));
    assert!(!authority.is_authoritative_for(&lower("www.example.com.")));
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn a_late_database_installs_a_snapshot_zone() {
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

    let mut conn = create_database(&path).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the first round installs the zone");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
    let _ = std::fs::remove_file(&path);
}

/// A zone whose row no longer decodes (an SOA mname that is not a name) is a
/// data condition, not a round failure: the previous metadata keeps serving,
/// the source stays up, and a writer's fix on the next poll is picked up.
#[tokio::test]
async fn an_invalid_metadata_row_keeps_the_previous_metadata() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    // Warm the cache: the kept metadata answers from it, while a miss would
    // read the zone row that is about to stop decoding.
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    sqlx::query("UPDATE zones SET soa_mname = 'bad name' WHERE id = ?1")
        .bind(zone)
        .execute(&mut conn)
        .await
        .expect("corrupt the mname");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("an invalid zone row is a data condition, not a round failure");
    assert!(
        !authority.snapshot().source_down,
        "a zone-local data error is not an outage"
    );
    assert_eq!(
        zone_stats(&authority, "example.com.").serial(),
        1,
        "the previous metadata keeps answering"
    );
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );

    sqlx::query("UPDATE zones SET soa_mname = 'ns1.example.com.', soa_serial = 2 WHERE id = ?1")
        .bind(zone)
        .execute(&mut conn)
        .await
        .expect("fix the mname");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("the fixed row refreshes");
    assert_eq!(
        zone_stats(&authority, "example.com.").serial(),
        2,
        "a writer's fix lands without a new handler"
    );
    conn.close().await.expect("close writer");
}

/// A `load_mode` flip without a serial bump is not a zone change: the current
/// handler keeps serving and the column is only read again after the serial
/// moves (the test above covers the flip that does arrive with one).
#[tokio::test]
async fn a_mode_flip_without_a_serial_bump_keeps_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    set_load_mode(&mut conn, zone, "snapshot").await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a mode change without a serial move is not a failed round");

    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Lazy,
        "the handler only changes with the serial"
    );
    assert_eq!(zone_stats(&authority, "example.com.").serial(), 1);
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await.expect("close writer");
}

/// One RRset over the record cap is a data error with different blast radii:
/// a snapshot refuses the whole zone at build time, while a lazy zone starts
/// and fails only the lookup that reads the oversized RRset.
#[tokio::test]
async fn an_oversized_rrset_fails_the_snapshot_build_and_the_lazy_lookup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "big.example.com.", false).await;
    let rdatas: Vec<RData> = (0..1025u32)
        .map(|i| RData::A(A(Ipv4Addr::new(10, 0, (i / 256) as u8, (i % 256) as u8))))
        .collect();
    insert_rrset(
        &mut conn,
        zone,
        "big.example.com.",
        RecordType::A,
        60,
        &rdatas,
    )
    .await;

    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert!(
        matches!(
            query(&authority, "big.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "the lazy lookup refuses the oversized RRset"
    );

    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    let error = match try_build(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        true,
    )
    .await
    {
        Ok(_) => panic!("the snapshot build must refuse the whole zone"),
        Err(error) => error,
    };
    assert!(is_invalid_zone(&error), "{error:#}");
    conn.close().await.expect("close writer");
}

/// A signature committed after the snapshot loaded is caught by the next
/// round's metadata read: the handler is dropped, so the zone answers SERVFAIL
/// instead of keeping an answer the source can no longer vouch for.
#[tokio::test]
async fn a_dnssec_row_after_the_snapshot_load_drops_the_handler() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );

    // The DNSSEC check reads `rrsets`, so the row alone is enough. The serial
    // stays put: only the metadata phase can notice, no build is queued.
    sqlx::query("INSERT INTO rrsets (zone_id, name, record_type, ttl) VALUES (?1, ?2, 46, 60)")
        .bind(zone)
        .bind("www.example.com.")
        .execute(&mut conn)
        .await
        .expect("insert the signature rrset");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("a signed zone is skipped, not a failed round");

    assert!(
        authority
            .snapshot()
            .zones
            .iter()
            .all(|loaded| loaded.origin != lower("example.com.")),
        "the signed zone's handler is dropped"
    );
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    conn.close().await.expect("close writer");
}

#[tokio::test]
async fn deleted_owner_overlay_default() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build_with_default(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        false,
    )
    .await;
    assert!(authority.is_authoritative_for(&lower("www.example.com.")));
    sqlx::query("DELETE FROM zones")
        .execute(&mut conn)
        .await
        .expect("delete");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");
    let flow = query(&authority, "www.example.com.", RecordType::A).await;
    assert!(matches!(
        flow,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn new_delegation_before_poll() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let mut tx = conn.begin().await.expect("tx");
    insert_name(&mut tx, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut tx,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(
            Name::from_str("ns.child.example.com.").expect("ns")
        ))],
    )
    .await;
    insert_a(
        &mut tx,
        zone,
        "ns.child.example.com.",
        Ipv4Addr::new(192, 0, 2, 4),
    )
    .await;
    set_serial(&mut tx, "example.com.", 2).await;
    tx.commit().await.expect("commit");
    let before = query(&authority, "ns.child.example.com.", RecordType::A).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh");
    let after = query(&authority, "ns.child.example.com.", RecordType::A).await;
    assert!(matches!(
        after,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert!(matches!(
        before,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}
