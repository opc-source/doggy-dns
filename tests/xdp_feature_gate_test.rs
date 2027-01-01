#![cfg(not(feature = "xdp"))]
#![allow(clippy::disallowed_methods)]

use std::process::Command;

#[test]
fn xdp_enabled_without_the_feature_warns_and_keeps_serving_userspace() {
    // Hold a TCP port so the server fails its bind after XDP initialization,
    // which gives a deterministic exit and complete startup output.
    let held = std::net::TcpListener::bind("127.0.0.1:0").expect("hold a tcp port");
    let port = held.local_addr().expect("held address").port();
    let path = std::env::temp_dir().join(format!(
        "doggy-xdp-gate-{}-{}.toml",
        std::process::id(),
        port
    ));
    std::fs::write(
        &path,
        format!(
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
        ),
    )
    .expect("write config");

    let output = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&path)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .output()
        .expect("run the binary");
    let _ = std::fs::remove_file(&path);

    assert!(
        !output.status.success(),
        "the held port must make startup fail"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("`xdp` cargo feature"),
        "expected the missing-feature warning; output:\n{combined}"
    );
}
