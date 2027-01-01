#![cfg(not(feature = "otlp"))]
#![allow(clippy::disallowed_methods)]

use std::process::Command;

#[test]
fn observability_enabled_without_the_otlp_feature_fails_at_startup() {
    let path = std::env::temp_dir().join(format!("doggy-otlp-gate-{}.toml", std::process::id()));
    std::fs::write(
        &path,
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[observability]
enabled = true
endpoint = "http://127.0.0.1:4318"

[[plugins]]
name = "system"
kind = "native"
enabled = true
"#,
    )
    .expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&path)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .output()
        .expect("run the binary");
    let _ = std::fs::remove_file(&path);

    assert!(!output.status.success(), "startup must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "observability.enabled requires a binary built with the `otlp` cargo feature"
        ),
        "unexpected stderr: {stderr}"
    );
}
