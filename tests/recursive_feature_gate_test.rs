#![allow(clippy::disallowed_methods)]
#![cfg(not(feature = "recursor"))]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

#[test]
fn a_recursive_plugin_without_the_feature_fails_at_startup() {
    let path = std::env::temp_dir().join(format!(
        "doggy-recursive-gate-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(
        &path,
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
name = "iterative"
kind = "recursive"
enabled = true
roots = "/usr/share/dns/root.hints"
"#,
    )
    .expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&path)
        .output()
        .expect("run the binary");
    let _ = std::fs::remove_file(&path);

    assert!(!output.status.success(), "startup must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("recursor"), "unexpected stderr: {stderr}");
}
