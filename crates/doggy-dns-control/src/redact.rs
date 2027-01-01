use thiserror::Error;

#[derive(Debug, Error)]
pub enum RedactError {
    #[error("failed to parse TOML configuration")]
    ParseError(#[from] toml::de::Error),
    #[error("failed to serialise redacted configuration")]
    SerializeError(#[from] toml::ser::Error),
}

/// Substrings that mark a key or error-message word as sensitive wherever they
/// appear, so operator-chosen or nested spellings such as `x-auth-token` or
/// `basic_auth_password` are masked without maintaining an exhaustive list.
const SENSITIVE_FRAGMENTS: &[&str] = &[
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

fn is_sensitive(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    SENSITIVE_FRAGMENTS
        .iter()
        .any(|fragment| lower.contains(fragment))
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Redact credentials from an error message before exposing it to logs or
/// control-plane state. Replaces `user:password@` in any `scheme://` authority
/// and masks values assigned to sensitive keys with `***`.
pub fn sanitize_error_message(message: &str) -> String {
    redact_assignments(&redact_url_userinfo(message))
}

fn redact_url_userinfo(message: &str) -> String {
    let mut output = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(scheme_end) = rest.find("://") {
        let split = scheme_end + 3;
        output.push_str(&rest[..split]);
        let after = &rest[split..];
        let authority_end = after
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '/' | '?' | '#' | '"' | '\'' | ')' | ',' | ';')
            })
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let Some(at) = authority.rfind('@') {
            output.push_str("***");
            output.push_str(&authority[at..]);
        } else {
            output.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    output.push_str(rest);
    output
}

/// Mask values after `key=`, `key:` or `key = "..."` for sensitive words.
fn redact_assignments(message: &str) -> String {
    let bytes = message.as_bytes();
    let mut output = String::with_capacity(message.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && is_word_byte(bytes[i]) {
            i += 1;
        }
        if i > start {
            let word = &message[start..i];
            output.push_str(word);
            if is_sensitive(word) {
                let mut j = i;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                    output.push_str(&message[i..=j]);
                    j += 1;
                    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                        let quote = bytes[j];
                        output.push(quote as char);
                        j += 1;
                        while j < bytes.len() {
                            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                j += 2;
                                continue;
                            }
                            if bytes[j] == quote {
                                break;
                            }
                            j += 1;
                        }
                        output.push_str("***");
                        if j < bytes.len() {
                            output.push(quote as char);
                            j += 1;
                        }
                    } else {
                        while j < bytes.len()
                            && !matches!(bytes[j], b',' | b';' | b'\n' | b'\r' | b')' | b'}')
                        {
                            j += 1;
                        }
                        output.push_str("***");
                    }
                    i = j;
                    continue;
                }
            }
            continue;
        }
        let ch = message[i..].chars().next().expect("i is in bounds");
        output.push(ch);
        i += ch.len_utf8();
    }
    output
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
