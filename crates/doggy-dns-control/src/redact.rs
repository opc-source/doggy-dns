use thiserror::Error;

#[derive(Debug, Error)]
pub enum RedactError {
    #[error("failed to parse TOML configuration")]
    ParseError(#[from] toml::de::Error),
    #[error("failed to serialise redacted configuration")]
    SerializeError(#[from] toml::ser::Error),
}

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
    "api_key",
    "apikey",
    // A SQL DSN can carry a user and password (`sqlite://user:secret@host/db`,
    // and every server-backed URL likewise), so the whole value is masked.
    "database_url",
];

/// Substrings that mark a key as sensitive wherever they appear, so
/// operator-chosen or nested spellings such as `x-auth-token` or
/// `basic_auth_password` are masked without maintaining an exhaustive list.
const SENSITIVE_FRAGMENTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
    "api_key",
    "apikey",
    "database_url",
];

fn is_sensitive(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|s| lower == *s)
        || SENSITIVE_FRAGMENTS
            .iter()
            .any(|fragment| lower.contains(fragment))
}

/// `[observability].headers` carries arbitrary operator-chosen header names
/// (`x-api-key`, `x-auth-token`, ...), so the key-name list cannot cover them:
/// every value under that table is masked.
const OBSERVABILITY_HEADERS_PREFIX: &str = "observability.headers.";

/// Parse TOML, replace sensitive values with `"***"`, and return the
/// serialised result together with the list of redacted key paths.
pub fn redact_toml(input: &str) -> Result<(String, Vec<String>), RedactError> {
    let mut doc: toml::Value = toml::from_str(input)?;
    let mut redacted = Vec::new();
    doggy_dns_basic::walk::walk_strings(&mut doc, "", &mut |path, key, text| {
        if key.is_some_and(is_sensitive) || path.starts_with(OBSERVABILITY_HEADERS_PREFIX) {
            *text = "***".to_string();
            redacted.push(path.to_string());
        }
        Ok(())
    })
    .expect("the redaction visitor never fails");
    let output = toml::to_string_pretty(&doc)?;
    Ok((output, redacted))
}
