//! Zone-name rules shared by config validation and runtime wiring.
//!
//! A zone name is configured as an absolute FQDN with a trailing dot, and is
//! canonicalized to lowercase. Validation and the authority builders must use
//! this one function so the two spellings cannot drift.

use anyhow::ensure;

/// Validate a configured zone name and return its canonical form.
///
/// The returned string is a lowercase FQDN ending in `.`; the root zone is
/// returned as `.`. Owner-only restrictions (for example rejecting the root)
/// are applied by the caller.
pub fn normalize_zone_name(input: &str) -> anyhow::Result<String> {
    ensure!(!input.is_empty(), "zone name must not be empty");
    ensure!(
        input == input.trim(),
        "zone name must not contain surrounding whitespace"
    );
    ensure!(
        input.ends_with('.'),
        "zone name must end with '.', for example 'example.com.'"
    );
    if input == "." {
        return Ok(".".to_string());
    }

    let body = &input[..input.len() - 1];
    ensure!(
        body.len() <= 253,
        "zone name must be at most 253 bytes without the trailing dot"
    );
    for label in body.split('.') {
        ensure!(!label.is_empty(), "zone name must not contain empty labels");
        ensure!(
            label.len() <= 63,
            "zone name label '{label}' must be at most 63 bytes"
        );
        ensure!(
            label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "zone name label '{label}' may only contain letters, digits and '-'"
        );
        ensure!(
            !label.starts_with('-') && !label.ends_with('-'),
            "zone name label '{label}' must not start or end with '-'"
        );
    }

    Ok(input.to_ascii_lowercase())
}
