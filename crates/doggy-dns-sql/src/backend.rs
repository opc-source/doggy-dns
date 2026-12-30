//! Backend detection and the per-database connect/poll seam.

use anyhow::{Context, Result};
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlSslMode};
use sqlx::pool::PoolOptions;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ColumnIndex, Connection, Database, Decode, Encode, Executor, IntoArguments, Row, Type};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
    MySql,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        match doggy_dns_basic::classify_sql_url(url) {
            Ok(doggy_dns_basic::SqlBackendKind::Sqlite) => Ok(Self::Sqlite),
            Ok(doggy_dns_basic::SqlBackendKind::Postgres) => Ok(Self::Postgres),
            Ok(doggy_dns_basic::SqlBackendKind::MySql) => Ok(Self::MySql),
            Err(reason) => anyhow::bail!("database_url {reason}"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
        }
    }
}

/// One configured zone's row as the backend's change probe reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestEntry {
    pub(crate) name: String,
    pub(crate) serial: i64,
    pub(crate) authoritative: i64,
    pub(crate) load_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    SqliteVersion(i64),
    Manifest(Vec<ManifestEntry>),
}

/// Read the `zones` rows that define the served set. A backend whose change
/// signal is per connection (SQLite's `PRAGMA data_version`) compares it
/// instead; a backend with no such counter (PostgreSQL, MySQL) reads the rows it
/// cares about and compares them.
///
/// `filter` is the configured `zones` pre-filter: `None` reads every row, so a
/// zone added to the database is discovered; `Some(names)` narrows the read to
/// those origins.
pub(crate) async fn manifest<DB>(
    conn: &mut DB::Connection,
    filter: Option<&[String]>,
) -> Result<Vec<ManifestEntry>>
where
    DB: SqlBackend,
    DB::Arguments: IntoArguments<DB>,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'a> &'a str: Encode<'a, DB>,
    for<'a> &'a str: ColumnIndex<DB::Row>,
    for<'a> i64: Decode<'a, DB>,
    for<'a> String: Decode<'a, DB>,
    i64: Type<DB>,
    String: Type<DB>,
    str: Type<DB>,
{
    let rows = match filter {
        // `IN ()` is not valid SQL on either backend.
        Some([]) => return Ok(Vec::new()),
        Some(configured) => {
            // `render_sql` writes one placeholder per gap between two segments,
            // so `n + 1` segments hold exactly `n` placeholders. The head and
            // tail carry the statement; the extension adds the gap after each
            // configured name but the first, which is spelled out rather than a
            // `resize` — a resize truncates when the list is longer than the
            // count it is given, and the bind loop below must fill exactly these
            // gaps in the same order.
            let mut segments = Vec::with_capacity(configured.len() + 1);
            segments.push(
                "SELECT name, soa_serial, authoritative, load_mode FROM zones WHERE name IN (",
            );
            segments.extend(configured.iter().skip(1).map(|_| ", "));
            segments.push(") ORDER BY name");
            let sql = render_sql::<DB>(&segments);
            let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql.as_str()));
            for name in configured {
                query = query.bind(name.as_str());
            }
            query.fetch_all(&mut *conn).await?
        }
        None => {
            sqlx::query::<DB>(
                "SELECT name, soa_serial, authoritative, load_mode FROM zones ORDER BY name",
            )
            .fetch_all(&mut *conn)
            .await?
        }
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ManifestEntry {
            name: row.try_get("name")?,
            serial: row.try_get("soa_serial")?,
            authoritative: row.try_get("authoritative")?,
            load_mode: row.try_get("load_mode")?,
        });
    }
    Ok(out)
}

/// Generate an inherent or trait impl whose sqlx bounds are the ones every SQL
/// read shares. `SqlBackend` does not imply them: `&mut` of the backend's
/// connection is an executor, its argument buffer is bindable, and the values
/// bound and decoded here are encodable, decodable and indexable on that
/// backend. They are written once here and injected at each reading impl.
macro_rules! sql_read_impl {
    ($(#[$attr:meta])* impl<$db:ident> $ty:ty { $($body:tt)* }) => {
        $(#[$attr])*
        impl<$db> $ty
        where
            $db: $crate::backend::SqlBackend,
            <$db as sqlx::Database>::Arguments: sqlx::IntoArguments<$db>,
            for<'c> &'c mut <$db as sqlx::Database>::Connection:
                sqlx::Executor<'c, Database = $db>,
            for<'a> &'a str: sqlx::Encode<'a, $db>,
            for<'a> &'a str: sqlx::ColumnIndex<<$db as sqlx::Database>::Row>,
            for<'a> i64: sqlx::Encode<'a, $db> + sqlx::Decode<'a, $db>,
            for<'a> String: sqlx::Decode<'a, $db>,
            for<'a> Vec<u8>: sqlx::Decode<'a, $db>,
            i64: sqlx::Type<$db>,
            String: sqlx::Type<$db>,
            Vec<u8>: sqlx::Type<$db>,
            str: sqlx::Type<$db>,
        {
            $($body)*
        }
    };
    ($(#[$attr:meta])* trait $trait:path, impl<$db:ident> $ty:ty { $($body:tt)* }) => {
        $(#[$attr])*
        impl<$db> $trait for $ty
        where
            $db: $crate::backend::SqlBackend,
            <$db as sqlx::Database>::Arguments: sqlx::IntoArguments<$db>,
            for<'c> &'c mut <$db as sqlx::Database>::Connection:
                sqlx::Executor<'c, Database = $db>,
            for<'a> &'a str: sqlx::Encode<'a, $db>,
            for<'a> &'a str: sqlx::ColumnIndex<<$db as sqlx::Database>::Row>,
            for<'a> i64: sqlx::Encode<'a, $db> + sqlx::Decode<'a, $db>,
            for<'a> String: sqlx::Decode<'a, $db>,
            for<'a> Vec<u8>: sqlx::Decode<'a, $db>,
            i64: sqlx::Type<$db>,
            String: sqlx::Type<$db>,
            Vec<u8>: sqlx::Type<$db>,
            str: sqlx::Type<$db>,
        {
            $($body)*
        }
    };
}
pub(crate) use sql_read_impl;

pub(crate) trait SqlBackend: Database {
    /// Whether `push_placeholder` numbers placeholders (`$n`) instead of
    /// emitting `?`. Static statements select their pre-rendered form by this.
    const NUMBERED_PLACEHOLDERS: bool = false;

    /// Append the placeholder for bind `index` (1-based) to `out`. SQLite writes
    /// one `?` per bind and ignores the index; a backend with numbered
    /// placeholders writes `$index`.
    fn push_placeholder(index: usize, out: &mut String);

    fn connect_options(url: &str) -> Result<<Self::Connection as Connection>::Options>;

    /// The pool a source reads through. The default is an unconfigured pool;
    /// a backend whose sessions need setting up overrides it.
    fn pool_options() -> PoolOptions<Self> {
        PoolOptions::new()
    }

    /// Whether the session on `conn` is read-only, as the server itself reports
    /// it. The options that ask for read-only are not proof that the server
    /// accepted the request — a pool's `after_connect` runs per connection and
    /// a startup probe reads only what it is given — so the contract test asks
    /// the session. Not `Send`: no caller moves this future across tasks.
    async fn session_read_only(conn: &mut Self::Connection) -> Result<bool>;

    /// Prepare one connection before it is used. The pool calls this from
    /// `after_connect`; the refresh loop calls it on its own dedicated
    /// connection, so a backend whose session settings matter on that
    /// connection too does not depend on the pool. The default does nothing.
    fn configure_connection(
        _conn: &mut Self::Connection,
    ) -> impl std::future::Future<Output = Result<(), sqlx::Error>> + Send {
        async { Ok(()) }
    }

    /// Open one connection outside a pool with [`Self::configure_connection`]
    /// applied, because the pool's `after_connect` never runs for it. The
    /// refresh loop's dedicated connection and the read-only probe share this
    /// path, so a backend cannot forget the setup on one of them.
    fn connect_dedicated(
        options: &<Self::Connection as Connection>::Options,
    ) -> impl std::future::Future<Output = Result<Self::Connection>> + Send {
        async move {
            let mut conn = <Self::Connection as Connection>::connect_with(options).await?;
            Self::configure_connection(&mut conn)
                .await
                .context("session setup failed")?;
            Ok(conn)
        }
    }

    /// The change probe the refresh loop polls. `filter` is the configured
    /// `zones` pre-filter (`None` means every database zone), for a backend whose
    /// change signal is the rows themselves; a per-connection signal ignores it.
    /// Its future is `Send` because the loop runs on the shared management
    /// runtime.
    fn probe(
        conn: &mut Self::Connection,
        filter: Option<&[String]>,
    ) -> impl std::future::Future<Output = Result<Probe>> + Send;
}

/// Render one statement for `DB` from its literal segments, one placeholder
/// between each pair.
///
/// Invariant: `segments.len()` is one more than the number of values the caller
/// then binds — every gap between two segments is exactly one placeholder and
/// every placeholder is filled by exactly one `.bind(...)` on the rendered
/// statement. The SQL text and the bind list are therefore written once, next
/// to each other, and cannot drift apart.
pub(crate) fn render_sql<DB: SqlBackend>(segments: &[impl AsRef<str>]) -> String {
    let mut sql = String::new();
    render_sql_into::<DB>(segments, &mut sql);
    sql
}

/// Render one statement into a caller-owned buffer, avoiding a fresh
/// allocation on every lookup. Every segment but the last is followed by one
/// placeholder.
pub(crate) fn render_sql_into<DB: SqlBackend>(segments: &[impl AsRef<str>], sql: &mut String) {
    debug_assert!(
        !segments.is_empty(),
        "render_sql needs at least one literal segment"
    );
    sql.clear();
    let literals: usize = segments.iter().map(|segment| segment.as_ref().len()).sum();
    sql.reserve(literals + segments.len() * 4);
    sql.push_str(segments[0].as_ref());
    for (index, segment) in segments[1..].iter().enumerate() {
        DB::push_placeholder(index + 1, sql);
        sql.push_str(segment.as_ref());
    }
}

impl SqlBackend for sqlx::Sqlite {
    fn push_placeholder(_index: usize, out: &mut String) {
        out.push('?');
    }

    fn connect_options(url: &str) -> Result<<Self::Connection as Connection>::Options> {
        Ok(SqliteConnectOptions::from_str(url)?
            // `read_only` is an open flag; `query_only` is the interpreter-level
            // guard on the same connection, and it is what
            // `SqlBackend::session_read_only` can observe (`PRAGMA query_only`
            // stays 0 on a connection that was merely opened read-only).
            .read_only(true)
            .pragma("query_only", "true"))
    }

    /// SQLite reports the interpreter-level guard, which `connect_options`
    /// turns on for every connection built from them.
    async fn session_read_only(conn: &mut Self::Connection) -> Result<bool> {
        let enabled: i64 = sqlx::query_scalar("PRAGMA query_only")
            .fetch_one(&mut *conn)
            .await?;
        Ok(enabled == 1)
    }

    // An `async fn` in a trait cannot promise a `Send` future, and the refresh
    // loop spawns the probe on the shared management runtime.
    #[allow(clippy::manual_async_fn)]
    fn probe(
        conn: &mut Self::Connection,
        _filter: Option<&[String]>,
    ) -> impl std::future::Future<Output = Result<Probe>> + Send {
        async move {
            let version = sqlx::query_scalar::<_, i64>("PRAGMA data_version")
                .fetch_one(&mut *conn)
                .await?;
            Ok(Probe::SqliteVersion(version))
        }
    }
}

/// sqlx seeds PostgreSQL's options from the libpq environment
/// (`PgConnectOptions::new_without_pgpass`), so these four are read before the
/// URL is applied and then silently overridden by the forced `Disable`. No DSN
/// can ask for TLS — validation rejects that — but the environment can, so the
/// ignored request is logged once per source instead of staying invisible.
fn warn_ignored_pg_ssl_env() {
    let requested: Vec<String> = ["PGSSLMODE", "PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"]
        .into_iter()
        .filter_map(|name| {
            let value = std::env::var(name).ok()?;
            let off = name == "PGSSLMODE" && value.eq_ignore_ascii_case("disable");
            (!value.is_empty() && !off).then(|| format!("{name}={value}"))
        })
        .collect();
    if !requested.is_empty() {
        tracing::warn!(
            variables = %requested.join(", "),
            "TLS is not supported by this build; ignoring PostgreSQL TLS environment variables"
        );
    }
}

impl SqlBackend for sqlx::Postgres {
    const NUMBERED_PLACEHOLDERS: bool = true;

    fn push_placeholder(index: usize, out: &mut String) {
        use std::fmt::Write;
        write!(out, "${index}").expect("writing to a String cannot fail");
    }

    /// PostgreSQL's change feed is server-wide, so the poll compares the
    /// configured zones' rows instead of a per-connection counter. The session
    /// is read-only at repeatable read, so a poll cannot write. There is no
    /// `statement_timeout` here: these options also build the dedicated refresh
    /// connection, and startup snapshot builds run on pool connections, both of
    /// which are budgeted well beyond one lookup; the client-side query timeout
    /// and the connection discard remain the bound, as on SQLite. TLS is off
    /// because this build carries no TLS features.
    fn connect_options(url: &str) -> Result<<Self::Connection as Connection>::Options> {
        warn_ignored_pg_ssl_env();
        Ok(PgConnectOptions::from_str(url)?
            .ssl_mode(PgSslMode::Disable)
            .options([
                ("default_transaction_read_only", "on".to_string()),
                (
                    "default_transaction_isolation",
                    "repeatable read".to_string(),
                ),
            ]))
    }

    /// The session default `connect_options` asked for: every transaction this
    /// connection opens starts read-only unless it says otherwise.
    async fn session_read_only(conn: &mut Self::Connection) -> Result<bool> {
        let value: String = sqlx::query_scalar("SHOW transaction_read_only")
            .fetch_one(&mut *conn)
            .await?;
        Ok(value == "on")
    }

    // Same reason as the SQLite impl: the refresh loop needs a `Send` future.
    #[allow(clippy::manual_async_fn)]
    fn probe(
        conn: &mut Self::Connection,
        filter: Option<&[String]>,
    ) -> impl std::future::Future<Output = Result<Probe>> + Send {
        async move { Ok(Probe::Manifest(manifest::<Self>(conn, filter).await?)) }
    }
}

impl SqlBackend for sqlx::MySql {
    fn push_placeholder(_index: usize, out: &mut String) {
        out.push('?');
    }

    /// MySQL has no server-wide change counter either, so the poll compares the
    /// configured zones' rows like PostgreSQL. TLS is off because this build
    /// carries no TLS features.
    fn connect_options(url: &str) -> Result<<Self::Connection as Connection>::Options> {
        Ok(MySqlConnectOptions::from_str(url)?.ssl_mode(MySqlSslMode::Disabled))
    }

    /// The source only reads, so every pooled connection is read-only. The
    /// session setup itself lives in [`SqlBackend::configure_connection`],
    /// because the refresh loop's dedicated connection is opened from
    /// `connect_options` and never passes through the pool. No statement limits
    /// are set: the pool also serves whole-zone snapshot builds, which are
    /// budgeted far beyond one lookup, so the client-side query timeout and the
    /// connection discard remain the bound (as on SQLite and PostgreSQL).
    fn pool_options() -> PoolOptions<Self> {
        MySqlPoolOptions::new().after_connect(|conn, _meta| {
            Box::pin(async move { Self::configure_connection(&mut *conn).await })
        })
    }

    /// The SOA serial, cuts and records must share one snapshot even when
    /// the server defaults to READ COMMITTED.
    // Same reason as the SQLite impl: the caller needs a `Send` future.
    #[allow(clippy::manual_async_fn)]
    fn configure_connection(
        conn: &mut Self::Connection,
    ) -> impl std::future::Future<Output = Result<(), sqlx::Error>> + Send {
        async move {
            sqlx::query("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut *conn)
                .await?;
            Ok(())
        }
    }

    // Same reason as the SQLite impl: the refresh loop needs a `Send` future.
    #[allow(clippy::manual_async_fn)]
    fn probe(
        conn: &mut Self::Connection,
        filter: Option<&[String]>,
    ) -> impl std::future::Future<Output = Result<Probe>> + Send {
        async move { Ok(Probe::Manifest(manifest::<Self>(conn, filter).await?)) }
    }

    /// Read back the session setting [`SqlBackend::configure_connection`] makes
    /// on every pooled connection; a pool whose `after_connect` never ran — or
    /// whose statement failed — reports `0` here.
    async fn session_read_only(conn: &mut Self::Connection) -> Result<bool> {
        let enabled: i64 = sqlx::query_scalar("SELECT @@session.transaction_read_only")
            .fetch_one(&mut *conn)
            .await?;
        Ok(enabled == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "needs MySQL"]
    async fn mysql_reader_overrides_read_committed() -> Result<()> {
        let url = std::env::var("DOGGY_TEST_MYSQL_URL")?;
        let options = sqlx::MySql::connect_options(&url)?;
        let mut conn = sqlx::MySqlConnection::connect_with(&options).await?;
        sqlx::query("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED, READ WRITE")
            .execute(&mut conn)
            .await?;
        sqlx::MySql::configure_connection(&mut conn).await?;
        let isolation: String = sqlx::query_scalar("SELECT @@session.transaction_isolation")
            .fetch_one(&mut conn)
            .await?;
        assert_eq!(isolation, "REPEATABLE-READ");
        assert!(sqlx::MySql::session_read_only(&mut conn).await?);
        Ok(())
    }
}
