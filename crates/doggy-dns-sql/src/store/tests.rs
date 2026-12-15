use super::SqlStore;
use crate::limits::MAX_ANY_RECORDS;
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

/// MySQL's READ COMMITTED isolation can empty the view's rrset between the
/// rrset query and the record load. The full-`ANY` read must fall back to
/// `default`'s same type, and omit a type that is empty on both sides.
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

    let selected = {
        let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city");
        let rrsets = store.load_all_rrsets(&name).await.expect("load rrsets");
        assert_eq!(rrsets.len(), 1);
        assert_eq!(rrsets[0].2, 2, "the view's rrset is selected");
        rrsets
    };

    sqlx::query("DELETE FROM records WHERE rrset_id = 2")
        .execute(&mut conn)
        .await
        .expect("empty the view rrset");
    let out = {
        let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city");
        store
            .load_any_rrsets(&name, &name, selected.clone(), MAX_ANY_RECORDS)
            .await
            .expect("load the ANY rrsets")
    };
    assert_eq!(out.len(), 1, "the emptied view rrset falls back");
    assert_eq!(out[0].0, RecordType::A);
    assert_eq!(out[0].1.len(), 1);
    assert!(
        matches!(out[0].1[0].data, RData::A(A(ip)) if ip == Ipv4Addr::new(192, 0, 2, 1)),
        "the fallback record is default's"
    );

    sqlx::query("DELETE FROM records WHERE rrset_id = 1")
        .execute(&mut conn)
        .await
        .expect("empty the default rrset");
    let out = {
        let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city");
        store
            .load_any_rrsets(&name, &name, selected, MAX_ANY_RECORDS)
            .await
            .expect("load the ANY rrsets")
    };
    assert!(
        out.is_empty(),
        "a type empty on both sides is omitted, not an empty entry"
    );
}
