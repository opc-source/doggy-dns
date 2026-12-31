use super::*;

#[test]
fn dns_and_management_runtime_start_and_stop() {
    let (config_path, _config_guard) = write_config("runtime-smoke", dns_port());

    let (mut guard, lines_rx, readers) = start_binary(&config_path);

    let mut seen = String::new();
    let mut control_port = None;
    for _ in 0..300 {
        match lines_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if let Some(port) = control_port_from_log(&line) {
                    control_port = Some(port);
                    seen.push_str(&line);
                    break;
                }
                seen.push_str(&line);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let control_port =
        control_port.unwrap_or_else(|| panic!("missing UDP or control listener; output:\n{seen}"));

    let response = get_healthz(control_port);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected /healthz response:\n{response}"
    );

    #[cfg(target_os = "linux")]
    {
        let names = thread_names(guard.0.id()).expect("read /proc thread names");
        assert!(
            names.iter().any(|name| name.starts_with("doggy-dns-worke")),
            "no dns worker thread; threads: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("doggy-dns-runti")),
            "the old single-runtime name is still present; threads: {names:?}"
        );
    }

    let kill = Command::new("kill")
        .arg("-TERM")
        .arg(guard.0.id().to_string())
        .status()
        .expect("run kill");
    assert!(kill.success(), "failed to send SIGTERM: {kill}");

    let status = match wait_for_exit(&mut guard.0) {
        Some(status) => status,
        None => panic!("doggy-dns did not exit after SIGTERM; output:\n{seen}"),
    };
    let output = collect_output(readers, &lines_rx);
    assert!(
        status.success(),
        "doggy-dns exited with {status}:\n{output}"
    );
    assert!(
        output.contains("doggy-dns shut down gracefully"),
        "expected a graceful drain after SIGTERM; output:\n{output}"
    );
    assert!(
        !output.contains("forcing exit"),
        "the drain was forced instead of graceful; output:\n{output}"
    );
}

#[test]
fn bind_failure_exits_non_zero() {
    // A plain listener without SO_REUSEPORT blocks the server's TCP bind on
    // every platform (on Linux all sockets on the port must set the option).
    let held = std::net::TcpListener::bind("127.0.0.1:0").expect("hold a tcp port");
    let port = held.local_addr().expect("held address").port();

    let (config_path, _config_guard) = write_config("bind-failure", port);

    let (mut guard, lines_rx, readers) = start_binary(&config_path);

    let status = match wait_for_exit(&mut guard.0) {
        Some(status) => status,
        None => panic!("doggy-dns did not exit after a bind failure"),
    };
    let output = collect_output(readers, &lines_rx);
    assert!(
        !status.success(),
        "expected a non-zero exit after a bind failure:\n{output}"
    );
    assert!(
        output.contains("failed to start the dns server"),
        "expected the startup error in the output:\n{output}"
    );
}

#[test]
fn encrypted_listeners_start_with_default_binary_features() {
    let (conf, _conf) = write_config_text(
        "openssl",
        "[req]\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\n[ext]\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    );
    let cert = RemoveFileOnDrop(temp_config_path("cert"));
    let key = RemoveFileOnDrop(temp_config_path("key"));
    assert!(
        Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-keyout"
            ])
            .arg(&key.0)
            .arg("-config")
            .arg(conf)
            .arg("-out")
            .arg(&cert.0)
            .output()
            .expect("openssl req")
            .status
            .success()
    );
    for section in ["tls", "https"] {
        let port = dns_port();
        let mut contents = config(port);
        let encrypted = std::iter::repeat_with(dns_port)
            .find(|p| *p != port)
            .unwrap();
        contents.push_str(&format!(
            r#"
[server.{section}]
enabled = true
port = {encrypted}
cert_path = "{}"
key_path = "{}"
"#,
            cert.0.display(),
            key.0.display()
        ));
        let (path, _cfg) = write_config_text(section, &contents);
        let (_child, lines, _readers) = start_binary(&path);
        await_ports(&lines);
        let out = Command::new("openssl")
            .args([
                "s_client",
                "-connect",
                &format!("127.0.0.1:{encrypted}"),
                "-alpn",
                if section == "https" { "h2" } else { "dot" },
                "-CAfile",
            ])
            .arg(&cert.0)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Verify return code: 0"),
            "{out:?}"
        );
    }
}
