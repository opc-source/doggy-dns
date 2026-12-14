//! Live-root end-to-end check for the built-in recursive resolver.
//!
//! Recursion leaves the host: it needs egress to the root servers on UDP/TCP
//! 53 and a root hints file, so the case is `#[ignore]`d and built only with
//! the `recursor` feature. Point `DOGGY_ROOT_HINTS` at IANA's `named.root`
//! (the `dns-root-data` package installs `/usr/share/dns/root.hints`).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursiveAuthority, RecursiveConfig,
};
use hickory_proto::rr::{Name, RecordType};
use hickory_server::zone_handler::{AuthLookup, LookupControlFlow, LookupOptions, ZoneHandler};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

#[tokio::test]
#[ignore = "needs egress to the root servers"]
async fn resolves_a_public_name_from_the_roots() {
    let roots_path = std::env::var("DOGGY_ROOT_HINTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/share/dns/root.hints"));
    let authority = RecursiveAuthority::new(
        RecursiveConfig {
            label: String::from("recursive[0]"),
            roots_path,
            cache_size: 4096,
            min_ttl: Duration::from_secs(10),
            max_ttl: Duration::from_secs(300),
            case_randomization: true,
            max_inflight: 16,
        },
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
    )
    .expect("recursor builds from root hints");

    let outcome = authority
        .lookup(
            &Name::from_str("example.com.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Ok(AuthLookup::Response(message))) => {
            assert!(!message.answers.is_empty());
        }
        _ => panic!("expected a positive recursive answer"),
    }
}
