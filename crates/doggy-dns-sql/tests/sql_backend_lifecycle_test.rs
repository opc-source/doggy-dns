#![allow(clippy::disallowed_methods)]

//! Backend-parameterized lifecycle tests: what a zone writer's commit does to
//! an authority that is already running. The harness gives each test its own
//! PostgreSQL schema or MySQL database, so a case runs only with the matching
//! URL set (`DOGGY_TEST_PG_URL` / `DOGGY_TEST_MYSQL_URL`) and a service
//! container reachable at it. The cases themselves live in `common::suite`.

#![cfg(all(feature = "postgres", feature = "mysql"))]
mod common;
use common::backend::BackendDb;
use common::suite::{
    answer_ip, backend_db, build_authority, build_unfiltered_authority, lifecycle_tests,
};
use common::*;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::LoadMode;
use hickory_proto::rr::RecordType;
use std::net::Ipv4Addr;

lifecycle_tests!(postgres, postgres);
lifecycle_tests!(mysql, mysql);

#[tokio::test]
#[ignore = "needs PostgreSQL and the 30s startup read timeout"]
async fn postgres_locked_enumeration_degrades_and_recovers() {
    use tokio::time::{Duration, timeout};
    let db = backend_db!(postgres);
    let mut writer = db.writer().await;
    db.insert_zone(&mut writer, "example.com.", 7).await;
    writer.execute("BEGIN").await.unwrap();
    writer
        .execute("LOCK TABLE zones IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let authority = timeout(Duration::from_secs(35), build_authority(db.url()))
        .await
        .expect("startup must finish even while locked");
    assert!(authority.snapshot().source_down);
    assert!(authority.snapshot().zones.is_empty());
    writer.execute("COMMIT").await.unwrap();
    let poll = authority.spawn_refresh(Duration::from_millis(100));
    timeout(Duration::from_secs(5), async {
        loop {
            let state = authority.snapshot();
            if !state.source_down && state.zones.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first available poll loads the zone");
    poll.abort();
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn postgres_flip_rejects_a_rollback_between_transactions() {
    use tokio::time::{Duration, timeout};
    let db = backend_db!(postgres);
    let mut writer = db.writer().await;
    for zone in ["aaa.test.", "zzz.test."] {
        db.insert_zone(&mut writer, zone, 7).await;
    }
    db.set_load_mode(&mut writer, "aaa.test.", "snapshot").await;
    let authority = build_unfiltered_authority(db.url()).await;
    let state = || {
        let zone = authority
            .snapshot()
            .zones
            .into_iter()
            .find(|z| z.origin == lower("zzz.test."))
            .unwrap();
        (zone.stats.mode(), zone.stats.serial())
    };
    let mut lock = db.writer().await;
    lock.execute("BEGIN").await.unwrap();
    // Hold the first build until the other zone has accepted its new metadata.
    lock.execute("LOCK TABLE records IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    writer
        .execute("UPDATE zones SET load_mode='snapshot', soa_serial=8")
        .await
        .unwrap();
    let mut reader = db.writer().await;
    timeout(Duration::from_secs(10), async {
        tokio::join!(
            async {
                db.refresh_metadata(&authority, &mut reader).await.unwrap();
            },
            async {
                while state() != (LoadMode::Lazy, 8) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                db.set_serial(&mut writer, "zzz.test.", 6).await;
                lock.execute("COMMIT").await.unwrap();
            }
        );
    })
    .await
    .expect("metadata round finishes");
    assert_eq!(state(), (LoadMode::Lazy, 8));
    db.set_serial(&mut writer, "zzz.test.", 9).await;
    db.refresh_metadata(&authority, &mut reader).await.unwrap();
    assert_eq!(state(), (LoadMode::Snapshot, 9));
}
