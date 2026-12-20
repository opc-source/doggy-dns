//! Validation of the SQL plugin's `database_url`.

/// Validate an enabled SQL plugin's `database_url` before the plugin opens it.
pub(super) fn validate_database_url(label: &str, url: &str) -> anyhow::Result<()> {
    // sqlx treats any string as a SQLite filename, so another scheme's DSN
    // would silently become a missing file and leave every zone unloaded.
    // Classification is shared with the SQL plugin so both agree on what it
    // can open.
    let kind = crate::classify_sql_url(url)
        .map_err(|reason| anyhow::anyhow!("{label}.database_url {reason}"))?;
    match kind {
        crate::SqlBackendKind::Sqlite => {
            let rest = url
                .strip_prefix("sqlite://")
                .or_else(|| url.strip_prefix("sqlite:"))
                .unwrap_or(url);
            // sqlx takes the part before the query/fragment as the database
            // filename, so a query-only DSN like `sqlite://?mode=ro` names no
            // file at all and would leave every zone unloaded. `:memory:` is
            // the supported in-memory spelling (`sqlite::memory:`).
            let path = rest.split(['?', '#']).next().unwrap_or_default();
            anyhow::ensure!(
                !path.trim().is_empty(),
                "{label}.database_url has no database path after the sqlite: scheme"
            );
        }
        crate::SqlBackendKind::Postgres => {
            let rest = url
                .strip_prefix("postgres://")
                .or_else(|| url.strip_prefix("postgresql://"))
                .unwrap_or_default();
            anyhow::ensure!(
                !rest.trim().is_empty(),
                "{label}.database_url has no connection string after the postgres scheme"
            );
            validate_sql_remote(label, rest, "disable")?;
        }
        crate::SqlBackendKind::MySql => {
            let rest = url.strip_prefix("mysql://").unwrap_or_default();
            anyhow::ensure!(
                !rest.trim().is_empty(),
                "{label}.database_url has no connection string after the mysql scheme"
            );
            validate_sql_remote(label, rest, "disabled")?;
        }
    }
    Ok(())
}

/// Validate the part of a PostgreSQL or MySQL `database_url` after its scheme.
///
/// Two failures are silent at runtime, so both are rejected here instead:
/// this build compiles no TLS backend and forces TLS off, so a DSN that asks
/// for it — a `ssl-mode`/`sslmode` other than the backend's off spelling, or
/// any certificate, root or key parameter — would connect in cleartext while
/// the operator believes otherwise; and a DSN with no database path leaves
/// every configured zone unloaded while startup and `/readyz` still look
/// healthy. `disabled` is the spelling each backend accepts for "off".
fn validate_sql_remote(label: &str, rest: &str, disabled: &str) -> anyhow::Result<()> {
    // Only the query string carries parameters: `key=value` pairs after the
    // first `?` and before any `#` fragment, separated by `&` — the same split
    // `url::query_pairs` gives sqlx. Keys and values are percent-decoded first,
    // because an encoded `ssl` key would otherwise slip past. sqlx accepts more
    // than the mode: `sslrootcert`/`ssl-ca`/`sslca`, `sslcert`/`ssl-cert` and
    // `sslkey`/`ssl-key` also ask for TLS, and the forced `ssl_mode(Disable)`
    // drops them just as silently as it drops the mode.
    let query = rest.split_once('?').map_or("", |(_, query)| query);
    let query = query.split('#').next().unwrap_or_default();
    for parameter in query.split('&') {
        // A parameter without `=` is a key with an empty value, as
        // `url::query_pairs` reports it, and sqlx would still set it.
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let key = percent_decode(key).to_ascii_lowercase();
        if !key.starts_with("ssl") {
            continue;
        }
        let value = percent_decode(value).to_ascii_lowercase();
        anyhow::ensure!(
            matches!(key.as_str(), "sslmode" | "ssl-mode") && value == disabled,
            "{label}.database_url requests TLS ({key}={value}), but this build has no TLS \
             backend and would silently connect in cleartext; remove the parameter or set \
             it to {disabled}"
        );
    }
    // Everything before the query string is `<userinfo@host[:port]>/<database>`;
    // require the separator and a non-empty database after it.
    let authority_and_path = rest.split(['?', '#']).next().unwrap_or_default();
    let database = authority_and_path
        .rsplit_once('/')
        .map(|(_, database)| database)
        .unwrap_or_default();
    anyhow::ensure!(
        !database.trim().is_empty(),
        "{label}.database_url names no database; PostgreSQL and MySQL need a path segment after \
         the host, or every configured zone stays unloaded"
    );
    Ok(())
}

/// Percent-decode one query-string component, leaving a malformed escape as
/// literal text — the same choice `url::query_pairs`, which sqlx parses the DSN
/// with, makes. The result is lossy for the same reason: a component must never
/// be dropped here, because skipping one would let a TLS parameter reach sqlx
/// unchecked.
fn percent_decode(component: &str) -> String {
    let bytes = component.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = component.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
