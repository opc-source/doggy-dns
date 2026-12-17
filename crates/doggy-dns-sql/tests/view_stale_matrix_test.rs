#![allow(clippy::disallowed_methods)]

//! Cross-feature matrix at the lazy SQL zone: view x TTL/stale. The cache key
//! carries the view, so one view's expiry, refresh attempt or stale fallback
//! never advances or leaks into another view's entry.

use async_trait::async_trait;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::lazy::{LazyZoneConfig, LazyZoneHandler};
use doggy_dns_sql::{LoadMode, LookupResult, SourceHealth, ZoneMetadata, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupOptions};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const ZONE: &str = "example.com.";
const DEFAULT_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const CITY_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);

struct ViewSource {
    city: u32,
    lookups: AtomicUsize,
    failing: AtomicBool,
}

impl ViewSource {
    fn new(city: u32) -> Arc<Self> {
        Arc::new(Self {
            city,
            lookups: AtomicUsize::new(0),
            failing: AtomicBool::new(false),
        })
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }

    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }

    fn ttl_for(&self, view: u32) -> u32 {
        if view == self.city { 10 } else { 1 }
    }
}

#[async_trait]
impl ZoneSource for ViewSource {
    async fn lookup(
        &self,
        _origin: &LowerName,
        view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.failing.load(Ordering::Relaxed) {
            anyhow::bail!("unavailable");
        }
        let response = if record_type == RecordType::A {
            let ip = if view == self.city {
                CITY_IP
            } else {
                DEFAULT_IP
            };
            AuthorityResponse::Answer {
                answers: vec![Record::from_rdata(
                    Name::from(name.clone()),
                    self.ttl_for(view),
                    RData::A(A(ip)),
                )]
                .into(),
                additionals: Vec::new().into(),
            }
        } else {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                soa: Arc::new(soa()),
            }
        };
        Ok(LookupResult {
            serial: 1,
            response,
        })
    }
}

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

fn soa() -> Record {
    let origin = Name::from_str(ZONE).expect("valid zone");
    let admin = Name::from_str("hostmaster.example.com.").expect("valid admin");
    Record::from_rdata(
        origin.clone(),
        60,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, 60)),
    )
}

fn metadata(views: &ViewCatalog) -> ZoneMetadata {
    let mut cuts: HashMap<String, HashSet<LowerName>> = HashMap::new();
    cuts.insert("default".to_string(), HashSet::new());
    cuts.insert(
        views
            .name(views.id("city").expect("city exists"))
            .to_string(),
        HashSet::new(),
    );
    let origin = Name::from_str(ZONE).expect("valid zone");
    let soa = match &soa().data {
        RData::SOA(data) => data.clone(),
        _ => unreachable!("soa helper always returns SOA"),
    };
    ZoneMetadata::new(origin, 60, soa, Arc::new(cuts), true, LoadMode::Lazy)
}

struct Harness {
    handler: LazyZoneHandler,
    source: Arc<ViewSource>,
    city: u32,
}

fn harness() -> Harness {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .expect("compile views"),
    );
    let city = views.id("city").expect("city exists");
    let source = ViewSource::new(city);
    let handler = LazyZoneHandler::new(
        lower(ZONE),
        source.clone(),
        metadata(&views),
        LazyZoneConfig {
            max_stale: Duration::from_secs(60),
            min_cache_ttl: Duration::ZERO,
            ..LazyZoneConfig::default()
        },
        Arc::new(SourceHealth::default()),
        views,
    );
    Harness {
        handler,
        source,
        city,
    }
}

async fn lookup(
    handler: &LazyZoneHandler,
    view: u32,
    qname: &str,
) -> LookupControlFlow<AuthorityResponse> {
    handler
        .lookup(
            &lower(qname),
            RecordType::A,
            None,
            LookupOptions::default(),
            view,
        )
        .await
}

fn answered_ip(outcome: LookupControlFlow<AuthorityResponse>) -> Ipv4Addr {
    match outcome {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. }))
        | LookupControlFlow::Continue(Ok(AuthorityResponse::Answer { answers, .. })) => answers
            .iter()
            .find_map(|record| match &record.data {
                RData::A(A(ip)) => Some(*ip),
                _ => None,
            })
            .expect("an A answer"),
        other => panic!("expected an answer, got {other}"),
    }
}

#[tokio::test(start_paused = true)]
async fn view_x_stale_matrix_serves_each_view_from_its_own_stale_entry() {
    let harness = harness();
    let name = "www.example.com.";

    assert_eq!(
        answered_ip(lookup(&harness.handler, DEFAULT_VIEW_ID, name).await),
        DEFAULT_IP
    );
    assert_eq!(
        answered_ip(lookup(&harness.handler, harness.city, name).await),
        CITY_IP
    );
    assert_eq!(
        harness.source.lookups(),
        2,
        "each view is a separate cache entry"
    );

    // Both entries are expired (default 1s, city 10s) while inside max_stale;
    // with the source failing, each view keeps serving its own stale answer
    // and each view makes its own bounded refresh attempt.
    tokio::time::advance(Duration::from_secs(11)).await;
    harness.source.set_failing(true);
    assert_eq!(
        answered_ip(lookup(&harness.handler, DEFAULT_VIEW_ID, name).await),
        DEFAULT_IP
    );
    assert_eq!(
        answered_ip(lookup(&harness.handler, harness.city, name).await),
        CITY_IP
    );
    assert_eq!(harness.source.lookups(), 4);
}

#[tokio::test(start_paused = true)]
async fn view_x_ttl_matrix_refreshes_only_the_expired_view() {
    let harness = harness();
    let name = "www.example.com.";

    assert_eq!(
        answered_ip(lookup(&harness.handler, DEFAULT_VIEW_ID, name).await),
        DEFAULT_IP
    );
    assert_eq!(
        answered_ip(lookup(&harness.handler, harness.city, name).await),
        CITY_IP
    );
    assert_eq!(harness.source.lookups(), 2);

    // default has a 1s TTL, city a 10s one: at 1.5s only default's entry is
    // due for a refresh; the city entry stays fresh and is not re-read.
    tokio::time::advance(Duration::from_millis(1500)).await;
    assert_eq!(
        answered_ip(lookup(&harness.handler, DEFAULT_VIEW_ID, name).await),
        DEFAULT_IP
    );
    assert_eq!(harness.source.lookups(), 3);
    assert_eq!(
        answered_ip(lookup(&harness.handler, harness.city, name).await),
        CITY_IP
    );
    assert_eq!(
        harness.source.lookups(),
        3,
        "a fresh city entry is not refreshed just because default expired"
    );

    // Advancing past the city TTL now refreshes the city entry alone.
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(
        answered_ip(lookup(&harness.handler, harness.city, name).await),
        CITY_IP
    );
    assert_eq!(harness.source.lookups(), 4);
}

#[tokio::test(start_paused = true)]
async fn failed_admin_refresh_keeps_both_view_revisions() {
    let h = harness();
    let name = "www.example.com.";
    for view in [DEFAULT_VIEW_ID, h.city] {
        answered_ip(lookup(&h.handler, view, name).await);
    }
    h.source.set_failing(true);
    assert!(matches!(
        doggy_dns_sql::refresh_lookup(lookup(&h.handler, h.city, name)).await,
        LookupControlFlow::Break(Err(_))
    ));
    assert_eq!(
        answered_ip(lookup(&h.handler, DEFAULT_VIEW_ID, name).await),
        DEFAULT_IP
    );
    assert_eq!(answered_ip(lookup(&h.handler, h.city, name).await), CITY_IP);
    assert_eq!(h.source.lookups(), 3);
}
