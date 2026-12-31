//! Backend-parameterized test databases. Each test gets its own PostgreSQL
//! schema, or its own MySQL database; both service containers are disposable,
//! so what a test creates is left for the container to discard.

#![cfg(all(feature = "postgres", feature = "mysql"))]

mod writer;
pub use writer::Writer;

use sqlx::Connection;
use sqlx::mysql::MySqlConnection;
use sqlx::postgres::PgConnection;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub enum TestKind {
    Postgres,
    MySql,
}

pub struct BackendDb {
    kind: TestKind,
    url: String,
}

/// Apply a schema file's statements on either backend's connection.
macro_rules! apply_schema {
    ($conn:expr, $path:literal) => {
        for statement in crate::common::schema_statements(include_str!($path)) {
            sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                .execute(&mut *$conn)
                .await
                .expect("schema");
        }
    };
}

impl BackendDb {
    pub async fn postgres() -> Option<Self> {
        let admin_url = std::env::var("DOGGY_TEST_PG_URL").ok()?;
        let namespace = format!(
            "doggy_test_{}_{}",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = PgConnection::connect(&admin_url)
            .await
            .expect("postgres admin");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE SCHEMA IF NOT EXISTS {namespace}"
        )))
        .execute(&mut admin)
        .await
        .expect("create schema");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SET search_path TO {namespace}"
        )))
        .execute(&mut admin)
        .await
        .expect("search_path");
        apply_schema!(&mut admin, "../../../schema.postgres.sql");
        admin.close().await.expect("close admin");
        let url = with_search_path(&admin_url, &namespace);
        Some(Self {
            kind: TestKind::Postgres,
            url,
        })
    }

    /// The MySQL admin URL carries no database: each test creates its own and
    /// connects to it, because MySQL has no per-connection schema path.
    pub async fn mysql() -> Option<Self> {
        let admin_url = std::env::var("DOGGY_TEST_MYSQL_URL").ok()?;
        let namespace = format!(
            "doggy_test_{}_{}",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = MySqlConnection::connect(&admin_url)
            .await
            .expect("mysql admin");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE IF NOT EXISTS `{namespace}`"
        )))
        .execute(&mut admin)
        .await
        .expect("create database");
        let url = with_database(&admin_url, &namespace);
        let mut conn = MySqlConnection::connect(&url)
            .await
            .expect("mysql schema connection");
        apply_schema!(&mut conn, "../../../schema.mysql.sql");
        conn.close().await.expect("close");
        admin.close().await.expect("close admin");
        Some(Self {
            kind: TestKind::MySql,
            url,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn writer(&self) -> Writer {
        match self.kind {
            TestKind::Postgres => {
                Writer::Postgres(PgConnection::connect(&self.url).await.expect("writer"))
            }
            TestKind::MySql => {
                Writer::MySql(MySqlConnection::connect(&self.url).await.expect("writer"))
            }
        }
    }

    /// A CHECK violation, in the shape each backend reports it: PostgreSQL
    /// names the constraint and an SQLSTATE, MySQL carries the name only in the
    /// message (`ER_CHECK_CONSTRAINT_VIOLATED`, SQLSTATE `HY000`).
    pub fn assert_check_violation(&self, error: &sqlx::Error, constraint: &str) {
        let sqlx::Error::Database(db) = error else {
            panic!("expected a constraint violation, got {error}");
        };
        let (state, message) = (db.code(), db.message());
        match self.kind {
            TestKind::Postgres => {
                assert_eq!(state.as_deref(), Some("23514"), "not a CHECK violation");
            }
            TestKind::MySql => {
                assert_eq!(state.as_deref(), Some("HY000"), "not a CHECK violation");
            }
        }
        assert!(
            message.contains(constraint),
            "unexpected message for the rejected insert: {message}"
        );
    }

    /// A CHECK violation when the schema leaves the constraint name
    /// backend-generated, so the caller only pins that a CHECK rejected it.
    pub fn assert_check_rejected(&self, error: &sqlx::Error) {
        let sqlx::Error::Database(db) = error else {
            panic!("expected a constraint violation, got {error}");
        };
        let (state, message) = (db.code(), db.message());
        match self.kind {
            TestKind::Postgres => {
                assert_eq!(state.as_deref(), Some("23514"), "not a CHECK violation");
            }
            TestKind::MySql => {
                assert_eq!(state.as_deref(), Some("HY000"), "not a CHECK violation");
            }
        }
        assert!(
            message.to_ascii_lowercase().contains("check"),
            "unexpected message for the rejected update: {message}"
        );
    }
}

fn with_search_path(url: &str, schema: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}options[search_path]={schema}")
}

/// Append a database path to a MySQL admin URL. The database has to go before
/// the query string: `mysql://host:3306?ssl-mode=disabled/db` is not a URL, and
/// a caller may well pass connection parameters there.
fn with_database(url: &str, database: &str) -> String {
    match url.split_once('?') {
        Some((base, query)) => format!("{}/{database}?{query}", base.trim_end_matches('/')),
        None => format!("{}/{database}", url.trim_end_matches('/')),
    }
}
