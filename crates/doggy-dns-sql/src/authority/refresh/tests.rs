use super::{
    BuildOutcome, InstalledZone, RefreshPlan, is_connection_error, plan_refresh,
    superseded_view_build_outcome,
};
use crate::LoadMode;
use crate::error::InvalidZoneError;
use hickory_proto::rr::{LowerName, Name};
use std::io;
use std::str::FromStr;

#[test]
fn view_reload_superseded_build_retries_unless_a_replacement_was_installed() {
    let origin = LowerName::from(Name::from_str("example.test.").expect("valid origin"));
    assert!(matches!(
        superseded_view_build_outcome(&origin, false),
        BuildOutcome::Retry(_)
    ));
    assert!(matches!(
        superseded_view_build_outcome(&origin, true),
        BuildOutcome::Settled
    ));
}

#[test]
fn classifies_connection_level_sqlx_errors() {
    let connection_errors = [
        sqlx::Error::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset by peer",
        )),
        sqlx::Error::Protocol("unexpected message".to_owned()),
        sqlx::Error::Tls(Box::new(io::Error::other("tls handshake"))),
        sqlx::Error::PoolClosed,
        sqlx::Error::PoolTimedOut,
        sqlx::Error::WorkerCrashed,
        sqlx::Error::BeginFailed,
    ];
    for error in connection_errors {
        let wrapped = anyhow::Error::new(error).context("loading zone example.com.");
        assert!(is_connection_error(&wrapped), "{wrapped:#}");
    }
}

#[test]
fn keeps_zone_data_and_other_sqlx_errors_local() {
    let invalid = anyhow::Error::new(InvalidZoneError {
        origin: LowerName::from(Name::from_str("example.com.").expect("valid origin")),
        field: "record rdata",
    })
    .context("loading zone example.com.");
    assert!(!is_connection_error(&invalid), "{invalid:#}");

    let local_errors = [
        sqlx::Error::RowNotFound,
        sqlx::Error::ColumnNotFound("rdata".to_owned()),
        sqlx::Error::InvalidArgument("bad bind".to_owned()),
        sqlx::Error::Decode(Box::new(io::Error::other("bad column"))),
    ];
    for error in local_errors {
        let wrapped = anyhow::Error::new(error).context("loading zone example.com.");
        assert!(!is_connection_error(&wrapped), "{wrapped:#}");
    }
}

#[test]
fn flip_build_must_match_or_advance_the_already_published_serial() {
    use super::flip_serial_allowed;
    assert!(!flip_serial_allowed(8, 6));
    assert!(!flip_serial_allowed(8, 8 + (1 << 31)));
    assert!(flip_serial_allowed(8, 8));
    assert!(flip_serial_allowed(8, 9));
    assert!(flip_serial_allowed(u32::MAX, 0));
}

#[tokio::test]
async fn lazy_budgets_are_redistributed_once_per_changed_phase() -> anyhow::Result<()> {
    use super::Inner;
    use crate::source::GenericSource;
    use doggy_dns_basic::view::ViewCatalog;
    use sqlx::{Connection, Executor, Sqlite, SqliteConnection};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let url = "sqlite:file:lazy-batches?mode=memory&cache=shared";
    let mut conn = SqliteConnection::connect(url).await?;
    conn.execute(include_str!("../../../schema.sql")).await?;
    let views = Arc::new(ViewCatalog::empty());
    let source = GenericSource::<Sqlite>::connect(url, 1, Default::default(), views.clone())?;
    let authority = Inner::build(
        Arc::new(source),
        vec![],
        Default::default(),
        views,
        Default::default(),
        true,
    )
    .await?;
    let count = || authority.lazy_redistributions.swap(0, Ordering::Relaxed);
    let insert = "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial,
                  soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl)
                  VALUES (?, 'ns.test.', 'admin.test.', 1, 3600, 600, 86400, 60, 60)";
    for origin in ["a.test.", "b.test.", "c.test.", "d.test.", "keep.test."] {
        sqlx::query(insert).bind(origin).execute(&mut conn).await?;
    }
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(count(), 1, "batch addition");

    conn.execute(
        "UPDATE zones SET load_mode='snapshot', soa_serial=2 WHERE name IN ('a.test.', 'b.test.')",
    )
    .await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(count(), 1, "both snapshots return their shares together");

    conn.execute(
        "UPDATE zones SET load_mode=CASE load_mode WHEN 'lazy' THEN 'snapshot' ELSE 'lazy' END,
                  soa_serial=3 WHERE name <> 'keep.test.'",
    )
    .await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(count(), 2, "one redistribution per direction");

    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(count(), 0, "unchanged round");
    conn.execute("DELETE FROM zones WHERE name='a.test.'")
        .await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(count(), 0, "deletion alone");
    Ok(())
}

#[tokio::test]
async fn pruning_provisional_filter_origins_reclaims_their_lazy_share() -> anyhow::Result<()> {
    use super::Inner;
    use crate::source::GenericSource;
    use doggy_dns_basic::view::ViewCatalog;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{Connection, Executor, Sqlite, SqliteConnection};
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "doggy-sql-prune-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}", path.display());
    let views = Arc::new(ViewCatalog::empty());
    let source = GenericSource::<Sqlite>::connect(&url, 1, Default::default(), views.clone())?;
    let origins = vec![
        LowerName::from(Name::from_str("a.test.").expect("origin")),
        LowerName::from(Name::from_str("b.test.").expect("origin")),
    ];
    let authority = Inner::build(
        Arc::new(source),
        origins,
        Default::default(),
        views,
        Default::default(),
        true,
    )
    .await?;
    assert_eq!(
        authority
            .startup_unloaded
            .read()
            .expect("startup_unloaded lock")
            .len(),
        2
    );

    let options = SqliteConnectOptions::from_str(&url)?.create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&options).await?;
    conn.execute(include_str!("../../../schema.sql")).await?;
    authority.refresh_metadata(&mut conn).await?;

    assert_eq!(
        authority.lazy_redistributions.load(Ordering::Relaxed),
        1,
        "pruning the provisional claims reclaims their share"
    );
    assert!(
        authority
            .startup_unloaded
            .read()
            .expect("startup_unloaded lock")
            .is_empty(),
        "pruned origins no longer dilute future splits"
    );
    drop(conn);
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[tokio::test]
async fn pruning_reclaim_survives_metadata_timeout() -> anyhow::Result<()> {
    use super::Inner;
    use crate::source::GenericSource;
    use doggy_dns_basic::view::ViewCatalog;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{Connection, Executor, Sqlite, SqliteConnection};
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static NEXT_DB: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "doggy-sql-prune-timeout-{}-{}.db",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}", path.display());
    let views = Arc::new(ViewCatalog::empty());
    let source = GenericSource::<Sqlite>::connect(&url, 1, Default::default(), views.clone())?;
    let origins = vec![
        LowerName::from(Name::from_str("a.test.").expect("origin")),
        LowerName::from(Name::from_str("b.test.").expect("origin")),
    ];
    let authority = Inner::build(
        Arc::new(source),
        origins,
        Default::default(),
        views,
        Default::default(),
        true,
    )
    .await?;
    authority.pause_after_prune.store(true, Ordering::Relaxed);

    let options = SqliteConnectOptions::from_str(&url)?.create_if_missing(true);
    let mut conn = SqliteConnection::connect_with(&options).await?;
    conn.execute(include_str!("../../../schema.sql")).await?;
    let expire = async {
        authority.prune_gate.notified().await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
    };
    let (result, ()) = tokio::join!(
        authority.refresh(&mut conn, Some(Duration::from_secs(30)), None),
        expire
    );
    tokio::time::resume();
    let failure = result.expect_err("metadata timeout after pruning must fail the round");

    assert!(
        failure
            .error
            .to_string()
            .contains("metadata refresh timed out"),
        "{}",
        failure.error
    );
    assert!(failure.connection_lost);
    assert_eq!(
        authority.lazy_redistributions.load(Ordering::Relaxed),
        1,
        "a cancelled metadata round must still reclaim the pruned share"
    );
    assert!(!authority.reclaim_pending.load(Ordering::Relaxed));
    assert!(
        authority
            .startup_unloaded
            .read()
            .expect("startup_unloaded lock")
            .is_empty(),
        "pruned origins no longer dilute future splits"
    );
    drop(conn);
    let _ = std::fs::remove_file(&path);
    Ok(())
}

fn installed(mode: LoadMode, serial: u32) -> InstalledZone {
    InstalledZone {
        mode,
        serial,
        snapshot_pending: false,
        retry_pending: false,
        retry_allowed: true,
    }
}

#[test]
fn refresh_plan_covers_absent_handlers_and_same_mode_moves() {
    assert_eq!(
        plan_refresh(None, LoadMode::Lazy, 1),
        RefreshPlan::QueueNewLazy
    );
    assert_eq!(
        plan_refresh(None, LoadMode::Snapshot, 1),
        RefreshPlan::QueueNewSnapshot
    );

    for serial in [7, 8, 7 + (1 << 31), 0] {
        assert_eq!(
            plan_refresh(Some(installed(LoadMode::Lazy, 7)), LoadMode::Lazy, serial),
            RefreshPlan::ApplyLazy,
            "lazy metadata is always handed to the lazy handler, serial {serial}"
        );
    }
    assert_eq!(
        plan_refresh(
            Some(installed(LoadMode::Snapshot, 7)),
            LoadMode::Snapshot,
            8
        ),
        RefreshPlan::QueueSnapshotBuild,
        "a forward serial rebuilds the snapshot"
    );
    for serial in [7, 6, 7 + (1 << 31)] {
        assert_eq!(
            plan_refresh(
                Some(installed(LoadMode::Snapshot, 7)),
                LoadMode::Snapshot,
                serial
            ),
            RefreshPlan::KeepSnapshot {
                retry_pending: false,
                retry_allowed: true,
            },
            "same, older and incomparable serials keep the snapshot, serial {serial}"
        );
    }
    for (retry_pending, retry_allowed) in [(true, false), (true, true)] {
        let mut retrying = installed(LoadMode::Snapshot, 7);
        retrying.retry_pending = retry_pending;
        retrying.retry_allowed = retry_allowed;
        assert_eq!(
            plan_refresh(Some(retrying), LoadMode::Snapshot, 7),
            RefreshPlan::KeepSnapshot {
                retry_pending,
                retry_allowed,
            },
            "a snapshot retry at the served serial reports its backoff state"
        );
    }
}

#[test]
fn refresh_plan_covers_mode_flips_and_flip_retry_carryover() {
    let mut pending = installed(LoadMode::Lazy, 7);
    pending.snapshot_pending = true;
    assert_eq!(
        plan_refresh(Some(pending), LoadMode::Snapshot, 7),
        RefreshPlan::QueueFlipBuild,
        "an accepted lazy-to-snapshot switch retries at the same serial"
    );
    for serial in [6, 7 + (1 << 31)] {
        assert_eq!(
            plan_refresh(Some(pending), LoadMode::Snapshot, serial),
            RefreshPlan::RejectModeChange,
            "only the same serial carries a pending switch, serial {serial}"
        );
    }

    let mut retry = installed(LoadMode::Lazy, 7);
    retry.retry_pending = true;
    retry.retry_allowed = true;
    assert_eq!(
        plan_refresh(Some(retry), LoadMode::Snapshot, 7),
        RefreshPlan::KeepFlipRetry {
            retry_allowed: true
        }
    );
    retry.retry_allowed = false;
    assert_eq!(
        plan_refresh(Some(retry), LoadMode::Snapshot, 7),
        RefreshPlan::KeepFlipRetry {
            retry_allowed: false
        }
    );
    for serial in [6, 7 + (1 << 31)] {
        assert_eq!(
            plan_refresh(Some(retry), LoadMode::Snapshot, serial),
            RefreshPlan::KeepFlipRetry {
                retry_allowed: false
            },
            "a pending lazy flip retry survives a refused serial, serial {serial}"
        );
    }

    let mut snapshot = installed(LoadMode::Snapshot, 7);
    snapshot.retry_pending = true;
    snapshot.retry_allowed = true;
    assert_eq!(
        plan_refresh(Some(snapshot), LoadMode::Lazy, 7),
        RefreshPlan::RejectModeChange,
        "only lazy handlers carry a flip retry"
    );
    assert_eq!(
        plan_refresh(Some(installed(LoadMode::Lazy, 7)), LoadMode::Snapshot, 7),
        RefreshPlan::RejectModeChange
    );

    assert_eq!(
        plan_refresh(Some(retry), LoadMode::Snapshot, 8),
        RefreshPlan::QueueFlipToSnapshot,
        "a forward serial queues the snapshot build"
    );
    assert_eq!(
        plan_refresh(Some(installed(LoadMode::Snapshot, 7)), LoadMode::Lazy, 8),
        RefreshPlan::QueueFlipToLazy,
        "a forward serial publishes the lazy switch"
    );
}

#[test]
fn snapshot_rebuild_allows_the_same_serial_but_rejects_rollback_and_2_pow_31() {
    use super::snapshot_serial_allowed;
    assert!(!snapshot_serial_allowed(8, 8, 6));
    assert!(!snapshot_serial_allowed(9, 8, 6));
    assert!(!snapshot_serial_allowed(8, 8, 8 + (1 << 31)));
    assert!(!snapshot_serial_allowed(9, 8, 8 + (1 << 31)));
    assert!(
        snapshot_serial_allowed(8, 8, 8),
        "a repaired retry queued at the served serial installs at that serial"
    );
    assert!(
        !snapshot_serial_allowed(9, 8, 8),
        "an advanced build must not install a snapshot that stayed at the served serial"
    );
    assert!(snapshot_serial_allowed(8, 8, 9));
    assert!(snapshot_serial_allowed(9, 8, 9));
    assert!(snapshot_serial_allowed(u32::MAX, u32::MAX, 0));
    assert!(snapshot_serial_allowed(0, u32::MAX, 0));
}

struct SnapshotFixture {
    path: std::path::PathBuf,
    url: String,
    writer: sqlx::SqliteConnection,
    rrset_id: i64,
    origin: LowerName,
    query_name: LowerName,
    authority: super::Inner<sqlx::Sqlite>,
}

impl SnapshotFixture {
    async fn new(label: &str, ip: std::net::Ipv4Addr) -> anyhow::Result<Self> {
        use super::Inner;
        use crate::source::GenericSource;
        use doggy_dns_basic::view::ViewCatalog;
        use hickory_proto::rr::RData;
        use hickory_proto::rr::rdata::A;
        use sqlx::sqlite::SqliteConnectOptions;
        use sqlx::{Connection, Executor, Sqlite, SqliteConnection};
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;

        static NEXT_DB: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "doggy-sql-{label}-{}-{}.db",
            std::process::id(),
            NEXT_DB.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let url = format!("sqlite://{}", path.display());
        let options = SqliteConnectOptions::from_str(&url)?.create_if_missing(true);
        let mut writer = SqliteConnection::connect_with(&options).await?;
        writer.execute(include_str!("../../../schema.sql")).await?;
        let zone_id: i64 = sqlx::query(
            "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, soa_refresh, soa_retry, \
             soa_expire, soa_minimum, soa_ttl, load_mode) \
             VALUES ('example.test.', 'ns.test.', 'admin.test.', 1, 3600, 600, 86400, 60, 60, 'snapshot')",
        )
        .execute(&mut writer)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO names (zone_id, view, name, is_cut, weighted) \
             VALUES (?1, 'default', 'www.example.test.', 0, 0)",
        )
        .bind(zone_id)
        .execute(&mut writer)
        .await?;
        let rrset_id: i64 = sqlx::query(
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
             VALUES (?1, 'default', 'www.example.test.', 1, 60)",
        )
        .bind(zone_id)
        .execute(&mut writer)
        .await?
        .last_insert_rowid();
        let first = crate::rdata::encode(&RData::A(A(ip)))?;
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata, weight) VALUES (?1, 0, ?2, 1)")
            .bind(rrset_id)
            .bind(first)
            .execute(&mut writer)
            .await?;

        let origin = LowerName::from(Name::from_str("example.test.").expect("origin"));
        let query_name = LowerName::from(Name::from_str("www.example.test.").expect("query name"));
        let views = Arc::new(ViewCatalog::empty());
        let source = GenericSource::<Sqlite>::connect(&url, 1, Default::default(), views.clone())?;
        let authority = Inner::build(
            Arc::new(source),
            vec![],
            Default::default(),
            views,
            Default::default(),
            true,
        )
        .await?;
        Ok(Self {
            path,
            url,
            writer,
            rrset_id,
            origin,
            query_name,
            authority,
        })
    }
}

async fn snapshot_served_ip(
    authority: &super::Inner<sqlx::Sqlite>,
    origin: &LowerName,
    query_name: &LowerName,
) -> std::net::Ipv4Addr {
    use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
    use doggy_dns_plugin::response::AuthorityResponse;
    use hickory_proto::rr::{RData, RecordType};
    use hickory_server::zone_handler::LookupControlFlow;

    let handler = authority.handler(origin).expect("snapshot handler");
    match handler
        .lookup(
            query_name,
            RecordType::A,
            None,
            Default::default(),
            DEFAULT_VIEW_ID,
        )
        .await
    {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            match answers.first().map(|record| &record.data) {
                Some(RData::A(address)) => address.0,
                other => panic!("expected one A record, got {other:?}"),
            }
        }
        _ => panic!("expected a positive answer"),
    }
}

#[tokio::test]
async fn keep_snapshot_rebuilds_a_due_retry_at_the_served_serial() -> anyhow::Result<()> {
    use hickory_proto::rr::RData;
    use hickory_proto::rr::rdata::A;
    use sqlx::{Connection, SqliteConnection};
    use std::net::Ipv4Addr;
    use std::time::Duration;

    let SnapshotFixture {
        path,
        url,
        mut writer,
        rrset_id,
        origin,
        query_name,
        authority,
    } = SnapshotFixture::new("snapshot-retry", Ipv4Addr::new(192, 0, 2, 1)).await?;
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 1)
    );

    // A writer repairs the corrupt row without a serial bump. Model a permanent
    // build failure at the served serial (a same-serial replacement left the
    // handler at the failed build's target serial with its retry still pending).
    let repaired = crate::rdata::encode(&RData::A(A(Ipv4Addr::new(192, 0, 2, 2))))?;
    sqlx::query("UPDATE records SET rdata = ?1 WHERE rrset_id = ?2")
        .bind(repaired)
        .bind(rrset_id)
        .execute(&mut writer)
        .await?;
    writer.close().await?;
    authority.build_retries.record_build_retry(&origin, 1);

    let mut conn = SqliteConnection::connect(&url).await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 1),
        "the backoff holds the retry"
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    sqlx::query("UPDATE zones SET soa_serial = 0 WHERE name = 'example.test.'")
        .execute(&mut conn)
        .await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 1),
        "a rollback while a retry is pending must keep the snapshot and retry state"
    );
    assert!(
        authority.build_retries.retry_state(&origin, 1).0,
        "the rejected build must not clear the pending retry"
    );
    assert!(
        !authority.build_retries.retry_due(),
        "a rollback must re-arm the backoff instead of retrying every poll"
    );
    sqlx::query("UPDATE zones SET soa_serial = 1 WHERE name = 'example.test.'")
        .execute(&mut conn)
        .await?;
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 1),
        "the re-armed backoff still holds the retry after the serial returns"
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    authority.refresh_metadata(&mut conn).await?;
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 2),
        "the due retry rebuilds and installs the repaired snapshot once the serial returns"
    );
    conn.close().await?;
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[tokio::test]
async fn same_serial_retry_rejected_by_rollback_keeps_the_pending_retry() -> anyhow::Result<()> {
    use super::PendingBuild;
    use hickory_proto::rr::RData;
    use hickory_proto::rr::rdata::A;
    use sqlx::{Connection, SqliteConnection};
    use std::net::Ipv4Addr;

    let SnapshotFixture {
        path,
        url,
        mut writer,
        rrset_id,
        origin,
        query_name,
        authority,
    } = SnapshotFixture::new("rollback-build", Ipv4Addr::new(192, 0, 2, 1)).await?;
    let previous = authority.handler(&origin).expect("snapshot handler");
    let generation = previous
        .as_snapshot()
        .expect("snapshot handler")
        .generation();
    authority.build_retries.record_build_retry(&origin, 1);

    // The metadata phase queued a same-serial retry at serial 1, then a writer
    // rolled the serial back before this build's own read transaction.
    let repaired = crate::rdata::encode(&RData::A(A(Ipv4Addr::new(192, 0, 2, 2))))?;
    sqlx::query("UPDATE records SET rdata = ?1 WHERE rrset_id = ?2")
        .bind(repaired)
        .bind(rrset_id)
        .execute(&mut writer)
        .await?;
    sqlx::query("UPDATE zones SET soa_serial = 0 WHERE name = 'example.test.'")
        .execute(&mut writer)
        .await?;

    let mut conn = SqliteConnection::connect(&url).await?;
    let mut reclaim_shares = false;
    let outcome = authority
        .build_snapshot(
            &mut conn,
            PendingBuild {
                origin: origin.clone(),
                previous: Some(previous),
                previous_generation: Some(generation),
                serial: 1,
            },
            &mut reclaim_shares,
        )
        .await;
    assert!(
        matches!(outcome, BuildOutcome::Permanent),
        "a same-serial retry rejected by a rollback must keep its retry backoff"
    );
    assert_eq!(
        snapshot_served_ip(&authority, &origin, &query_name).await,
        Ipv4Addr::new(192, 0, 2, 1)
    );
    conn.close().await?;
    writer.close().await?;
    let _ = std::fs::remove_file(&path);
    Ok(())
}
