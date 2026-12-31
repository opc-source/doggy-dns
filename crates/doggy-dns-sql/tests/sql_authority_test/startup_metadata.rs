use super::*;

#[tokio::test]
async fn idn_lazy() {
    idn_record("lazy").await;
}

#[tokio::test]
async fn idn_snapshot() {
    idn_record("snapshot").await;
}

#[tokio::test]
async fn idn_filter() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let origin = "xn--fsqu00a.com.";
    insert_zone(&mut conn, origin, 1).await;
    let authority = build(&db.url(), &[origin], LazyZoneConfig::default()).await;
    let actual = query(&authority, origin, RecordType::SOA).await;
    assert_eq!(authority.snapshot().configured, 1);
    assert!(matches!(
        actual,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
}

#[tokio::test]
async fn failed_startup_enumeration_marks_a_filterless_source_down() {
    let authority = build(&missing_db_url(), &[], LazyZoneConfig::default()).await;
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(
        authority.snapshot().source_down,
        "startup enumeration failed"
    );
}

#[tokio::test]
async fn a_zone_missing_after_enumeration_blocks_even_an_overlay_at_startup() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    // An escaped label enumerates as example.com. but the canonical equality
    // lookup misses, deterministically simulating a deletion between reads.
    insert_zone(&mut conn, r"\145xample.com.", 1).await;
    let authority = build_with_default(&db.url(), &[], LazyZoneConfig::default(), false).await;
    assert_eq!(authority.snapshot().configured, 1);
    assert!(authority.snapshot().zones.is_empty());
    assert!(matches!(
        query(&authority, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn refresh_race_cancelled_metadata_round_keeps_snapshot_flip_retryable() {
    use std::task::Poll;

    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    insert_zone(&mut conn, "zzz.test.", 1).await;
    let authority = build(&db.url(), &[], LazyZoneConfig::default()).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    set_serial(&mut conn, "example.com.", 2).await;
    {
        // Model the metadata deadline by dropping the future at its first
        // suspension after the lazy handler has accepted the flip serial.
        let mut reader = writer(&db.url()).await;
        let mut round = std::pin::pin!(authority.refresh_metadata_sqlite(&mut reader));
        std::future::poll_fn(|cx| {
            let step = round.as_mut().poll(cx);
            let current = zone_stats(&authority, "example.com.");
            if let Poll::Ready(result) = step {
                result.expect("complete metadata round");
                return Poll::Ready(());
            }
            if current.serial() == 2 && current.mode() == LoadMode::Lazy {
                return Poll::Ready(());
            }
            Poll::Pending
        })
        .await;
    }
    // Give a normal build retry its full backoff without delaying SQLite.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("retry metadata");
    let restored = zone_stats(&authority, "example.com.");
    assert_eq!(
        (restored.mode(), restored.serial()),
        (LoadMode::Snapshot, 2)
    );
}
