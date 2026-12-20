#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::zone_scope::ZoneSet;
use hickory_proto::rr::{LowerName, Name};

fn name(text: &str) -> LowerName {
    LowerName::from(Name::from_ascii(text).expect("valid test name"))
}

fn zone_set(zones: &[&str]) -> ZoneSet {
    ZoneSet::new(zones.iter().map(|zone| name(zone)).collect())
}

#[test]
fn an_empty_set_matches_every_name() {
    let zones = zone_set(&[]);
    assert!(zones.contains(&name("example.com.")));
    assert!(zones.contains(&name("anything.internal.")));
    assert!(zones.longest_match(&name("example.com.")).is_none());
}

#[test]
fn matching_is_a_label_suffix_not_a_string_suffix() {
    let zones = zone_set(&["example.com."]);
    assert!(zones.contains(&name("example.com.")));
    assert!(zones.contains(&name("www.example.com.")));
    assert!(!zones.contains(&name("evil-example.com.")));
    assert!(!zones.contains(&name("example.com.evil.")));
    assert!(!zones.contains(&name("example.org.")));
}

#[test]
fn the_longest_zone_wins() {
    let zones = zone_set(&["example.com.", "sub.example.com."]);
    assert_eq!(
        zones
            .longest_match(&name("host.sub.example.com."))
            .expect("matches the child")
            .to_string(),
        "sub.example.com."
    );
    assert_eq!(
        zones
            .longest_match(&name("host.example.com."))
            .expect("matches the parent")
            .to_string(),
        "example.com."
    );
}

#[test]
fn the_root_zone_matches_every_name() {
    let zones = zone_set(&["."]);
    assert!(zones.contains(&name("example.com.")));
    assert_eq!(
        zones
            .longest_match(&name("example.com."))
            .expect("root matches")
            .to_string(),
        "."
    );
}
