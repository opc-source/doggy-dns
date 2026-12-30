//! In-process resolution that `flush_cache`
//! refresh and `explain_query(resolve = true)` use.

use super::{DoggyDnsHandler, InternalCall};
use async_trait::async_trait;
use doggy_dns_plugin::naming::response_status_name;
use hickory_proto::op::{Header, HeaderCounts, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, Record, RecordType};
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::NetError;
use hickory_server::net::xfer::Protocol;
use hickory_server::server::{Request, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::MessageResponse;
use std::borrow::Cow;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};

/// What one in-process resolution produced.
#[derive(Debug)]
pub struct Resolution {
    /// Final response code of the emitted message.
    pub rcode: ResponseCode,
    /// Answer-section records, re-parsed from the emitted response.
    pub answers: Vec<Record>,
    pub aa: bool,
    pub ra: bool,
    /// Chain label of the handler that answered, when one did.
    pub answered_by: Option<String>,
}

impl Resolution {
    /// The status name operators see: `NODATA` when NOERROR carries no answer,
    /// otherwise the RFC mnemonic.
    pub fn status(&self) -> Cow<'static, str> {
        response_status_name(self.rcode, !self.answers.is_empty())
    }
}

/// The shape reported when a resolution failed before producing a response or
/// the emitted response could not be serialized or re-read: always `SERVFAIL`
/// with no answers, so a failure is never mistaken for an empty `NOERROR`
/// (NODATA) by either `flush_cache refresh` or `explain_query`.
fn failed_resolution() -> Resolution {
    Resolution {
        rcode: ResponseCode::ServFail,
        answers: Vec::new(),
        aa: false,
        ra: false,
        answered_by: None,
    }
}

/// `ResponseHandler` that serializes the response and keeps what refresh and
/// explain report: the rcode, flags and the answer records.
///
/// `MessageResponse` exposes neither its counts nor its answers, so the sink
/// emits the message and reads them back from the wire form. The emission is
/// what the server would have sent anyway; refresh and explain are admin
/// paths, so the extra serialization is not on any query's critical path. A
/// failed emission or re-read records [`failed_resolution`] (`SERVFAIL`, no
/// answers), never the metadata's response code with an empty answer section,
/// so a failure cannot surface as `NODATA`. The returned `ResponseInfo` is the
/// accurate one from the emission when it succeeded, so the handler's own
/// return value carries real record counts; on an emit failure it is the
/// header-only fallback built from the metadata.
#[derive(Clone, Default)]
struct CapturingSink(Arc<Mutex<Option<Resolution>>>);

impl CapturingSink {
    fn store(&self, resolution: Resolution) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(resolution);
    }

    fn take(&self) -> Option<Resolution> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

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
        let aa = metadata.authoritative;
        let ra = metadata.recursion_available;

        let mut bytes = Vec::new();
        let mut encoder = BinEncoder::new(&mut bytes);
        let (info, resolution) = match response.destructive_emit(&mut encoder) {
            Ok(info) => match Message::from_vec(&bytes) {
                Ok(message) => (
                    info,
                    Resolution {
                        rcode,
                        answers: message.answers,
                        aa,
                        ra,
                        answered_by: None,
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

        self.store(resolution);
        Ok(info)
    }
}

/// Records which chain entry answered, so explain can report `answered_by`
/// without changing what `flush_cache refresh` reads.
pub(crate) struct ResolutionObserver {
    answered_by: Mutex<Option<Arc<str>>>,
}

impl ResolutionObserver {
    pub(crate) fn new() -> Self {
        Self {
            answered_by: Mutex::new(None),
        }
    }

    pub(crate) fn record(&self, name: Option<Arc<str>>) {
        *self
            .answered_by
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = name;
    }

    fn take(&self) -> Option<String> {
        self.answered_by
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .map(|name| name.to_string())
    }
}

/// Resolve one query through the full handler pipeline (middlewares included),
/// bypassing only the client ACL.
///
/// The ACL bypass is deliberate and has no configuration: this path only ever
/// carries the server's own admin traffic (`flush_cache`'s `refresh` strategy
/// and `explain_query` with `resolve = true`), which must work on a listener
/// that refuses every client. It is not a query entry point — a client request
/// never reaches it — so the listener policy is the only gate a client has to
/// pass.
///
/// The XDP cache middleware writes its entry before the request returns, so a
/// completed call is also the cache overwrite. The call goes through `emit`, so
/// it also advances the process-wide rotation cursor: one extra turn on an
/// admin path, harmless for live traffic.
///
/// It goes through the private dispatch path with [`InternalCall`] rather than
/// the public `RequestHandler` path: the synthetic request comes from loopback
/// but is not client traffic, so a deny-by-default listener must not refuse its
/// own admin resolution and count it in the ACL counters.
///
/// `view` is the already-resolved view the entry belongs to. The synthetic
/// request's source is loopback, so without it the refresh would select
/// whatever view that address falls into; the caller validates the name and
/// resolves its id once, and an unknown name never reaches here.
pub async fn resolve_in_process(
    handler: &DoggyDnsHandler,
    name: &Name,
    rtype: RecordType,
    view: Option<u32>,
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

    let observer = ResolutionObserver::new();
    let sink = CapturingSink::default();
    handler
        .dispatch(
            &request,
            sink.clone(),
            Some(InternalCall {
                view_override: view,
                observer: &observer,
            }),
        )
        .await;
    let mut resolution = sink.take().unwrap_or_else(failed_resolution);
    resolution.answered_by = observer.take();
    resolution
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_poisoned_sink_lock_is_recovered() {
        let sink = CapturingSink::default();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = sink.0.lock().expect("fresh sink lock");
            panic!("poison the resolution sink");
        }));
        assert!(poisoned.is_err());
        assert!(sink.0.is_poisoned());
        sink.store(failed_resolution());
        assert_eq!(
            sink.take().expect("stored resolution").rcode,
            ResponseCode::ServFail
        );
    }

    #[test]
    fn a_poisoned_observer_lock_is_recovered() {
        let observer = ResolutionObserver::new();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = observer.answered_by.lock().expect("fresh observer lock");
            panic!("poison the resolution observer");
        }));
        assert!(poisoned.is_err());
        assert!(observer.answered_by.is_poisoned());
        observer.record(Some(Arc::from("sql[example.com]")));
        assert_eq!(observer.take().as_deref(), Some("sql[example.com]"));
    }
}
