//! The read contract the SQL source implements and both load modes consume.

use crate::LoadMode;
use async_trait::async_trait;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::collections::HashSet;
use std::sync::Arc;

/// The zone's current SOA, its delegation cuts (empty when none) and whether
/// the row makes this zone an authoritative owner or an overlay. The mode is
/// part of the metadata, so it changes with the zone's serial like any other
/// metadata.
#[derive(Clone)]
pub struct ZoneMetadata {
    pub(crate) soa: Record,
    pub cuts: Arc<HashSet<LowerName>>,
    /// Whether the zone owns its names. An authoritative zone breaks on every
    /// answer, negative or error; an overlay only breaks on a positive or a
    /// referral and leaves the rest to a later resolver (`AA=0`, `RA=1`).
    pub authoritative: bool,
    /// How the zone is served. A mode flip is a zone change like any other and
    /// must arrive with a serial bump.
    pub load_mode: LoadMode,
}

impl ZoneMetadata {
    /// Build the metadata around the zone's SOA. The record is built here, so
    /// a serial is never read off a record that is not an SOA.
    pub fn new(
        origin: Name,
        soa_ttl: u32,
        soa: SOA,
        cuts: Arc<HashSet<LowerName>>,
        authoritative: bool,
        load_mode: LoadMode,
    ) -> Self {
        Self {
            soa: Record::from_rdata(origin, soa_ttl, RData::SOA(soa)),
            cuts,
            authoritative,
            load_mode,
        }
    }

    /// The serial the SOA record carries.
    pub fn serial(&self) -> u32 {
        match &self.soa.data {
            RData::SOA(soa) => soa.serial,
            // `new` is the only way to build this and it builds an SOA.
            _ => unreachable!("ZoneMetadata::new builds an SOA record"),
        }
    }
}

/// One source answer plus the serial the read transaction observed.
pub struct LookupResult {
    pub serial: u32,
    pub response: AuthorityResponse,
}

/// Read-only backend for one zone. The lazy handler reads through this trait,
/// which is also its fault-injection seam in tests; startup and refresh read
/// the source's concrete methods instead, because they need the metadata and
/// the whole zone in one transaction.
#[async_trait]
pub trait ZoneSource: Send + Sync {
    async fn lookup(
        &self,
        origin: &LowerName,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult>;
}
