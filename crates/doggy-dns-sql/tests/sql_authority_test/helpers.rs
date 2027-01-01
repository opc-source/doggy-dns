use super::*;

pub(crate) static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// A path no database file exists at, under the same temp directory.
pub(crate) fn absent_path() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "doggy-sql-absent-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    path
}

pub(crate) fn missing_db_url() -> String {
    url_of(&absent_path())
}

/// A REAL in the INTEGER serial column passes the schema CHECK and fails the
/// row decode at read time: one zone's metadata error, not the source's.
pub(crate) async fn corrupt_serial(conn: &mut SqliteConnection, zone: &str) {
    sqlx::query("UPDATE zones SET soa_serial = 1.5 WHERE name = ?1")
        .bind(zone)
        .execute(&mut *conn)
        .await
        .expect("corrupt the serial");
}

/// A temp database holding one `example.com.` zone with a single `A` record at
/// `www.example.com.`, the shape most snapshot tests serve, and its writer.
pub(crate) async fn single_a_zone(db: &TempDb) -> (SqliteConnection, i64) {
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    insert_a(
        &mut conn,
        zone,
        "www.example.com.",
        Ipv4Addr::new(192, 0, 2, 1),
    )
    .await;
    (conn, zone)
}

pub(crate) async fn try_build(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    default_authoritative: bool,
) -> anyhow::Result<Arc<SqlAuthority>> {
    try_build_with_health(
        url,
        zones,
        config,
        Arc::new(SourceHealth::default()),
        default_authoritative,
    )
    .await
}

pub(crate) async fn try_build_with_health(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    health: Arc<SourceHealth>,
    default_authoritative: bool,
) -> anyhow::Result<Arc<SqlAuthority>> {
    let origins = zones.iter().map(|zone| lower(zone)).collect();
    Ok(Arc::new(
        SqlAuthority::build(
            shared_source(url),
            origins,
            config,
            Arc::new(ViewCatalog::empty()),
            health,
            default_authoritative,
        )
        .await?,
    ))
}

pub(crate) async fn build(url: &str, zones: &[&str], config: LazyZoneConfig) -> Arc<SqlAuthority> {
    build_with_default(url, zones, config, true).await
}

/// A plugin whose `[[plugins]].authoritative` default is `default_authoritative`,
/// which only matters for a configured zone whose metadata has not loaded.
pub(crate) async fn build_with_default(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    default_authoritative: bool,
) -> Arc<SqlAuthority> {
    try_build(url, zones, config, default_authoritative)
        .await
        .expect("build authority")
}

pub(crate) async fn build_with_health(
    url: &str,
    zones: &[&str],
    config: LazyZoneConfig,
    health: Arc<SourceHealth>,
) -> Arc<SqlAuthority> {
    try_build_with_health(url, zones, config, health, true)
        .await
        .expect("build authority")
}

pub(crate) async fn query(
    authority: &SqlAuthority,
    name: &str,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse, LookupError> {
    authority
        .lookup(
            &lower(name),
            record_type,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
}

pub(crate) fn a_address(control: LookupControlFlow<AuthorityResponse, LookupError>) -> Ipv4Addr {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            match answers.first().map(|record| &record.data) {
                Some(RData::A(address)) => address.0,
                _ => panic!("expected one A record in the answer"),
            }
        }
        LookupControlFlow::Break(Err(_)) => panic!("query failed with an error"),
        other => panic!("expected an answer, got {other}"),
    }
}

pub(crate) fn response_code(
    control: LookupControlFlow<AuthorityResponse, LookupError>,
) -> ResponseCode {
    match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            response_code
        }
        LookupControlFlow::Break(Err(_)) => panic!("query failed with an error"),
        other => panic!("expected a negative answer, got {other}"),
    }
}

pub(crate) fn zone_stats(authority: &SqlAuthority, zone: &str) -> ZoneStats {
    let zone = lower(zone);
    authority
        .snapshot()
        .zones
        .into_iter()
        .find(|loaded| loaded.origin == zone)
        .expect("zone has stats")
        .stats
}

pub(crate) fn stats_of(authority: &SqlAuthority, zone: &str) -> LazyZoneStats {
    match zone_stats(authority, zone) {
        ZoneStats::Lazy(stats) => stats,
        ZoneStats::Snapshot(_) => panic!("zone is lazy"),
    }
}

pub(crate) fn snapshot_stats_of(authority: &SqlAuthority, zone: &str) -> SnapshotZoneStats {
    match zone_stats(authority, zone) {
        ZoneStats::Snapshot(stats) => stats,
        ZoneStats::Lazy(_) => panic!("zone is snapshot"),
    }
}

/// Wait (in real time) for `condition`, up to two seconds.
pub(crate) async fn wait_for(mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within two seconds");
}

/// Sum of every zone's cache hits: the fixture test only needs "a repeated
/// query was answered from a cache somewhere", and the name's owner is not
/// known without repeating the suffix dispatch the authority already did.
pub(crate) fn total_hits(authority: &SqlAuthority) -> u64 {
    authority
        .snapshot()
        .zones
        .into_iter()
        .map(|zone| match zone.stats {
            ZoneStats::Lazy(stats) => stats.hits,
            ZoneStats::Snapshot(_) => 0,
        })
        .sum()
}

pub(crate) fn total_entries(authority: &SqlAuthority) -> usize {
    authority
        .snapshot()
        .zones
        .into_iter()
        .map(|zone| match zone.stats {
            ZoneStats::Lazy(stats) => stats.entries,
            ZoneStats::Snapshot(_) => 0,
        })
        .sum()
}

pub(crate) async fn idn_record(mode: &str) {
    let db = TempDb::new().await;
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    set_load_mode(&mut conn, zone, mode).await;
    let label = "xn--fsqu00a.example.com.";
    let ip = Ipv4Addr::new(192, 0, 2, 9);
    insert_a(&mut conn, zone, label, ip).await;
    let authority = build(&db.url(), &["example.com."], LazyZoneConfig::default()).await;
    let actual = query(&authority, label, RecordType::A).await;
    if let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) = &actual
    {
        panic!(
            "{label} was looked up as {} and answered {response_code:?}",
            lower(label)
        );
    }
    assert_eq!(a_address(actual), ip);
}

pub(crate) async fn refresh_new_delegation(
    db: &TempDb,
    health: Arc<SourceHealth>,
) -> Arc<SqlAuthority> {
    let mut conn = writer(&db.url()).await;
    let zone = insert_zone(&mut conn, "example.com.", 1).await;
    let host = "ns.child.example.com.";
    insert_a(&mut conn, zone, host, Ipv4Addr::new(192, 0, 2, 4)).await;
    let authority = build_with_health(
        &db.url(),
        &["example.com."],
        LazyZoneConfig::default(),
        health,
    )
    .await;
    assert!(matches!(
        query(&authority, host, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let mut tx = conn.begin().await.expect("tx");
    insert_name(&mut tx, zone, "child.example.com.", true).await;
    insert_rrset(
        &mut tx,
        zone,
        "child.example.com.",
        RecordType::NS,
        60,
        &[RData::NS(NS(Name::from_str(host).expect("ns")))],
    )
    .await;
    set_serial(&mut tx, "example.com.", 2).await;
    tx.commit().await.expect("commit");
    let fresh = doggy_dns_sql::refresh_lookup(query(&authority, host, RecordType::A)).await;
    assert!(matches!(
        fresh,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    authority
}

pub(crate) async fn build_with_views(
    url: &str,
    zones: &[&str],
    views: Arc<ViewCatalog>,
) -> Arc<SqlAuthority> {
    let origins = zones.iter().map(|zone| lower(zone)).collect();
    Arc::new(
        SqlAuthority::build(
            Arc::new(
                SqlZoneSource::connect(url, 2, SqlSourceConfig::default(), Arc::clone(&views))
                    .expect("connect source"),
            ),
            origins,
            LazyZoneConfig::default(),
            views,
            Arc::new(SourceHealth::default()),
            true,
        )
        .await
        .expect("build authority"),
    )
}
