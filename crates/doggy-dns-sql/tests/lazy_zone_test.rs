#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::explain::{AuthorityExplain, ExplainDetail, SqlExplain};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::lazy::{LazyZoneConfig, LazyZoneHandler};
use doggy_dns_sql::{LoadMode, LookupResult, SourceHealth, ZoneMetadata, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, NS, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

type ResponseFn = dyn Fn(&LowerName, RecordType) -> AuthorityResponse + Send + Sync;

struct FakeSource {
    lookups: AtomicUsize,
    serial: AtomicU32,
    failing: AtomicBool,
    blocked: AtomicBool,
    entered: AtomicUsize,
    gate: tokio::sync::Semaphore,
    response: Arc<ResponseFn>,
    requests: std::sync::Mutex<Vec<(LowerName, RecordType)>>,
}

impl FakeSource {
    fn new(
        serial: u32,
        response: impl Fn(&LowerName, RecordType) -> AuthorityResponse + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            lookups: AtomicUsize::new(0),
            serial: AtomicU32::new(serial),
            failing: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            gate: tokio::sync::Semaphore::new(0),
            response: Arc::new(response),
            requests: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }

    fn set_serial(&self, serial: u32) {
        self.serial.store(serial, Ordering::Relaxed);
    }

    fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }

    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::Relaxed);
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::Relaxed)
    }

    fn release(&self) {
        self.gate.add_permits(16);
    }

    fn requests(&self) -> Vec<(LowerName, RecordType)> {
        self.requests.lock().expect("requests lock").clone()
    }
}

#[async_trait]
impl ZoneSource for FakeSource {
    async fn lookup(
        &self,
        _origin: &LowerName,
        _view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult> {
        // Counted before the failure check: a failed attempt is still an attempt.
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.failing.load(Ordering::Relaxed) {
            anyhow::bail!("unavailable");
        }
        if self.blocked.load(Ordering::Relaxed) {
            self.entered.fetch_add(1, Ordering::Relaxed);
            let _ = self.gate.acquire().await;
        }
        self.requests
            .lock()
            .expect("requests lock")
            .push((name.clone(), record_type));
        Ok(LookupResult {
            serial: self.serial.load(Ordering::Relaxed),
            response: (self.response)(name, record_type),
        })
    }
}

struct FailingSource;

#[async_trait]
impl ZoneSource for FailingSource {
    async fn lookup(
        &self,
        _origin: &LowerName,
        _view: u32,
        _name: &LowerName,
        _record_type: RecordType,
    ) -> anyhow::Result<LookupResult> {
        anyhow::bail!("unavailable")
    }
}

fn name(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

fn a_record(owner: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
}

fn soa(zone: &str, ttl: u32) -> Record {
    let origin = Name::from_str(zone).expect("valid zone");
    let admin = Name::from_str(&format!("hostmaster.{zone}")).expect("valid admin");
    Record::from_rdata(
        origin.clone(),
        ttl,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, ttl)),
    )
}

fn metadata(zone: &str, serial: u32, cuts: &[&str]) -> ZoneMetadata {
    metadata_with(zone, serial, cuts, true)
}

/// The same metadata with the DB column set to overlay (`authoritative = 0`).
fn overlay_metadata(zone: &str, serial: u32, cuts: &[&str]) -> ZoneMetadata {
    metadata_with(zone, serial, cuts, false)
}

fn metadata_with(zone: &str, serial: u32, cuts: &[&str], authoritative: bool) -> ZoneMetadata {
    let mut soa = match &soa(zone, 60).data {
        RData::SOA(data) => data.clone(),
        _ => unreachable!("soa helper always returns SOA"),
    };
    soa.serial = serial;
    ZoneMetadata::new(
        Name::from_str(zone).expect("valid zone"),
        60,
        soa,
        Arc::new(
            [(
                "default".to_string(),
                cuts.iter().map(|cut| name(cut)).collect::<HashSet<_>>(),
            )]
            .into_iter()
            .collect(),
        ),
        authoritative,
        LoadMode::Lazy,
    )
}

fn answer(name: &LowerName, record_type: RecordType) -> AuthorityResponse {
    if record_type == RecordType::A {
        AuthorityResponse::Answer {
            answers: vec![a_record(&name.to_string())].into(),
            additionals: Vec::new().into(),
        }
    } else {
        AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            soa: Arc::new(soa("example.com.", 60)),
        }
    }
}

fn referral() -> AuthorityResponse {
    AuthorityResponse::Referral {
        authorities: vec![Record::from_rdata(
            Name::from_str("sub.example.com.").expect("valid cut"),
            60,
            RData::NS(NS(Name::from_str("ns1.sub.example.com.").expect("valid ns"))),
        )]
        .into(),
        additionals: vec![a_record("ns1.sub.example.com.")].into(),
    }
}

async fn lookup(
    handler: &LazyZoneHandler,
    qname: &str,
    record_type: RecordType,
) -> LookupControlFlow<AuthorityResponse> {
    handler
        .lookup(
            &name(qname),
            record_type,
            None,
            LookupOptions::default(),
            DEFAULT_VIEW_ID,
        )
        .await
}

#[tokio::test]
async fn skips_names_outside_the_zone() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.other.com.", RecordType::A).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn same_serial_view_metadata_keeps_the_zone_mode() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    handler.apply_view_metadata(overlay_metadata("example.com.", 1, &[]));
    assert!(
        handler.is_authoritative(),
        "a view-only metadata refresh must not flip authoritative to overlay without a serial bump"
    );
}

#[tokio::test]
async fn answers_from_the_source() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an answer, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn answers_nodata_from_the_source() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "www.example.com.", RecordType::AAAA).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn names_below_a_cut_get_a_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.sub.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
    assert_eq!(
        source.requests(),
        vec![(name("sub.example.com."), RecordType::NS)]
    );
}

#[tokio::test]
async fn ds_at_a_cut_is_authoritative_nodata_without_the_source() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn a_stale_serial_is_not_served() {
    let source = FakeSource::new(6, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn a_failing_source_answers_servfail() {
    let source = Arc::new(FailingSource);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

fn a_record_ttl(owner: &str, ttl: u32) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        ttl,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2))),
    )
}

fn handler_with(
    source: Arc<FakeSource>,
    zone_metadata: ZoneMetadata,
    config: LazyZoneConfig,
) -> LazyZoneHandler {
    handler_with_health(
        source,
        zone_metadata,
        config,
        Arc::new(SourceHealth::default()),
    )
}

fn handler_with_health(
    source: Arc<FakeSource>,
    zone_metadata: ZoneMetadata,
    config: LazyZoneConfig,
    health: Arc<SourceHealth>,
) -> LazyZoneHandler {
    LazyZoneHandler::new(
        name("example.com."),
        source,
        zone_metadata,
        config,
        health,
        Arc::new(ViewCatalog::empty()),
    )
}

/// The common fixture: serial 1, no cuts, the canned `answer`.
fn default_handler(source: &Arc<FakeSource>) -> LazyZoneHandler {
    handler_with(
        Arc::clone(source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    )
}

#[tokio::test]
async fn a_repeated_query_hits_the_cache() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn different_qtypes_are_different_entries() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 2);
}

/// A and AAAA race their cold misses for a shared NXDOMAIN. Both read from the
/// source with no observed entry; the second commit must still be accepted
/// instead of turning a follower's retry into SERVFAIL.
#[tokio::test(start_paused = true)]
async fn concurrent_cold_nxdomain_misses_both_answer() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    source.set_blocked(true);
    // A zero negative TTL makes the first shared NXDOMAIN unusable in
    // `shared_answer`, so a superseded leader sends its follower through the
    // retry path rather than straight to the cached shared negative.
    let config = LazyZoneConfig {
        negative_ttl_cap: Some(0),
        ..LazyZoneConfig::default()
    };
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        config,
    ));
    let query = |record_type| {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move { lookup(&handler, "missing.example.com.", record_type).await })
    };
    let a_leader = query(RecordType::A);
    wait_for(|| source.entered() == 1).await;
    let a_follower = query(RecordType::A);
    wait_for(|| handler.stats().misses == 2).await;
    source.set_blocked(false);
    let aaaa = lookup(&handler, "missing.example.com.", RecordType::AAAA).await;
    source.release();

    for result in [
        aaaa,
        a_leader.await.expect("task"),
        a_follower.await.expect("task"),
    ] {
        match result {
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
                assert_eq!(response_code, ResponseCode::NXDomain)
            }
            other => panic!("expected NXDOMAIN for every concurrent cold miss, got {other}"),
        }
    }
}

#[tokio::test]
async fn nxdomain_is_shared_across_qtypes() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let handler = default_handler(&source);
    lookup(&handler, "missing.example.com.", RecordType::A).await;
    lookup(&handler, "missing.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn nodata_is_per_type() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::AAAA).await;
    lookup(&handler, "www.example.com.", RecordType::TXT).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test(start_paused = true)]
async fn ttl_zero_uses_the_min_cache_ttl() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 0)].into(),
        additionals: Vec::new().into(),
    });
    let config = LazyZoneConfig {
        min_cache_ttl: Duration::from_secs(10),
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);

    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1, "the 10s floor keeps the entry alive");

    tokio::time::advance(Duration::from_secs(6)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the floor expires after 10s");
}

#[tokio::test]
async fn the_entry_cap_evicts_the_least_recently_used() {
    let source = FakeSource::new(1, answer);
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "c.example.com.", RecordType::A).await;
    // LRU keeps `a` (touched second) and evicts `b`; FIFO would have evicted `a`.
    lookup(&handler, "a.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "a was not evicted when c arrived");
}

#[tokio::test]
async fn the_byte_budget_is_enforced() {
    let source = FakeSource::new(1, answer);
    let config = LazyZoneConfig {
        max_cache_bytes: 1,
        ..LazyZoneConfig::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "an entry over the byte budget is evicted"
    );
}

#[tokio::test]
async fn a_referral_is_cached_by_cut_not_by_qname() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    lookup(&handler, "b.sub.example.com.", RecordType::AAAA).await;
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn ds_nodata_at_a_cut_is_cached() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn ds_nodata_at_a_cut_clamps_the_soa_ttl() {
    // Record TTL 60, SOA MINIMUM 30: the carried SOA must be clamped to the
    // negative TTL the entry also expires at.
    let apex = Name::from_str("example.com.").expect("valid zone");
    let soa = SOA::new(
        apex.clone(),
        Name::from_str("hostmaster.example.com.").expect("valid admin"),
        1,
        3600,
        600,
        86400,
        30,
    );
    let zone_metadata = ZoneMetadata::new(
        apex,
        60,
        soa,
        Arc::new(
            [(
                "default".to_string(),
                [name("sub.example.com.")].into_iter().collect(),
            )]
            .into_iter()
            .collect(),
        ),
        true,
        LoadMode::Lazy,
    );
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(source, zone_metadata, LazyZoneConfig::default());

    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { soa, .. })) => {
            assert_eq!(soa.ttl, 30);
        }
        other => panic!("expected NODATA, got {other}"),
    }
}

#[tokio::test]
async fn an_error_negative_is_not_cached() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::ServFail,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let handler = default_handler(&source);

    for expected in [1, 2] {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(source.lookups(), expected, "an error must not be cached");
    }
}

fn with_stale(source: Arc<FakeSource>, max_stale: Duration) -> LazyZoneHandler {
    let config = LazyZoneConfig {
        max_stale,
        ..LazyZoneConfig::default()
    };
    handler_with(source, metadata("example.com.", 1, &[]), config)
}

fn one_second_answer(name: &LowerName, _: RecordType) -> AuthorityResponse {
    AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 1)].into(),
        additionals: Vec::new().into(),
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_entry_within_max_stale_is_served() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(2)).await;

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected stale answer, got {other}"),
    }
    assert_eq!(source.lookups(), 2, "the expired entry attempted a refresh");
}

#[tokio::test(start_paused = true)]
async fn refresh_timeout_cannot_extend_the_stale_window() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    let name = "www.example.com.";
    lookup(&handler, name, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    // Only one second of stale allowance remains when the 3s lookup starts.
    source.set_blocked(true);
    assert!(matches!(
        lookup(&handler, name, RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 2);
    assert_eq!(handler.stats().rejected_stale, 1);
    assert_eq!(handler.stats().stale_hits, 0);
}

#[tokio::test(start_paused = true)]
async fn healthy_source_refills_over_age_entry_on_first_query() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
    assert_eq!(handler.stats().rejected_stale, 0);
}

#[tokio::test(start_paused = true)]
async fn stale_beyond_max_stale_is_servfail() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(5));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(7)).await;
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "an over-age entry must try the source without stale fallback"
    );
    assert_eq!(handler.stats().rejected_stale, 1);
}

#[tokio::test(start_paused = true)]
async fn a_down_source_serves_stale_beyond_max_stale() {
    let source = FakeSource::new(1, one_second_answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(5),
            ..LazyZoneConfig::default()
        },
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;

    health.mark_down();
    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(7)).await;

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the cached answer during an outage, got {other}"),
    }
    assert_eq!(source.lookups(), 1, "an outage must not attempt the source");
    assert_eq!(handler.stats().rejected_stale, 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_backs_off() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = with_stale(source.clone(), Duration::from_secs(60));
    lookup(&handler, "www.example.com.", RecordType::A).await;
    source.set_failing(true);

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);

    tokio::time::advance(Duration::from_millis(500)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "inside the 1s backoff: no new attempt");

    tokio::time::advance(Duration::from_secs(1)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "after the backoff: one more attempt");
}

#[tokio::test]
async fn a_greater_serial_retires_the_previous_generation() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    assert_eq!(handler.epoch(), 1);
    assert_eq!(handler.serial(), 2);
    let stats = handler.stats();
    assert_eq!(stats.entries, 1, "the bump must not clear the cache");
    assert_eq!(stats.retired_entries, 1);
    assert!(stats.retired_bytes > 0);

    source.set_serial(2);
    source.set_failing(true);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the retired answer, got {other}"),
    }
    assert_eq!(handler.stats().retired_hits, 1);
    assert_eq!(
        source.lookups(),
        2,
        "a healthy source gets one refill attempt; the retired answer covers its failure"
    );
}

#[tokio::test]
async fn a_down_source_serves_the_retired_generation_after_a_bump() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the retired answer during an outage, got {other}"),
    }
    assert_eq!(
        source.lookups(),
        1,
        "the retired answer must not hit the source"
    );
    assert_eq!(handler.stats().retired_hits, 1);
}

#[tokio::test]
async fn a_down_source_does_not_serve_a_retired_nxdomain() {
    let source = FakeSource::new(1, |_, _| AuthorityResponse::Negative {
        response_code: ResponseCode::NXDomain,
        soa: Arc::new(soa("example.com.", 60)),
    });
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    assert!(matches!(
        lookup(&handler, "gone.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    assert!(matches!(
        lookup(&handler, "gone.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        1,
        "a retired negative must not be served or re-fetched"
    );
}

#[tokio::test]
async fn a_down_source_does_not_hit_the_source_on_a_cold_miss() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    health.mark_down();
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 0, "an outage must not attempt the source");
}

#[tokio::test]
async fn a_second_bump_drops_the_older_generation() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    lookup(&handler, "other.example.com.", RecordType::A).await;

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 3, &[]))
            .is_some()
    );
    source.set_serial(3);
    source.set_failing(true);
    health.mark_down();

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "only the two initial fills reached the source"
    );
}

#[tokio::test]
async fn a_down_source_serves_a_retired_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );

    lookup(&handler, "www.sub.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &["sub.example.com."]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    health.mark_down();

    match lookup(&handler, "www.sub.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. })) => {}
        other => panic!("expected the retired referral during an outage, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn flush_cache_clears_the_retired_generation() {
    let source = FakeSource::new(1, answer);
    let health = Arc::new(SourceHealth::default());
    let handler = handler_with_health(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::clone(&health),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    health.mark_down();

    CachePurge::clear_all(&handler);

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_healthy_source_bounds_the_retired_fallback() {
    let source = FakeSource::new(1, one_second_answer);
    let handler = handler_with(
        Arc::clone(&source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(5),
            ..LazyZoneConfig::default()
        },
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert!(
        handler
            .apply_metadata(metadata("example.com.", 2, &[]))
            .is_some()
    );
    source.set_serial(2);
    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(7)).await;

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "the healthy source gets one refill attempt"
    );
}

#[tokio::test]
async fn a_serial_rollback_is_rejected() {
    let source = FakeSource::new(5, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 5, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 4, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
    assert_eq!(handler.serial(), 5);
}

#[tokio::test]
async fn an_equal_serial_is_a_noop() {
    let source = FakeSource::new(3, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 3, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 3, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
}

#[tokio::test]
async fn a_wrapping_serial_is_an_increase() {
    let source = FakeSource::new(0xFFFF_FFFF, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 0xFFFF_FFFF, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 0, &[]))
            .is_some()
    );
    assert_eq!(handler.epoch(), 1);
}

#[tokio::test]
async fn a_half_range_serial_is_rejected() {
    // Exactly 2^31 apart: RFC 1982 leaves the ordering undefined, so the old
    // metadata stays like it does for a rollback.
    let source = FakeSource::new(0, answer);
    let handler = handler_with(
        source,
        metadata("example.com.", 0, &[]),
        LazyZoneConfig::default(),
    );

    assert!(
        handler
            .apply_metadata(metadata("example.com.", 0x8000_0000, &[]))
            .is_none()
    );
    assert_eq!(handler.epoch(), 0);
    assert_eq!(handler.serial(), 0);
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if predicate() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("condition was not reached");
}

#[tokio::test]
async fn concurrent_misses_share_one_source_call() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, "www.example.com.", RecordType::A).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(
            task.await.expect("task"),
            LookupControlFlow::Break(Ok(_))
        ));
    }
    assert_eq!(source.lookups(), 1, "only the leader queried the source");
}

#[tokio::test]
async fn the_inflight_limit_refuses_a_second_miss() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let config = LazyZoneConfig {
        max_inflight_lookups: 1,
        ..LazyZoneConfig::default()
    };
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        config,
    ));

    let first = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move { lookup(&handler, "www.example.com.", RecordType::A).await })
    };
    wait_for(|| source.entered() == 1).await;

    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        handler.stats().rejected_inflight,
        1,
        "the second miss was refused, not queued"
    );

    source.release();
    assert!(matches!(
        first.await.expect("task"),
        LookupControlFlow::Break(Ok(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_near_expiry_hit_refreshes_in_the_background() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    wait_for(|| source.lookups() == 2).await;

    tokio::time::advance(Duration::from_secs(2)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2, "the refreshed entry is still fresh");
}

#[tokio::test(start_paused = true)]
async fn a_failed_background_refresh_keeps_the_entry() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;

    source.set_failing(true);
    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;
    wait_for(|| source.lookups() == 2).await;
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("expected the cached answer, got {other}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_refresh_that_breaks_the_referral_contract_is_refused_and_not_cached() {
    let broken = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&broken);
    let source = FakeSource::new(1, move |name, rtype| {
        if flag.load(Ordering::Relaxed) {
            answer(name, rtype)
        } else {
            AuthorityResponse::Referral {
                authorities: vec![Record::from_rdata(
                    Name::from_str("sub.example.com.").expect("valid cut"),
                    1,
                    RData::NS(NS(Name::from_str("ns1.sub.example.com.").expect("valid ns"))),
                )]
                .into(),
                additionals: vec![a_record_ttl("ns1.sub.example.com.", 1)].into(),
            }
        }
    });
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    broken.store(true, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(2)).await;

    for expected in [2, 3] {
        assert!(matches!(
            lookup(&handler, "a.sub.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(
            source.lookups(),
            expected,
            "the bad answer must not be cached"
        );
    }
}

#[tokio::test]
async fn concurrent_referral_misses_all_answer() {
    let source = FakeSource::new(1, |_, _| referral());
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for qname in [
        "a.sub.example.com.",
        "b.sub.example.com.",
        "c.sub.example.com.",
    ] {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, qname, RecordType::A).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(
            task.await.expect("task"),
            LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
        ));
    }
    assert_eq!(source.lookups(), 1, "followers reuse the leader's referral");
}

use doggy_dns_plugin::cache_purge::CachePurge;

#[tokio::test]
async fn clear_all_drops_every_entry() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    CachePurge::clear_all(&handler);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn clear_name_drops_only_that_name() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.example.com.", RecordType::A).await;
    lookup(&handler, "b.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 3, "only a was dropped");
}

#[tokio::test]
async fn clear_name_under_a_cut_drops_the_referral() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;

    CachePurge::clear_name(
        &handler,
        &Name::from_str("a.sub.example.com.").expect("valid name"),
        &[RecordType::A],
    );

    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn stats_count_hits_and_misses() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    lookup(&handler, "www.example.com.", RecordType::A).await;
    lookup(&handler, "www.example.com.", RecordType::A).await;

    let stats = handler.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
}

#[tokio::test]
async fn stats_count_cut_paths() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    // Cold referral miss, then a referral hit.
    lookup(&handler, "a.sub.example.com.", RecordType::A).await;
    lookup(&handler, "b.sub.example.com.", RecordType::A).await;
    let stats = handler.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);

    // DS at the cut: first synthesized (miss), then served from cache (hit).
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    lookup(&handler, "sub.example.com.", RecordType::DS).await;
    let stats = handler.stats();
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.hits, 2);
    assert_eq!(source.lookups(), 1, "DS at a cut never reaches the source");
}

#[tokio::test]
async fn overlay_positive_returns_overlay_not_answer() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());
    assert!(!handler.is_authoritative());
    assert!(!handler.stats().authoritative);

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { answers, .. })) => {
            assert_eq!(answers.len(), 1);
        }
        other => panic!("expected an overlay answer, got {other}"),
    }
    assert_eq!(source.lookups(), 1);
}

#[tokio::test]
async fn overlay_negative_falls_through() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    // `answer` returns NODATA for anything but A.
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Skip
    ));
}

/// An overlay caches its negatives, but only as a fall-through marker: a
/// repeated lookup skips again without asking the source, and the cached
/// negative never reaches a client.
#[tokio::test]
async fn overlay_negative_hits_do_not_reach_clients() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    // `answer` returns NODATA for anything but A.
    for _ in 0..2 {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::AAAA).await,
            LookupControlFlow::Skip
        ));
    }
    assert_eq!(
        source.lookups(),
        1,
        "the second lookup read the cached fall-through marker"
    );
}

/// The leader stores its negative, so a follower that wakes after it must read
/// that entry and skip like the leader instead of answering `SERVFAIL`.
#[tokio::test]
async fn overlay_negatives_are_shared_by_singleflight() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = Arc::new(handler_with(
        source.clone(),
        zone_metadata,
        LazyZoneConfig::default(),
    ));

    let mut tasks = Vec::new();
    for _ in 0..2 {
        let handler = Arc::clone(&handler);
        tasks.push(tokio::spawn(async move {
            lookup(&handler, "www.example.com.", RecordType::AAAA).await
        }));
    }

    wait_for(|| source.entered() == 1).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    source.release();

    for task in tasks {
        assert!(matches!(task.await.expect("task"), LookupControlFlow::Skip));
    }
    assert_eq!(
        source.lookups(),
        1,
        "the follower reused the leader's negative marker"
    );
}

/// Negative caching is internal: a cached positive still breaks as `Overlay`
/// on every hit.
#[tokio::test]
async fn overlay_positive_hits_stay_overlay() {
    let zone_metadata = overlay_metadata("example.com.", 1, &[]);
    let source = FakeSource::new(1, answer);
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    for _ in 0..2 {
        assert!(matches!(
            lookup(&handler, "www.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. }))
        ));
    }
    assert_eq!(source.lookups(), 1, "the positive entry is cached");
}

#[tokio::test]
async fn overlay_source_failure_is_provisional() {
    let handler = LazyZoneHandler::new(
        name("example.com."),
        Arc::new(FailingSource),
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

#[tokio::test]
async fn overlay_referral_still_breaks() {
    let zone_metadata = overlay_metadata("example.com.", 1, &["sub.example.com."]);
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(source.clone(), zone_metadata, LazyZoneConfig::default());

    assert!(matches!(
        lookup(&handler, "www.sub.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
    ));
}

/// The mode travels with the metadata: a serial bump that flips the column
/// changes the classification on the next lookup, config untouched.
#[tokio::test]
async fn applying_metadata_flips_the_mode_on_the_next_lookup() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    assert!(handler.is_authoritative());

    assert!(
        handler
            .apply_metadata(overlay_metadata("example.com.", 2, &[]))
            .is_some()
    );
    assert!(!handler.is_authoritative());
    assert!(!handler.stats().authoritative);
    source.set_serial(2);

    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Overlay { .. })) => {}
        other => panic!("expected an overlay answer after the flip, got {other}"),
    }
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Skip
    ));
}

#[tokio::test]
async fn authoritative_negative_is_still_a_break() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    assert!(handler.is_authoritative());

    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::AAAA).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
    ));
}

/// A writer's commit moves the source serial before the poll moves the cached
/// metadata. The read is newer than the metadata, so it must answer instead of
/// opening a SERVFAIL window on every cache miss.
#[tokio::test]
async fn a_newer_read_is_answered_instead_of_a_servfail_window() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);

    source.set_serial(2);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("a newer read must answer, got {other}"),
    }
    assert_eq!(
        handler.serial(),
        1,
        "metadata catches up on the poll, not inline"
    );

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1, "the accepted answer was cached");
}

/// A read behind the cached serial is a rollback: it must not be served, and a
/// miss after it answers SERVFAIL until the writer moves the serial forward.
#[tokio::test]
async fn a_rolled_back_serial_is_servfail() {
    let source = FakeSource::new(5, answer);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 5, &[]),
        LazyZoneConfig::default(),
    );
    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(source.lookups(), 1);

    source.set_serial(4);
    assert!(matches!(
        lookup(&handler, "other.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(source.lookups(), 3, "two attempts, then SERVFAIL");
}

/// RFC 1982 leaves exactly 2^31 unorderable, so the lookup path must treat it
/// like a rollback: retry once, then SERVFAIL. `apply_metadata` covers the
/// refresh path; this pins `fetch_checked`.
#[tokio::test]
async fn a_half_range_serial_on_the_lookup_path_is_servfail() {
    let source = FakeSource::new(0, answer);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 0, &[]),
        LazyZoneConfig::default(),
    );

    source.set_serial(0x8000_0000);
    assert!(matches!(
        lookup(&handler, "www.example.com.", RecordType::A).await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        source.lookups(),
        2,
        "exactly 2^31 apart is ordered neither way"
    );
}

/// Dropping a singleflight leader must remove its entry, so the next query for
/// the same key starts a fresh fetch instead of waiting on a dead channel.
#[tokio::test]
async fn a_cancelled_leader_does_not_wedge_the_key() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    source.set_blocked(true);

    let mut pending = Box::pin(lookup(&handler, "www.example.com.", RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() > 0) => {}
        _ = &mut pending => panic!("the lookup must block on the source"),
    }
    drop(pending);

    source.set_blocked(false);
    match lookup(&handler, "www.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("a fresh lookup must not inherit the dropped flight, got {other}"),
    }
}

/// `flush_cache` bumps the epoch, so a fetch that started before it answers but
/// does not re-insert the entry the purge just dropped.
#[tokio::test]
async fn a_purge_is_not_undone_by_an_in_flight_lookup() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    source.set_blocked(true);

    let mut pending = Box::pin(lookup(&handler, "www.example.com.", RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() > 0) => {}
        _ = &mut pending => panic!("the lookup must block on the source"),
    }

    CachePurge::clear_all(&handler);
    source.set_blocked(false);
    source.release();
    match pending.await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. })) => {}
        other => panic!("the in-flight lookup still answers, got {other}"),
    }

    lookup(&handler, "www.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "the purged key must not have been re-inserted"
    );
}

fn chained_source(code: ResponseCode) -> Arc<FakeSource> {
    FakeSource::new(1, move |name, _| AuthorityResponse::ChainedNegative {
        response_code: code,
        answers: vec![Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::CNAME(hickory_proto::rr::rdata::CNAME(
                Name::from_str("missing.example.com.").expect("target"),
            )),
        )]
        .into(),
        soa: Arc::new(soa("example.com.", 60)),
    })
}

#[tokio::test]
async fn chained_negatives_are_cached_per_query_type() {
    let source = chained_source(ResponseCode::NXDomain);
    let handler = default_handler(&source);
    for qtype in [
        RecordType::A,
        RecordType::A,
        RecordType::AAAA,
        RecordType::AAAA,
    ] {
        match lookup(&handler, "alias.example.com.", qtype).await {
            LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
                response_code,
                answers,
                ..
            })) => {
                assert_eq!(response_code, ResponseCode::NXDomain);
                assert_eq!(answers[0].record_type(), RecordType::CNAME);
            }
            _ => panic!("expected chained negative"),
        }
    }
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn chained_error_is_not_cached() {
    let source = chained_source(ResponseCode::ServFail);
    let handler = default_handler(&source);
    for expected in [1, 2] {
        assert!(matches!(
            lookup(&handler, "alias.example.com.", RecordType::A).await,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(source.lookups(), expected);
    }
}

#[tokio::test]
async fn small_cache_follower() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_cache_bytes: 1,
            ..Default::default()
        },
    );
    let (a, b, _) = tokio::join!(
        lookup(&handler, "www.example.com.", RecordType::A),
        lookup(&handler, "www.example.com.", RecordType::A),
        async {
            tokio::task::yield_now().await;
            source.release()
        }
    );
    assert_eq!(source.lookups(), 1);
    for item in [a, b] {
        assert!(matches!(
            item,
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        ));
    }
}

#[tokio::test]
async fn uncacheable_answer_preserves_other_names() {
    let source = FakeSource::new(1, |owner, qtype| {
        if owner == &name("large.example.com.") {
            let records = (1..=32)
                .map(|i| {
                    Record::from_rdata(
                        Name::from(owner.clone()),
                        60,
                        RData::A(A(Ipv4Addr::new(192, 0, 2, i))),
                    )
                })
                .collect::<Vec<_>>();
            AuthorityResponse::Answer {
                answers: records.into(),
                additionals: [].into(),
            }
        } else {
            answer(owner, qtype)
        }
    });
    let config = LazyZoneConfig {
        max_cache_bytes: 1024,
        ..Default::default()
    };
    let handler = handler_with(source.clone(), metadata("example.com.", 1, &[]), config);
    lookup(&handler, "small.example.com.", RecordType::A).await;
    assert_eq!(handler.stats().entries, 1);
    lookup(&handler, "large.example.com.", RecordType::A).await;
    lookup(&handler, "small.example.com.", RecordType::A).await;
    assert_eq!(
        source.lookups(),
        2,
        "a single oversize answer evicted the small entry"
    );
}

#[tokio::test(start_paused = true)]
async fn queued_refresh_cannot_install_parent_data_under_a_new_delegation() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    let name = "ns.child.example.com.";
    lookup(&handler, name, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    lookup(&handler, name, RecordType::A).await;
    // The refresh is queued on this runtime, but has not read the source.
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &["child.example.com."]));
    tokio::task::yield_now().await;
    assert_eq!(source.lookups(), 1);
    assert_eq!(handler.stats().entries, handler.stats().retired_entries);
}

#[tokio::test(start_paused = true)]
async fn an_inflight_refresh_cannot_remove_a_retired_answer() {
    let source = FakeSource::new(1, |name, _| AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 10)].into(),
        additionals: Vec::new().into(),
    });
    let handler = default_handler(&source);
    let owner = "www.example.com.";
    lookup(&handler, owner, RecordType::A).await;
    tokio::time::advance(Duration::from_secs(9)).await;
    source.set_blocked(true);
    lookup(&handler, owner, RecordType::A).await;
    wait_for(|| source.entered() == 1).await;
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &[]));
    source.release();
    wait_for(|| handler.stats().refreshes == 1).await;
    assert_eq!(handler.stats().retired_entries, 1);
    source.set_failing(true);
    lookup(&handler, owner, RecordType::A).await;
    assert_eq!(handler.stats().retired_hits, 1);
}

#[tokio::test]
async fn a_new_epoch_does_not_join_a_previous_lookup() {
    for (purge, delegated) in [(false, false), (true, false), (false, true), (true, true)] {
        let cuts: &[&str] = if delegated {
            &["sub.example.com."]
        } else {
            &[]
        };
        let source = FakeSource::new(1, move |name, ty| {
            if delegated {
                referral()
            } else {
                answer(name, ty)
            }
        });
        let handler = handler_with(
            source.clone(),
            metadata("example.com.", 1, cuts),
            LazyZoneConfig::default(),
        );
        let owner = "www.sub.example.com.";
        source.set_blocked(true);
        let mut old = Box::pin(lookup(&handler, owner, RecordType::A));
        tokio::select! {
            () = wait_for(|| source.entered() > 0) => {}
            _ = &mut old => panic!("the first lookup must block"),
        }
        if purge {
            CachePurge::clear_all(&handler);
        } else {
            source.set_serial(2);
            handler.apply_metadata(metadata("example.com.", 2, cuts));
        }
        source.set_blocked(false);
        let fresh = lookup(&handler, owner, RecordType::A);
        let finish = async {
            source.release();
            old.await
        };
        let (later, earlier) = tokio::join!(biased; fresh, finish);
        for result in [later, earlier, lookup(&handler, owner, RecordType::A).await] {
            assert!(matches!(
                (delegated, result),
                (
                    false,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
                ) | (
                    true,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. }))
                )
            ));
        }
        assert_eq!(source.lookups(), 2, "one fetch per epoch, purge={purge}");
    }
}

#[tokio::test(start_paused = true)]
async fn late_refresh_cannot_replace_or_back_off_a_newer_nxdomain() {
    for timeout in [false, true] {
        let source = FakeSource::new(1, |name, ty| {
            if ty == RecordType::A {
                return answer(name, ty);
            }
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 3)),
            }
        });
        let handler = default_handler(&source);
        let owner = "missing.example.com.";
        lookup(&handler, owner, RecordType::AAAA).await;
        tokio::time::advance(Duration::from_millis(2500)).await;
        // A and AAAA refresh independently but share the same NXDOMAIN key.
        source.set_blocked(true);
        lookup(&handler, owner, RecordType::A).await;
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        lookup(&handler, owner, RecordType::AAAA).await;
        wait_for(|| handler.stats().refreshes == 1).await;
        if timeout {
            tokio::time::advance(Duration::from_secs(3)).await;
            wait_for(|| handler.stats().failures == 1).await;
        } else {
            source.release();
            wait_for(|| handler.stats().refreshes == 2).await;
        }
        let result = lookup(&handler, owner, RecordType::AAAA).await;
        assert!(matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative { .. }))
        ));
        assert_eq!(source.lookups(), if timeout { 4 } else { 3 });
    }
}

#[tokio::test]
async fn admin_refresh_waits_for_the_zone_permit() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..LazyZoneConfig::default()
        },
    );
    let (a, aaaa, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::A)),
        doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 1).await;
            source.release();
        }
    );
    assert!(matches!(a, LookupControlFlow::Break(Ok(_))));
    assert!(matches!(aaaa, LookupControlFlow::Break(Ok(_))));
    assert_eq!(handler.stats().rejected_inflight, 0);
}

#[tokio::test(start_paused = true)]
async fn client_miss_does_not_wait_for_queued_admin_refresh() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..Default::default()
        },
    );
    let first = lookup(&handler, "busy.example.com.", RecordType::A);
    let second =
        doggy_dns_sql::refresh_lookup(lookup(&handler, "queued.example.com.", RecordType::A));
    let client = async {
        assert_eq!(source.entered(), 1);
        let result = lookup(&handler, "queued.example.com.", RecordType::A).await;
        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
        assert_eq!(handler.stats().rejected_inflight, 1);
    };
    tokio::select! {
        biased;
        _ = first => panic!("first query should still hold the permit"),
        _ = second => panic!("admin should be queued"),
        _ = client => {}
        _ = tokio::time::sleep(Duration::from_millis(100)) => panic!("client waited for admin"),
    }
}

#[tokio::test(start_paused = true)]
async fn admin_refresh_replaces_shared_nxdomain_with_both_types() {
    let absent = Arc::new(AtomicBool::new(true));
    let missing = absent.clone();
    let source = FakeSource::new(1, move |q, t| {
        if missing.load(Ordering::Relaxed) {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        } else {
            answer(q, t)
        }
    });
    let handler = default_handler(&source);
    let owner = "new.example.com.";
    lookup(&handler, owner, RecordType::A).await;
    absent.store(false, Ordering::Relaxed);
    source.set_serial(2);
    source.set_blocked(true);
    let (a, b, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::A)),
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 2).await;
            source.release();
        }
    );
    assert!(matches!(
        a,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert!(matches!(
        b,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NoError,
            ..
        }))
    ));
    assert_eq!(source.lookups(), 3);
    lookup(&handler, owner, RecordType::A).await;
    lookup(&handler, owner, RecordType::AAAA).await;
    assert_eq!(source.lookups(), 3, "both refreshed entries should be warm");
}

#[tokio::test(start_paused = true)]
async fn client_and_admin_share_an_admitted_refresh() {
    let source = FakeSource::new(1, answer);
    source.set_blocked(true);
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_inflight_lookups: 1,
            ..Default::default()
        },
    );
    let query = || lookup(&handler, "www.example.com.", RecordType::A);
    let (admin, client, ()) = tokio::join!(
        biased;
        doggy_dns_sql::refresh_lookup(query()),
        query(),
        async {
            assert_eq!(source.entered(), 1);
            source.release();
        }
    );
    assert!(matches!(admin, LookupControlFlow::Break(Ok(_))));
    assert!(matches!(client, LookupControlFlow::Break(Ok(_))));
    assert_eq!(source.lookups(), 1);
    assert_eq!(handler.stats().rejected_inflight, 0);
}

#[tokio::test(start_paused = true)]
async fn refresh_replaces_nodata_hidden_by_shared_nxdomain() {
    for concurrent in [false, true] {
        let exists = Arc::new(AtomicBool::new(false));
        let present = exists.clone();
        let source = FakeSource::new(1, move |q, t| {
            if present.load(Ordering::Relaxed) {
                answer(q, t)
            } else {
                AuthorityResponse::Negative {
                    response_code: if t == RecordType::TXT {
                        ResponseCode::NXDomain
                    } else {
                        ResponseCode::NoError
                    },
                    soa: Arc::new(soa("example.com.", 60)),
                }
            }
        });
        let handler = default_handler(&source);
        let owner = "new.example.com.";
        let query = |t| lookup(&handler, owner, t);
        for (serial, ty, expected) in [
            (1, RecordType::A, ResponseCode::NoError),
            (2, RecordType::TXT, ResponseCode::NXDomain),
        ] {
            source.set_serial(serial);
            let LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) =
                query(ty).await
            else {
                panic!("expected a negative for {ty}");
            };
            assert_eq!(response_code, expected);
        }
        exists.store(true, Ordering::Relaxed);
        source.set_serial(3);
        let refresh = |ty| doggy_dns_sql::refresh_lookup(query(ty));
        let refreshed = if concurrent {
            source.set_blocked(true);
            let (aaaa, a, ()) = tokio::join!(
                biased;
                refresh(RecordType::AAAA),
                refresh(RecordType::A),
                async {
                    wait_for(|| source.entered() == 2).await;
                    source.release();
                }
            );
            assert!(matches!(
                aaaa,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }))
            ));
            a
        } else {
            refresh(RecordType::A).await
        };
        for result in [refreshed, query(RecordType::A).await] {
            assert!(
                matches!(
                    result,
                    LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
                ),
                "concurrent={concurrent}: {result}"
            );
        }
        assert_eq!(source.lookups(), 3 + usize::from(concurrent));
    }
}

#[tokio::test(start_paused = true)]
async fn refresh_race_outage_confirmed_while_refilling_an_over_age_entry() {
    let health = Arc::new(SourceHealth::default());
    let source = FakeSource::new(1, one_second_answer);
    let handler = handler_with_health(
        source.clone(),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig {
            max_stale: Duration::from_secs(1),
            query_timeout: Duration::from_secs(3),
            ..Default::default()
        },
        health.clone(),
    );
    let query = || lookup(&handler, "www.example.com.", RecordType::A);
    query().await;
    tokio::time::advance(Duration::from_secs(3)).await;
    source.set_blocked(true);
    let (pending, ()) = tokio::join!(
        biased;
        query(),
        async {
            assert_eq!(source.entered(), 1);
            health.mark_down();
            tokio::time::advance(Duration::from_secs(4)).await;
        }
    );
    for response in [pending, query().await] {
        assert!(
            matches!(
                response,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ),
            "the source was already down at fallback: {response}"
        );
    }
    assert_eq!(handler.stats().rejected_stale, 0);
    assert_eq!(handler.stats().outage_stale_hits, 2);
}

// Hold the deletion at serial 8 until another read observes serial 9.
// Only www is recreated, gone stays absent.
struct DelayedDeletion {
    serial: AtomicU32,
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl ZoneSource for DelayedDeletion {
    async fn lookup(
        &self,
        _: &LowerName,
        _: u32,
        owner: &LowerName,
        ty: RecordType,
    ) -> anyhow::Result<LookupResult> {
        let serial = self.serial.load(Ordering::SeqCst);
        if serial == 8 {
            self.started.notify_one();
            self.resume.notified().await;
        }
        let response = if serial == 8 || (serial == 9 && owner == &name("gone.example.com.")) {
            let mut zone_soa = soa("example.com.", 60);
            if let RData::SOA(data) = &mut zone_soa.data {
                data.serial = serial;
            }
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(zone_soa),
            }
        } else {
            answer(owner, ty)
        };
        Ok(LookupResult { serial, response })
    }
}

fn deletion_fixture() -> (Arc<DelayedDeletion>, LazyZoneHandler) {
    let source = Arc::new(DelayedDeletion {
        serial: AtomicU32::new(7),
        started: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    (source, handler)
}

async fn check_delayed_deletion(warm: bool) {
    let (source, handler) = deletion_fixture();
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    if warm {
        query(RecordType::A).await;
        query(RecordType::AAAA).await;
    }
    source.serial.store(8, Ordering::SeqCst);
    let read = |ty| async move {
        if warm {
            doggy_dns_sql::refresh_lookup(query(ty)).await
        } else {
            query(ty).await
        }
    };
    let exercise = async {
        tokio::join!(
            biased;
            read(RecordType::AAAA),
            async {
                source.started.notified().await;
                source.serial.store(9, Ordering::SeqCst);
                for response in [read(RecordType::A).await, query(RecordType::A).await] {
                    assert!(matches!(
                        response,
                        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
                    ));
                }
                source.resume.notify_one();
            }
        );
    };
    tokio::time::timeout(Duration::from_secs(5), exercise)
        .await
        .expect("both reads finish");
    let after = query(RecordType::A).await;
    assert!(
        matches!(
            after,
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        ),
        "a late NXDOMAIN must not hide the newer A result, warm={warm}"
    );
}

#[tokio::test(start_paused = true)]
async fn refresh_race_delayed_nxdomain_on_cold_miss() {
    check_delayed_deletion(false).await;
}

#[tokio::test(start_paused = true)]
async fn refresh_race_delayed_nxdomain_over_cached_nodata() {
    check_delayed_deletion(true).await;
}

fn source_recreating_an_address() -> Arc<FakeSource> {
    FakeSource::new(7, |owner, ty| {
        if ty == RecordType::AAAA {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        } else {
            answer(owner, ty)
        }
    })
}

#[tokio::test(start_paused = true)]
async fn newer_typed_miss_removes_an_older_nxdomain_published_during_the_read() {
    let source = source_recreating_an_address();
    source.set_serial(8);
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    source.set_blocked(true);
    tokio::join!(query(RecordType::A), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        query(RecordType::AAAA).await;
        source.set_serial(9);
        source.release();
    });
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    assert_eq!(source.lookups(), 2);
}

#[tokio::test(start_paused = true)]
async fn newer_answer_supersedes_a_concurrent_refresh_of_shared_nxdomain() {
    let source = source_recreating_an_address();
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::AAAA).await;
    source.set_blocked(true);
    let (fresh, ()) = tokio::join!(doggy_dns_sql::refresh_lookup(query(RecordType::A)), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        source.set_serial(8);
        doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)).await;
        source.set_serial(9);
        source.release();
    });
    assert!(matches!(
        fresh,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let result = query(RecordType::A).await;
    assert!(
        matches!(
            result,
            LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
        ),
        "cached A returned {result}"
    );
    assert_eq!(source.lookups(), 3);
}

#[tokio::test(start_paused = true)]
async fn late_deletion_invalidates_the_old_address_after_an_unrelated_read() {
    let (source, handler) = deletion_fixture();
    let query = |owner| lookup(&handler, owner, RecordType::A);
    assert!(matches!(
        query("gone.example.com.").await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    source.serial.store(8, Ordering::SeqCst);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(query("gone.example.com.")),
        async {
            source.started.notified().await;
            source.serial.store(9, Ordering::SeqCst);
            query("other.example.com.").await;
            source.resume.notify_one();
        }
    );
    assert!(matches!(
        deleted,
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            ..
        }))
    ));
    assert_eq!(
        handler.stats().entries,
        2,
        "the deletion and unrelated address are cached independently"
    );
    let before = handler.stats().hits;
    let cached = query("gone.example.com.").await;
    assert_eq!(
        handler.stats().hits,
        before + 1,
        "the cached deletion must be usable"
    );
    assert!(
        matches!(
            cached,
            LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                ..
            }))
        ),
        "the deleted name still answered with the old address"
    );
}

#[tokio::test(start_paused = true)]
async fn deletion_on_a_cold_type_invalidates_all_siblings_despite_an_unrelated_read() {
    let (source, handler) = deletion_fixture();
    let owner = "gone.example.com.";
    assert!(matches!(
        lookup(&handler, owner, RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    source.serial.store(8, Ordering::SeqCst);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(lookup(&handler, owner, RecordType::AAAA)),
        async {
            source.started.notified().await;
            source.serial.store(9, Ordering::SeqCst);
            lookup(&handler, "other.example.com.", RecordType::A).await;
            source.resume.notify_one();
        }
    );
    for result in [deleted, lookup(&handler, owner, RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "cached positive after deletion: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn newer_deletion_wins_after_a_sibling_consumes_the_shared_negative() {
    let present = Arc::new(AtomicBool::new(false));
    let exists = present.clone();
    let source = FakeSource::new(7, move |owner, ty| {
        if exists.load(Ordering::SeqCst) {
            answer(owner, ty)
        } else {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(soa("example.com.", 60)),
            }
        }
    });
    let handler = default_handler(&source);
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::AAAA).await;
    source.set_blocked(true);
    let (deleted, ()) = tokio::join!(
        doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)),
        async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            present.store(true, Ordering::SeqCst);
            source.set_serial(8);
            assert!(matches!(
                doggy_dns_sql::refresh_lookup(query(RecordType::A)).await,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ));
            source.set_serial(9);
            present.store(false, Ordering::SeqCst);
            source.release();
        }
    );
    for result in [deleted, query(RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "cached positive after latest NXDOMAIN: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn newer_address_replaces_nxdomain_after_eviction_of_the_original_key() {
    let source = source_recreating_an_address();
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig {
            cache_size: 1,
            ..Default::default()
        },
    );
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    query(RecordType::A).await;
    source.set_blocked(true);
    let (fresh, ()) = tokio::join!(doggy_dns_sql::refresh_lookup(query(RecordType::A)), async {
        wait_for(|| source.entered() == 1).await;
        source.set_blocked(false);
        source.set_serial(8);
        query(RecordType::AAAA).await;
        source.set_serial(9);
        source.release();
    });
    for result in [fresh, query(RecordType::A).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
            ),
            "cached older NXDOMAIN: {}",
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_replay_a_replaced_or_purged_address() {
    for purge in [false, true] {
        let source = FakeSource::new(7, |owner, ty| {
            if ty == RecordType::A {
                one_second_answer(owner, ty)
            } else {
                AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    soa: Arc::new(soa("example.com.", 60)),
                }
            }
        });
        let handler = default_handler(&source);
        let owner = "www.example.com.";
        let query = |ty| lookup(&handler, owner, ty);
        query(RecordType::A).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        source.set_blocked(true);
        let (pending, ()) = tokio::join!(query(RecordType::A), async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            if purge {
                CachePurge::clear_name(&handler, &Name::from(name(owner)), &[RecordType::A]);
            } else {
                source.set_serial(8);
                query(RecordType::AAAA).await;
            }
            tokio::time::advance(Duration::from_secs(4)).await;
        });
        if purge {
            assert!(matches!(pending, LookupControlFlow::Break(Err(_))));
        } else {
            assert!(matches!(
                pending,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ));
        }
        assert_eq!(handler.stats().stale_hits, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn cold_timeout_rechecks_a_concurrent_deletion_before_retired_fallback() {
    for retired in [true, false] {
        let source = source_recreating_an_address();
        let handler = default_handler(&source);
        let query = |ty| lookup(&handler, "www.example.com.", ty);
        if retired {
            query(RecordType::A).await;
            handler.apply_metadata(metadata("example.com.", 8, &[]));
        }
        source.set_serial(8);
        source.set_blocked(true);
        let (pending, ()) = tokio::join!(query(RecordType::A), async {
            wait_for(|| source.entered() == 1).await;
            source.set_blocked(false);
            query(RecordType::AAAA).await;
            tokio::time::advance(Duration::from_secs(4)).await;
        });
        assert!(
            matches!(
                pending,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NXDomain,
                    ..
                }))
            ),
            "retired={retired}, retired_hits={}",
            handler.stats().retired_hits
        );
        assert_eq!(handler.stats().retired_hits, 0);
    }
}

#[tokio::test]
async fn late_non_referral_cannot_purge_the_new_epoch() {
    let source = FakeSource::new(1, answer);
    let cut = "sub.example.com.";
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &[cut]),
        LazyZoneConfig::default(),
    );
    source.set_blocked(true);
    let mut old = Box::pin(lookup(&handler, cut, RecordType::A));
    tokio::select! {
        () = wait_for(|| source.entered() == 1) => {}
        _ = &mut old => panic!("old delegation lookup must block"),
    }
    source.set_blocked(false);
    source.set_serial(2);
    handler.apply_metadata(metadata("example.com.", 2, &[]));
    lookup(&handler, cut, RecordType::A).await;
    source.release();
    assert!(matches!(
        old.await,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    lookup(&handler, cut, RecordType::A).await;
    assert_eq!(source.lookups(), 2, "new A must remain cached");
}

#[tokio::test]
async fn follower_retries_after_a_sibling_publishes_a_newer_serial() {
    let (source, handler) = deletion_fixture();
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    source.serial.store(8, Ordering::SeqCst);
    let mut old = Box::pin(query(RecordType::AAAA));
    tokio::select! {
        () = source.started.notified() => {},
        _ = &mut old => panic!("old should stall"),
    }
    source.serial.store(9, Ordering::SeqCst);
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    let (first, second, _) = tokio::join!(
        biased;
        query(RecordType::AAAA),
        query(RecordType::AAAA),
        async {
            source.resume.notify_one();
            old.await
        }
    );
    for result in [first, second, query(RecordType::AAAA).await] {
        assert!(
            matches!(
                result,
                LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
                    response_code: ResponseCode::NoError,
                    ..
                }))
            ),
            "serial 9 has the name but no AAAA"
        );
    }
}

#[tokio::test]
async fn follower_prefers_a_newer_cached_deletion_to_another_read() {
    for already_sent in [false, true] {
        let (source, handler) = deletion_fixture();
        let query = |ty| lookup(&handler, "gone.example.com.", ty);
        source.serial.store(8, Ordering::SeqCst);
        let mut old = Box::pin(query(RecordType::A));
        tokio::select! {
            () = source.started.notified() => {},
            _ = &mut old => panic!("old should stall"),
        }
        let (follower, _) = tokio::join!(
            biased;
            query(RecordType::A),
            async {
                if already_sent {
                    // Complete the flight, but keep the follower from polling it yet.
                    source.resume.notify_one();
                    old.as_mut().await;
                }
                source.serial.store(9, Ordering::SeqCst);
                doggy_dns_sql::refresh_lookup(query(RecordType::AAAA)).await;
                // A redundant retry would now see a recreated name.
                source.serial.store(10, Ordering::SeqCst);
                if !already_sent {
                    source.resume.notify_one();
                    old.await;
                }
            }
        );
        let LookupControlFlow::Break(Ok(AuthorityResponse::Negative {
            response_code: ResponseCode::NXDomain,
            soa,
        })) = follower
        else {
            panic!("expected the cached deletion");
        };
        assert!(matches!(&soa.data, RData::SOA(data) if data.serial == 9));
    }
}

#[tokio::test]
async fn failed_follower_retry_cannot_revive_a_retired_address() {
    let (source, handler) = deletion_fixture();
    let query = |ty| lookup(&handler, "www.example.com.", ty);
    assert!(matches!(
        query(RecordType::A).await,
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { .. }))
    ));
    handler.apply_metadata(metadata("example.com.", 8, &[]));
    source.serial.store(8, Ordering::SeqCst);
    let mut old = Box::pin(query(RecordType::A));
    tokio::select! {
        () = source.started.notified() => {},
        _ = &mut old => panic!("old should stall"),
    }
    source.serial.store(9, Ordering::SeqCst);
    query(RecordType::AAAA).await;
    // The retry encounters a rollback below the routing serial.
    source.serial.store(7, Ordering::SeqCst);
    let (follower, _) = tokio::join!(
        biased;
        query(RecordType::A),
        async {
            source.resume.notify_one();
            old.await
        }
    );
    assert!(matches!(
        follower,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(handler.stats().retired_hits, 0);
}

#[tokio::test]
async fn explain_miss_is_read_only() {
    let source = FakeSource::new(7, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 7, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert_eq!(explain.reason, Some("cache_miss"));
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            assert_eq!(sql.mode, Some("lazy"));
            assert_eq!(sql.soa_serial, Some(7));
            assert_eq!(sql.cache.expect("cache").state, "miss");
            assert!(sql.result.is_none());
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn explain_hit_reports_result_without_counting_or_promoting_lru() {
    let config = LazyZoneConfig {
        cache_size: 2,
        ..LazyZoneConfig::default()
    };
    let source = FakeSource::new(3, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source.clone(),
        metadata("example.com.", 3, &[]),
        config,
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "a.example.com.", RecordType::A).await;
    let _ = lookup(&handler, "b.example.com.", RecordType::A).await;
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    match explain.detail {
        ExplainDetail::Sql(sql) => {
            let cache = sql.cache.expect("cache");
            assert_eq!(cache.state, "hit");
            assert!(cache.remaining_ttl_secs.is_some());
            assert_eq!(sql.soa_serial, Some(3));
            let result = sql.result.as_ref().expect("result");
            assert_eq!(result.status, "NOERROR");
            assert!(result.aa);
            assert!(!result.ra);
        }
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(source.lookups(), 2);

    // A non-promoting peek leaves `a` as the LRU entry, so inserting `c`
    // evicts `a`; a promoting `get` would have evicted `b` instead.
    let _ = lookup(&handler, "c.example.com.", RecordType::A).await;
    let again = handler
        .explain_read_only(&name("a.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match again.detail {
        ExplainDetail::Sql(sql) => assert_eq!(sql.cache.expect("cache").state, "miss"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test]
async fn explain_overlay_negative_reports_skip_reason() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "www.example.com.", RecordType::AAAA).await;

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::AAAA, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    match explain.detail {
        ExplainDetail::Sql(sql) => assert!(sql.result.is_none()),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
    assert_eq!(explain.reason, Some("overlay_negative_skip"));
}

fn sql_detail(explain: &AuthorityExplain) -> &SqlExplain {
    match &explain.detail {
        ExplainDetail::Sql(sql) => sql,
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}

#[tokio::test(start_paused = true)]
async fn explain_stale_reports_state_and_reason_without_refreshing() {
    let source = FakeSource::new(1, answer);
    let handler = default_handler(&source);
    let _ = lookup(&handler, "www.example.com.", RecordType::A).await;
    tokio::time::advance(Duration::from_secs(61)).await;
    let before = handler.stats();

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert_eq!(explain.reason, Some("cache_stale"));
    let sql = sql_detail(&explain);
    assert_eq!(sql.mode, Some("lazy"));
    assert_eq!(sql.soa_serial, Some(1));
    let cache = sql.cache.expect("cache");
    assert_eq!(cache.state, "stale");
    assert_eq!(cache.remaining_ttl_secs, None);
    assert!(sql.result.is_none());

    let after = handler.stats();
    assert_eq!(before.hits, after.hits);
    assert_eq!(before.misses, after.misses);
    assert_eq!(before.stale_hits, after.stale_hits);
    assert_eq!(before.in_flight, after.in_flight);
    assert_eq!(
        source.lookups(),
        1,
        "explain must not refresh a stale entry"
    );
}

#[tokio::test]
async fn refresh_lookup_bypasses_a_cached_hit_and_refills_from_source() {
    let updated = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&updated);
    let source = FakeSource::new(1, move |q, _| {
        let ip = if flag.load(Ordering::Relaxed) {
            Ipv4Addr::new(198, 51, 100, 9)
        } else {
            Ipv4Addr::new(192, 0, 2, 1)
        };
        AuthorityResponse::Answer {
            answers: vec![Record::from_rdata(
                Name::from_str(&q.to_string()).expect("valid owner"),
                60,
                RData::A(A(ip)),
            )]
            .into(),
            additionals: Vec::new().into(),
        }
    });
    let handler = default_handler(&source);

    let cached = |control: LookupControlFlow<AuthorityResponse>| match control {
        LookupControlFlow::Break(Ok(AuthorityResponse::Answer { answers, .. })) => {
            match answers.first().map(|record| &record.data) {
                Some(RData::A(A(ip))) => *ip,
                _ => panic!("expected one A record"),
            }
        }
        other => panic!("expected an answer, got {other}"),
    };
    assert_eq!(
        cached(lookup(&handler, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(192, 0, 2, 1)
    );
    assert_eq!(source.lookups(), 1);

    updated.store(true, Ordering::Relaxed);
    source.set_serial(2);
    assert_eq!(
        cached(
            doggy_dns_sql::refresh_lookup(lookup(&handler, "www.example.com.", RecordType::A))
                .await
        ),
        Ipv4Addr::new(198, 51, 100, 9),
        "the admin refresh must bypass the cached hit"
    );
    assert_eq!(source.lookups(), 2);

    // The refilled entry is what an ordinary query sees afterwards.
    assert_eq!(
        cached(lookup(&handler, "www.example.com.", RecordType::A).await),
        Ipv4Addr::new(198, 51, 100, 9)
    );
    assert_eq!(source.lookups(), 2);
}

#[tokio::test]
async fn explain_delegation_and_ds_at_cut_match_real_lookup() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        source.clone(),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );

    // A query below the cut caches the referral under the cut's NS question;
    // explain reports the same hit and referral AA/RA.
    match lookup(&handler, "www.sub.example.com.", RecordType::A).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral { .. })) => {}
        other => panic!("expected a referral, got {other}"),
    }
    let explain = handler
        .explain_read_only(
            &name("www.sub.example.com."),
            RecordType::A,
            DEFAULT_VIEW_ID,
        )
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "hit");
    let result = sql.result.as_ref().expect("referral result");
    assert_eq!(result.status, "NOERROR");
    assert!(!result.aa);
    assert!(!result.ra);
    assert_eq!(
        source.requests(),
        vec![(name("sub.example.com."), RecordType::NS)]
    );

    // DS at the cut: the live lookup synthesizes NODATA from metadata and never
    // reads the source; explain reports the same result as a miss.
    let ds_source = FakeSource::new(1, |_, _| referral());
    let ds_handler = handler_with(
        Arc::clone(&ds_source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    let explain = ds_handler
        .explain_read_only(&name("sub.example.com."), RecordType::DS, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "miss");
    let result = sql.result.as_ref().expect("synthesized result");
    assert_eq!(result.status, "NODATA");
    assert!(result.aa);
    assert!(!result.ra);
    match lookup(&ds_handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(ds_source.lookups(), 0);
}

#[tokio::test(start_paused = true)]
async fn explain_expired_ds_at_cut_reports_miss_with_synthesized_nodata() {
    let source = FakeSource::new(1, |_, _| referral());
    let handler = handler_with(
        Arc::clone(&source),
        metadata("example.com.", 1, &["sub.example.com."]),
        LazyZoneConfig::default(),
    );
    let _ = lookup(&handler, "sub.example.com.", RecordType::DS).await;
    tokio::time::advance(Duration::from_secs(61)).await;

    let explain = handler
        .explain_read_only(&name("sub.example.com."), RecordType::DS, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    let cache = sql.cache.expect("cache");
    assert_eq!(cache.state, "miss");
    assert_eq!(cache.remaining_ttl_secs, None);
    let result = sql.result.as_ref().expect("synthesized result");
    assert_eq!(result.status, "NODATA");
    assert!(result.aa);
    assert!(!result.ra);

    // The live lookup also ignores the expired entry and synthesizes fresh.
    match lookup(&handler, "sub.example.com.", RecordType::DS).await {
        LookupControlFlow::Break(Ok(AuthorityResponse::Negative { response_code, .. })) => {
            assert_eq!(response_code, ResponseCode::NoError);
        }
        other => panic!("expected NODATA, got {other}"),
    }
    assert_eq!(source.lookups(), 0);
}

#[tokio::test]
async fn explain_overlay_positive_reports_aa0_ra1() {
    let source = FakeSource::new(1, answer);
    let handler = LazyZoneHandler::new(
        name("example.com."),
        source,
        overlay_metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    );
    let _ = lookup(&handler, "www.example.com.", RecordType::A).await;

    let explain = handler
        .explain_read_only(&name("www.example.com."), RecordType::A, DEFAULT_VIEW_ID)
        .expect("claimed by zone");
    assert!(explain.reason.is_none());
    let sql = sql_detail(&explain);
    assert_eq!(sql.cache.expect("cache").state, "hit");
    let result = sql.result.as_ref().expect("overlay result");
    assert_eq!(result.status, "NOERROR");
    assert!(!result.aa);
    assert!(result.ra);
}
