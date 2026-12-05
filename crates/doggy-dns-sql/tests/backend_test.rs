#![allow(clippy::disallowed_methods)]

use doggy_dns_sql::Backend;

#[test]
fn a_bare_path_and_a_sqlite_url_are_sqlite() {
    assert_eq!(
        Backend::from_url("zones.db").expect("path"),
        Backend::Sqlite
    );
    assert_eq!(
        Backend::from_url("sqlite:///tmp/zones.db").expect("url"),
        Backend::Sqlite
    );
}

#[test]
fn postgres_schemes_select_the_postgres_backend() {
    assert_eq!(
        Backend::from_url("postgres://user:pw@host:5432/db").expect("postgres"),
        Backend::Postgres
    );
    assert_eq!(
        Backend::from_url("postgresql://host/db").expect("postgresql"),
        Backend::Postgres
    );
}

#[test]
fn mysql_scheme_selects_the_mysql_backend() {
    assert_eq!(
        Backend::from_url("mysql://user:pw@host:3306/db").expect("mysql"),
        Backend::MySql
    );
}

#[test]
fn an_unknown_scheme_is_rejected() {
    let error = Backend::from_url("mongodb://host/db").expect_err("unknown scheme");
    assert!(
        error.to_string().contains("sqlite:"),
        "the message names the accepted forms: {error}"
    );
}

/// Without `//`, sqlx reads the whole string as a SQLite filename; a remote
/// DSN missing its slashes must fail here instead of opening a missing file.
#[test]
fn a_remote_scheme_without_slashes_is_rejected() {
    for bad in ["postgres:db", "postgresql:/host/db", "mysql:db"] {
        assert!(Backend::from_url(bad).is_err(), "{bad} must be rejected");
    }
}
