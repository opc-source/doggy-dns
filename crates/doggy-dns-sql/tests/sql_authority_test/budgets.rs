use super::*;

#[test]
fn split_divides_the_plugin_budgets_across_zones() {
    let config = LazyZoneConfig {
        cache_size: 100,
        max_cache_bytes: 1_000,
        max_inflight_lookups: 10,
        negative_ttl_cap: Some(7),
        query_timeout: Duration::from_secs(2),
        ..LazyZoneConfig::default()
    };

    let split = config.split(4);
    assert_eq!(split.cache_size, 25);
    assert_eq!(split.max_cache_bytes, 250);
    assert_eq!(split.max_inflight_lookups, 2);
    assert_eq!(
        split.negative_ttl_cap,
        Some(7),
        "the TTL cap is not a total"
    );
    assert_eq!(split.query_timeout, config.query_timeout);

    let clamped = config.split(64);
    assert_eq!(clamped.cache_size, 1, "a zone keeps at least one unit");
    assert_eq!(clamped.max_cache_bytes, 15);

    let single = config.split(0);
    assert_eq!(single.cache_size, 100, "no zones divides nothing");
    assert_eq!(single.max_inflight_lookups, 10);
}

/// The multi-zone scale fixture, which is generated rather than committed:
///
/// ```text
/// python3 scripts/generate_sql_zone_fixture.py            # target/sql-fixture/zones.db
/// DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
///     cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
/// ```
///
/// Ignored by default: the default fixture is ~1M names, far past what a normal
/// test run should build. What it adds over the small tests is breadth — 100
/// zones with the real schema, a suffix dispatch that has to pick one of them,
/// and per-zone caches that are read under whatever the random names hit.
#[tokio::test]
#[ignore = "needs DOGGY_SQL_FIXTURE (python3 scripts/generate_sql_zone_fixture.py)"]
async fn the_scale_fixture_answers_random_names_from_every_zone() {
    let path = std::env::var("DOGGY_SQL_FIXTURE").expect(
        "set DOGGY_SQL_FIXTURE to the fixture database \
         (python3 scripts/generate_sql_zone_fixture.py)",
    );
    // sqlx reads a `sqlite:` URL as absolute, and this test binary runs with
    // the crate directory as its working directory, so a path is resolved here
    // rather than left to the URL parser.
    let url = if path.starts_with("sqlite:") {
        path
    } else {
        let absolute = std::fs::canonicalize(&path)
            .unwrap_or_else(|error| panic!("DOGGY_SQL_FIXTURE={path}: {error}"));
        format!("sqlite://{}", absolute.display())
    };
    let mut conn = SqliteConnection::connect(&url)
        .await
        .expect("open the fixture");

    // The zones come from the fixture itself, so the test does not depend on
    // the generator's naming scheme. The mode is a column too: a sampled name
    // in an overlay zone legitimately falls through instead of breaking.
    let zones: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, authoritative FROM zones ORDER BY id")
            .fetch_all(&mut conn)
            .await
            .expect("read zones");
    let origins: Vec<String> = zones.iter().map(|(origin, _)| origin.clone()).collect();
    let modes: std::collections::HashMap<String, bool> = zones
        .iter()
        .map(|(origin, mode)| (origin.clone(), *mode != 0))
        .collect();
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM names ORDER BY RANDOM() LIMIT 50")
            .fetch_all(&mut conn)
            .await
            .expect("sample names");
    assert_eq!(origins.len(), 100, "the default fixture has 100 zones");
    assert_eq!(names.len(), 50, "the fixture must hold at least 50 names");
    assert!(
        modes.values().any(|authoritative| !authoritative),
        "the fixture holds an overlay zone"
    );

    let configured: Vec<&str> = origins.iter().map(String::as_str).collect();
    let authority = build(&url, &configured, LazyZoneConfig::default()).await;
    assert_eq!(
        authority.snapshot().zones.len(),
        origins.len(),
        "every configured zone loaded its metadata at startup"
    );

    // Every sampled name is inside a configured zone, so the authority must
    // decide it (Break) or, in an overlay zone, leave it to the next plugin.
    let mut cacheable: Option<&String> = None;
    for name in &names {
        let owner = origins
            .iter()
            .filter(|origin| name.ends_with(origin.as_str()))
            .max_by_key(|origin| origin.len())
            .expect("a sampled name is inside a configured zone");
        let authoritative = modes[owner];
        match query(&authority, name, RecordType::A).await {
            LookupControlFlow::Break(Ok(_)) => {
                cacheable.get_or_insert(name);
            }
            LookupControlFlow::Break(Err(_)) if authoritative => {}
            LookupControlFlow::Skip | LookupControlFlow::Continue(_) if !authoritative => {}
            other => panic!("{name} was not decided by the authority: {other}"),
        }
    }
    assert!(
        total_entries(&authority) > 0,
        "the lookups filled at least one zone cache"
    );

    // The loop above just cached this positive answer, so a second query is a
    // cache hit: the cache is what keeps a 100-zone fixture answering without a
    // read per query.
    let name = cacheable.expect("a sampled name was answered with a cached form");
    let hits = total_hits(&authority);
    query(&authority, name, RecordType::A).await;
    assert!(
        total_hits(&authority) > hits,
        "a repeated query is served from a zone cache"
    );

    conn.close().await.expect("close the fixture");
}

#[tokio::test]
async fn a_snapshot_zone_answers_after_its_rows_are_deleted() {
    let db = TempDb::new().await;
    let (mut conn, zone) = single_a_zone(&db).await;
    set_load_mode(&mut conn, zone, "snapshot").await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;

    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    let stats = snapshot_stats_of(&authority, "example.com.");
    assert_eq!(
        zone_stats(&authority, "example.com.").mode(),
        LoadMode::Snapshot
    );
    assert!(stats.records >= 1);
    assert!(stats.bytes > 0);
    assert_eq!(stats.builds, 1);

    // The query path holds no connection: dropping the data behind the snapshot
    // must not change an answer that is already in memory.
    sqlx::query("DELETE FROM records")
        .execute(&mut conn)
        .await
        .expect("delete records");
    sqlx::query("DELETE FROM rrsets")
        .execute(&mut conn)
        .await
        .expect("delete rrsets");
    assert_eq!(
        a_address(query(&authority, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1),
        "the snapshot still answers without the database rows"
    );
    conn.close().await.expect("close writer");
}

/// The plugin-level cache budget belongs to the lazy zones: a snapshot zone
/// holds its whole zone in memory and must not take a share of it.
#[tokio::test]
async fn snapshot_zones_do_not_take_a_share_of_the_lazy_cache_budget() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy = insert_zone(&mut conn, "lazy.test.", 1).await;
    insert_a(&mut conn, lazy, "a.lazy.test.", Ipv4Addr::new(192, 0, 2, 1)).await;
    insert_a(&mut conn, lazy, "b.lazy.test.", Ipv4Addr::new(192, 0, 2, 2)).await;
    let snapshot = insert_zone(&mut conn, "snap.test.", 1).await;
    insert_a(
        &mut conn,
        snapshot,
        "a.snap.test.",
        Ipv4Addr::new(192, 0, 2, 3),
    )
    .await;
    set_load_mode(&mut conn, snapshot, "snapshot").await;

    // Two entries fit only when the lazy zone gets the whole plugin budget;
    // a split across both zones would leave room for one.
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &["lazy.test.", "snap.test."], config).await;
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        2,
        "the lazy zone keeps both entries"
    );
    conn.close().await.expect("close writer");
}

/// A configured zone that startup could not load is counted as lazy in the
/// initial split. When it later first loads as a snapshot it must hand that
/// diluted share back to the lazy zones, even though it installs with no lazy
/// predecessor to flip from.
#[tokio::test]
async fn a_startup_unloaded_snapshot_hands_its_lazy_share_back() {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let lazy = insert_zone(&mut conn, "lazy.test.", 1).await;
    insert_a(&mut conn, lazy, "a.lazy.test.", Ipv4Addr::new(192, 0, 2, 1)).await;
    insert_a(&mut conn, lazy, "b.lazy.test.", Ipv4Addr::new(192, 0, 2, 2)).await;
    let late = insert_zone(&mut conn, "zzz.test.", 1).await;
    insert_a(&mut conn, late, "a.zzz.test.", Ipv4Addr::new(192, 0, 2, 3)).await;
    set_load_mode(&mut conn, late, "snapshot").await;
    // The corrupt serial makes only this zone's startup load fail; the lazy
    // zone before it in sorted order already loaded. Startup still counts the
    // unloaded zone as lazy, so the loaded lazy zone gets half the budget.
    corrupt_serial(&mut conn, "zzz.test.").await;

    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let authority = build(&db.url(), &[], config).await;
    // A zone-local metadata error keeps the round retryable, but the committed
    // round still proves the source answered and lifts the startup outage flag.
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect_err("the corrupt zone fails its metadata read");
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        1,
        "the unloaded zone dilutes the lazy zone's startup share"
    );

    set_serial(&mut conn, "zzz.test.", 2).await;
    authority
        .refresh_metadata_sqlite(&mut conn)
        .await
        .expect("refresh round");
    assert_eq!(
        zone_stats(&authority, "zzz.test.").mode(),
        LoadMode::Snapshot,
        "the zone now loads as a snapshot"
    );
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        0,
        "the lazy zone was rebuilt with its restored share"
    );
    query(&authority, "a.lazy.test.", RecordType::A).await;
    query(&authority, "b.lazy.test.", RecordType::A).await;
    assert_eq!(
        stats_of(&authority, "lazy.test.").entries,
        2,
        "the lazy zone takes the full budget once the snapshot loads"
    );
    conn.close().await.expect("close writer");
}
