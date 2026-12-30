use crate::watcher::CachedInstance;
use hickory_proto::rr::rdata::{A, AAAA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::borrow::Cow;
use std::net::IpAddr;

/// The Nacos service a `<service>.<zone>` name asks for.
///
/// The zone suffix is dropped from the right, so a dotted service
/// (`com.example.api`) survives to this layer; membership uses
/// [`LowerName::zone_of`], so `evilnacos.local` never matches `nacos.local`.
/// `LowerName` labels are already lowercase, so no per-query lowering runs.
///
/// `None` means the name is not below `zone`, has no label above it, or carries
/// a label that is not UTF-8 or contains a control byte or a dot.
pub fn service_name_from_name<'a>(name: &'a LowerName, zone: &LowerName) -> Option<Cow<'a, str>> {
    let zone_len = usize::from(zone.num_labels());
    // `num_labels()` discounts a leading wildcard, but a literal `*` label is
    // part of the service name here: `*.api.zone.` asks for service `*.api`.
    let name_len = name.iter().count();
    if name_len <= zone_len || !zone.zone_of(name) {
        return None;
    }
    let service_len = name_len - zone_len;

    let mut labels = name.iter();
    let mut service: Cow<'_, str> = Cow::Borrowed("");
    for (index, label) in labels.by_ref().take(service_len).enumerate() {
        let text = label_text(label)?;
        if index == 0 {
            service = Cow::Borrowed(text);
        } else {
            service.to_mut().push('.');
            service.to_mut().push_str(text);
        }
    }

    Some(service)
}

/// A DNS label as text.
///
/// Rejects a label carrying a control byte - no Nacos service, group or
/// namespace is named with one, and this is untrusted network input heading for
/// the SDK and the logs - rejects a dot so the escaped single-label spelling of a
/// dotted service cannot alias the canonical multi-label one, and rejects
/// non-UTF-8 (RFC 1035 binary) labels.
fn label_text(label: &[u8]) -> Option<&str> {
    if label.iter().any(u8::is_ascii_control) || label.contains(&b'.') {
        return None;
    }
    std::str::from_utf8(label).ok()
}

/// Convert a service's instances to records matching `rtype`.
///
/// Only the requested family is produced, and the record owner is built per
/// record, so a family with no match allocates no name.
pub fn to_dns_records(
    name: &LowerName,
    instances: &[CachedInstance],
    ttl: u32,
    rtype: RecordType,
) -> Vec<Record> {
    // One allocation sized to the input; the family filter may leave it
    // partially unused.
    let mut records = Vec::with_capacity(instances.len());
    records.extend(
        instances
            .iter()
            .filter_map(|instance| record_for_instance(name, instance, ttl, rtype)),
    );
    records
}

/// Convert a service's matching-family instances to records and aligned weights.
pub fn to_weighted_records(
    name: &LowerName,
    instances: &[CachedInstance],
    ttl: u32,
    rtype: RecordType,
) -> (Vec<Record>, Vec<u32>) {
    let mut records = Vec::with_capacity(instances.len());
    let mut weights = Vec::with_capacity(instances.len());
    for instance in instances {
        if let Some(record) = record_for_instance(name, instance, ttl, rtype) {
            records.push(record);
            weights.push(instance.weight);
        }
    }
    (records, weights)
}

fn record_for_instance(
    name: &LowerName,
    instance: &CachedInstance,
    ttl: u32,
    rtype: RecordType,
) -> Option<Record> {
    match (instance.ip, rtype) {
        (IpAddr::V4(ipv4), RecordType::A) => Some(Record::from_rdata(
            Name::from(name.clone()),
            ttl,
            RData::A(A(ipv4)),
        )),
        (IpAddr::V6(ipv6), RecordType::AAAA) => Some(Record::from_rdata(
            Name::from(name.clone()),
            ttl,
            RData::AAAA(AAAA(ipv6)),
        )),
        _ => None,
    }
}
