#![allow(clippy::disallowed_methods)]

use doggy_dns_sql::rdata;
use hickory_proto::rr::rdata::{A, NS};
use hickory_proto::rr::{Name, RData, RecordType};
use std::net::Ipv4Addr;
use std::str::FromStr;

/// The wire blobs in `demo-zone.sql`: apex NS, glue for that NS, and the `www`
/// A record. `records.rdata` is wire format, so a typo — or swapping two blobs
/// between owners — is a silently wrong zone rather than a SQL error.
const NS_HEX: &str = "036e7331076578616d706c6503636f6d00";
const NS_GLUE_HEX: &str = "c0000235";
const WWW_HEX: &str = "c0000201";

fn hex(text: &str) -> Vec<u8> {
    assert!(
        text.len().is_multiple_of(2),
        "hex literals have whole bytes"
    );
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex digits"))
        .collect()
}

/// The one statement that inserts `blob`, so the owner and type beside it can
/// be checked rather than just the blob's presence somewhere in the file. A
/// second insert of the same blob would slip past a plain `contains` check, so
/// it is rejected here.
fn statement_with<'a>(statements: &[&'a str], blob: &str) -> &'a str {
    let mut matches = statements
        .iter()
        .copied()
        .filter(|statement| statement.contains(blob));
    let first = matches
        .next()
        .unwrap_or_else(|| panic!("demo-zone.sql has no insert carrying {blob}"));
    assert!(
        matches.next().is_none(),
        "demo-zone.sql inserts {blob} more than once"
    );
    first
}

#[test]
fn demo_zone_seed_carries_the_records_the_readme_promises() {
    let sql = include_str!("../../../examples/deploy/authoritative/demo-zone.sql");
    let statements: Vec<&str> = sql.split(';').collect();

    let ns = statement_with(&statements, NS_HEX);
    assert!(ns.contains("INSERT INTO records"), "{ns}");
    assert!(
        ns.contains("r.record_type = 2"),
        "NS blob must sit on type 2: {ns}"
    );
    assert!(
        ns.contains("r.name = 'example.com.'"),
        "NS blob must sit on the apex: {ns}"
    );
    assert_eq!(
        rdata::decode(RecordType::NS, &hex(NS_HEX)).expect("NS rdata decodes"),
        RData::NS(NS(Name::from_str("ns1.example.com.").expect("valid name")))
    );

    let glue = statement_with(&statements, NS_GLUE_HEX);
    assert!(
        glue.contains("r.record_type = 1"),
        "glue must be type 1: {glue}"
    );
    assert!(
        glue.contains("r.name = 'ns1.example.com.'"),
        "glue must sit on ns1: {glue}"
    );
    assert_eq!(
        rdata::decode(RecordType::A, &hex(NS_GLUE_HEX)).expect("glue rdata decodes"),
        RData::A(A(Ipv4Addr::new(192, 0, 2, 53)))
    );

    let www = statement_with(&statements, WWW_HEX);
    assert!(
        www.contains("r.record_type = 1"),
        "www must be type 1: {www}"
    );
    assert!(
        www.contains("r.name = 'www.example.com.'"),
        "www blob must sit on www: {www}"
    );
    assert_eq!(
        rdata::decode(RecordType::A, &hex(WWW_HEX)).expect("www rdata decodes"),
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))
    );

    // The shipped config must serve the zone this seed fills.
    let config = include_str!("../../../examples/deploy/authoritative/config.toml");
    assert!(
        config.contains("zones = [\"example.com.\"]"),
        "the example config must list the zone demo-zone.sql seeds"
    );
}

#[test]
fn authoritative_example_manifests_and_readme_agree_on_names() {
    let deployment = include_str!("../../../examples/deploy/authoritative/deployment.yaml");
    let init = include_str!("../../../examples/deploy/authoritative/db-init.yaml");
    let readme = include_str!("../../../examples/deploy/authoritative/README.md");

    // The pod mounts this ConfigMap through subPath; a rename in only one place
    // would leave it reading the image's baked default instead.
    assert!(deployment.contains("name: doggy-dns-authoritative-config"));
    assert!(deployment.contains("subPath: doggy-dns.toml"));
    assert!(deployment.contains("key: ro-url"));
    assert!(init.contains("key: admin-url"));
    assert!(init.contains("name: doggy-dns-schema"));
    assert!(init.contains("name: doggy-dns-demo-zone"));
    for name in [
        "doggy-dns-authoritative-config",
        "doggy-dns-schema",
        "doggy-dns-demo-zone",
    ] {
        assert!(readme.contains(name), "README must create {name}");
    }
}
