use super::*;

#[tokio::test]
async fn explain_lazy_zone_reports_miss_then_hit_without_counters() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 41).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert!(
        authority
            .explain(&lower("other.test."), RecordType::A, DEFAULT_VIEW_ID)
            .await
            .is_none()
    );

    let miss = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert_eq!(miss.reason, Some("cache_miss"));
    match miss.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(41));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(stats) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(stats.misses, 0);
    assert_eq!(stats.hits, 0);

    let _ = query(&authority, "www.example.com.", RecordType::A).await;
    let ZoneStats::Lazy(before) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    let hit = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(hit.reason.is_none());
    match hit.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Lazy(after) = zone_stats(&authority, "example.com.") else {
        panic!("lazy zone");
    };
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
}

#[tokio::test]
async fn explain_snapshot_zone_does_not_count_lookups() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 42).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 2),
    )
    .await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    let ZoneStats::Snapshot(before) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("sql claims the zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("snapshot"));
            assert!(sql.cache.is_none());
            assert_eq!(sql.soa_serial, Some(42));
            let result = sql.result.expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let ZoneStats::Snapshot(after) = zone_stats(&authority, "example.com.") else {
        panic!("snapshot zone");
    };
    assert_eq!(before.lookups, after.lookups);
    assert_eq!(before.lookup_failures, after.lookup_failures);
}

#[tokio::test]
async fn explain_tombstoned_zone_reports_reason() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    insert_zone(&mut conn, "example.com.", 1).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    sqlx::query("DELETE FROM zones WHERE name = 'example.com.'")
        .execute(&mut conn)
        .await
        .expect("delete zone row");
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh metadata");

    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("tombstone retains the origin");
    assert_eq!(explain.reason, Some("zone_tombstoned"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_lazy_zone_isolates_views() {
    const CITY: &str = "city";
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_name(&mut conn, zone, "www.example.com.", false).await;
    insert_rrset(
        &mut conn,
        zone,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))],
    )
    .await;
    insert_name_in(&mut conn, zone, CITY, "www.example.com.", false).await;
    insert_rrset_in(
        &mut conn,
        zone,
        CITY,
        "www.example.com.",
        RecordType::A,
        60,
        &[RData::A(A(Ipv4Addr::new(10, 0, 0, 1)))],
    )
    .await;
    drop(conn);
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: CITY.into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("compile views"),
    );
    let city = views.id(CITY).expect("city view");
    let authority = build_with_views(&db.url(), &["example.com."], Arc::clone(&views)).await;

    // Only the default view is warmed; the city view must still explain as a
    // miss because the cache key carries the view.
    let _ = query(&authority, "www.example.com.", RecordType::A).await;
    let default_hit = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("claimed by zone");
    assert!(default_hit.reason.is_none());
    match default_hit.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "hit"),
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    let city_miss = authority
        .explain(&lower("www.example.com."), RecordType::A, city)
        .await
        .expect("claimed by zone");
    assert_eq!(city_miss.reason, Some("cache_miss"));
    match city_miss.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "miss"),
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    // A live city query reads the view's own row, independent of default's hit.
    let city_answer = authority
        .lookup(
            &lower("www.example.com."),
            RecordType::A,
            None,
            LookupOptions::default(),
            city,
        )
        .await;
    assert_eq!(
        a_address(city_answer),
        Ipv4Addr::new(10, 0, 0, 1),
        "the city view must not serve the default entry"
    );
    let city_hit = authority
        .explain(&lower("www.example.com."), RecordType::A, city)
        .await
        .expect("claimed by zone");
    assert!(city_hit.reason.is_none());
    match city_hit.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "hit"),
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_unloaded_zone_reports_zone_not_loaded() {
    let authority = build(
        &missing_db_url(),
        &["example.com."],
        LazyZoneConfig::default(),
    )
    .await;
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("configured origin is claimed");
    assert_eq!(explain.reason, Some("zone_not_loaded"));
    assert_eq!(explain.matched_zone, Some(lower("example.com.")));
    assert_eq!(explain.authoritative, Some(true));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.soa_serial.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_unknown_zone_set_reports_zone_set_unknown() {
    let authority = build(&missing_db_url(), &[], LazyZoneConfig::default()).await;
    let explain = authority
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("filterless unknown-set plugin claims every name");
    assert_eq!(explain.reason, Some("zone_set_unknown"));
    assert_eq!(explain.matched_zone, None);
    assert_eq!(explain.authoritative, Some(true));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert!(sql.mode.is_none());
            assert!(sql.cache.is_none());
            assert!(sql.soa_serial.is_none());
            assert!(sql.result.is_none());
        }
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let overlay =
        build_with_default(&missing_db_url(), &[], LazyZoneConfig::default(), false).await;
    let explain = overlay
        .explain(&lower("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .await
        .expect("unknown set still claims the name");
    assert_eq!(explain.reason, Some("zone_set_unknown"));
    assert_eq!(explain.authoritative, Some(false));
}
