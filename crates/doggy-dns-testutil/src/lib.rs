#![allow(clippy::disallowed_methods)]

//! Shared test scaffolding for the doggy-dns test targets and benchmarks.
//!
//! Dev-only (`publish = false`): nothing in a product crate depends on this, so
//! the helpers may `unwrap()` exactly like the test files they came from.
//!
//! The pieces here used to be copied per test target: the wire-level query
//! builder (five copies), the response handler that serialises what the server
//! would send (`MockResponseHandler`, `ByteCapturingHandler`,
//! `MockResponseHandler` again as a no-op), and the ~50-line `ZoneHandler` mocks
//! (`ErrorZoneHandler`, `LookupErrorZoneHandler`, `BreakZoneHandler`,
//! `ExternalAnswerHandler`, ...).

use async_trait::async_trait;
use doggy_dns_plugin::authority::{AuthorityHandler, ZoneAuthority};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::RData;
use hickory_proto::rr::rdata::{A, SOA};
use hickory_proto::rr::{DNSClass, LowerName, Name, Record, RecordType};
use hickory_proto::serialize::binary::BinEncoder;
use hickory_server::net::xfer::Protocol;
use hickory_server::net::{DnsError, NetError, NoRecords};
use hickory_server::server::{Request, RequestInfo, ResponseHandler, ResponseInfo};
use hickory_server::zone_handler::{
    AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, MessageResponse,
    ZoneHandler, ZoneType,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::UdpSocket;

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

/// A private (0700) temporary directory removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "doggy-dns-test-{}-{}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Encode one recursion-desired `UDP` query for `domain`/`rtype`.
///
/// A `Request` cannot be built from a `Query` alone: hickory hands handlers the
/// datagram it parsed, so a test must encode a whole message first. Each target
/// used to repeat those ten lines, with the message id and the EDNS opt-in
/// drifting between copies — the golden test pins its id into the expected
/// bytes, so the id stays an explicit argument rather than a hidden default.
pub fn dns_request(id: u16, domain: &str, rtype: RecordType, edns: Option<Edns>) -> Request {
    dns_request_with_opcode(id, domain, rtype, edns, OpCode::Query)
}

/// The same wire builder with an explicit opcode, for the non-`QUERY` paths
/// that must be refused before any authority is asked.
pub fn dns_request_with_opcode(
    id: u16,
    domain: &str,
    rtype: RecordType,
    edns: Option<Edns>,
    op_code: OpCode,
) -> Request {
    dns_request_full(id, domain, rtype, edns, op_code, DNSClass::IN)
}

/// The same wire builder with an explicit query class, for the non-IN paths
/// that must be refused before any authority is asked.
pub fn dns_request_with_class(
    id: u16,
    domain: &str,
    rtype: RecordType,
    edns: Option<Edns>,
    query_class: DNSClass,
) -> Request {
    dns_request_full(id, domain, rtype, edns, OpCode::Query, query_class)
}

fn dns_request_full(
    id: u16,
    domain: &str,
    rtype: RecordType,
    edns: Option<Edns>,
    op_code: OpCode,
    query_class: DNSClass,
) -> Request {
    let mut message = Message::new(id, MessageType::Query, op_code);
    message.metadata.recursion_desired = true;

    let mut query = Query::new();
    query.set_name(Name::from_str(domain).unwrap());
    query.set_query_type(rtype);
    query.set_query_class(query_class);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }

    let bytes = message.to_vec().unwrap();
    let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 12345));
    Request::from_bytes(bytes, src, Protocol::Udp).unwrap()
}

/// A `ResponseHandler` that serialises the response exactly as the server would.
///
/// It keeps the raw datagram for byte comparison and the reparsed `Message` for
/// structural assertions. The message is parsed from the emitted bytes, never
/// re-serialised from the response object, so a caller asserting on it sees the
/// same thing a client would.
#[derive(Clone, Default)]
pub struct CapturingHandler {
    bytes: Arc<Mutex<Vec<u8>>>,
    message: Arc<Mutex<Option<Message>>>,
}

impl CapturingHandler {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last emitted datagram.
    pub fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().unwrap().clone()
    }

    /// The last emitted datagram, reparsed.
    pub fn message(&self) -> Option<Message> {
        self.message.lock().unwrap().clone()
    }

    /// The response code of the last emitted datagram, if anything was sent.
    pub fn response_code(&self) -> Option<ResponseCode> {
        self.message().map(|message| message.metadata.response_code)
    }
}

#[async_trait]
impl ResponseHandler for CapturingHandler {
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
        let mut bytes = Vec::new();
        let mut encoder = BinEncoder::new(&mut bytes);
        encoder.set_max_size(u16::MAX);
        let info = response
            .destructive_emit(&mut encoder)
            .expect("serialize test response");
        let message = Message::from_vec(&bytes).expect("parse serialized test response");
        *self.bytes.lock().unwrap() = bytes;
        *self.message.lock().unwrap() = Some(message);
        Ok(info)
    }
}

/// The lookup decision a [`MockZoneHandler`] makes for one query.
///
/// The full `lookup` argument list is forwarded, so a test that observes the
/// request info or the lookup options needs no `ZoneHandler` boilerplate of its
/// own.
type LookupFn = dyn for<'a, 'b, 'c> Fn(
        &'a LowerName,
        RecordType,
        Option<&'b RequestInfo<'c>>,
        LookupOptions,
    ) -> LookupControlFlow<AuthLookup>
    + Send
    + Sync;

/// A `ZoneHandler` backed by a closure.
///
/// `search` and `nsec_records` always skip; every test that needed a handler
/// mock only ever varied the `lookup` outcome and the zone identity, which is
/// what the constructor takes.
pub struct MockZoneHandler {
    zone_type: ZoneType,
    origin: LowerName,
    behavior: Box<LookupFn>,
}

impl MockZoneHandler {
    /// A handler in `zone_type` zone with `origin`, answering through `behavior`.
    pub fn new(
        zone_type: ZoneType,
        origin: &str,
        behavior: impl for<'a, 'b, 'c> Fn(
            &'a LowerName,
            RecordType,
            Option<&'b RequestInfo<'c>>,
            LookupOptions,
        ) -> LookupControlFlow<AuthLookup>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            zone_type,
            origin: LowerName::from(Name::from_str(origin).expect("valid zone origin")),
            behavior: Box::new(behavior),
        }
    }
}

#[async_trait]
impl ZoneHandler for MockZoneHandler {
    fn zone_type(&self) -> ZoneType {
        self.zone_type
    }

    fn metrics_label(&self) -> &'static str {
        "mock"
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
        request_info: Option<&RequestInfo<'_>>,
        lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        (self.behavior)(name, rtype, request_info, lookup_options)
    }

    async fn search(
        &self,
        _request: &Request,
        _lookup_options: LookupOptions,
    ) -> (
        LookupControlFlow<AuthLookup>,
        Option<hickory_proto::rr::TSigResponseContext>,
    ) {
        (LookupControlFlow::Skip, None)
    }

    async fn nsec_records(
        &self,
        _name: &LowerName,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }
}

/// An external handler that breaks with a clamped upstream negative, the way
/// `forward` does after carrying the SOA out of the resolver. The `response_code`
/// picks the verdict the negative reports (NXDomain or NoError for NODATA).
pub fn external_negative_soa(response_code: ResponseCode) -> MockZoneHandler {
    MockZoneHandler::new(ZoneType::External, ".", move |_, _, _, _| {
        // Typed `Record<SOA>`: `NoRecords::soa` rejects an untyped `Record`,
        // which is why this cannot reuse `test_soa`'s `Record<RData>`.
        let soa = Record::from_rdata(
            Name::from_str("test.").unwrap(),
            60,
            SOA::new(
                Name::from_str("test.").unwrap(),
                Name::from_str("admin.test.").unwrap(),
                1,
                3600,
                600,
                86400,
                60,
            ),
        );
        // `NoRecords` is `#[non_exhaustive]`: build through the constructor and
        // the public fields, not a struct literal.
        let mut no_records = NoRecords::new(Query::new(), response_code);
        no_records.soa = Some(Box::new(soa));
        no_records.negative_ttl = Some(60);
        LookupControlFlow::Break(Err(LookupError::NetError(NetError::Dns(
            DnsError::NoRecordsFound(no_records),
        ))))
    })
}

/// A deterministic apex SOA for tests that need an authoritative adapter.
pub fn test_soa(zone: &str, ttl: u32) -> Record {
    let origin = Name::from_str(zone).expect("valid test zone");
    let admin = Name::from_str(&format!("hostmaster.{zone}")).expect("valid admin name");
    Record::from_rdata(
        origin.clone(),
        ttl,
        RData::SOA(SOA::new(origin, admin, 1, 3600, 600, 86400, ttl)),
    )
}

/// Wrap a hickory zone handler as an external (native/forward) authority.
pub fn external_authority<Z>(handler: Z) -> Arc<dyn AuthorityHandler>
where
    Z: ZoneHandler + 'static,
{
    Arc::new(ZoneAuthority::external(Arc::new(handler)))
}

/// Wrap a hickory zone handler as a zone-owning authority.
pub fn authoritative_authority<Z>(
    handler: Z,
    soa: Record,
    negative_ttl: u32,
) -> Arc<dyn AuthorityHandler>
where
    Z: ZoneHandler + 'static,
{
    Arc::new(ZoneAuthority::authoritative(
        Arc::new(handler),
        Arc::new(soa),
        negative_ttl,
    ))
}

/// A name from the host's `/etc/hosts` that maps to an IPv4 address and is not
/// one of hickory's RFC 6761 special-use zones (`.localhost.`, `.invalid.`,
/// `.local.`, `.onion.`).
///
/// Those names are answered inside the resolver before the hosts file is read,
/// so they cannot prove that a resolver consults it. Returns `None` when the
/// file holds only such entries (a minimal Linux image); the caller should skip
/// its assertion instead of assuming a particular file.
pub fn hosts_a_entry() -> Option<(String, Ipv4Addr)> {
    let contents = std::fs::read_to_string("/etc/hosts").ok()?;
    for line in contents.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        let mut fields = line.split_whitespace();
        let Some(ip) = fields.next().and_then(|ip| ip.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        for label in fields {
            let fqdn = format!("{}.", label.to_ascii_lowercase());
            let special = ["localhost.", "invalid.", "local.", "onion."]
                .iter()
                .any(|zone| fqdn.ends_with(&format!(".{zone}")) || fqdn == *zone);
            if !special && Name::from_ascii(&fqdn).is_ok() {
                return Some((fqdn, ip));
            }
        }
    }
    None
}

/// Spawn a loopback UDP upstream that answers every query with a NOERROR
/// reply carrying one A record (`192.0.2.1`), so forward-path tests stay
/// hermetic and never reach a public resolver.
pub async fn spawn_mock_upstream() -> SocketAddr {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind mock upstream");
    let addr = socket.local_addr().expect("mock upstream addr");
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, src)) = socket.recv_from(&mut buf).await {
            let Ok(request) = Message::from_vec(&buf[..n]) else {
                continue;
            };
            let Some(query) = request.queries.first().cloned() else {
                continue;
            };
            let mut response =
                Message::new(request.metadata.id, MessageType::Response, OpCode::Query);
            response.metadata.recursion_desired = request.metadata.recursion_desired;
            response.metadata.recursion_available = true;
            response.metadata.response_code = ResponseCode::NoError;
            response.add_query(query.clone());
            response.add_answer(Record::from_rdata(
                query.name().clone(),
                30,
                RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
            ));
            if let Ok(bytes) = response.to_vec() {
                let _ = socket.send_to(&bytes, src).await;
            }
        }
    });
    addr
}

/// Pick distinct ports for parallel fixtures, below the usual ephemeral range
/// so outgoing connections and mock upstreams won't take them before startup.
/// The child binds its own sockets, so an unrelated process can still race it.
pub fn dns_test_port(ip: impl Into<std::net::IpAddr>) -> u16 {
    use std::net::{TcpListener, UdpSocket};
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);
    let ip = ip.into();
    for _ in 0..128 {
        let offset = std::process::id()
            .wrapping_mul(131)
            .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = 10000 + (offset % 20000) as u16;
        if let Ok(_tcp) = TcpListener::bind((ip, port))
            && UdpSocket::bind((ip, port)).is_ok()
        {
            return port;
        }
    }
    panic!("no free TCP and UDP port for {ip}");
}
