//! The write side of the backend harness: the connection wrapper the row
//! helpers run on, and the `BackendDb` methods that insert, update and delete
//! the rows a case needs. A sibling module may hold an inherent `impl` block
//! for a type declared in the parent, so the read-only surface (`url`,
//! `writer`) stays in `backend/mod.rs`.

#![cfg(all(feature = "postgres", feature = "mysql"))]

use super::{BackendDb, TestKind};
use doggy_dns_sql::authority::SqlAuthority;
use hickory_proto::rr::Name;
use hickory_proto::rr::RData;
use hickory_proto::rr::RecordType;
use hickory_proto::rr::rdata::{A, AAAA, MX};
use sqlx::mysql::MySqlConnection;
use sqlx::postgres::PgConnection;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

pub enum Writer {
    Postgres(PgConnection),
    MySql(MySqlConnection),
}

impl Writer {
    /// Run one literal statement on the writer's backend.
    pub async fn execute(&mut self, sql: &str) -> Result<u64, sqlx::Error> {
        match self {
            Writer::Postgres(conn) => sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut *conn)
                .await
                .map(|result| result.rows_affected()),
            Writer::MySql(conn) => sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut *conn)
                .await
                .map(|result| result.rows_affected()),
        }
    }
}

/// Run one statement on whichever backend the writer holds, as
/// `Result<u64, sqlx::Error>` of the rows affected. Both SQL strings stay at
/// the call site: only the placeholder syntax (`$n` vs `?`) differs between the
/// dialects.
macro_rules! exec_on {
    ($conn:expr, $pg_sql:expr, $my_sql:expr $(, $bind:expr)*) => {
        async {
            match $conn {
                Writer::Postgres(conn) => sqlx::query($pg_sql)
                    $(.bind($bind))*
                    .execute(&mut *conn)
                    .await
                    .map(|result| result.rows_affected()),
                Writer::MySql(conn) => sqlx::query($my_sql)
                    $(.bind($bind))*
                    .execute(&mut *conn)
                    .await
                    .map(|result| result.rows_affected()),
            }
        }
    };
}

/// Insert one row and return its id, whichever backend the writer holds:
/// PostgreSQL returns it from the statement, MySQL from `last_insert_id`.
macro_rules! insert_id {
    ($conn:expr, $pg_sql:expr, $my_sql:expr $(, $bind:expr)*) => {
        async {
            match $conn {
                Writer::Postgres(conn) => sqlx::query_scalar::<_, i64>($pg_sql)
                    $(.bind($bind))*
                    .fetch_one(&mut *conn)
                    .await,
                Writer::MySql(conn) => sqlx::query($my_sql)
                    $(.bind($bind))*
                    .execute(&mut *conn)
                    .await
                    .map(|result| {
                        i64::try_from(result.last_insert_id()).expect("row id fits i64")
                    }),
            }
        }
    };
}

impl BackendDb {
    pub async fn insert_zone(&self, conn: &mut Writer, zone: &str, serial: i64) -> i64 {
        insert_id!(
            conn,
            "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
             soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
             VALUES ($1, $2, $3, $4, 3600, 600, 86400, 60, 60) RETURNING id",
            "INSERT INTO zones (name, soa_mname, soa_rname, soa_serial, \
             soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) \
             VALUES (?, ?, ?, ?, 3600, 600, 86400, 60, 60)",
            zone,
            format!("ns1.{zone}"),
            format!("admin.{zone}"),
            serial
        )
        .await
        .expect("insert zone")
    }

    pub async fn insert_name(&self, conn: &mut Writer, zone_id: i64, name: &str, cut: bool) {
        exec_on!(
            conn,
            "INSERT INTO names (zone_id, name, is_cut) VALUES ($1, $2, $3)",
            "INSERT INTO names (zone_id, name, is_cut) VALUES (?, ?, ?)",
            zone_id,
            name,
            i64::from(cut)
        )
        .await
        .expect("insert name");
    }

    pub async fn insert_a(&self, conn: &mut Writer, zone_id: i64, name: &str, ip: Ipv4Addr) {
        self.insert_a_in(conn, zone_id, "default", name, ip).await;
    }

    /// The same `A` RRset written under one view. The schema's `UNIQUE` includes
    /// `view`, so a view's row beside `default`'s is a second RRset.
    pub async fn insert_a_in(
        &self,
        conn: &mut Writer,
        zone_id: i64,
        view: &str,
        name: &str,
        ip: Ipv4Addr,
    ) {
        let rrset_id = insert_id!(
            conn,
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
             VALUES ($1, $2, $3, $4, 60) RETURNING id",
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) VALUES (?, ?, ?, ?, 60)",
            zone_id,
            view,
            name,
            i64::from(u16::from(RecordType::A))
        )
        .await
        .expect("insert rrset");
        let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode a");
        exec_on!(
            conn,
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES ($1, 0, $2)",
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, 0, ?)",
            rrset_id,
            rdata
        )
        .await
        .expect("insert record");
    }

    /// An `AAAA` RRset written under one view, so a case can prove that a view
    /// falling back on a type it never wrote still reads `default`'s row.
    pub async fn insert_aaaa_in(
        &self,
        conn: &mut Writer,
        zone_id: i64,
        view: &str,
        name: &str,
        ip: Ipv6Addr,
    ) {
        let rrset_id = insert_id!(
            conn,
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
             VALUES ($1, $2, $3, $4, 60) RETURNING id",
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) VALUES (?, ?, ?, ?, 60)",
            zone_id,
            view,
            name,
            i64::from(u16::from(RecordType::AAAA))
        )
        .await
        .expect("insert rrset");
        let rdata = doggy_dns_sql::rdata::encode(&RData::AAAA(AAAA(ip))).expect("encode aaaa");
        exec_on!(
            conn,
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES ($1, 0, $2)",
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, 0, ?)",
            rrset_id,
            rdata
        )
        .await
        .expect("insert record");
    }

    /// A default-view `MX` RRset pointing at `exchange`, for additional-section
    /// batching cases.
    pub async fn insert_mx(&self, conn: &mut Writer, zone_id: i64, name: &str, exchange: &str) {
        let rrset_id = insert_id!(
            conn,
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl)              VALUES ($1, 'default', $2, $3, 60) RETURNING id",
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl)              VALUES (?, 'default', ?, ?, 60)",
            zone_id,
            name,
            i64::from(u16::from(RecordType::MX))
        )
        .await
        .expect("insert mx rrset");
        let rdata = doggy_dns_sql::rdata::encode(&RData::MX(MX::new(
            10,
            Name::from_str(exchange).expect("valid mx exchange"),
        )))
        .expect("encode mx");
        exec_on!(
            conn,
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES ($1, 0, $2)",
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, 0, ?)",
            rrset_id,
            rdata
        )
        .await
        .expect("insert mx record");
    }

    /// The fixture every case starts from: `zone` at serial 1 with one `A` at
    /// `name`. A case that needs a snapshot calls `set_load_mode` after it.
    pub async fn seed_a_zone(
        &self,
        conn: &mut Writer,
        zone: &str,
        name: &str,
        ip: Ipv4Addr,
    ) -> i64 {
        let zone_id = self.insert_zone(conn, zone, 1).await;
        self.insert_name(conn, zone_id, name, false).await;
        self.insert_a(conn, zone_id, name, ip).await;
        zone_id
    }

    /// Move a zone's serial. Only the writer's own commit of a new serial is a
    /// change signal on PostgreSQL/MySQL, so every metadata change below pairs
    /// with this or stays invisible to a poller.
    pub async fn set_serial(&self, conn: &mut Writer, zone: &str, serial: i64) {
        let affected = exec_on!(
            conn,
            "UPDATE zones SET soa_serial = $1 WHERE name = $2",
            "UPDATE zones SET soa_serial = ? WHERE name = ?",
            serial,
            zone
        )
        .await
        .expect("set serial");
        assert_eq!(affected, 1, "set serial matched no zone row: {zone}");
    }

    pub async fn set_load_mode(&self, conn: &mut Writer, zone: &str, mode: &str) {
        let affected = exec_on!(
            conn,
            "UPDATE zones SET load_mode = $1 WHERE name = $2",
            "UPDATE zones SET load_mode = ? WHERE name = ?",
            mode,
            zone
        )
        .await
        .expect("set load mode");
        assert_eq!(affected, 1, "set load mode matched no zone row: {zone}");
    }

    pub async fn set_authoritative(&self, conn: &mut Writer, zone: &str, authoritative: bool) {
        let affected = exec_on!(
            conn,
            "UPDATE zones SET authoritative = $1 WHERE name = $2",
            "UPDATE zones SET authoritative = ? WHERE name = ?",
            i64::from(authoritative),
            zone
        )
        .await
        .expect("set authoritative");
        assert_eq!(affected, 1, "set authoritative matched no zone row: {zone}");
    }

    /// Toggle the weighted A/AAAA switch on one `names` row.
    pub async fn set_name_weighted(
        &self,
        conn: &mut Writer,
        zone_id: i64,
        name: &str,
        weighted: bool,
    ) {
        let affected = exec_on!(
            conn,
            "UPDATE names SET weighted = $1 WHERE zone_id = $2 AND name = $3",
            "UPDATE names SET weighted = ? WHERE zone_id = ? AND name = ?",
            i64::from(weighted),
            zone_id,
            name
        )
        .await
        .expect("set name weighted");
        assert_eq!(
            affected, 1,
            "set name weighted matched no names row: {name}"
        );
    }

    /// Insert one `A` RRset whose records carry explicit weights.
    pub async fn insert_weighted_a(
        &self,
        conn: &mut Writer,
        zone_id: i64,
        name: &str,
        entries: &[(i64, Ipv4Addr)],
    ) {
        let rrset_id = insert_id!(
            conn,
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) \
             VALUES ($1, $2, $3, $4, 60) RETURNING id",
            "INSERT INTO rrsets (zone_id, view, name, record_type, ttl) VALUES (?, ?, ?, ?, 60)",
            zone_id,
            "default",
            name,
            i64::from(u16::from(RecordType::A))
        )
        .await
        .expect("insert weighted rrset");
        for (ordinal, (weight, ip)) in entries.iter().enumerate() {
            let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(*ip))).expect("encode a");
            exec_on!(
                conn,
                "INSERT INTO records (rrset_id, ordinal, rdata, weight) \
                 VALUES ($1, $2, $3, $4)",
                "INSERT INTO records (rrset_id, ordinal, rdata, weight) VALUES (?, ?, ?, ?)",
                rrset_id,
                i64::try_from(ordinal).expect("ordinal fits i64"),
                rdata,
                *weight
            )
            .await
            .expect("insert weighted record");
        }
    }

    /// Rewrite the `A` record at `name`; the harness' RRsets hold one ordinal,
    /// so a wrong key shows up here as a 0-row write. A serial bump has to
    /// accompany this for a metadata poller to notice.
    pub async fn update_a(&self, conn: &mut Writer, name: &str, ip: Ipv4Addr) {
        let rdata = doggy_dns_sql::rdata::encode(&RData::A(A(ip))).expect("encode a");
        let affected = exec_on!(
            conn,
            "UPDATE records SET rdata = $1 WHERE rrset_id IN \
                 (SELECT id FROM rrsets WHERE name = $2 AND record_type = $3)",
            "UPDATE records SET rdata = ? WHERE rrset_id IN \
                 (SELECT id FROM rrsets WHERE name = ? AND record_type = ?)",
            rdata,
            name,
            i64::from(u16::from(RecordType::A))
        )
        .await
        .expect("update a");
        assert_eq!(affected, 1, "update a matched no record: {name}");
    }

    /// Delete a `zones` row; the names, rrsets and records go with it through the
    /// schema's cascade.
    pub async fn delete_zone(&self, conn: &mut Writer, zone: &str) {
        let affected = exec_on!(
            conn,
            "DELETE FROM zones WHERE name = $1",
            "DELETE FROM zones WHERE name = ?",
            zone
        )
        .await
        .expect("delete zone");
        assert_eq!(affected, 1, "delete zone matched no zone row: {zone}");
    }

    /// One metadata round on the writer's own connection, as the poller would
    /// run it but without the poll budgets.
    pub async fn refresh_metadata(
        &self,
        authority: &SqlAuthority,
        conn: &mut Writer,
    ) -> anyhow::Result<()> {
        debug_assert!(
            matches!(
                (self.kind, &*conn),
                (TestKind::Postgres, Writer::Postgres(_)) | (TestKind::MySql, Writer::MySql(_))
            ),
            "refresh_metadata: the writer backend must match the TestKind \
             (Postgres with Postgres, MySql with MySql)"
        );
        match conn {
            Writer::Postgres(conn) => authority.refresh_metadata_postgres(conn).await,
            Writer::MySql(conn) => authority.refresh_metadata_mysql(conn).await,
        }
    }
}
