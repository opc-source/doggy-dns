#![cfg(not(feature = "nacos"))]
#![allow(clippy::disallowed_methods)]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

fn run_with_config(contents: &str) -> (bool, String) {
    let path = std::env::temp_dir().join(format!(
        "doggy-nacos-gate-{}-{}.toml",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, contents).expect("write config");
    let output = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&path)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .output()
        .expect("run the binary");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), stderr)
}

#[test]
fn a_nacos_plugin_without_the_feature_fails_at_startup() {
    let (success, stderr) = run_with_config(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[[plugins]]
name = "services"
kind = "nacos"
enabled = true
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
zones = ["nacos.local."]
"#,
    );
    assert!(!success, "startup must fail");
    assert!(
        stderr.contains("built without the `nacos` feature"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn a_nacos_config_source_without_the_feature_fails_at_startup() {
    let cache_dir =
        std::env::temp_dir().join(format!("doggy-nacos-config-gate-{}", std::process::id()));
    let (success, stderr) = run_with_config(&format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = 15353

[config]
source = "nacos"

[config.nacos]
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DNS"
data_id = "runtime"
cache_dir = "{}"
"#,
        cache_dir.display()
    ));
    assert!(!success, "startup must fail");
    assert!(
        stderr.contains(
            "Nacos configuration source requires a binary built with the `nacos` cargo feature"
        ),
        "unexpected stderr: {stderr}"
    );
}
