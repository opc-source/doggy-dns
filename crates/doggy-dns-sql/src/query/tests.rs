#![allow(clippy::disallowed_methods)]

use super::*;
use crate::LoadMode;
use crate::limits::MAX_ADDITIONAL_RECORDS;
use hickory_proto::rr::rdata::{A, MX, SOA};
use std::net::Ipv4Addr;
use std::str::FromStr;

struct ManyA;

impl ZoneStore for ManyA {
    async fn is_cut(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
    async fn names_has(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
    async fn rrset(
        &mut self,
        _lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>> {
        if record_type != RecordType::A {
            return Ok(None);
        }
        let records = (0u32..1024)
            .map(|index| {
                let ip = Ipv4Addr::from(0x0a00_0000 + index);
                Record::from_rdata(Name::from(owner.clone()), 60, RData::A(A(ip)))
            })
            .collect();
        Ok(Some(RecordSet::Owned(records)))
    }
    async fn all_rrsets(&mut self, _lookup: &LowerName, _owner: &LowerName) -> Result<Vec<Record>> {
        Ok(Vec::new())
    }
    async fn has_dnssec(&mut self) -> Result<bool> {
        Ok(false)
    }
}

fn zone_row() -> ZoneRow {
    let origin = Name::from_str("example.com.").unwrap();
    let origin_lower = LowerName::from(origin.clone());
    let soa = SOA::new(origin.clone(), origin.clone(), 1, 60, 60, 60, 60);
    ZoneRow {
        id: 1,
        origin,
        origin_lower,
        soa,
        soa_ttl: 60,
        serial: 1,
        minimum: 60,
        authoritative: true,
        load_mode: LoadMode::Lazy,
    }
}

#[tokio::test]
async fn additional_records_are_capped_in_total() {
    let answers: Vec<Record> = (0..8)
        .map(|index| {
            Record::from_rdata(
                Name::from_str("www.example.com.").unwrap(),
                60,
                RData::MX(MX::new(
                    10,
                    Name::from_str(&format!("mx{index}.example.com.")).unwrap(),
                )),
            )
        })
        .collect();
    let mut store = ManyA;
    let zone = zone_row();
    let additionals = additionals_for(&mut store, &zone, &answers)
        .await
        .expect("additional records");
    assert_eq!(additionals.len(), MAX_ADDITIONAL_RECORDS);
    assert_eq!(MAX_ADDITIONAL_RECORDS, 4096);
}
