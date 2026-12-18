//! The recursor-enabled binary's own wiring: `kind = "recursive"` is built,
//! registered as a chain entry, and reports its dedicated pool through
//! `/readyz`. The recursion itself is not exercised here (that is the live-root
//! `#[ignore]`d case); the roots point at TEST-NET-1 so the probe stays in
//! flight for the short life of this test.
#![cfg(feature = "recursor")]
#![allow(clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

static NEXT: AtomicU32 = AtomicU32::new(0);

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct RemoveFilesOnDrop(Vec<PathBuf>);

impl Drop for RemoveFilesOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn temp_path(label: &str, extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "doggy-recursive-{label}-{}-{}.{extension}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[test]
fn a_recursive_plugin_reports_its_dedicated_pool() {
    let hints = temp_path("hints", "txt");
    std::fs::write(
        &hints,
        ".                   3600000 IN NS a.root-servers.net.\n\
         a.root-servers.net. 3600000 IN A  192.0.2.1\n",
    )
    .expect("write root hints");

    let port = doggy_dns_testutil::dns_test_port(std::net::Ipv4Addr::LOCALHOST);
    let config = temp_path("config", "toml");
    std::fs::write(
        &config,
        format!(
            r#"
[server]
listen_addr = "127.0.0.1"
port = {port}
worker_threads = 1
shutdown_timeout = 2

[middleware]
log_format = "text"

[control]
enabled = true
listen_addr = "127.0.0.1"
port = 0
endpoints = ["readyz"]

[[plugins]]
name = "iterative"
kind = "recursive"
enabled = true
roots = "{}"
worker_threads = 2
"#,
            hints.display()
        ),
    )
    .expect("write config");
    let _files = RemoveFilesOnDrop(vec![hints, config.clone()]);

    let mut child = Command::new(env!("CARGO_BIN_EXE_doggy-dns"))
        .arg(&config)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn doggy-dns");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let _guard = KillOnDrop(child);

    let (lines_tx, lines_rx) = mpsc::channel::<String>();
    for stream in [
        Box::new(stdout) as Box<dyn Read + Send>,
        Box::new(stderr) as Box<dyn Read + Send>,
    ] {
        let lines_tx = lines_tx.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while let Ok(read) = reader.read_line(&mut line) {
                if read == 0 {
                    break;
                }
                let _ = lines_tx.send(std::mem::take(&mut line));
            }
        });
    }
    drop(lines_tx);

    let mut seen = String::new();
    let mut control_port = None;
    for _ in 0..300 {
        match lines_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                seen.push_str(&line);
                if let Some(port) = control_port_from_log(&line) {
                    control_port = Some(port);
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let control_port =
        control_port.unwrap_or_else(|| panic!("control plane never listened; output:\n{seen}"));

    let (status, body) = get_readyz(control_port);
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "unexpected status: {status}"
    );
    let snapshot: serde_json::Value = serde_json::from_str(&body).expect("/readyz is JSON");
    let signal = &snapshot["signals"]["recursive[iterative]"];
    assert_eq!(signal["pool"], "dedicated", "{snapshot}");
    assert_eq!(signal["workerThreads"], 2, "{snapshot}");
    assert_eq!(
        signal["primed"], false,
        "the TEST-NET root cannot have answered: {snapshot}"
    );
}

fn control_port_from_log(line: &str) -> Option<u16> {
    if !line.contains("control plane listening") {
        return None;
    }
    let addr = line.split_once("addr=")?.1.split_whitespace().next()?;
    addr.rsplit_once(':')?.1.parse().ok()
}

fn get_readyz(port: u16) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to /readyz");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .write_all(b"GET /readyz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("send /readyz request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read /readyz response");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response:\n{response}"));
    (head.to_string(), body.to_string())
}
