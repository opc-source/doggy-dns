#![allow(clippy::disallowed_methods)]

use doggy_dns_control::redact::{redact_toml, sanitize_error_message};

#[test]
fn redacts_nested_secrets_and_every_observability_header_value() {
    let input = r#"
[observability.basic_auth]
username = "root@example.com"
password = "hunter2"

[observability.headers]
stream-name = "doggy-dns"
authorization = "Basic abc123"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(out.contains("root@example.com"));
    assert!(!out.contains("doggy-dns"), "got: {out}");
    assert!(
        out.contains("stream-name = \"***\""),
        "the key stays while its value is masked: got: {out}"
    );
    assert!(!out.contains("hunter2"));
    assert!(!out.contains("abc123"));
    assert!(redacted.iter().any(|k| k.ends_with(".password")));
    assert!(
        redacted
            .iter()
            .any(|k| k.ends_with("observability.headers.stream-name")),
        "got: {redacted:?}"
    );
    assert!(
        redacted
            .iter()
            .any(|k| k.ends_with("observability.headers.authorization")),
        "got: {redacted:?}"
    );
}

#[test]
fn redacts_custom_observability_header_names_and_records_their_paths() {
    let input = r#"
[observability.headers]
x-api-key = "custom-key-123"
x-auth-token = "custom-token-456"
X-Custom-Secret = "custom-secret-789"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("custom-key-123"), "got: {out}");
    assert!(!out.contains("custom-token-456"), "got: {out}");
    assert!(!out.contains("custom-secret-789"), "got: {out}");
    assert_eq!(redacted.len(), 3, "got: {redacted:?}");
    assert!(
        redacted
            .iter()
            .any(|k| k == "observability.headers.x-api-key"),
        "got: {redacted:?}"
    );
    assert!(
        redacted
            .iter()
            .any(|k| k == "observability.headers.x-auth-token"),
        "got: {redacted:?}"
    );
    assert!(
        redacted
            .iter()
            .any(|k| k == "observability.headers.X-Custom-Secret"),
        "got: {redacted:?}"
    );
}

#[test]
fn invalid_toml_returns_error_not_raw_input() {
    let err = redact_toml("not = [valid").unwrap_err();
    assert!(!format!("{err}").contains("not = [valid"));
}

#[test]
fn redacts_token_in_top_level_table() {
    let input = r#"
[mcp]
enabled = true
token = "super-secret-token"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("super-secret-token"));
    assert!(redacted.iter().any(|k| k.ends_with(".token")));
}

#[test]
fn redacts_api_key_and_passwd() {
    let input = r#"
[service]
api_key = "key-12345"
passwd = "mypass"
name = "visible"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("key-12345"));
    assert!(!out.contains("mypass"));
    assert!(out.contains("visible"));
    assert!(redacted.iter().any(|k| k.ends_with(".api_key")));
    assert!(redacted.iter().any(|k| k.ends_with(".passwd")));
}

#[test]
fn redacts_secrets_inside_arrays() {
    let input = r#"
[[endpoints]]
name = "primary"
secret = "array-secret"

[[endpoints]]
name = "secondary"
token = "array-token"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("array-secret"));
    assert!(!out.contains("array-token"));
    assert!(out.contains("primary"));
    assert!(out.contains("secondary"));
    assert!(redacted.len() >= 2);
}

#[test]
fn case_insensitive_key_matching() {
    let input = r#"
[auth]
Password = "mixed-case"
API_KEY = "upper-key"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("mixed-case"));
    assert!(!out.contains("upper-key"));
    assert!(redacted.len() >= 2);
}

#[test]
fn no_secrets_returns_empty_redacted_keys() {
    let input = r#"
[server]
listen_addr = "127.0.0.1"
port = 53
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(out.contains("127.0.0.1"));
    assert!(redacted.is_empty());
}

#[test]
fn redacts_database_url_credentials() {
    let input = r#"
[[plugins]]
name = "catalog"
kind = "sql"
database_url = "sqlite://user:secret@host/db"
zones = ["example.com."]
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("user:secret"), "got: {out}");
    assert!(!out.contains("secret"), "got: {out}");
    assert!(out.contains("example.com."), "got: {out}");
    assert!(
        redacted.iter().any(|k| k.ends_with(".database_url")),
        "got: {redacted:?}"
    );
}

#[test]
fn a_string_array_under_a_sensitive_key_is_not_redacted() {
    // Pins the pre-existing rule the shared walker inherits: redaction keys off
    // a table entry's own key, and an array item carries none, so a sensitive
    // key holding an array of strings passes through. A future change to this
    // behaviour should update this test on purpose, not by drift.
    let (out, redacted) = redact_toml("token = [\"s1\", \"s2\"]\n").unwrap();
    assert!(out.contains("s1"), "got: {out}");
    assert!(out.contains("s2"), "got: {out}");
    assert!(redacted.is_empty(), "got: {redacted:?}");
}

#[test]
fn redacts_keys_containing_sensitive_fragments() {
    let input = r#"
x-auth-token = "frag-token"
basic_auth_password = "frag-password"
client_secret = "frag-secret"
plain_setting = "keep-me"
"#;
    let (out, redacted) = redact_toml(input).unwrap();
    assert!(!out.contains("frag-token"), "got: {out}");
    assert!(!out.contains("frag-password"), "got: {out}");
    assert!(!out.contains("frag-secret"), "got: {out}");
    assert!(out.contains("keep-me"), "non-sensitive values stay: {out}");
    assert_eq!(redacted.len(), 3, "got: {redacted:?}");
}

/// A parse error from `ConfigSnapshot::capture` must not echo the offending
/// TOML source line: credentials in URLs, sensitive assignments, or arbitrary
/// header values never reach `get_config`.
#[test]
fn config_snapshot_parse_errors_are_sanitized() {
    use doggy_dns_control::ConfigSnapshot;

    let url = ConfigSnapshot::capture("endpoint = postgres://alice:hunter2@db.internal/zones\n");
    let ConfigSnapshot::Error { code, message } = url else {
        panic!("unquoted URL must be a TOML parse error");
    };
    assert_eq!(code, "config_parse_error");
    assert!(message.starts_with("failed to parse config: "), "{message}");
    assert!(!message.contains("alice"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    assert!(!message.contains("endpoint ="), "{message}");

    let assignment = ConfigSnapshot::capture("password = letmein\n");
    let ConfigSnapshot::Error { code, message } = assignment else {
        panic!("unquoted value must be a TOML parse error");
    };
    assert_eq!(code, "config_parse_error");
    assert!(message.starts_with("failed to parse config: "), "{message}");
    assert!(!message.contains("letmein"), "{message}");
    assert!(!message.contains("password ="), "{message}");

    let headers = ConfigSnapshot::capture(
        "[observability.headers]\nX-Custom = \"custom-header-secret\"\nnot valid\n",
    );
    let ConfigSnapshot::Error { code, message } = headers else {
        panic!("invalid table must be a TOML parse error");
    };
    assert_eq!(code, "config_parse_error");
    assert!(message.starts_with("failed to parse config: "), "{message}");
    assert!(!message.contains("custom-header-secret"), "{message}");
}

#[test]
fn sanitize_error_message_redacts_url_userinfo_and_sensitive_assignments() {
    let message = sanitize_error_message(
        "connect postgres://alice:hunter2@db.internal:5432/zones failed: \
         token = \"abc123\", password=letmein, authorization: Bearer header-secret, \
         upstream okay",
    );
    assert!(message.contains("db.internal:5432"), "{message}");
    assert!(message.contains("upstream okay"), "{message}");
    assert!(!message.contains("alice:"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
    assert!(!message.contains("abc123"), "{message}");
    assert!(!message.contains("letmein"), "{message}");
    assert!(!message.contains("header-secret"), "{message}");
}

#[test]
fn sanitize_error_message_redacts_sensitive_keys_wrapped_in_quotes() {
    let message = sanitize_error_message(
        r#"invalid request {"password": "secret-json", 'token': 'token-single', "x-auth-token" : "frag-secret", "keep": "visible"} done"#,
    );
    assert!(message.contains(r#""password": "***""#), "{message}");
    assert!(message.contains(r#"'token': '***'"#), "{message}");
    assert!(
        message.contains(r#""x-auth-token" : "***""#),
        "whitespace before the separator is preserved: {message}"
    );
    assert!(message.contains(r#""keep": "visible""#), "{message}");
    assert!(message.contains("done"), "{message}");
    assert!(!message.contains("secret-json"), "{message}");
    assert!(!message.contains("token-single"), "{message}");
    assert!(!message.contains("frag-secret"), "{message}");
}

#[test]
fn sanitize_error_message_preserves_escapes_in_quoted_sensitive_values() {
    let message = sanitize_error_message(
        r#"bad {"password": "ab\"cd", 'secret': 'x\'y', "note": "keep\"me"} tail"#,
    );
    assert!(message.contains(r#""password": "***""#), "{message}");
    assert!(message.contains(r#"'secret': '***'"#), "{message}");
    assert!(message.contains(r#""note": "keep\"me""#), "{message}");
    assert!(message.contains("tail"), "{message}");
    assert!(!message.contains(r#"ab\"cd"#), "{message}");
    assert!(!message.contains(r#"x\'y"#), "{message}");
}

#[test]
fn sanitize_error_message_keeps_unquoted_sensitive_assignments_redacted() {
    let message = sanitize_error_message(
        "password=plain-secret, token: 'quoted-value', authorization: bearer-value, ok=yes",
    );
    assert!(message.contains("ok=yes"), "{message}");
    assert!(!message.contains("plain-secret"), "{message}");
    assert!(!message.contains("quoted-value"), "{message}");
    assert!(!message.contains("bearer-value"), "{message}");
}

#[test]
fn sanitize_error_message_redacts_triple_quoted_sensitive_values() {
    let message = sanitize_error_message(
        r##"bad password = """secret-1""" token = '''secret-2''' note = """keep me""" tail"##,
    );
    assert!(message.contains(r##"password = """***""""##), "{message}");
    assert!(message.contains("token = '''***'''"), "{message}");
    assert!(message.contains(r##"note = """keep me""""##), "{message}");
    assert!(message.contains("tail"), "{message}");
    assert!(!message.contains("secret-1"), "{message}");
    assert!(!message.contains("secret-2"), "{message}");

    let escaped = sanitize_error_message(r##"password = """abc\qdef""" ok"##);
    assert!(!escaped.contains("abc"), "{escaped}");
    assert!(!escaped.contains("def"), "{escaped}");
    assert!(escaped.contains("ok"), "{escaped}");
}

#[test]
fn sanitize_error_message_handles_escaped_quotes_in_sensitive_values() {
    let message = sanitize_error_message(
        r#"failed to parse: password = "ab\"cd" overrides = ok; secret = 'x\'y' tail"#,
    );
    assert!(message.contains("overrides = ok"), "{message}");
    assert!(message.contains("tail"), "{message}");
    assert!(!message.contains(r#"ab\"cd"#), "{message}");
    assert!(!message.contains("cd\""), "{message}");
    assert!(!message.contains(r#"x\'y"#), "{message}");
}
