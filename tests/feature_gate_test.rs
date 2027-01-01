#![allow(clippy::disallowed_methods, dead_code)]

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Run {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run_config(contents: &str) -> Run {
    let path = std::env::temp_dir().join(format!(
        "doggy-feature-gate-{}-{}.toml",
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
    Run {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[cfg(not(feature = "nacos"))]
#[test]
fn a_nacos_plugin_without_the_feature_fails_at_startup() {
    let run = run_config(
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
    assert!(!run.success, "startup must fail");
    assert!(
        run.stderr.contains("built without the `nacos` feature"),
        "unexpected stderr: {}",
        run.stderr
    );
}

#[cfg(not(feature = "nacos"))]
#[test]
fn a_nacos_config_source_without_the_feature_fails_at_startup() {
    let cache_dir =
        std::env::temp_dir().join(format!("doggy-nacos-config-gate-{}", std::process::id()));
    let run = run_config(&format!(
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
    assert!(!run.success, "startup must fail");
    assert!(
        run.stderr.contains(
            "Nacos configuration source requires a binary built with the `nacos` cargo feature"
        ),
        "unexpected stderr: {}",
        run.stderr
    );
}

#[cfg(not(feature = "otlp"))]
#[test]
fn observability_enabled_without_the_otlp_feature_fails_at_startup() {
    let run = run_config(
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
    );
    assert!(!run.success, "startup must fail");
    assert!(
        run.stderr.contains(
            "observability.enabled requires a binary built with the `otlp` cargo feature"
        ),
        "unexpected stderr: {}",
        run.stderr
    );
}

#[cfg(not(feature = "xdp"))]
#[test]
fn xdp_enabled_without_the_feature_warns_and_keeps_serving_userspace() {
    // Hold a TCP port so the server fails its bind after XDP initialization,
    // which gives a deterministic exit and complete startup output.
    let held = std::net::TcpListener::bind("127.0.0.1:0").expect("hold a tcp port");
    let port = held.local_addr().expect("held address").port();
    let run = run_config(&format!(
        r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1

[xdp]
enabled = true

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["127.0.0.1:9"]
"#
    ));
    assert!(!run.success, "the held port must make startup fail");
    let combined = format!("{}\n{}", run.stdout, run.stderr);
    assert!(
        combined.contains("`xdp` cargo feature"),
        "expected the missing-feature warning; output:\n{combined}"
    );
}
