//! Zone-name canonicalization rules.

use doggy_dns_basic::zone::normalize_zone_name;

#[test]
fn accepts_canonical_and_mixed_case_fqdn() {
    assert_eq!(
        normalize_zone_name("example.com.").expect("canonical"),
        "example.com."
    );
    assert_eq!(
        normalize_zone_name("Example.COM.").expect("mixed case"),
        "example.com."
    );
    assert_eq!(normalize_zone_name(".").expect("root"), ".");
}

#[test]
fn rejects_a_missing_trailing_dot() {
    let error = normalize_zone_name("example.com").expect_err("must require the dot");
    assert!(error.to_string().contains("end with '.'"), "{error}");
}

#[test]
fn rejects_empty_and_malformed_names() {
    for name in ["", "..", "example..com.", "bad zone.", "*.example.com."] {
        assert!(
            normalize_zone_name(name).is_err(),
            "{name:?} must be rejected"
        );
    }
}

#[test]
fn rejects_labels_with_leading_or_trailing_hyphen_or_underscore() {
    for name in ["-bad.example.", "bad-.example.", "_sip.example."] {
        assert!(
            normalize_zone_name(name).is_err(),
            "{name:?} must be rejected"
        );
    }
}

#[test]
fn rejects_overlong_labels_and_names() {
    let long_label = format!("{}.", "a".repeat(64));
    assert!(normalize_zone_name(&long_label).is_err());

    let long_name = format!("{}.", vec!["a".repeat(63); 4].join("."));
    assert!(long_name.len() > 254);
    assert!(normalize_zone_name(&long_name).is_err());
}

#[test]
fn rejects_non_ascii() {
    assert!(normalize_zone_name("exämple.com.").is_err());
}
