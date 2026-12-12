#![allow(clippy::disallowed_methods)]

use async_trait::async_trait;
use doggy_dns_basic::view::{ViewCatalog, ViewConfig};
use doggy_dns_core::handler::{AnswerRotation, DoggyDnsHandler, resolve_in_process};
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::authority_chain::AuthorityChain;
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_plugin::{Middleware, MiddlewareAction, RequestOutcome};
use doggy_dns_testutil::CapturingHandler;
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{DNSClass, LowerName, Name, RData, Record, RecordType};
use hickory_server::net::runtime::TokioTime;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler, RequestInfo};
use hickory_server::zone_handler::{LookupControlFlow, LookupError, LookupOptions};
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

/// An authority that records the view id it was handed and skips the query, so
/// the chain keeps looking and the handler answers REFUSED.
struct RecordingAuthority {
    seen: Arc<Mutex<Vec<u32>>>,
}

#[async_trait]
impl AuthorityHandler for RecordingAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _rtype: RecordType,
        _info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        self.seen.lock().unwrap().push(view);
        LookupControlFlow::Skip
    }

    fn is_authoritative(&self) -> bool {
        false
    }
}

fn request_from(src: &str) -> Request {
    let mut message = Message::new(7, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str("svc.example.").unwrap());
    query.set_query_type(RecordType::A);
    query.set_query_class(DNSClass::IN);
    message.add_query(query);
    Request::from_bytes(
        message.to_vec().unwrap(),
        SocketAddr::new(src.parse().unwrap(), 53000),
        Protocol::Udp,
    )
    .unwrap()
}

/// The client source picks the view, once, before the chain runs: a source in
/// the configured block reaches the authority with that view's id, and a source
/// outside every block with `default`'s.
#[tokio::test]
async fn request_source_selects_the_view_passed_to_the_chain() {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.1.0.0/16".into()],
        }])
        .unwrap(),
    );
    let city = views.id("city").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let chain = AuthorityChain::new(vec![(
        "recording".into(),
        Arc::new(RecordingAuthority {
            seen: Arc::clone(&seen),
        }) as Arc<dyn AuthorityHandler>,
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false))
        .with_views(Arc::clone(&views));

    handler
        .handle_request::<_, TokioTime>(&request_from("10.1.2.3"), CapturingHandler::new())
        .await;
    handler
        .handle_request::<_, TokioTime>(&request_from("192.0.2.1"), CapturingHandler::new())
        .await;

    assert_eq!(*seen.lock().unwrap(), vec![city, DEFAULT_VIEW_ID]);
}

/// The admin override wins over the source: `resolve_in_process` builds a
/// loopback request, so without the override `other` would be selected, but the
/// chain must see the requested view's id instead.
#[tokio::test]
async fn in_process_override_reaches_the_chain_instead_of_the_source() {
    let views = Arc::new(
        ViewCatalog::compile(&[
            ViewConfig {
                name: "other".into(),
                match_clients: vec!["127.0.0.1/32".into()],
            },
            ViewConfig {
                name: "city".into(),
                match_clients: vec!["10.0.0.0/8".into()],
            },
        ])
        .unwrap(),
    );
    let city = views.id("city").unwrap();
    let other = views.id("other").unwrap();
    assert_ne!(city, other);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let chain = AuthorityChain::new(vec![(
        "recording".into(),
        Arc::new(RecordingAuthority {
            seen: Arc::clone(&seen),
        }) as Arc<dyn AuthorityHandler>,
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false))
        .with_views(Arc::clone(&views));

    let name = Name::from_str("svc.example.").unwrap();
    resolve_in_process(&handler, &name, RecordType::A, Some("city")).await;

    assert_eq!(*seen.lock().unwrap(), vec![city]);
}

/// An explicit `default` is a fixed override, not a request to fall back to the
/// source: the admin refresh passes `Some(DEFAULT_VIEW_NAME)` when `flush_cache`
/// omits `view`, so a catalog view covering loopback must not claim the entry.
#[tokio::test]
async fn in_process_explicit_default_overrides_the_loopback_source() {
    let views = Arc::new(
        ViewCatalog::compile(&[
            ViewConfig {
                name: "other".into(),
                match_clients: vec!["127.0.0.1/32".into()],
            },
            ViewConfig {
                name: "city".into(),
                match_clients: vec!["10.0.0.0/8".into()],
            },
        ])
        .unwrap(),
    );
    let other = views.id("other").unwrap();
    assert_ne!(other, DEFAULT_VIEW_ID);
    // The trap: the synthetic request's loopback source would select `other`.
    assert_eq!(views.select(Ipv4Addr::LOCALHOST.into()), other);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let chain = AuthorityChain::new(vec![(
        "recording".into(),
        Arc::new(RecordingAuthority {
            seen: Arc::clone(&seen),
        }) as Arc<dyn AuthorityHandler>,
    )]);
    let handler = DoggyDnsHandler::new(vec![], Arc::new(chain), false, AnswerRotation::new(false))
        .with_views(Arc::clone(&views));

    let name = Name::from_str("svc.example.").unwrap();
    resolve_in_process(&handler, &name, RecordType::A, Some("default")).await;

    assert_eq!(*seen.lock().unwrap(), vec![DEFAULT_VIEW_ID]);
}

/// Stores the final `RequestOutcome` the XDP cache middleware would key its
/// entry from. The outcome carries `xdp_view_id`, so a dropped `view` in the
/// `QueryContext` literal would show up here as `default`.
struct OutcomeCaptureMiddleware {
    outcome: Mutex<Option<RequestOutcome>>,
}

impl OutcomeCaptureMiddleware {
    fn new() -> Self {
        Self {
            outcome: Mutex::new(None),
        }
    }

    fn take(&self) -> RequestOutcome {
        self.outcome
            .lock()
            .unwrap()
            .take()
            .expect("outcome not captured")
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

/// What [`ScriptedAuthority`] answers, so a test can reach each send path.
#[derive(Clone, Copy)]
enum Scripted {
    /// One authoritative A record: the positive path the XDP cache writes.
    Answer,
    /// `SERVFAIL` on the error channel: the `send_lookup_error` path.
    Fail,
}

struct ScriptedAuthority {
    reply: Scripted,
}

#[async_trait]
impl AuthorityHandler for ScriptedAuthority {
    async fn lookup(
        &self,
        _name: &LowerName,
        _rtype: RecordType,
        _info: Option<&RequestInfo<'_>>,
        _options: LookupOptions,
        _view: u32,
    ) -> LookupControlFlow<AuthorityResponse, LookupError> {
        match self.reply {
            Scripted::Answer => {
                let record = Record::from_rdata(
                    Name::from_str("svc.example.").unwrap(),
                    60,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
                );
                LookupControlFlow::Break(Ok(AuthorityResponse::Answer {
                    answers: Arc::from(vec![record]),
                    additionals: Arc::from(Vec::new()),
                }))
            }
            Scripted::Fail => {
                LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
            }
        }
    }

    fn is_authoritative(&self) -> bool {
        true
    }
}

/// A handler with the XDP fast path on (so the outcome carries response bytes,
/// as it would in production) and the capturing middleware attached.
fn handler_with(
    views: &Arc<ViewCatalog>,
    authority: Arc<dyn AuthorityHandler>,
    capture: &Arc<OutcomeCaptureMiddleware>,
) -> DoggyDnsHandler {
    let chain = AuthorityChain::new(vec![("scripted".into(), authority)]);
    DoggyDnsHandler::new(
        vec![Arc::clone(capture) as Arc<dyn Middleware>],
        Arc::new(chain),
        true,
        AnswerRotation::new(false),
    )
    .with_views(Arc::clone(views))
}

fn answering_authority() -> Arc<dyn AuthorityHandler> {
    Arc::new(ScriptedAuthority {
        reply: Scripted::Answer,
    })
}

/// A refresh names its view: the outcome the XDP cache writer reads must carry
/// that view's id, not `default` and not the loopback source's view.
#[tokio::test]
async fn in_process_override_stamps_the_xdp_view_id() {
    let views = Arc::new(
        ViewCatalog::compile(&[
            ViewConfig {
                name: "other".into(),
                match_clients: vec!["127.0.0.1/32".into()],
            },
            ViewConfig {
                name: "city".into(),
                match_clients: vec!["10.0.0.0/8".into()],
            },
        ])
        .unwrap(),
    );
    let city = views.id("city").unwrap();
    assert_ne!(city, DEFAULT_VIEW_ID);
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = handler_with(&views, answering_authority(), &capture);

    let name = Name::from_str("svc.example.").unwrap();
    let resolution = resolve_in_process(&handler, &name, RecordType::A, Some("city")).await;

    assert_eq!(resolution.rcode, ResponseCode::NoError);
    let outcome = capture.take();
    assert!(outcome.response_bytes.is_some(), "the entry is cacheable");
    assert_eq!(outcome.xdp_view_id, city);
}

/// Without a named view the source still picks it: the in-process request comes
/// from loopback, so the catalog's loopback view is what the entry is keyed by.
#[tokio::test]
async fn in_process_without_a_view_keys_by_the_loopback_source() {
    let views = Arc::new(
        ViewCatalog::compile(&[
            ViewConfig {
                name: "loopback".into(),
                match_clients: vec!["127.0.0.1/32".into()],
            },
            ViewConfig {
                name: "city".into(),
                match_clients: vec!["10.0.0.0/8".into()],
            },
        ])
        .unwrap(),
    );
    let loopback = views.id("loopback").unwrap();
    assert_ne!(loopback, DEFAULT_VIEW_ID);
    assert_eq!(loopback, views.select(Ipv4Addr::LOCALHOST.into()));
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = handler_with(&views, answering_authority(), &capture);

    let name = Name::from_str("svc.example.").unwrap();
    resolve_in_process(&handler, &name, RecordType::A, None).await;

    assert_eq!(capture.take().xdp_view_id, loopback);
}

/// The error send path stamps the view too: an authoritative `SERVFAIL` is not
/// cached, but the outcome must still report the request's context.
#[tokio::test]
async fn in_process_error_stamps_the_xdp_view_id() {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.0.0.0/8".into()],
        }])
        .unwrap(),
    );
    let city = views.id("city").unwrap();
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = handler_with(
        &views,
        Arc::new(ScriptedAuthority {
            reply: Scripted::Fail,
        }),
        &capture,
    );

    let name = Name::from_str("svc.example.").unwrap();
    let resolution = resolve_in_process(&handler, &name, RecordType::A, Some("city")).await;

    assert_eq!(resolution.rcode, ResponseCode::ServFail);
    let outcome = capture.take();
    assert!(outcome.response_bytes.is_none(), "SERVFAIL is not cached");
    assert_eq!(outcome.xdp_view_id, city);
}

/// An all-`Skip` chain answers `REFUSED`; it is never cached, but it still
/// carries the view the request selected.
#[tokio::test]
async fn all_skip_refused_carries_the_selected_view() {
    let views = Arc::new(
        ViewCatalog::compile(&[ViewConfig {
            name: "city".into(),
            match_clients: vec!["10.0.0.0/8".into()],
        }])
        .unwrap(),
    );
    let city = views.id("city").unwrap();
    let capture = Arc::new(OutcomeCaptureMiddleware::new());
    let handler = handler_with(
        &views,
        Arc::new(RecordingAuthority {
            seen: Arc::new(Mutex::new(Vec::new())),
        }),
        &capture,
    );

    let name = Name::from_str("svc.example.").unwrap();
    let resolution = resolve_in_process(&handler, &name, RecordType::A, Some("city")).await;

    assert_eq!(resolution.rcode, ResponseCode::Refused);
    let outcome = capture.take();
    assert!(outcome.response_bytes.is_none(), "REFUSED is not cached");
    assert_eq!(outcome.xdp_view_id, city);
}
