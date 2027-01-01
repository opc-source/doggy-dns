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
            // sqlx maps `allow` to plaintext rather than trying TLS after a
            // refused plaintext connection, so accepting it would silently drop
            // the fallback an operator selected.
            validate_sql_remote(
                label,
                rest,
                &["disable", "prefer", "require", "verify-ca", "verify-full"],
                &[
                    "sslrootcert",
                    "ssl-root-cert",
                    "ssl-ca",
                    "sslcert",
                    "ssl-cert",
                    "sslkey",
                    "ssl-key",
                ],
            )?;
        }
        crate::SqlBackendKind::MySql => {
            let rest = url.strip_prefix("mysql://").unwrap_or_default();
            anyhow::ensure!(
                !rest.trim().is_empty(),
                "{label}.database_url has no connection string after the mysql scheme"
            );
            validate_sql_remote(
                label,
                rest,
                &[
                    "disabled",
                    "preferred",
                    "required",
                    "verify_ca",
                    "verify_identity",
                ],
                &[
                    "sslca", "ssl-ca", "sslcert", "ssl-cert", "sslkey", "ssl-key",
                ],
            )?;
        }
    }
    Ok(())
}

/// Validate the part of a PostgreSQL or MySQL `database_url` after its scheme.
///
/// TLS is negotiated by sqlx's rustls backend, so the mode must use the
/// spelling that backend accepts and any certificate/root parameter must be
/// one it understands. A typo in an SSL parameter would otherwise be ignored
/// and the connection could fall back to cleartext while the operator believes
/// TLS is active; a DSN with no database path leaves every configured zone
/// unloaded while startup and `/readyz` still look healthy.
fn validate_sql_remote(
    label: &str,
    rest: &str,
    modes: &[&str],
    cert_keys: &[&str],
) -> anyhow::Result<()> {
    // Only the query string carries parameters: `key=value` pairs after the
    // first `?` and before any `#` fragment, separated by `&` — the same split
    // `url::query_pairs` gives sqlx. Strip the fragment first so a `?` inside
    // it cannot masquerade as the query delimiter. Keys and values are
    // percent-decoded first, because an encoded `ssl` key would otherwise slip
    // past.
    let before_fragment = rest.split('#').next().unwrap_or_default();
    let query = before_fragment
        .split_once('?')
        .map_or("", |(_, query)| query);
    let mut seen_slots = Vec::new();
    for parameter in query.split('&') {
        // A parameter without `=` is a key with an empty value, as
        // `url::query_pairs` reports it, and sqlx would still set it.
        let (raw_key, raw_value) = parameter.split_once('=').unwrap_or((parameter, ""));
        if !percent_decode(raw_key)
            .to_ascii_lowercase()
            .starts_with("ssl")
        {
            continue;
        }
        let key = percent_decode_strict(raw_key).ok_or_else(|| {
            anyhow::anyhow!(
                "{label}.database_url has a TLS parameter with malformed percent-encoding: \
                 {raw_key}"
            )
        })?;
        // sqlx matches query keys case-sensitively against lowercase names and
        // logs-and-ignores anything else, so an uppercase SSL key would fall
        // back to the backend's default TLS mode instead of applying.
        anyhow::ensure!(
            key == key.to_ascii_lowercase(),
            "{label}.database_url has unsupported TLS parameter {key}; sqlx parameter names are \
             lowercase"
        );
        let value = percent_decode_strict(raw_value).ok_or_else(|| {
            anyhow::anyhow!(
                "{label}.database_url TLS parameter {key} has malformed percent-encoding"
            )
        })?;
        let slot = match key.as_str() {
            "sslmode" | "ssl-mode" => "TLS mode",
            "sslrootcert" | "ssl-root-cert" | "ssl-ca" | "sslca" => "TLS root certificate",
            "sslcert" | "ssl-cert" => "TLS client certificate",
            "sslkey" | "ssl-key" => "TLS client key",
            _ => anyhow::bail!(
                "{label}.database_url has unsupported TLS parameter {key}; allowed: sslmode, \
                 ssl-mode, {}",
                cert_keys.join(", ")
            ),
        };
        anyhow::ensure!(
            !seen_slots.contains(&slot),
            "{label}.database_url has duplicate {slot} parameter"
        );
        seen_slots.push(slot);
        if slot == "TLS mode" {
            anyhow::ensure!(
                !value.trim().is_empty(),
                "{label}.database_url TLS mode {key} must not be empty"
            );
            let lower = value.to_ascii_lowercase();
            anyhow::ensure!(
                modes.contains(&lower.as_str()),
                "{label}.database_url has unsupported TLS mode {key}={value}; allowed: {}",
                modes.join(", ")
            );
        } else {
            anyhow::ensure!(
                cert_keys.contains(&key.as_str()),
                "{label}.database_url has unsupported TLS parameter {key}; allowed: sslmode, \
                 ssl-mode, {}",
                cert_keys.join(", ")
            );
            anyhow::ensure!(
                !value.trim().is_empty(),
                "{label}.database_url TLS parameter {key} must not be empty"
            );
        }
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
    let (decoded, _) = decode_percent(component);
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Percent-decode a TLS parameter component, refusing malformed escapes and
/// invalid UTF-8 instead of passing a path sqlx would read literally.
fn percent_decode_strict(component: &str) -> Option<String> {
    let (decoded, malformed) = decode_percent(component);
    if malformed {
        return None;
    }
    String::from_utf8(decoded).ok()
}

fn decode_percent(component: &str) -> (Vec<u8>, bool) {
    let bytes = component.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut malformed = false;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if let Some(byte) = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| hex_value(pair[0]).zip(hex_value(pair[1])))
                .map(|(high, low)| (high << 4) | low)
            {
                decoded.push(byte);
                index += 3;
                continue;
            }
            malformed = true;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    (decoded, malformed)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
