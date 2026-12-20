use super::SqlStore;
use crate::query::ZoneStore;
use crate::rdata;
use doggy_dns_basic::view::DEFAULT_VIEW_NAME;
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{LowerName, Name, RData, RecordType};
use sqlx::{Connection, SqliteConnection};
use std::net::Ipv4Addr;
use std::str::FromStr;

async fn memory_db() -> SqliteConnection {
    let mut conn = SqliteConnection::connect("sqlite::memory:")
        .await
        .expect("open in-memory sqlite");
    for sql in [
        "CREATE TABLE rrsets (id INTEGER PRIMARY KEY, zone_id INTEGER NOT NULL, \
         view TEXT NOT NULL, name TEXT NOT NULL, record_type INTEGER NOT NULL, \
         ttl INTEGER NOT NULL, UNIQUE (zone_id, view, name, record_type))",
        "CREATE TABLE records (rrset_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, \
         rdata BLOB NOT NULL, PRIMARY KEY (rrset_id, ordinal))",
    ] {
        sqlx::query(sql)
            .execute(&mut conn)
            .await
            .expect("create table");
    }
    conn
}

async fn insert_rrset(
    conn: &mut SqliteConnection,
    rrset_id: i64,
    view: &str,
    name: &LowerName,
    record_type: RecordType,
    data: &RData,
) {
    sqlx::query(
        "INSERT INTO rrsets (id, zone_id, view, name, record_type, ttl) \
         VALUES (?1, 1, ?2, ?3, ?4, 60)",
    )
    .bind(rrset_id)
    .bind(view)
    .bind(name.to_string())
    .bind(i64::from(u16::from(record_type)))
    .execute(&mut *conn)
    .await
    .expect("insert rrset");
    let blob = rdata::encode(data).expect("encode rdata");
    sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?1, 0, ?2)")
        .bind(rrset_id)
        .bind(blob)
        .execute(&mut *conn)
        .await
        .expect("insert record");
}

/// Typed and full ANY reads must agree when either view loses its records.
#[tokio::test]
async fn an_emptied_view_rrset_falls_back_to_default_under_any() {
    let mut conn = memory_db().await;
    let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
    let name = LowerName::from(Name::from_str("www.example.com.").expect("name"));
    insert_rrset(
        &mut conn,
        1,
        DEFAULT_VIEW_NAME,
        &name,
        RecordType::A,
        &RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
    .await;
    insert_rrset(
        &mut conn,
        2,
        "city",
        &name,
        RecordType::A,
        &RData::A(A(Ipv4Addr::new(10, 0, 0, 1))),
    )
    .await;

    for (remove, expected) in [
        (0, Some(Ipv4Addr::new(10, 0, 0, 1))),
        (2, Some(Ipv4Addr::new(192, 0, 2, 1))),
        (1, None),
    ] {
        sqlx::query("DELETE FROM records WHERE rrset_id = ?")
            .bind(remove)
            .execute(&mut conn)
            .await
            .expect("remove records");
        let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city", true);
        let typed = store
            .rrset(&name, &name, RecordType::A)
            .await
            .expect("typed lookup");
        let all = store.all_rrsets(&name, &name).await.expect("ANY");
        assert_eq!(typed.is_some(), expected.is_some());
        assert_eq!(
            typed
                .as_ref()
                .map(crate::query::RecordSet::as_slice)
                .unwrap_or(&[]),
            all.as_slice()
        );
        match expected {
            Some(ip) => {
                assert_eq!(all.len(), 1);
                assert_eq!(all[0].data, RData::A(A(ip)));
            }
            None => assert!(all.is_empty()),
        }
    }
}

/// Batched glue reads obey the same empty-view fallback as typed reads.
#[tokio::test]
async fn emptied_view_glue_falls_back_to_default() {
    let mut conn = memory_db().await;
    let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
    let name = LowerName::from(Name::from_str("www.example.com.").expect("name"));
    insert_rrset(
        &mut conn,
        1,
        DEFAULT_VIEW_NAME,
        &name,
        RecordType::A,
        &RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
    .await;
    insert_rrset(
        &mut conn,
        2,
        "city",
        &name,
        RecordType::A,
        &RData::A(A(Ipv4Addr::new(10, 0, 0, 1))),
    )
    .await;
    sqlx::query("DELETE FROM records WHERE rrset_id = 2")
        .execute(&mut conn)
        .await
        .expect("empty view rrset");
    let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city", true);
    let glue = store
        .additional_records(std::slice::from_ref(&name), 8)
        .await
        .expect("glue lookup");
    assert_eq!(glue.len(), 1);
    assert_eq!(glue[0].len(), 1);
    assert_eq!(glue[0][0].data, RData::A(A(Ipv4Addr::new(192, 0, 2, 1))));
}
