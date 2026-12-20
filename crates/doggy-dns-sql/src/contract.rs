//! The read contract the SQL source implements and both load modes consume.

use crate::LoadMode;
use async_trait::async_trait;
use doggy_dns_plugin::response::AuthorityResponse;
use hickory_proto::rr::rdata::SOA;
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The zone's current SOA, its delegation cuts grouped by view (empty when
/// none) and whether the row makes this zone an authoritative owner or an
/// overlay. The mode is part of the metadata, so it changes with the zone's
/// serial like any other metadata.
///
/// Cuts are grouped by the view name they were written under: `default`'s cuts
/// apply to every view, and a view's own cuts are added on top of them.
#[derive(Clone)]
pub struct ZoneMetadata {
    pub(crate) soa: Record,
    /// The SOA's serial, kept beside the record so a serial read never has to
    /// match on the record's data.
    serial: u32,
    pub cuts: Arc<HashMap<String, HashSet<LowerName>>>,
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
    /// the serial is read from the SOA the record is made of.
    pub fn new(
        origin: Name,
        soa_ttl: u32,
        soa: SOA,
        cuts: Arc<HashMap<String, HashSet<LowerName>>>,
        authoritative: bool,
        load_mode: LoadMode,
    ) -> Self {
        let serial = soa.serial;
        Self {
            soa: Record::from_rdata(origin, soa_ttl, RData::SOA(soa)),
            serial,
            cuts,
            authoritative,
            load_mode,
        }
    }

    /// The serial the SOA record carries.
    pub fn serial(&self) -> u32 {
        self.serial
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
    /// `view` is the client view the answer is derived for. A source whose zone
    /// holds per-view rows merges them with `default`; a source that does not
    /// can ignore it.
    async fn lookup(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult>;

    /// The serial and authority mode used for the caller's delegation decision.
    /// Transactional sources can revalidate that decision on a newer read.
    async fn lookup_routed(
        &self,
        origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
        _route: Option<(u32, bool, bool)>,
    ) -> anyhow::Result<LookupResult> {
        self.lookup(origin, view, name, record_type).await
    }
}
