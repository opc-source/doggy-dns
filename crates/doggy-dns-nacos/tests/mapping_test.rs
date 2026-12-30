#![allow(clippy::disallowed_methods)]

use doggy_dns_nacos::mapping::{service_name_from_name, to_dns_records, to_weighted_records};
use doggy_dns_nacos::test_support::{instances, qname};
use doggy_dns_nacos::watcher::CachedInstance;
use hickory_proto::rr::{LowerName, Name, Record, RecordType};
use std::str::FromStr;

fn zone() -> LowerName {
    LowerName::from(Name::from_str("nacos.local.").unwrap())
}

/// The service name a name maps to under the configured zone.
fn service_of(text: &str) -> Option<String> {
    service_name_from_name(&qname(text), &zone()).map(String::from)
}

#[test]
fn service_name_from_valid_dns_name() {
    assert_eq!(
        service_of("user-service.nacos.local."),
        Some("user-service".to_string())
    );
}

#[test]
fn service_name_from_dotted_service_name() {
    assert_eq!(
        service_of("com.example.api.nacos.local."),
        Some("com.example.api".to_string()),
        "dots inside the service name are not boundaries"
    );
}

#[test]
fn service_name_needs_a_label_above_the_zone() {
    assert!(
        service_of("nacos.local.").is_none(),
        "the apex is not a service"
    );
    assert_eq!(
        service_of("a.nacos.local."),
        Some("a".to_string()),
        "one label is a service; group and namespace are no longer part of the name"
    );
}

#[test]
fn a_literal_wildcard_label_belongs_to_the_service_name() {
    // `LowerName::num_labels` discounts a leading wildcard label; the service
    // is still everything above the zone, `*` included.
    assert_eq!(service_of("*.api.nacos.local."), Some("*.api".to_string()));
}

#[test]
fn labels_above_the_zone_are_part_of_the_service() {
    // Group and namespace are client configuration, not DNS labels. A dotted
    // service may carry them only if `service_pattern` accepts the joined name.
    assert_eq!(
        service_of("user-service.OTHER_GROUP.nacos.local."),
        Some("user-service.other_group".to_string())
    );
}

#[test]
fn service_name_rejects_a_sibling_zone() {
    assert!(
        service_of("user-service.evilnacos.local.").is_none(),
        "evilnacos.local is a different zone"
    );
}

#[test]
fn service_name_rejects_a_label_carrying_a_control_byte() {
    // This is untrusted network input heading for the SDK and the logs. The label
    // must be supplied as raw bytes: `&str` labels go through IDNA/UTS46
    // validation, which rejects or rewrites a control byte.
    for label in [b"a\x01b".as_slice(), b"a\x7fb".as_slice()] {
        let forged = Name::from_labels([label, b"nacos".as_slice(), b"local".as_slice()])
            .expect("raw labels are only length-checked (1..=63 bytes)");
        assert!(service_name_from_name(&LowerName::from(forged), &zone()).is_none());
    }
}

#[test]
fn service_name_rejects_a_dot_inside_one_label() {
    // `com\.example\.api` is one label whose text contains dots, and it must not
    // alias `com.example.api` (three labels), the canonical spelling of a dotted
    // service.
    assert!(service_of("com\\.example\\.api.nacos.local.").is_none());
}

/// Every record must carry the name it was asked for, case-folded.
fn assert_records_named(records: &[Record], name: &LowerName) {
    let expected = Name::from(name.clone());
    for record in records {
        assert_eq!(
            &record.name, &expected,
            "record {record} carries a name other than the queried one"
        );
    }
}

#[test]
fn to_dns_records_creates_a_records() {
    let name = qname("user-service.nacos.local.");
    let records = to_dns_records(
        &name,
        &instances(&["10.0.1.5", "10.0.1.6"]),
        6,
        RecordType::A,
    );

    assert_eq!(records.len(), 2);
    assert_records_named(&records, &name);
    for record in &records {
        assert_eq!(record.record_type(), RecordType::A);
        assert_eq!(record.ttl, 6);
    }
}

#[test]
fn to_dns_records_handles_ipv6() {
    let name = qname("svc.nacos.local.");
    let records = to_dns_records(&name, &instances(&["::1"]), 6, RecordType::AAAA);

    assert_eq!(records.len(), 1);
    assert_records_named(&records, &name);
    assert_eq!(records[0].record_type(), RecordType::AAAA);
}

#[test]
fn to_dns_records_filters_a_records_for_a_query() {
    let name = qname("svc.nacos.local.");
    let records = to_dns_records(
        &name,
        &instances(&["10.0.1.5", "2001:db8::1"]),
        6,
        RecordType::A,
    );

    assert_eq!(records.len(), 1);
    assert_records_named(&records, &name);
    assert_eq!(records[0].record_type(), RecordType::A);
}

#[test]
fn to_dns_records_filters_aaaa_records_for_aaaa_query() {
    let name = qname("svc.nacos.local.");
    let records = to_dns_records(
        &name,
        &instances(&["10.0.1.5", "2001:db8::1"]),
        6,
        RecordType::AAAA,
    );

    assert_eq!(records.len(), 1);
    assert_records_named(&records, &name);
    assert_eq!(records[0].record_type(), RecordType::AAAA);
}

/// Answer order is the cache order; the adapter's split into `Arc<[Record]>`
/// (and the materialization that copies each record into it) preserves it, so
/// pin it down before anything can reorder.
#[test]
fn to_dns_records_preserves_instance_order() {
    let name = qname("svc.nacos.local.");
    let records = to_dns_records(
        &name,
        &instances(&["10.0.1.5", "10.0.1.6", "10.0.1.7"]),
        6,
        RecordType::A,
    );

    assert_records_named(&records, &name);
    let addresses: Vec<String> = records
        .iter()
        .map(|record| record.data.to_string())
        .collect();
    assert_eq!(addresses, ["10.0.1.5", "10.0.1.6", "10.0.1.7"]);
}

#[test]
fn to_weighted_records_aligns_weights_with_the_filtered_family() {
    let name = qname("svc.nacos.local.");
    let cached = [
        CachedInstance {
            ip: "10.0.1.5".parse().expect("IPv4"),
            weight: 500,
            weighted: true,
        },
        CachedInstance {
            ip: "2001:db8::1".parse().expect("IPv6"),
            weight: 700,
            weighted: true,
        },
        CachedInstance {
            ip: "10.0.1.6".parse().expect("IPv4"),
            weight: 0,
            weighted: false,
        },
    ];

    let (records, weights) = to_weighted_records(&name, &cached, 6, RecordType::A);

    assert_records_named(&records, &name);
    assert_eq!(
        records
            .iter()
            .map(|record| record.data.to_string())
            .collect::<Vec<_>>(),
        ["10.0.1.5", "10.0.1.6"]
    );
    assert_eq!(weights, [500, 0]);

    let (records, weights) = to_weighted_records(&name, &cached, 6, RecordType::AAAA);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].record_type(), RecordType::AAAA);
    assert_eq!(weights, [700]);
}
