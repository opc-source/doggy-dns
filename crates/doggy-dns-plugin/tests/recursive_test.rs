#![allow(clippy::disallowed_methods)]
#![cfg(feature = "recursor")]

use doggy_dns_plugin::CachePurge;
use doggy_dns_plugin::builtin::recursive::{
    RecursionExecutor, RecursiveAuthority, RecursiveLookup,
};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType, rdata::A};
use hickory_resolver::recursor::RecursorError;
use hickory_server::net::{DnsError, NetError};
use hickory_server::zone_handler::{
    AuthLookup, LookupControlFlow, LookupError, LookupOptions, ZoneHandler,
};
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

fn a_message(name: &str) -> Message {
    let mut message = Message::new(0, MessageType::Response, OpCode::Query);
    message.add_answer(Record::from_rdata(
        Name::from_str(name).expect("name"),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    ));
    message
}

struct Scripted {
    results: Mutex<VecDeque<Result<Message, RecursorError>>>,
}

impl Scripted {
    fn new(results: Vec<Result<Message, RecursorError>>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into()),
        })
    }
}

#[async_trait::async_trait]
impl RecursiveLookup for Scripted {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        self.results
            .lock()
            .expect("script lock")
            .pop_front()
            .expect("scripted result")
    }
}

fn authority(
    lookup: Arc<dyn RecursiveLookup>,
    max_ttl: Duration,
    deadline: Duration,
) -> Arc<RecursiveAuthority> {
    RecursiveAuthority::from_parts(
        lookup,
        Arc::new(move || Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        max_ttl,
        deadline,
    )
}

#[tokio::test]
async fn positive_answer_breaks_with_the_message() {
    let lookup = Scripted::new(vec![Ok(a_message("www.example."))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Ok(AuthLookup::Response(message))) => {
            assert_eq!(message.answers.len(), 1);
        }
        _ => panic!("expected a positive response"),
    }
}

#[tokio::test]
async fn empty_answer_is_nodata_not_a_positive() {
    let lookup = Scripted::new(vec![Ok(Message::new(
        0,
        MessageType::Response,
        OpCode::Query,
    ))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Break(Err(LookupError::NameExists))
    ));
}

#[tokio::test]
async fn negative_carries_a_clamped_soa() {
    let query = Box::new(Query::query(
        Name::from_str("missing.example.").expect("name"),
        RecordType::A,
    ));
    let soa = hickory_proto::rr::rdata::SOA::new(
        Name::from_str("example.").expect("mname"),
        Name::from_str("ns.example.").expect("rname"),
        1,
        3600,
        600,
        86_400,
        3600,
    );
    let record: Record<hickory_proto::rr::rdata::SOA> =
        Record::from_rdata(Name::from_str("example.").expect("owner"), 3600, soa);
    let data = hickory_resolver::recursor::AuthorityData::new(
        query,
        Some(Box::new(record)),
        true,
        true,
        None,
    );
    let lookup = Scripted::new(vec![Err(RecursorError::Negative(data))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("missing.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        )))) => {
            assert_eq!(no_records.response_code, ResponseCode::NXDomain);
            let soa = no_records.soa.expect("soa");
            assert!(soa.ttl <= 300, "ttl must be clamped to max_ttl");
        }
        _ => panic!("expected a SOA-bearing negative"),
    }
}

#[tokio::test]
async fn a_lower_upstream_soa_ttl_is_kept_not_raised_to_max_ttl() {
    let query = Box::new(Query::query(
        Name::from_str("missing.example.").expect("name"),
        RecordType::A,
    ));
    let soa = hickory_proto::rr::rdata::SOA::new(
        Name::from_str("example.").expect("mname"),
        Name::from_str("ns.example.").expect("rname"),
        1,
        3600,
        600,
        86_400,
        3600,
    );
    let record: Record<hickory_proto::rr::rdata::SOA> =
        Record::from_rdata(Name::from_str("example.").expect("owner"), 60, soa);
    let data = hickory_resolver::recursor::AuthorityData::new(
        query,
        Some(Box::new(record)),
        false,
        true,
        None,
    );
    let lookup = Scripted::new(vec![Err(RecursorError::Negative(data))]);
    let handler = authority(lookup, Duration::from_secs(300), Duration::from_secs(1));
    let outcome = handler
        .lookup(
            &Name::from_str("missing.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    match outcome {
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        )))) => {
            assert_eq!(
                no_records.negative_ttl,
                Some(60),
                "max_ttl is a ceiling, not the value to emit"
            );
            let soa = no_records.soa.expect("soa");
            assert_eq!(soa.ttl, 60);
            assert_eq!(soa.data.minimum, 60);
        }
        _ => panic!("expected a SOA-bearing negative"),
    }
}

#[tokio::test]
async fn upstream_refused_is_final_but_servfail_is_provisional() {
    let refused = Scripted::new(vec![Err(RecursorError::Net(NetError::Dns(
        DnsError::ResponseCode(ResponseCode::Refused),
    )))]);
    let outcome = authority(refused, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::Refused)))
    ));

    let servfail = Scripted::new(vec![Err(RecursorError::Net(NetError::Dns(
        DnsError::ResponseCode(ResponseCode::ServFail),
    )))]);
    let outcome = authority(servfail, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(outcome, LookupControlFlow::Continue(_)));
}

#[tokio::test]
async fn forward_ns_is_a_provisional_servfail() {
    let lookup = Scripted::new(vec![Err(RecursorError::ForwardNS(Arc::from(Vec::<
        hickory_server::net::ForwardNSData,
    >::new())))]);
    let outcome = authority(lookup, Duration::from_secs(300), Duration::from_secs(1))
        .lookup(
            &Name::from_str("www.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

/// A lookup that never answers, so the deadline path is exercised.
struct Pending;

#[async_trait::async_trait]
impl RecursiveLookup for Pending {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn the_deadline_turns_a_stuck_recursion_into_servfail() {
    let handler = authority(
        Arc::new(Pending),
        Duration::from_secs(300),
        Duration::from_millis(50),
    );
    let outcome = handler
        .lookup(
            &Name::from_str("slow.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        outcome,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
}

/// Never answers the first lookup, answers the second.
struct SlowFirstThenAnswer {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl RecursiveLookup for SlowFirstThenAnswer {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            std::future::pending::<()>().await;
        }
        Ok(a_message("second.example."))
    }
}

/// Cancellation is cooperative. A new lookup must be admitted once the
/// aborted child has finished cleaning up.
#[tokio::test]
async fn an_aborted_recursion_releases_its_permit() {
    let handler = RecursiveAuthority::from_parts(
        Arc::new(SlowFirstThenAnswer {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        1,
        Duration::from_secs(300),
        Duration::from_millis(50),
    );
    let first = handler
        .lookup(
            &Name::from_str("slow.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(matches!(
        first,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));

    let name = Name::from_str("slow.example.").expect("name").into();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let next = handler
                .lookup(&name, RecordType::A, None, LookupOptions::default())
                .await;
            match next {
                LookupControlFlow::Break(Ok(AuthLookup::Response(_))) => break,
                LookupControlFlow::Continue(Err(LookupError::ResponseCode(
                    ResponseCode::ServFail,
                ))) => {
                    tokio::task::yield_now().await;
                }
                _ => panic!("unexpected recursion outcome"),
            }
        }
    })
    .await
    .expect("the aborted child must release its permit");
}

struct Gated {
    started: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl RecursiveLookup for Gated {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(a_message("gated.example."))
    }
}

#[tokio::test]
async fn a_full_gate_sheds_load_immediately() {
    let gated = Arc::new(Gated {
        started: Notify::new(),
        release: Notify::new(),
    });
    let handler = RecursiveAuthority::from_parts(
        gated.clone(),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        1,
        Duration::from_secs(300),
        Duration::from_secs(5),
    );
    let first = {
        let handler = Arc::clone(&handler);
        tokio::spawn(async move {
            handler
                .lookup(
                    &Name::from_str("first.example.").expect("name").into(),
                    RecordType::A,
                    None,
                    LookupOptions::default(),
                )
                .await
        })
    };
    gated.started.notified().await;

    let second = handler
        .lookup(
            &Name::from_str("second.example.").expect("name").into(),
            RecordType::A,
            None,
            LookupOptions::default(),
        )
        .await;
    assert!(
        matches!(
            second,
            LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ),
        "the second lookup must not wait for a permit"
    );

    gated.release.notify_one();
    assert!(matches!(
        first.await.expect("first lookup joins"),
        LookupControlFlow::Break(Ok(AuthLookup::Response(_)))
    ));
}

/// Fails the first probe, then answers: the probe must back off and recover.
struct Recovering {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl RecursiveLookup for Recovering {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            Err(RecursorError::Timeout)
        } else {
            Ok(a_message("."))
        }
    }
}

#[tokio::test]
async fn the_probe_backs_off_and_recovers() {
    let handler = RecursiveAuthority::from_parts(
        Arc::new(Recovering {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    let task = handler.spawn_prime();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the probe recovers");
    assert!(handler.prime_state().last_error().is_none());
    assert!(handler.prime_state().last_success_age_secs().is_some());
    task.abort();
}

#[tokio::test]
async fn clear_all_re_arms_the_probe_on_the_new_instance() {
    let rebuilds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rebuild = {
        let rebuilds = Arc::clone(&rebuilds);
        Arc::new(move || {
            rebuilds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Scripted::new(vec![Ok(a_message("."))]) as Arc<dyn RecursiveLookup>)
        })
    };
    let handler = RecursiveAuthority::from_parts(
        Scripted::new(vec![Ok(a_message("."))]),
        rebuild,
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    let task = handler.spawn_prime();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first probe");

    handler.clear_all();
    assert!(
        !handler.prime_state().primed(),
        "a swapped instance starts unprobed"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handler.prime_state().primed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("re-probe");
    assert_eq!(rebuilds.load(std::sync::atomic::Ordering::SeqCst), 1);
    task.abort();
}

/// Never answers, but records that a probe reached it.
struct Stuck {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl RecursiveLookup for Stuck {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending::<Result<Message, RecursorError>>().await
    }
}

#[tokio::test]
async fn a_probe_in_flight_across_clear_all_does_not_prime_the_new_instance() {
    let new_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rebuild = {
        let new_calls = Arc::clone(&new_calls);
        Arc::new(move || {
            let calls = Arc::clone(&new_calls);
            Ok(Arc::new(Stuck { calls }) as Arc<dyn RecursiveLookup>)
        })
    };
    let gated = Arc::new(Gated {
        started: Notify::new(),
        release: Notify::new(),
    });
    let handler = RecursiveAuthority::from_parts(
        gated.clone(),
        rebuild,
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    let task = handler.spawn_prime();
    gated.started.notified().await;

    // Swap the recursor while the first probe is still inside `resolve`, then
    // let that stale probe report success.
    handler.clear_all();
    assert!(!handler.prime_state().primed());
    gated.release.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        !handler.prime_state().primed(),
        "a stale success must not mark the rebuilt instance primed"
    );
    assert!(
        new_calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the rebuilt instance must be probed by the next iteration"
    );
    task.abort();
}

/// The recursion cache is dropped whole, so a name-scoped flush must skip it
/// rather than cold-start it.
#[tokio::test]
async fn a_recursion_layer_does_not_flush_by_name() {
    let handler = authority(
        Arc::new(Pending),
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    assert!(!handler.flushes_by_name());
}

#[tokio::test]
async fn a_recursion_instance_reports_its_executor() {
    let shared = authority(
        Arc::new(Pending),
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    assert!(shared.dedicated().is_none());
    assert_eq!(shared.metrics_label(), "recursive");

    let dedicated = RecursiveAuthority::from_parts(
        Arc::new(Pending),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Dedicated(
            doggy_dns_plugin::builtin::recursive::RecursionPool::new(2).expect("dedicated pool"),
        ),
        4,
        Duration::from_secs(300),
        Duration::from_secs(1),
    );
    assert_eq!(dedicated.dedicated().map(|(_, threads)| threads), Some(2));
}

struct PendingUntilCancelled {
    started: Notify,
    stopped: Notify,
}

#[async_trait::async_trait]
impl RecursiveLookup for PendingUntilCancelled {
    async fn resolve(
        &self,
        _query: Query,
        _now: tokio::time::Instant,
    ) -> Result<Message, RecursorError> {
        struct OnDrop<'a>(&'a Notify);
        impl Drop for OnDrop<'_> {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let _guard = OnDrop(&self.stopped);
        self.started.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancelling_a_lookup_stops_the_recursion() {
    let pending = Arc::new(PendingUntilCancelled {
        started: Notify::new(),
        stopped: Notify::new(),
    });
    let handler = authority(
        pending.clone(),
        Duration::from_secs(300),
        Duration::from_secs(20),
    );
    let request = tokio::spawn(async move {
        handler
            .lookup(
                &Name::from_str("cancel.example.").expect("name").into(),
                RecordType::A,
                None,
                LookupOptions::default(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(1), pending.started.notified())
        .await
        .expect("recursion started");
    request.abort();
    assert!(request.await.is_err());
    tokio::time::timeout(Duration::from_secs(1), pending.stopped.notified())
        .await
        .expect("the child must be dropped when its caller goes away");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_does_not_wait_for_child_cleanup() {
    struct SlowCleanup {
        started: Notify,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl RecursiveLookup for SlowCleanup {
        async fn resolve(
            &self,
            _query: Query,
            _now: tokio::time::Instant,
        ) -> Result<Message, RecursorError> {
            struct Guard<'a>(&'a SlowCleanup);
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.0.started.notify_one();
                    let _ = self
                        .0
                        .release
                        .lock()
                        .expect("receiver")
                        .recv_timeout(Duration::from_secs(3));
                }
            }
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _guard = Guard(self);
            std::future::pending().await
        }
    }

    let (release, wait) = std::sync::mpsc::channel();
    let slow = Arc::new(SlowCleanup {
        started: Notify::new(),
        release: Mutex::new(wait),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let handler = RecursiveAuthority::from_parts(
        slow.clone(),
        Arc::new(|| Err(RecursorError::Timeout)),
        RecursionExecutor::Shared(tokio::runtime::Handle::current()),
        1,
        Duration::from_secs(300),
        Duration::from_millis(50),
    );
    let name = Name::from_str("slow.example.").expect("name").into();
    let lookup = || handler.lookup(&name, RecordType::A, None, LookupOptions::default());
    let result = tokio::time::timeout(Duration::from_secs(1), lookup())
        .await
        .expect("deadline must not wait for cleanup");
    assert!(matches!(
        result,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    tokio::time::timeout(Duration::from_secs(1), slow.started.notified())
        .await
        .expect("cleanup started");
    assert!(matches!(
        lookup().await,
        LookupControlFlow::Continue(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
    ));
    assert_eq!(
        slow.calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "permit held during cleanup"
    );
    release.send(()).expect("cleanup can now finish");
}
