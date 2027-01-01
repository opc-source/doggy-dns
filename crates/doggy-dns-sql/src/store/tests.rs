use super::{
    NAME_PRESENT_CUTS_SQL, NAME_PRESENT_SQL, NAME_WEIGHTED_SQL, SqlStore, render_names_in_sql,
};
#[cfg(feature = "postgres")]
use super::{
    NAME_PRESENT_CUTS_SQL_NUMBERED, NAME_PRESENT_SQL_NUMBERED, NAME_WEIGHTED_SQL_NUMBERED,
};
use crate::backend::render_sql;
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
        "CREATE TABLE names (zone_id INTEGER NOT NULL, view TEXT NOT NULL, \
         name TEXT NOT NULL, is_cut INTEGER NOT NULL DEFAULT 0, \
         weighted INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (zone_id, view, name))",
        "CREATE TABLE rrsets (id INTEGER PRIMARY KEY, zone_id INTEGER NOT NULL, \
         view TEXT NOT NULL, name TEXT NOT NULL, record_type INTEGER NOT NULL, \
         ttl INTEGER NOT NULL, UNIQUE (zone_id, view, name, record_type))",
        "CREATE TABLE records (rrset_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, \
         rdata BLOB NOT NULL, weight INTEGER NOT NULL DEFAULT 1, \
         PRIMARY KEY (rrset_id, ordinal))",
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

/// The glue LIMIT must keep targets in answer order, not alphabetical order,
/// in both the baseline query and the view merge query.
#[tokio::test]
async fn additional_records_keep_target_order_under_the_cap() {
    for (view, network) in [(DEFAULT_VIEW_NAME, [192, 0, 2]), ("city", [10, 0, 0])] {
        let mut conn = memory_db().await;
        let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
        let late = LowerName::from(Name::from_str("z.example.com.").expect("late target"));
        let early = LowerName::from(Name::from_str("a.example.com.").expect("early target"));
        insert_rrset(
            &mut conn,
            1,
            view,
            &late,
            RecordType::A,
            &RData::A(A(Ipv4Addr::new(network[0], network[1], network[2], 10))),
        )
        .await;
        insert_rrset(
            &mut conn,
            2,
            view,
            &early,
            RecordType::A,
            &RData::A(A(Ipv4Addr::new(network[0], network[1], network[2], 20))),
        )
        .await;
        let extra = rdata::encode(&RData::A(A(Ipv4Addr::new(
            network[0], network[1], network[2], 11,
        ))))
        .expect("encode");
        sqlx::query("INSERT INTO records (rrset_id, ordinal, rdata) VALUES (1, 1, ?1)")
            .bind(extra)
            .execute(&mut conn)
            .await
            .expect("insert second late record");

        let mut store = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, view, true);
        let glue = store
            .additional_records(&[late, early], 2)
            .await
            .expect("glue lookup");
        assert_eq!(
            glue[0].len(),
            2,
            "the first target must fill the cap in view {view}"
        );
        assert!(
            glue[1].is_empty(),
            "the later target is truncated first in view {view}"
        );
    }
}

/// The batched probe maps the deepest cut back to the right ancestor when
/// several cuts lie on the lookup path.
#[tokio::test]
async fn deepest_cut_picks_the_deepest_cut_on_the_path() {
    let mut conn = memory_db().await;
    let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
    for (name, is_cut) in [
        ("example.com.", 1),
        ("a.example.com.", 1),
        ("deep.a.example.com.", 1),
        ("other.example.com.", 1),
    ] {
        sqlx::query("INSERT INTO names (zone_id, view, name, is_cut) VALUES (1, ?1, ?2, ?3)")
            .bind(DEFAULT_VIEW_NAME)
            .bind(name)
            .bind(is_cut)
            .execute(&mut conn)
            .await
            .expect("insert cut");
    }
    let mut store =
        SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, DEFAULT_VIEW_NAME, true);
    let query = LowerName::from(Name::from_str("x.deep.a.example.com.").expect("query"));
    assert_eq!(
        store.deepest_cut(&origin, &query).await.expect("cut probe"),
        Some(LowerName::from(
            Name::from_str("deep.a.example.com.").expect("deepest cut")
        )),
        "the query path must select deep.a.example.com., not a.example.com."
    );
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

/// The weight switch check uses the same view union as name presence and
/// rejects corrupt values even when no RRset row exists.
#[tokio::test]
async fn weighted_switch_check_uses_the_view_union() {
    let mut conn = memory_db().await;
    let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
    let name = LowerName::from(Name::from_str("www.example.com.").expect("name"));
    sqlx::query("INSERT INTO names (zone_id, view, name, weighted) VALUES (1, 'default', ?1, 1)")
        .bind(name.to_ascii())
        .execute(&mut conn)
        .await
        .expect("default switch");
    let mut store =
        SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, DEFAULT_VIEW_NAME, true);
    store
        .check_weighted_switch(&name)
        .await
        .expect("valid switch without an rrset");

    sqlx::query("INSERT INTO names (zone_id, view, name, weighted) VALUES (1, 'city', ?1, 2)")
        .bind(name.to_ascii())
        .execute(&mut conn)
        .await
        .expect("corrupt city switch");
    let mut city = SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, "city", true);
    let error = city
        .check_weighted_switch(&name)
        .await
        .expect_err("a corrupt switch in the selected view must fail");
    assert!(crate::error::is_invalid_zone(&error), "{error:#}");

    let other = LowerName::from(Name::from_str("missing.example.com.").expect("missing"));
    let mut store =
        SqlStore::<'_, sqlx::Sqlite>::new(&mut conn, 1, &origin, DEFAULT_VIEW_NAME, true);
    store
        .check_weighted_switch(&other)
        .await
        .expect("a name without rows carries no switch");
}

/// The pre-rendered probe statements and the reusable buffer builder must stay
/// byte-for-byte identical to `render_sql`'s output.
#[test]
fn probe_statements_match_render_sql() {
    let cuts = [
        "SELECT 1 FROM names WHERE zone_id = ",
        " AND view IN (",
        ", 'default') AND name = ",
        " AND is_cut = 1 LIMIT 1",
    ];
    let plain = [
        "SELECT 1 FROM names WHERE zone_id = ",
        " AND view IN (",
        ", 'default') AND name = ",
        " LIMIT 1",
    ];
    assert_eq!(NAME_PRESENT_CUTS_SQL, render_sql::<sqlx::Sqlite>(&cuts));
    #[cfg(feature = "postgres")]
    assert_eq!(
        NAME_PRESENT_CUTS_SQL_NUMBERED,
        render_sql::<sqlx::Postgres>(&cuts)
    );
    assert_eq!(NAME_PRESENT_SQL, render_sql::<sqlx::Sqlite>(&plain));
    #[cfg(feature = "postgres")]
    assert_eq!(
        NAME_PRESENT_SQL_NUMBERED,
        render_sql::<sqlx::Postgres>(&plain)
    );
    let weighted = [
        "SELECT weighted FROM names WHERE zone_id = ",
        " AND view IN (",
        ", 'default') AND name = ",
        "",
    ];
    assert_eq!(NAME_WEIGHTED_SQL, render_sql::<sqlx::Sqlite>(&weighted));
    #[cfg(feature = "postgres")]
    assert_eq!(
        NAME_WEIGHTED_SQL_NUMBERED,
        render_sql::<sqlx::Postgres>(&weighted)
    );

    for key_count in [1, 2, 5] {
        for cuts_only in [false, true] {
            let mut segments: Vec<&str> = vec![
                "SELECT name FROM names WHERE zone_id = ",
                " AND view IN (",
                ", 'default') AND name IN (",
            ];
            segments.extend(std::iter::repeat_n(", ", key_count - 1));
            segments.push(if cuts_only { ") AND is_cut = 1" } else { ")" });
            let mut rendered = String::new();
            render_names_in_sql::<sqlx::Sqlite>(key_count, cuts_only, &mut rendered);
            assert_eq!(rendered, render_sql::<sqlx::Sqlite>(&segments));
            #[cfg(feature = "postgres")]
            {
                render_names_in_sql::<sqlx::Postgres>(key_count, cuts_only, &mut rendered);
                assert_eq!(rendered, render_sql::<sqlx::Postgres>(&segments));
            }
        }
    }
}
