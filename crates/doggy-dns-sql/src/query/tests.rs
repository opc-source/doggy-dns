#![allow(clippy::disallowed_methods)]

use super::answer::additionals_for;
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
        let records: Vec<Record> = (0u32..1024)
            .map(|index| {
                let ip = Ipv4Addr::from(0x0a00_0000 + index);
                Record::from_rdata(Name::from(owner.clone()), 60, RData::A(A(ip)))
            })
            .collect();
        Ok(Some(RecordSet::Owned {
            weights: vec![1; records.len()],
            records,
            weighted: false,
        }))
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

struct WideCnameChain;

impl ZoneStore for WideCnameChain {
    async fn is_cut(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
    async fn names_has(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(true)
    }
    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>> {
        if record_type != RecordType::CNAME {
            return Ok(None);
        }
        let Some(index) = (0u32..10).find(|index| {
            lookup
                == &LowerName::from(
                    Name::from_str(&format!("n{index}.example.com.")).expect("chain name"),
                )
        }) else {
            return Ok(None);
        };
        let target = Name::from_str(&format!("n{}.example.com.", index + 1)).expect("target");
        let records: Vec<Record> = (0u32..1024)
            .map(|_| {
                Record::from_rdata(
                    Name::from(owner.clone()),
                    60,
                    RData::CNAME(hickory_proto::rr::rdata::CNAME(target.clone())),
                )
            })
            .collect();
        Ok(Some(RecordSet::Owned {
            weights: vec![1; records.len()],
            records,
            weighted: false,
        }))
    }
    async fn all_rrsets(&mut self, _lookup: &LowerName, _owner: &LowerName) -> Result<Vec<Record>> {
        Ok(Vec::new())
    }
    async fn has_dnssec(&mut self) -> Result<bool> {
        Ok(false)
    }
}

#[tokio::test]
async fn cname_chain_records_are_capped_in_total() {
    let mut store = WideCnameChain;
    let zone = zone_row();
    let error = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("n0.example.com.").expect("query name")),
        RecordType::A,
    )
    .await
    .expect_err("a chain over 4096 records must fail closed");
    assert!(
        error.to_string().contains("exceeds 4096 records"),
        "got {error}"
    );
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

struct WeightedA {
    records: Vec<RData>,
    weights: Vec<u32>,
    weighted: bool,
    owner: LowerName,
}

impl WeightedA {
    fn new(records: Vec<RData>, weights: Vec<u32>, weighted: bool) -> Self {
        Self {
            records,
            weights,
            weighted,
            owner: LowerName::from(Name::from_str("www.example.com.").expect("owner")),
        }
    }
}

impl ZoneStore for WeightedA {
    async fn is_cut(&mut self, _name: &LowerName) -> Result<bool> {
        Ok(false)
    }
    async fn names_has(&mut self, name: &LowerName) -> Result<bool> {
        Ok(name == &self.owner)
    }
    async fn rrset(
        &mut self,
        lookup: &LowerName,
        owner: &LowerName,
        record_type: RecordType,
    ) -> Result<Option<RecordSet>> {
        if lookup != &self.owner || record_type != RecordType::A {
            return Ok(None);
        }
        let records = self
            .records
            .iter()
            .map(|rdata| Record::from_rdata(Name::from(owner.clone()), 60, rdata.clone()))
            .collect();
        Ok(Some(RecordSet::Owned {
            records,
            weights: self.weights.clone(),
            weighted: self.weighted,
        }))
    }
    async fn all_rrsets(&mut self, _lookup: &LowerName, _owner: &LowerName) -> Result<Vec<Record>> {
        Ok(Vec::new())
    }
    async fn has_dnssec(&mut self) -> Result<bool> {
        Ok(false)
    }
}

fn a_records(count: u8) -> Vec<RData> {
    (0..count)
        .map(|index| RData::A(A(Ipv4Addr::new(192, 0, 2, index + 1))))
        .collect()
}

#[tokio::test]
async fn weighted_name_returns_all_candidates_with_original_ttl() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(4), vec![0, 5, 0, 5], true);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    match answer {
        AuthorityResponse::Weighted {
            answers,
            start,
            weights,
            overlay,
            ..
        } => {
            assert_eq!(start, 0);
            assert_eq!(answers.len(), 4, "SQL keeps every weighted record");
            assert_eq!(weights.as_ref(), &[0, 5, 0, 5]);
            assert!(!overlay);
            assert!(
                answers.iter().all(|record| record.ttl == 60),
                "the service does not clamp record TTLs"
            );
        }
        other => panic!("expected a weighted answer, got {other:?}"),
    }
}

#[tokio::test]
async fn switch_off_returns_all_records_without_weighting() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(4), vec![0, 5, 0, 5], false);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    match answer {
        AuthorityResponse::Answer { answers, .. } => {
            assert_eq!(answers.len(), 4);
            assert!(answers.iter().all(|record| record.ttl == 60));
        }
        other => panic!("expected a plain answer, got {other:?}"),
    }
}

#[tokio::test]
async fn all_zero_weights_answer_nodata() {
    let zone = zone_row();
    let mut store = WeightedA::new(a_records(3), vec![0, 0, 0], true);
    let answer = answer(
        &SqlSourceConfig::default(),
        &zone,
        &mut store,
        &LowerName::from(Name::from_str("www.example.com.").expect("qname")),
        RecordType::A,
    )
    .await
    .expect("answer");
    assert!(
        matches!(
            answer,
            AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                ..
            }
        ),
        "all-zero weights answer NODATA, got {answer:?}"
    );
}
