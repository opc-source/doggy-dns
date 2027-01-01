//! Nacos-backed authority: the zone set, its apex data, and the chain adapter.

use crate::mapping::{service_name_from_name, to_dns_records, to_weighted_records};
use crate::watcher::CachedInstance;
use async_trait::async_trait;
use doggy_dns_plugin::authority::AuthorityHandler;
use doggy_dns_plugin::explain::{
    AuthorityExplain, CacheExplain, ExplainDetail, NacosExplain, ResultExplain,
};
use doggy_dns_plugin::naming::response_status_name;
use doggy_dns_plugin::response::{AuthorityResponse, enter_chain};
use doggy_dns_plugin::zone_scope::ZoneSet;
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{NS, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::server::RequestInfo;
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

/// What a [`ServiceCatalog`] knows about one service.
#[derive(Debug, Clone)]
pub enum CatalogAnswer {
    /// The service exists with at least one usable instance. The production
    /// watcher maps a confirmed empty list, or one with no parseable address,
    /// to [`Self::Unknown`] (NXDOMAIN) per the Nacos contract; a custom catalog
    /// that returns an empty list is still answered as NODATA. A known service
    /// lacking the queried family is NODATA.
    Instances(Arc<[CachedInstance]>),
    /// The catalog does not know the name (authoritative NXDOMAIN).
    Unknown,
    /// The catalog could not answer because its backend failed. Never report
    /// this as a negative: a client would cache NXDOMAIN through the outage.
    Unavailable,
}

/// Read-only catalog evidence for `explain`.
///
/// `peek` must not touch ledger timestamps, caches, subscriptions or Nacos.
#[derive(Debug, Clone)]
pub enum CatalogPeek {
    /// The decision is backed by a cached snapshot; cache state is `hit`.
    Cached(CatalogAnswer),
    /// The catalog decides locally without consulting a cache.
    Local(CatalogAnswer),
    /// No local evidence exists; a real lookup would read Nacos (cache miss).
    Miss,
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

    /// Read-only evidence for [`AuthorityHandler::explain`]; the default has
    /// none, so an unimplemented catalog reports a cache miss rather than
    /// risking a side effect.
    fn peek(&self, _service: &str) -> impl Future<Output = CatalogPeek> + Send {
        std::future::ready(CatalogPeek::Miss)
    }
}

/// Apex data for one configured zone, built once.
struct ZoneApex {
    soa: Arc<Record>,
    ns: Vec<Record>,
}

impl ZoneApex {
    fn decision(&self, rtype: RecordType) -> Decision {
        match rtype {
            RecordType::SOA => Decision::Positive(vec![self.soa.as_ref().clone()]),
            RecordType::NS if !self.ns.is_empty() => Decision::Positive(self.ns.clone()),
            // The zone exists, so every other apex type is NODATA.
            _ => Decision::Negative(ResponseCode::NoError, Arc::clone(&self.soa)),
        }
    }
}

/// One answer decision, before the class (AA/RA, SOA attachment) is applied.
enum Decision {
    /// The name is outside every configured zone.
    Skip,
    /// A positive answer in the answer section.
    Positive(Vec<Record>),
    /// A positive weighted A/AAAA answer with weights aligned to `answers`.
    Weighted {
        answers: Vec<Record>,
        weights: Vec<u32>,
    },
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
            return apex.decision(rtype);
        }

        let Some(service) = service_name_from_name(name, origin) else {
            return Decision::Negative(ResponseCode::NXDomain, Arc::clone(&apex.soa));
        };

        // Every in-zone query reads the catalog, address type or not: without a
        // local copy this is the only way to tell an existing service (NODATA for
        // a type it does not serve) from an unknown one (NXDOMAIN).
        let answer = self.catalog.instances(&service).await;
        self.decide_catalog_answer(name, rtype, &apex.soa, answer)
    }

    fn decide_catalog_answer(
        &self,
        name: &LowerName,
        rtype: RecordType,
        soa: &Arc<Record>,
        answer: CatalogAnswer,
    ) -> Decision {
        match answer {
            CatalogAnswer::Instances(instances) => {
                self.decide_instances(name, rtype, soa, &instances)
            }
            CatalogAnswer::Unknown => Decision::Negative(ResponseCode::NXDomain, Arc::clone(soa)),
            CatalogAnswer::Unavailable => Decision::Failure,
        }
    }

    fn decide_instances(
        &self,
        name: &LowerName,
        rtype: RecordType,
        soa: &Arc<Record>,
        instances: &[CachedInstance],
    ) -> Decision {
        // The service exists, but we only serve address records.
        if !matches!(rtype, RecordType::A | RecordType::AAAA) {
            return Decision::Negative(ResponseCode::NoError, Arc::clone(soa));
        }
        if instances.iter().any(|instance| instance.weighted) {
            let (answers, weights) = to_weighted_records(name, instances, self.ttl, rtype);
            if answers.is_empty() || weights.iter().all(|&weight| weight == 0) {
                // The family has no records or every weight is zero.
                Decision::Negative(ResponseCode::NoError, Arc::clone(soa))
            } else {
                Decision::Weighted { answers, weights }
            }
        } else {
            let records = to_dns_records(name, instances, self.ttl, rtype);
            if records.is_empty() {
                // Service exists, but has no address of the requested family.
                Decision::Negative(ResponseCode::NoError, Arc::clone(soa))
            } else {
                Decision::Positive(records)
            }
        }
    }

    fn explain_decision(
        &self,
        origin: &LowerName,
        decision: Decision,
        cache: Option<CacheExplain>,
        weighted: Option<bool>,
    ) -> AuthorityExplain {
        let (result, reason) = match decision {
            Decision::Skip => (None, None),
            Decision::Positive(_) | Decision::Weighted { .. } => (
                Some(ResultExplain {
                    status: "NOERROR".to_string(),
                    aa: self.authoritative,
                    ra: !self.authoritative,
                }),
                None,
            ),
            Decision::Negative(code, _) if self.authoritative => (
                Some(ResultExplain {
                    status: response_status_name(code, false).into_owned(),
                    aa: true,
                    ra: false,
                }),
                None,
            ),
            Decision::Negative(_, _) => (None, Some("overlay_negative_skip")),
            Decision::Failure => (None, Some("lookup_error")),
        };
        AuthorityExplain {
            matched_zone: Some(origin.clone()),
            authoritative: Some(self.authoritative),
            detail: ExplainDetail::Nacos(NacosExplain {
                cache,
                result,
                weighted,
            }),
            reason,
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
            Decision::Weighted { answers, weights } => enter_chain(
                self.authoritative,
                Ok(AuthorityResponse::Weighted {
                    answers: answers.into(),
                    additionals: Vec::new().into(),
                    start: 0,
                    weights: weights.into(),
                    overlay: false,
                }),
            ),
            Decision::Negative(code, soa) => enter_chain(
                self.authoritative,
                Ok(AuthorityResponse::Negative {
                    response_code: code,
                    soa,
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

    async fn explain(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _view: u32,
    ) -> Option<AuthorityExplain> {
        let origin = self.zones.longest_match(name)?;
        let apex = self.apexes.get(origin)?;
        if name == origin {
            return Some(self.explain_decision(origin, apex.decision(record_type), None, None));
        }
        let Some(service) = service_name_from_name(name, origin) else {
            return Some(self.explain_decision(
                origin,
                Decision::Negative(ResponseCode::NXDomain, Arc::clone(&apex.soa)),
                None,
                None,
            ));
        };
        let (answer, cache) = match self.catalog.peek(&service).await {
            CatalogPeek::Miss => {
                return Some(AuthorityExplain {
                    matched_zone: Some(origin.clone()),
                    authoritative: Some(self.authoritative),
                    detail: ExplainDetail::Nacos(NacosExplain {
                        cache: Some(CacheExplain {
                            state: "miss",
                            remaining_ttl_secs: None,
                        }),
                        result: None,
                        weighted: None,
                    }),
                    reason: Some("cache_miss"),
                });
            }
            CatalogPeek::Cached(answer) => (
                answer,
                Some(CacheExplain {
                    state: "hit",
                    remaining_ttl_secs: None,
                }),
            ),
            CatalogPeek::Local(answer) => (answer, None),
        };
        let decision = self.decide_catalog_answer(name, record_type, &apex.soa, answer);
        let weighted = match &decision {
            Decision::Weighted { .. } => Some(true),
            Decision::Positive(_) => Some(false),
            _ => None,
        };
        Some(self.explain_decision(origin, decision, cache, weighted))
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
