#![allow(clippy::disallowed_methods)]

use doggy_dns_plugin::zone_scope::{ZoneIndex, ZoneSet};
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

#[test]
fn an_index_returns_the_deepest_match_and_supports_removal() {
    let mut index = ZoneIndex::new();
    let example = name("example.com.");
    let sub = name("sub.example.com.");
    let other = name("other.org.");

    assert_eq!(index.insert(&example, 1), None);
    assert_eq!(index.insert(&sub, 2), None);
    assert_eq!(index.insert(&other, 3), None);
    assert_eq!(
        index.longest_match(&name("host.sub.example.com.")),
        Some((&sub, &2))
    );
    assert_eq!(
        index.longest_match(&name("host.example.com.")),
        Some((&example, &1))
    );
    assert_eq!(
        index.longest_match(&name("host.other.org.")),
        Some((&other, &3))
    );
    assert!(index.longest_match(&name("example.org.")).is_none());

    assert_eq!(index.remove(&sub), Some(2));
    assert_eq!(
        index.longest_match(&name("host.sub.example.com.")),
        Some((&example, &1))
    );
    assert!(
        index.longest_match(&sub).is_some(),
        "the parent still claims it"
    );
    assert_eq!(index.remove(&sub), None);
    assert_eq!(index.remove(&example), Some(1));
    assert_eq!(index.remove(&other), Some(3));
    assert!(index.is_empty());
    assert!(index.longest_match(&name("host.example.com.")).is_none());
}

#[test]
fn removing_one_branch_keeps_a_sibling_branch() {
    let mut index = ZoneIndex::new();
    let example = name("example.com.");
    let alpha = name("alpha.example.com.");
    let beta = name("beta.example.com.");
    index.insert(&example, 1);
    index.insert(&alpha, 2);
    index.insert(&beta, 3);

    assert_eq!(index.remove(&alpha), Some(2));
    assert_eq!(
        index.longest_match(&name("host.alpha.example.com.")),
        Some((&example, &1))
    );
    assert_eq!(
        index.longest_match(&name("host.beta.example.com.")),
        Some((&beta, &3))
    );
    assert_eq!(
        index.longest_match(&name("beta.example.com.")),
        Some((&beta, &3))
    );
}

#[test]
fn an_index_matches_names_case_insensitively() {
    let mut index = ZoneIndex::new();
    let example = name("Example.COM.");
    index.insert(&example, 1);
    assert_eq!(
        index.longest_match(&name("WWW.example.com.")),
        Some((&example, &1))
    );
}

#[test]
fn an_index_root_entry_matches_below_deeper_zones() {
    let mut index = ZoneIndex::new();
    let root = name(".");
    let deep = name("example.com.");
    index.insert(&root, "root");
    index.insert(&deep, "deep");

    assert_eq!(
        index.longest_match(&name("example.com.")),
        Some((&deep, &"deep"))
    );
    assert_eq!(
        index.longest_match(&name("other.org.")),
        Some((&root, &"root"))
    );
}

#[test]
fn replacing_an_index_entry_returns_the_old_value() {
    let mut index = ZoneIndex::new();
    let example = name("example.com.");
    assert_eq!(index.insert(&example, 1), None);
    assert_eq!(index.insert(&example, 2), Some(1));
    assert_eq!(
        index.longest_match(&name("www.example.com.")),
        Some((&example, &2))
    );
}
