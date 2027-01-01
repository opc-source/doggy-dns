use super::*;

pub(crate) type ResponseFn = dyn Fn(&LowerName, RecordType) -> AuthorityResponse + Send + Sync;

pub(crate) struct FakeSource {
    lookups: AtomicUsize,
    pub(crate) serial: AtomicU32,
    failing: AtomicBool,
    blocked: AtomicBool,
    entered: AtomicUsize,
    gate: tokio::sync::Semaphore,
    response: Arc<ResponseFn>,
    requests: std::sync::Mutex<Vec<(LowerName, RecordType)>>,
}

impl FakeSource {
    pub(crate) fn new(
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

    pub(crate) fn lookups(&self) -> usize {
        self.lookups.load(Ordering::Relaxed)
    }

    pub(crate) fn set_serial(&self, serial: u32) {
        self.serial.store(serial, Ordering::Relaxed);
    }

    pub(crate) fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }

    pub(crate) fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::Relaxed);
    }

    pub(crate) fn entered(&self) -> usize {
        self.entered.load(Ordering::Relaxed)
    }

    pub(crate) fn release(&self) {
        self.gate.add_permits(16);
    }

    pub(crate) fn requests(&self) -> Vec<(LowerName, RecordType)> {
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

pub(crate) struct FailingSource;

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

pub(crate) fn name(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("valid name"))
}

pub(crate) fn a_record(owner: &str) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    )
}

pub(crate) fn soa(zone: &str, ttl: u32) -> Record {
    let origin = Name::from_str(zone).expect("valid zone");
    let admin = Name::from_str(&format!("hostmaster.{zone}")).expect("valid admin");
    Record::from_rdata(
        origin.clone(),
        ttl,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, ttl)),
    )
}

pub(crate) fn metadata(zone: &str, serial: u32, cuts: &[&str]) -> ZoneMetadata {
    metadata_with(zone, serial, cuts, true)
}

/// The same metadata with the DB column set to overlay (`authoritative = 0`).
pub(crate) fn overlay_metadata(zone: &str, serial: u32, cuts: &[&str]) -> ZoneMetadata {
    metadata_with(zone, serial, cuts, false)
}

pub(crate) fn metadata_with(
    zone: &str,
    serial: u32,
    cuts: &[&str],
    authoritative: bool,
) -> ZoneMetadata {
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

pub(crate) fn answer(name: &LowerName, record_type: RecordType) -> AuthorityResponse {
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

pub(crate) fn referral() -> AuthorityResponse {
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

pub(crate) async fn lookup(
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

pub(crate) fn a_record_ttl(owner: &str, ttl: u32) -> Record {
    Record::from_rdata(
        Name::from_str(owner).expect("valid owner"),
        ttl,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 2))),
    )
}

pub(crate) fn handler_with(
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

pub(crate) fn handler_with_health(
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
pub(crate) fn default_handler(source: &Arc<FakeSource>) -> LazyZoneHandler {
    handler_with(
        Arc::clone(source),
        metadata("example.com.", 1, &[]),
        LazyZoneConfig::default(),
    )
}

pub(crate) fn with_stale(source: Arc<FakeSource>, max_stale: Duration) -> LazyZoneHandler {
    let config = LazyZoneConfig {
        max_stale,
        ..LazyZoneConfig::default()
    };
    handler_with(source, metadata("example.com.", 1, &[]), config)
}

pub(crate) fn one_second_answer(name: &LowerName, _: RecordType) -> AuthorityResponse {
    AuthorityResponse::Answer {
        answers: vec![a_record_ttl(&name.to_string(), 1)].into(),
        additionals: Vec::new().into(),
    }
}

pub(crate) async fn wait_for(mut predicate: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if predicate() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("condition was not reached");
}

pub(crate) fn chained_source(code: ResponseCode) -> Arc<FakeSource> {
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

// Hold the deletion at serial 8 until another read observes serial 9.
// Only www is recreated, gone stays absent.
pub(crate) struct DelayedDeletion {
    pub(crate) serial: AtomicU32,
    pub(crate) started: tokio::sync::Notify,
    pub(crate) resume: tokio::sync::Notify,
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

pub(crate) fn deletion_fixture() -> (Arc<DelayedDeletion>, LazyZoneHandler) {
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

pub(crate) async fn check_delayed_deletion(warm: bool) {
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

pub(crate) fn source_recreating_an_address() -> Arc<FakeSource> {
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

pub(crate) fn sql_detail(explain: &AuthorityExplain) -> &SqlExplain {
    match &explain.detail {
        ExplainDetail::Sql(sql) => sql,
        ExplainDetail::Nacos(_) => panic!("expected sql detail"),
        ExplainDetail::Unsupported => panic!("expected sql detail"),
    }
}
