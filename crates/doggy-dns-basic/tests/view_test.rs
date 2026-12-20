#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::view::{
    DEFAULT_VIEW_ID, DEFAULT_VIEW_NAME, ViewCatalog, ViewConfig, ViewPolicy,
};
use std::sync::Arc;

fn view(name: &str, nets: &[&str]) -> ViewConfig {
    ViewConfig {
        name: name.to_string(),
        match_clients: nets.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn longest_prefix_wins_and_default_is_zero() {
    let catalog = ViewCatalog::compile(&[
        view("region", &["10.0.0.0/8"]),
        view("city", &["10.1.0.0/16"]),
    ])
    .unwrap();

    assert_eq!(
        catalog.select("10.1.2.3".parse().unwrap()),
        catalog.id("city").unwrap()
    );
    assert_eq!(
        catalog.select("10.2.3.4".parse().unwrap()),
        catalog.id("region").unwrap()
    );
    assert_eq!(
        catalog.select("192.0.2.1".parse().unwrap()),
        DEFAULT_VIEW_ID
    );
    assert_eq!(catalog.name(DEFAULT_VIEW_ID), DEFAULT_VIEW_NAME);
    assert_eq!(catalog.name(catalog.id("city").unwrap()), "city");
}

#[test]
fn ipv4_mapped_source_matches_ipv4_rule() {
    let catalog = ViewCatalog::compile(&[view("city", &["10.1.0.0/16"])]).unwrap();
    assert_eq!(
        catalog.select("::ffff:10.1.2.3".parse().unwrap()),
        catalog.id("city").unwrap()
    );
}

#[test]
fn duplicate_cidr_across_views_is_rejected() {
    let error = ViewCatalog::compile(&[view("a", &["10.0.0.0/8"]), view("b", &["10.0.0.0/8"])])
        .unwrap_err()
        .to_string();
    assert!(error.contains("more than one view"), "{error}");
}

#[test]
fn default_and_empty_views_are_rejected() {
    assert!(ViewCatalog::compile(&[view("default", &["10.0.0.0/8"])]).is_err());
    assert!(ViewCatalog::compile(&[view("empty", &[])]).is_err());
    assert!(ViewCatalog::compile(&[view("Bad Name", &["10.0.0.0/8"])]).is_err());
}

#[test]
fn a_view_declared_twice_is_named_as_a_duplicate_not_a_hash_collision() {
    let error = ViewCatalog::compile(&[
        view("city", &["10.0.0.0/8"]),
        view("city", &["192.0.2.0/24"]),
    ])
    .unwrap_err()
    .to_string();
    assert!(error.contains("declared more than once"), "{error}");
}

#[test]
fn a_rule_count_over_the_cap_is_rejected() {
    let nets: Vec<String> = (0..4097)
        .map(|i| format!("10.{}.{}.0/32", i / 256, i % 256))
        .collect();
    let nets: Vec<&str> = nets.iter().map(String::as_str).collect();
    let error = ViewCatalog::compile(&[view("wide", &nets)])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("at most 4096 match_clients rules"),
        "{error}"
    );
}

/// The view cap is separate from the rule cap: every view here carries one
/// rule, so only the count can reject this catalogue.
#[test]
fn a_view_count_over_the_cap_is_rejected() {
    let views: Vec<ViewConfig> = (0..4097)
        .map(|i| {
            view(
                &format!("view{i}"),
                &[&format!("10.{}.{}.0/32", i / 256, i % 256)],
            )
        })
        .collect();
    let error = ViewCatalog::compile(&views).unwrap_err().to_string();
    assert!(error.contains("at most 4096 views"), "{error}");
}

/// A bad entry is reported in the words of `[[views]]`, with the view and the
/// index: the shared parser's `[acl]` lead-ins must not leak into the message.
#[test]
fn a_bad_match_clients_entry_names_the_view_not_the_acl_table() {
    let error = ViewCatalog::compile(&[view("city", &["::ffff:10.0.0.0/104"])])
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("view `city` match_clients[0]: invalid address:"),
        "{error}"
    );
    assert!(
        !error.contains("ACL"),
        "a view error must not speak in ACL terms: {error}"
    );

    let error = ViewCatalog::compile(&[view("city", &["10.0.0.0/33"])])
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("view `city` match_clients[0]: prefix out of range:"),
        "{error}"
    );

    let error = ViewCatalog::compile(&[view("city", &["10.0.0.0/x"])])
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with("view `city` match_clients[0]: invalid prefix:"),
        "{error}"
    );
    assert!(
        !error.contains("ACL"),
        "a view error must not speak in ACL terms: {error}"
    );
}

#[test]
fn view_policy_keeps_removed_view_names_for_in_flight_lookups() {
    use doggy_dns_basic::view::ViewPolicy;
    use std::sync::Arc;

    let first = ViewCatalog::compile(&[view("city", &["10.1.0.0/16"])]).expect("catalog");
    let city_id = first.id("city").expect("city id");
    let policy = ViewPolicy::new(Arc::new(first));
    let next = ViewCatalog::compile(&[view("town", &["10.2.0.0/16"])]).expect("catalog");
    policy.replace(next).expect("replace");
    let current = policy.load();
    assert_eq!(current.id("city"), None);
    assert_eq!(
        current.id("town"),
        Some(current.select("10.2.1.1".parse().unwrap()))
    );
    assert_eq!(
        current.name(city_id),
        "city",
        "an old request's selected view id still resolves to its original name"
    );
    assert_eq!(
        current.data_view_name(city_id),
        "default",
        "data reads fall back to default for a view no longer declared"
    );
    assert_eq!(current.data_view_name(0), "default");
    assert_eq!(
        current.data_view_name(current.id("town").expect("town id")),
        "town"
    );
}

#[test]
fn view_data_generation_tracks_declaration_changes_only() {
    let policy = ViewPolicy::new(Arc::new(
        ViewCatalog::compile(&[view("city", &["10.0.0.0/8"])]).unwrap(),
    ));
    assert_eq!(policy.data_generation(), 0);
    assert_eq!(policy.load_versioned().1, 0);

    policy
        .replace(ViewCatalog::compile(&[view("city", &["10.1.0.0/16"])]).unwrap())
        .unwrap();
    assert_eq!(
        policy.data_generation(),
        0,
        "a match_clients-only change keeps existing snapshot rows valid"
    );

    policy
        .replace(
            ViewCatalog::compile(&[
                view("city", &["10.1.0.0/16"]),
                view("other", &["192.0.2.0/24"]),
            ])
            .unwrap(),
        )
        .unwrap();
    assert!(policy.data_generation() > 0);

    let before = policy.data_generation();
    policy.replace_validated(Arc::new(
        ViewCatalog::compile(&[
            view("city", &["10.2.0.0/16"]),
            view("other", &["192.0.2.0/24"]),
        ])
        .unwrap(),
    ));
    assert_eq!(
        policy.data_generation(),
        before,
        "validated reload with unchanged declarations does not invalidate snapshots"
    );
}
