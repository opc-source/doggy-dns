#![allow(clippy::disallowed_methods)]

use doggy_dns_core::config::DoggyDnsConfig;
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler};
use doggy_dns_core::server::build_server;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use std::sync::Arc;

fn handler() -> DoggyDnsHandler {
    DoggyDnsHandler::new(
        Vec::new(),
        Arc::new(AuthorityChain::new(Vec::new())),
        false,
        AnswerRotation::new(false),
    )
}

fn config(listen_addr: &str, port: u16) -> DoggyDnsConfig {
    toml::from_str(&format!(
        r#"
[server]
listen_addr = "{listen_addr}"
port = {port}
"#
    ))
    .expect("parse config")
}

#[tokio::test]
async fn build_server_binds_ipv6_wildcard_listen_addr() {
    let port = doggy_dns_testutil::dns_test_port(std::net::Ipv6Addr::UNSPECIFIED);
    build_server(&config("::", port), handler())
        .await
        .expect("IPv6 listen address should bind");
}

#[tokio::test]
async fn build_server_binds_bracketed_ipv6_listen_addr() {
    let port = doggy_dns_testutil::dns_test_port(std::net::Ipv6Addr::LOCALHOST);
    build_server(&config("[::1]", port), handler())
        .await
        .expect("bracketed IPv6 listen address should bind");
}

#[tokio::test]
async fn build_server_rejects_zero_dns_port_without_config_validation() {
    let config = config("127.0.0.1", 0);
    let Err(error) = build_server(&config, handler()).await else {
        panic!("zero DNS port should fail before binding");
    };
    assert!(error.to_string().contains("server.port"));
}
