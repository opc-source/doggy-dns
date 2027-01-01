#![allow(clippy::disallowed_methods)]

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::Arc;

use hickory_proto::rr::rdata::{A, AAAA, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};

use super::*;
use crate::query::ZoneStore;
use crate::zone::ZoneRow;

fn snapshot(serial: u32) -> ZoneSnapshot {
    let origin = Name::from_str("example.com.").expect("name");
    let origin_lower = LowerName::from(origin.clone());
    let soa = SOA::new(origin.clone(), origin.clone(), serial, 60, 60, 60, 60);
    let zone = ZoneRow {
        id: 1,
        origin,
        origin_lower,
        soa,
        soa_ttl: 60,
        serial,
        minimum: 60,
        load_mode: LoadMode::Snapshot,
        authoritative: true,
    };
    ZoneSnapshot::assemble(zone, HashMap::new(), 0, 0)
}

#[test]
fn replace_if_generation_is_an_atomic_compare_and_swap() {
    let handler = SnapshotZoneHandler::new(snapshot(1), SqlSourceConfig::default());
    assert_eq!(handler.generation(), 0);
    assert!(handler.replace_if_generation(0, snapshot(2)));
    assert_eq!(handler.generation(), 1);
    assert_eq!(handler.serial(), 2);
    assert!(
        !handler.replace_if_generation(0, snapshot(3)),
        "a stale build must not overwrite a newer snapshot"
    );
    assert_eq!(handler.serial(), 2);
    assert_eq!(handler.generation(), 1);
    assert!(handler.replace_if_generation(1, snapshot(4)));
    assert_eq!(handler.serial(), 4);
    assert_eq!(handler.generation(), 2);
}

fn a_set(records: Vec<Record>, weights: Vec<u32>) -> SnapshotRrset {
    SnapshotRrset {
        record_type: RecordType::A,
        records: records.into(),
        weights: weights.into(),
    }
}

fn aaaa_set(records: Vec<Record>, weights: Vec<u32>) -> SnapshotRrset {
    SnapshotRrset {
        record_type: RecordType::AAAA,
        records: records.into(),
        weights: weights.into(),
    }
}

fn a_record(owner: &str, last: u8) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("owner"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, last))),
    )
}

fn aaaa_record(owner: &str, last: u16) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("owner"),
        60,
        RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last))),
    )
}

#[tokio::test]
async fn additional_records_merge_view_over_default_and_respect_caps() {
    let origin = LowerName::from(Name::from_str("example.com.").expect("origin"));
    let a_name = LowerName::from(Name::from_str("a.example.com.").expect("target a"));
    let b_name = LowerName::from(Name::from_str("b.example.com.").expect("target b"));
    let c_name = LowerName::from(Name::from_str("c.example.com.").expect("target c"));
    let default = ViewData {
        weighted_names: [a_name.clone()].into_iter().collect(),
        rrsets: HashMap::from([
            (
                a_name.clone(),
                vec![
                    a_set(vec![a_record("a.example.com.", 1)], vec![0]),
                    aaaa_set(vec![aaaa_record("a.example.com.", 1)], vec![0]),
                ],
            ),
            (
                b_name.clone(),
                vec![a_set(vec![a_record("b.example.com.", 2)], vec![1])],
            ),
            (
                c_name.clone(),
                vec![a_set(vec![a_record("c.example.com.", 3)], vec![1])],
            ),
        ]),
        ..Default::default()
    };
    let view = ViewData {
        weighted_names: [a_name.clone()].into_iter().collect(),
        names: HashSet::from([a_name.clone()]),
        rrsets: HashMap::from([(
            a_name.clone(),
            vec![a_set(vec![a_record("a.example.com.", 4)], vec![0])],
        )]),
        ..Default::default()
    };
    let negative_soa = Arc::new(Record::from_rdata(
        Name::from_str("example.com.").expect("origin"),
        60,
        RData::SOA(SOA::new(
            Name::from_str("ns.example.com.").expect("mname"),
            Name::from_str("admin.example.com.").expect("rname"),
            1,
            60,
            60,
            60,
            60,
        )),
    ));
    let mut store = MergedSnapshotStore {
        origin: &origin,
        view: Some(&view),
        default: &default,
        negative_soa: &negative_soa,
    };
    let targets = [a_name.clone(), b_name.clone(), c_name.clone()];

    // The view's A shadows default's A, default's AAAA still fills in, and
    // zero weights are ignored because glue never samples them.
    let glue = store
        .additional_records(&targets, 3)
        .await
        .expect("glue records");
    assert_eq!(glue.len(), 3);
    assert_eq!(glue[0].len(), 2);
    assert_eq!(glue[0][0].data, RData::A(A(Ipv4Addr::new(192, 0, 2, 4))));
    assert_eq!(
        glue[0][1].data,
        RData::AAAA(AAAA(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)))
    );
    assert_eq!(glue[1].len(), 1);
    assert_eq!(glue[1][0].data, RData::A(A(Ipv4Addr::new(192, 0, 2, 2))));
    assert!(glue[2].is_empty(), "the total cap truncates later targets");

    // A smaller cap keeps target order and truncates inside the first target.
    let capped = store
        .additional_records(&targets, 1)
        .await
        .expect("capped glue");
    assert_eq!(capped.len(), 3);
    assert_eq!(capped[0].len(), 1);
    assert_eq!(capped[0][0].data, RData::A(A(Ipv4Addr::new(192, 0, 2, 4))));
    assert!(capped[1].is_empty());
    assert!(capped[2].is_empty());
}
