//! Shared handler handle and the in-process resolution `flush_cache` refresh uses.

use super::DoggyDnsHandler;
use async_trait::async_trait;
use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
use doggy_dns_plugin::naming::response_code_name;
use hickory_proto::op::{Header, HeaderCounts, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, Record, RecordType};
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::NetError;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponse;
use std::borrow::Cow;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};

/// A handler shared between the DNS runtime and later callers (refresh).
///
/// hickory has no blanket `RequestHandler` impl for smart pointers, and the
/// orphan rule rules out `impl RequestHandler for Arc<DoggyDnsHandler>` here —
/// neither the trait nor `Arc` is local, and `Arc` is not a fundamental type, so
/// the handler inside it does not make the impl legal. This newtype is local, so
/// it can carry the shared handle to `build_server` and delegate every request
/// to the one `DoggyDnsHandler` both sides hold.
#[derive(Clone)]
pub struct SharedHandler(Arc<DoggyDnsHandler>);

impl SharedHandler {
    pub fn new(handler: Arc<DoggyDnsHandler>) -> Self {
        Self(handler)
    }
}

#[async_trait]
impl RequestHandler for SharedHandler {
    async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        self.0
            .handle_request::<R, T>(request, response_handle)
            .await
    }
}

/// What one in-process resolution produced.
#[derive(Debug)]
pub struct Resolution {
    /// Final response code of the emitted message.
    pub rcode: ResponseCode,
    /// Answer-section records, re-parsed from the emitted response.
    pub answers: Vec<Record>,
}

impl Resolution {
    /// The status name operators see: `NODATA` when NOERROR carries no answer,
    /// otherwise the RFC mnemonic the logs already use.
    pub fn status(&self) -> Cow<'static, str> {
        if self.rcode == ResponseCode::NoError && self.answers.is_empty() {
            Cow::Borrowed("NODATA")
        } else {
            response_code_name(self.rcode)
        }
    }
}

/// The shape reported when the response could not be emitted or re-read.
fn failed_resolution() -> Resolution {
    Resolution {
        rcode: ResponseCode::ServFail,
        answers: Vec::new(),
    }
}

/// `ResponseHandler` that serializes the response and keeps what refresh
/// reports: the rcode and the answer records.
///
/// `MessageResponse` exposes neither its counts nor its answers, so the sink
/// emits the message and reads them back from the wire form. The emission is
/// what the server would have sent anyway; refresh is an admin path, so the
/// extra serialization is not on any query's critical path. A failed emission
/// or re-read is reported as `SERVFAIL`, never as an empty successful answer.
/// The returned `ResponseInfo` is the accurate one from the emission, so the
/// handler's own return value carries real record counts.
#[derive(Clone, Default)]
struct CapturingSink(Arc<Mutex<Option<Resolution>>>);

#[async_trait]
impl ResponseHandler for CapturingSink {
    async fn send_response<'a>(
        &mut self,
        response: MessageResponse<
            '_,
            'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
            impl Iterator<Item = &'a Record> + Send + 'a,
        >,
    ) -> Result<ResponseInfo, NetError> {
        let metadata = *response.metadata();
        let rcode = metadata.response_code;

        let mut bytes = Vec::new();
        let mut encoder = BinEncoder::new(&mut bytes);
        let (info, resolution) = match response.destructive_emit(&mut encoder) {
            Ok(info) => match Message::from_vec(&bytes) {
                Ok(message) => (
                    info,
                    Resolution {
                        rcode,
                        answers: message.answers,
                    },
                ),
                Err(_) => (info, failed_resolution()),
            },
            Err(_) => (
                ResponseInfo::from(Header {
                    metadata,
                    counts: HeaderCounts::default(),
                }),
                failed_resolution(),
            ),
        };

        *self.0.lock().expect("resolution sink poisoned") = Some(resolution);
        Ok(info)
    }
}

/// Resolve one query through the full handler pipeline (middlewares included),
/// bypassing only the client ACL.
///
/// The ACL bypass is deliberate and has no configuration: this path only ever
/// carries the server's own admin traffic (`flush_cache`'s `refresh` strategy),
/// which must work on a listener that refuses every client. It is not a query
/// entry point — a client request never reaches it — so the listener policy is
/// the only gate a client has to pass.
///
/// The XDP cache middleware writes its entry before the request returns, so a
/// completed call is also the cache overwrite. The call goes through `emit`, so
/// it also advances the process-wide rotation cursor: one extra turn on an
/// admin path, harmless for live traffic.
///
/// It goes through `DoggyDnsHandler::handle_request_internal` rather than the
/// public `RequestHandler` path: the synthetic request comes from loopback but
/// is not client traffic, so a deny-by-default listener must not refuse its own
/// cache refresh and count it in the ACL counters.
///
/// `view` names the view the entry belongs to. The synthetic request's source
/// is loopback, so without it the refresh would select whatever view that
/// address falls into instead of the one the cached entry was written for. An
/// unknown name falls back to `default`; the admin tooling validates the name
/// before it gets here.
pub async fn resolve_in_process(
    handler: &DoggyDnsHandler,
    name: &Name,
    rtype: RecordType,
    view: Option<&str>,
) -> Resolution {
    static NEXT_ID: AtomicU16 = AtomicU16::new(1);
    let mut message = Message::new(
        NEXT_ID.fetch_add(1, Ordering::Relaxed),
        MessageType::Query,
        OpCode::Query,
    );
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(rtype);
    message.add_query(query);

    let Ok(bytes) = message.to_vec() else {
        return failed_resolution();
    };
    let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let Ok(request) = Request::from_bytes(bytes, src, Protocol::Udp) else {
        return failed_resolution();
    };

    let sink = CapturingSink::default();
    let override_id = view.map(|name| handler.view_id(name).unwrap_or(DEFAULT_VIEW_ID));
    handler
        .handle_request_internal(&request, sink.clone(), override_id)
        .await;
    sink.0
        .lock()
        .expect("resolution sink poisoned")
        .take()
        .unwrap_or_else(failed_resolution)
}
