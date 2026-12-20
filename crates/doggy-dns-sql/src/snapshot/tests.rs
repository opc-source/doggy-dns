#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::str::FromStr;

use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name};

use super::*;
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
