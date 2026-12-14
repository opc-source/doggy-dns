//! Nacos-backed authority: the zone set, its apex data, and the chain adapter.

use crate::mapping::{service_name_from_name, to_dns_records};
use crate::watcher::CachedInstance;
use async_trait::async_trait;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use doggy_dns_plugin::zone_scope::ZoneSet;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{NS, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType, TSigResponseContext};
use hickory_server::server::{Request, RequestInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, LookupRecords,
    ZoneHandler, ZoneType,
};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

/// What a [`ServiceCatalog`] knows about one service.
#[derive(Debug, Clone)]
pub enum CatalogAnswer {
    /// The service exists. An empty list is a service with no usable instance
    /// right now, which the authority answers as NODATA.
    Instances(Vec<CachedInstance>),
    /// The catalog does not know the name (authoritative NXDOMAIN).
    Unknown,
    /// The catalog could not answer because its backend failed. Never report
    /// this as a negative: a client would cache NXDOMAIN through the outage.
    Unavailable,
}

/// Where the authority reads a service's instances from on every query.
///
/// The authority keeps no second copy, so a deletion the catalog has absorbed
/// is never served stale. `service` is a plain name: one catalog belongs to one
/// group and namespace, so nothing downstream can tell two apart.
///
/// Generic rather than `dyn` to keep the query path inline.
pub trait ServiceCatalog: Send + Sync {
    fn instances(&self, service: &str) -> impl Future<Output = CatalogAnswer> + Send;
}

/// Apex data for one configured zone, built once.
struct ZoneApex {
    soa: Arc<Record>,
    ns: Vec<Record>,
}

/// One answer decision, before the class (AA/RA, SOA attachment) is applied.
enum Decision {
    /// The name is outside every configured zone.
    Skip,
    /// A positive answer in the answer section.
    Positive(Vec<Record>),
    /// NODATA (NoError) or NXDOMAIN, carrying the owning zone's SOA.
    Negative(ResponseCode, Arc<Record>),
    /// The catalog could not answer.
    Failure,
}

pub struct NacosAuthority<C: ServiceCatalog + 'static> {
    catalog: Arc<C>,
    ttl: u32,
    zones: ZoneSet,
    apexes: HashMap<LowerName, ZoneApex>,
    /// The plugin-level mode: an owner answers its negatives with the matched
    /// zone's SOA, an overlay hands every negative to a later resolver.
    authoritative: bool,
    /// A multi-zone handler has no single origin; the hickory trait requires
    /// one, and the root is the conservative "no specific zone" answer.
    origin: LowerName,
}

impl<C: ServiceCatalog + 'static> NacosAuthority<C> {
    /// Answer every query from `catalog` for the configured zone set.
    pub fn new(catalog: Arc<C>, zones: Vec<LowerName>, ttl: u32) -> Self {
        Self::with_nameservers(catalog, zones, ttl, Vec::new())
    }

    /// Same as [`new`], plus each zone's apex NS set. The first nameserver
    /// becomes every zone's SOA MNAME; an empty set leaves the apex NS query at
    /// NODATA.
    pub fn with_nameservers(
        catalog: Arc<C>,
        zones: Vec<LowerName>,
        ttl: u32,
        nameservers: Vec<Name>,
    ) -> Self {
        let mut apexes = HashMap::with_capacity(zones.len());
        for origin in &zones {
            let zone = Name::from(origin.clone());
            let mname = nameservers.first().cloned().unwrap_or_else(|| zone.clone());
            let soa = Arc::new(build_soa_record(&zone, ttl, &mname));
            let apex_ns = nameservers
                .iter()
                .cloned()
                .map(|nameserver| Record::from_rdata(zone.clone(), ttl, RData::NS(NS(nameserver))))
                .collect();
            apexes.insert(origin.clone(), ZoneApex { soa, ns: apex_ns });
        }
        Self {
            catalog,
            ttl,
            zones: ZoneSet::new(zones),
            apexes,
            authoritative: true,
            origin: LowerName::from(Name::root()),
        }
    }

    /// Resolve one query into a class-free decision.
    async fn decide(&self, name: &LowerName, rtype: RecordType) -> Decision {
        let Some(origin) = self.zones.longest_match(name) else {
            return Decision::Skip;
        };
        let Some(apex) = self.apexes.get(origin) else {
            return Decision::Skip;
        };

        // `num_labels()` discounts a leading wildcard label, so equal counts
        // are not equality here: `*.zone.` would look like its own apex.
        if name == origin {
            return match rtype {
                RecordType::SOA => Decision::Positive(vec![apex.soa.as_ref().clone()]),
                RecordType::NS if !apex.ns.is_empty() => Decision::Positive(apex.ns.clone()),
                // The zone exists, so every other apex type is NODATA.
                _ => Decision::Negative(ResponseCode::NoError, Arc::clone(&apex.soa)),
            };
        }

        let Some(service) = service_name_from_name(name, origin) else {
            return Decision::Negative(ResponseCode::NXDomain, Arc::clone(&apex.soa));
        };

        // Every in-zone query reads the catalog, address type or not: without a
        // local copy this is the only way to tell an existing service (NODATA for
        // a type it does not serve) from an unknown one (NXDOMAIN).
        match self.catalog.instances(&service).await {
            CatalogAnswer::Instances(instances) => {
                // The service exists, but we only serve address records.
                if !matches!(rtype, RecordType::A | RecordType::AAAA) {
                    return Decision::Negative(ResponseCode::NoError, Arc::clone(&apex.soa));
                }
                let records = to_dns_records(name, &instances, self.ttl, rtype);
                if records.is_empty() {
                    // Service exists, but has no address of the requested family.
                    Decision::Negative(ResponseCode::NoError, Arc::clone(&apex.soa))
                } else {
                    Decision::Positive(records)
                }
            }
            CatalogAnswer::Unknown => {
                Decision::Negative(ResponseCode::NXDomain, Arc::clone(&apex.soa))
            }
            CatalogAnswer::Unavailable => Decision::Failure,
        }
    }

    /// Consume the authority into its chain entry. `authoritative` selects the
    /// configured mode; this is the constructor most call sites use.
    pub fn into_authority(mut self, authoritative: bool) -> Arc<dyn AuthorityHandler> {
        self.authoritative = authoritative;
        Arc::new(self)
    }
}

#[async_trait]
impl<C: ServiceCatalog + 'static> AuthorityHandler for NacosAuthority<C> {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match self.decide(name, record_type).await {
            Decision::Skip => LookupControlFlow::Skip,
            Decision::Positive(records) => enter_chain(
                self.authoritative,
                Ok(AuthorityResponse::Answer {
                    answers: records.into(),
                    additionals: Vec::new().into(),
                }),
            ),
            Decision::Negative(code, soa) => enter_chain(
                self.authoritative,
                Ok(AuthorityResponse::Negative {
                    response_code: code,
                    soa,
                    negative_ttl: self.ttl,
                }),
            ),
            Decision::Failure => enter_chain(
                self.authoritative,
                Err(LookupError::ResponseCode(ResponseCode::ServFail)),
            ),
        }
    }

    fn is_authoritative(&self) -> bool {
        self.authoritative
    }

    fn is_authoritative_for(&self, name: &LowerName) -> bool {
        self.authoritative && self.zones.contains(name)
    }
}

/// SOA for the zone apex.
///
/// The zone is synthesized from Nacos, so there is no real primary or serial:
/// `mname` is the first configured nameserver (the apex itself when the zone
/// defines none), `hostmaster.<zone>` is the RNAME and the configured record
/// TTL doubles as the negative-caching TTL.
fn build_soa_record(zone: &Name, ttl: u32, mname: &Name) -> Record {
    let admin = Name::from_ascii(format!("hostmaster.{zone}")).unwrap_or_default();
    let soa = SOA::new(mname.clone(), admin, 1, 3600, 600, 86400, ttl);
    Record::from_rdata(zone.clone(), ttl, RData::SOA(soa))
}

#[async_trait]
impl<C: ServiceCatalog + 'static> ZoneHandler for NacosAuthority<C> {
    fn zone_type(&self) -> ZoneType {
        ZoneType::Primary
    }

    fn metrics_label(&self) -> &'static str {
        doggy_dns_basic::PluginKind::Nacos.as_str()
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn origin(&self) -> &LowerName {
        &self.origin
    }

    async fn lookup(
        &self,
        name: &LowerName,
        rtype: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        match self.decide(name, rtype).await {
            Decision::Skip => LookupControlFlow::Skip,
            Decision::Positive(records) => LookupControlFlow::Break(Ok(AuthLookup::answers(
                LookupRecords::Section(records),
                None,
            ))),
            Decision::Negative(code, _) => LookupControlFlow::Break(Err(match code {
                ResponseCode::NoError => LookupError::NameExists,
                other => LookupError::ResponseCode(other),
            })),
            Decision::Failure => {
                // Inside the zone we are authoritative: never fall through to
                // native/forward, or internal names could leak upstream.
                LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
        }
    }

    async fn search(
        &self,
        request: &Request,
        lookup_options: LookupOptions,
    ) -> (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>) {
        doggy_dns_plugin::zone_handler::search_via_lookup(self, request, lookup_options).await
    }

    async fn nsec_records(
        &self,
        _name: &LowerName,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }
}
