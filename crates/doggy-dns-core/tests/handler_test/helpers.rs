use super::*;

// --- Helpers ---

pub(crate) fn make_dns_request(domain: &str, rtype: RecordType) -> Request {
    dns_request(1234, domain, rtype, None)
}

/// A middleware with a fixed action that counts `after_request` calls.
pub(crate) struct CountingMiddleware {
    short_circuit: bool,
    after_request_count: AtomicU64,
}

impl CountingMiddleware {
    pub(crate) fn short_circuit() -> Self {
        Self {
            short_circuit: true,
            after_request_count: AtomicU64::new(0),
        }
    }

    pub(crate) fn pass_through() -> Self {
        Self {
            short_circuit: false,
            after_request_count: AtomicU64::new(0),
        }
    }

    pub(crate) fn after_request_calls(&self) -> u64 {
        self.after_request_count.load(Ordering::Relaxed)
    }
}

impl Middleware for CountingMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        if self.short_circuit {
            MiddlewareAction::ShortCircuit
        } else {
            MiddlewareAction::Continue
        }
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, _outcome: &RequestOutcome) {
        self.after_request_count.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn make_nacos_authority_with_hit() -> Arc<dyn AuthorityHandler> {
    make_nacos_authority_with_ips(&["10.0.0.1"])
}

pub(crate) fn make_nacos_authority_with_ips(ips: &[&str]) -> Arc<dyn AuthorityHandler> {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "my-svc".to_string(),
        ips.iter()
            .map(|ip| CachedInstance {
                ip: ip.parse().unwrap(),
                weight: 1000,
                weighted: false,
            })
            .collect(),
    );
    NacosAuthority::new(
        cache,
        vec![LowerName::from(
            Name::from_str("nacos.local.").expect("zone name"),
        )],
        60,
    )
    .into_authority(true)
}

/// Captures the final `RequestOutcome` so tests can inspect the XDP cache payload.
pub(crate) struct OutcomeCaptureMiddleware {
    outcome: Arc<std::sync::Mutex<Option<RequestOutcome>>>,
}

impl OutcomeCaptureMiddleware {
    pub(crate) fn new() -> Self {
        Self {
            outcome: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub(crate) fn outcome(&self) -> Option<RequestOutcome> {
        self.outcome.lock().unwrap().clone()
    }
}

impl Middleware for OutcomeCaptureMiddleware {
    fn before_request(&self, _request: &Request) -> MiddlewareAction {
        MiddlewareAction::Continue
    }

    fn after_request(&self, _request: &Request, _duration_ms: u64, outcome: &RequestOutcome) {
        *self.outcome.lock().unwrap() = Some(outcome.clone());
    }
}

pub(crate) async fn external_response(
    qname: &str,
    reply: impl Fn(&LowerName) -> Message + Send + Sync + 'static,
) -> (Option<Message>, RequestOutcome) {
    let upstream = MockZoneHandler::new(ZoneType::External, ".", move |name, _, _, _| {
        LookupControlFlow::Break(Ok(AuthLookup::Response(reply(name))))
    });
    let chain = AuthorityChain::new(vec![(
        "recursive".to_string(),
        external_authority(upstream),
    )]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        false,
        AnswerRotation::new(false),
    );
    let request = make_dns_request(qname, RecordType::A);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    (
        mock.message(),
        capture.outcome().expect("outcome not captured"),
    )
}

pub(crate) fn many_ips() -> Vec<String> {
    (1..=40).map(|i| format!("10.0.0.{i}")).collect()
}

/// An in-zone handler that answers NXDOMAIN, behind the authoritative adapter.
pub(crate) fn nxdomain_authority() -> Arc<dyn AuthorityHandler> {
    authoritative_authority(
        MockZoneHandler::new(ZoneType::Primary, "nacos.local.", |_, _, _, _| {
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        }),
        test_soa("nacos.local.", 60),
        60,
    )
}

pub(crate) fn soa_records(message: &Message) -> Vec<&Record> {
    message
        .authorities
        .iter()
        .filter(|record| record.record_type() == RecordType::SOA)
        .collect()
}

// --- Answer rotation ---

pub(crate) fn instance(octet: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, octet)
}

/// The A-record answers of a message, in the order they went out.
pub(crate) fn answer_ipv4s(message: &Message) -> Vec<Ipv4Addr> {
    ipv4s(&message.answers)
}

/// The A records of `records`, in order.
pub(crate) fn ipv4s(records: &[Record]) -> Vec<Ipv4Addr> {
    records
        .iter()
        .map(|record| match &record.data {
            RData::A(address) => address.0,
            other => panic!("expected an A record, got {other:?}"),
        })
        .collect()
}

/// The A and AAAA records of `records`, in order.
pub(crate) fn addresses(records: &[Record]) -> Vec<IpAddr> {
    records
        .iter()
        .map(|record| match &record.data {
            RData::A(address) => IpAddr::V4(address.0),
            RData::AAAA(address) => IpAddr::V6(address.0),
            other => panic!("expected an address record, got {other:?}"),
        })
        .collect()
}

/// The two A records both rotation tests answer with.
pub(crate) fn two_a_records(name: &Name) -> [Record; 2] {
    [
        Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 1)))),
        Record::from_rdata(name.clone(), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 2)))),
    ]
}

/// One A query against `handler`; the handler is shared, not rebuilt per query.
pub(crate) async fn ask(handler: &DoggyDnsHandler, domain: &str) -> Message {
    ask_type(handler, domain, RecordType::A).await
}

/// One `rtype` query against `handler`, which stays shared across queries.
pub(crate) async fn ask_type(
    handler: &DoggyDnsHandler,
    domain: &str,
    rtype: RecordType,
) -> Message {
    let request = make_dns_request(domain, rtype);
    let mock = CapturingHandler::new();
    handler
        .handle_request::<_, TokioTime>(&request, mock.clone())
        .await;
    mock.message().expect("response not captured")
}

/// An external handler that answers every query with `records`, rotation on.
pub(crate) fn rotating_answer_handler(records: Vec<Record>) -> DoggyDnsHandler {
    let chain = AuthorityChain::new(vec![(
        "external".to_string(),
        external_authority(MockZoneHandler::new(
            ZoneType::External,
            ".",
            move |_, _, _, _| {
                LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(records.clone()),
                    None,
                )))
            },
        )),
    )]);
    DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(true))
}

/// A three-instance `nacos` service behind one handler, with the outcome
/// capture that carries the XDP cache payload when `xdp_enabled` is set.
///
/// The handler must stay shared across queries: the rotation cursor lives on
/// it, so a fresh handler per query would restart the cycle and prove nothing.
pub(crate) fn rotating_handler(
    rotation: AnswerRotation,
    xdp_enabled: bool,
) -> (DoggyDnsHandler, Arc<OutcomeCaptureMiddleware>) {
    let authority = make_nacos_authority_with_ips(&["10.0.0.1", "10.0.0.2", "10.0.0.3"]);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority)]);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = DoggyDnsHandler::new(
        vec![capture.clone() as Arc<dyn Middleware>],
        Arc::new(chain),
        xdp_enabled,
        rotation,
    );
    (handler, capture)
}

pub(crate) const THREE_INSTANCE_SERVICE: &str = "my-svc.nacos.local.";

// --- Referral and additionals ---

/// An authority that delegates a subzone: an NS in the authority section plus
/// glue in the additional section, and no answer. Only the error path reads
/// `is_authoritative()`, so it cannot influence the AA flag a referral emits.
pub(crate) struct ReferralHandler;

#[async_trait::async_trait]
impl AuthorityHandler for ReferralHandler {
    async fn lookup(
        &self,
        _name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse> {
        LookupControlFlow::Break(Ok(AuthorityResponse::Referral {
            authorities: vec![Record::from_rdata(
                Name::from_str("sub.example.com.").unwrap(),
                60,
                RData::NS(NS(Name::from_str("ns1.sub.example.com.").unwrap())),
            )]
            .into(),
            additionals: vec![Record::from_rdata(
                Name::from_str("ns1.sub.example.com.").unwrap(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 53))),
            )]
            .into(),
        }))
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

/// An authoritative handler answering an MX with its mail server's glue as
/// `additionals`. The adapter splits those out of the `AuthLookup` and the emit
/// path has to carry them into the additional section; a loop that copied only
/// the answer records would drop them. The XDP payload must carry the same two
/// sections: a cache hit replays it instead of building a response again.
pub(crate) fn mx_with_glue_handler() -> MockZoneHandler {
    MockZoneHandler::new(ZoneType::Primary, "example.com.", |name, _, _, _| {
        let mx = Record::from_rdata(
            Name::from(name.clone()),
            60,
            RData::MX(MX::new(10, Name::from_str("mail.example.com.").unwrap())),
        );
        let glue = Record::from_rdata(
            Name::from_str("mail.example.com.").unwrap(),
            60,
            RData::A(A(Ipv4Addr::new(192, 0, 2, 25))),
        );
        LookupControlFlow::Break(Ok(AuthLookup::answers(
            LookupRecords::Section(vec![mx]),
            Some(LookupRecords::Section(vec![glue])),
        )))
    })
}

pub(crate) struct ChainedNegativeHandler(pub(crate) ResponseCode);

#[async_trait::async_trait]
impl AuthorityHandler for ChainedNegativeHandler {
    async fn lookup(
        &self,
        name: &LowerName,
        _record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse> {
        LookupControlFlow::Break(Ok(AuthorityResponse::ChainedNegative {
            response_code: self.0,
            answers: vec![Record::from_rdata(
                Name::from(name.clone()),
                60,
                RData::CNAME(CNAME(Name::from_str("missing.example.com.").unwrap())),
            )]
            .into(),
            soa: Arc::new(test_soa("example.com.", 60)),
        }))
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

pub(crate) struct WeightedAuthority {
    pub(crate) overlay: bool,
}

#[async_trait::async_trait]
impl AuthorityHandler for WeightedAuthority {
    async fn lookup(
        &self,
        name: &LowerName,
        record_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        if record_type != RecordType::A {
            return LookupControlFlow::Skip;
        }
        let owner = Name::from(name.clone());
        let record = |octet: u8| {
            Record::from_rdata(
                owner.clone(),
                60,
                RData::A(A(Ipv4Addr::new(192, 0, 2, octet))),
            )
        };
        LookupControlFlow::Break(Ok(AuthorityResponse::Weighted {
            answers: vec![record(1), record(2)].into(),
            additionals: [].into(),
            start: 0,
            weights: vec![0, 5].into(),
            overlay: self.overlay,
        }))
    }

    fn is_authoritative(&self) -> bool {
        !self.overlay
    }
}
