#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::builtin::recursive::roots::parse_roots;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

fn write_roots(contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "doggy-roots-{}-{}.hints",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, contents).expect("write roots fixture");
    path
}

fn sample() -> &'static str {
    r#".                        3600000  NS    A.ROOT-SERVERS.NET.
A.ROOT-SERVERS.NET.      3600000  A     198.41.0.4
A.ROOT-SERVERS.NET.      3600000  AAAA  2001:503:ba3e::2:30
"#
}

#[test]
fn parses_v4_and_v6_root_addresses() {
    let path = write_roots(sample());
    let roots = parse_roots(&path).expect("valid roots");
    let _ = std::fs::remove_file(&path);
    assert_eq!(roots.len(), 2, "{roots:?}");
    assert!(roots.iter().any(|ip| ip.is_ipv4()));
    assert!(roots.iter().any(|ip| ip.is_ipv6()));
}

#[test]
fn rejects_a_roots_file_without_addresses() {
    let path = write_roots(". 3600000 NS A.ROOT-SERVERS.NET.\n");
    let error = parse_roots(&path).expect_err("empty address set must fail");
    let _ = std::fs::remove_file(&path);
    assert!(error.to_string().contains("no A/AAAA"), "{error}");
}

#[test]
fn rejects_a_missing_roots_file() {
    let error =
        parse_roots(std::path::Path::new("/nonexistent/root.hints")).expect_err("missing file");
    assert!(error.to_string().contains("root.hints"), "{error}");
}

#[test]
fn recursor_options_pin_the_documented_values() {
    use doggy_dns_plugin::builtin::recursive::{RECURSIVE_LOOKUP_DEADLINE, recursor_options};
    use hickory_proto::rr::RecordType;
    use hickory_resolver::config::OpportunisticEncryption;
    use hickory_resolver::recursor::RecursorOptions;
    use std::time::Duration;

    let options = recursor_options(
        131_072,
        Duration::from_secs(10),
        Duration::from_secs(300),
        true,
    );
    assert_eq!(options.response_cache_size, 131_072);
    assert!(options.case_randomization);
    assert_eq!(
        *options
            .cache_policy
            .negative_response_ttl_bounds(RecordType::A)
            .end(),
        Duration::from_secs(300)
    );
    assert_eq!(
        *options
            .cache_policy
            .positive_response_ttl_bounds(RecordType::A)
            .start(),
        Duration::from_secs(10)
    );
    assert_eq!(
        *options
            .cache_policy
            .positive_response_ttl_bounds(RecordType::A)
            .end(),
        Duration::from_secs(300)
    );
    assert_eq!(
        *options
            .cache_policy
            .negative_response_ttl_bounds(RecordType::A)
            .start(),
        Duration::from_secs(0)
    );
    assert_eq!(RECURSIVE_LOOKUP_DEADLINE, Duration::from_secs(20));
    // Hickory's non-configurable defaults are the amplification ceiling the
    // docs quote: pin them so an upstream default change fails here.
    assert_eq!(options.ns_cache_size, 1_024);
    assert_eq!(options.recursion_limit, 24);
    assert_eq!(options.ns_recursion_limit, 24);
    assert!(options.allow_answers.is_empty());
    assert!(options.deny_answers.is_empty());
    assert!(options.allow_server.is_empty());
    assert_eq!(options.deny_server, RecursorOptions::default().deny_server);
    assert!(options.avoid_local_udp_ports.is_empty());
    assert_eq!(options.edns_payload_len, 1232);
    assert_eq!(
        options.opportunistic_encryption,
        OpportunisticEncryption::Disabled
    );
    assert_eq!(
        options.qname_minimization,
        hickory_resolver::recursor::QNameMinimization::Strict
    );
    assert!(
        !options.deny_server.is_empty(),
        "the default server filter must keep recursion off private/special ranges"
    );
}
