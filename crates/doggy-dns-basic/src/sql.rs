//! Shared classification of SQL zone DSNs.
//!
//! Configuration validation and the SQL plugin must agree on which schemes it
//! can open: sqlx treats any string as a SQLite filename, so a DSN for an
//! unknown scheme would silently open a missing file instead of failing.

/// The SQL backend a DSN selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlBackendKind {
    Sqlite,
    Postgres,
    MySql,
}

/// Classify a `database_url` by its scheme. A bare path or `sqlite:` URL is
/// SQLite; `postgres://`/`postgresql://` and `mysql://` select the remote
/// backends; a scheme-like prefix without `//` is rejected instead of being
/// mistaken for a file name.
pub fn classify_sql_url(url: &str) -> Result<SqlBackendKind, String> {
    if url.starts_with("sqlite:") {
        return Ok(SqlBackendKind::Sqlite);
    }
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        return Ok(SqlBackendKind::Postgres);
    }
    if url.starts_with("mysql://") {
        return Ok(SqlBackendKind::MySql);
    }
    if !url.contains("://")
        && !url.starts_with("postgres:")
        && !url.starts_with("postgresql:")
        && !url.starts_with("mysql:")
    {
        return Ok(SqlBackendKind::Sqlite);
    }
    Err("must be a sqlite: URL, a file path, a postgres:// URL or a mysql:// URL".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_each_supported_scheme_and_rejects_lookalikes() {
        assert_eq!(
            classify_sql_url("sqlite:///tmp/z.db"),
            Ok(SqlBackendKind::Sqlite)
        );
        assert_eq!(
            classify_sql_url("sqlite::memory:"),
            Ok(SqlBackendKind::Sqlite)
        );
        assert_eq!(
            classify_sql_url("/tmp/zones.db"),
            Ok(SqlBackendKind::Sqlite)
        );
        assert_eq!(
            classify_sql_url("postgres://doggy:doggy@127.0.0.1/doggy"),
            Ok(SqlBackendKind::Postgres)
        );
        assert_eq!(
            classify_sql_url("postgresql://host/db"),
            Ok(SqlBackendKind::Postgres)
        );
        assert_eq!(
            classify_sql_url("mysql://host/db"),
            Ok(SqlBackendKind::MySql)
        );
        for bad in [
            "postgres:db",
            "postgresql:db",
            "mysql:db",
            "redis://host/db",
        ] {
            assert!(classify_sql_url(bad).is_err(), "{bad}");
        }
    }
}
