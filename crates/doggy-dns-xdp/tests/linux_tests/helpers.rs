#![allow(clippy::disallowed_methods)]

use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_basic::{XdpAttachMode, XdpConfig, XdpRefreshMode};
use doggy_dns_xdp::XdpManager;
use doggy_dns_xdp::middleware::compute_cache_entry as build_cache_entry;
use doggy_dns_xdp::pin::versioned_pin_path;
use doggy_dns_xdp::stats::XdpStatsReader;
use doggy_dns_xdp::types::{CacheKey, CacheValue, XdpStats};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{
    DNSClass, Name, RData, Record, RecordType,
    rdata::{A, SOA},
};
use std::net::{Ipv4Addr, UdpSocket};
use std::str::FromStr;
use std::time::Duration;

/// Transaction id the helpers below stamp on cached responses; the query
/// helper takes its own id so a test can prove the id gets rewritten.
pub(super) const CACHED_ID: u16 = 0x1234;

/// Kernel fixtures build entries with fixed TTLs; this adapter keeps their
/// signature and leaves the positive cap open so their expiry assertions
/// stay valid. The production verdict/TTL policy is covered by the core
/// and middleware tests.
#[allow(clippy::too_many_arguments)]
pub(super) fn fixture_entry(
    qname: &Name,
    qtype: u16,
    qclass: u16,
    response_code: ResponseCode,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    negative_ttl: u64,
    now_ns: u64,
) -> (CacheKey, CacheValue) {
    fixture_entry_shaped(
        qname,
        qtype,
        qclass,
        0,
        response_code,
        resp_bytes,
        min_answer_ttl,
        negative_ttl,
        now_ns,
    )
}

/// The same fixture with an explicit cache shape. An EDNS entry must store
/// a reply that ends with the echoed 11-byte OPT.
#[allow(clippy::too_many_arguments)]
pub(super) fn fixture_entry_shaped(
    qname: &Name,
    qtype: u16,
    qclass: u16,
    shape: u32,
    response_code: ResponseCode,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    negative_ttl: u64,
    now_ns: u64,
) -> (CacheKey, CacheValue) {
    build_cache_entry(
        qname,
        qtype,
        qclass,
        shape,
        0,
        response_code == ResponseCode::NXDomain,
        0,
        resp_bytes,
        min_answer_ttl,
        u64::MAX,
        negative_ttl,
        now_ns,
    )
    .expect("cache entry")
}

/// A positive entry written into an explicit view. The cache key carries
/// the view, so a reply cached for one view is never replayed for another.
#[allow(clippy::too_many_arguments)]
pub(super) fn fixture_entry_with_view(
    qname: &Name,
    qtype: u16,
    qclass: u16,
    view_id: u32,
    resp_bytes: &[u8],
    min_answer_ttl: Option<u32>,
    negative_ttl: u64,
    now_ns: u64,
) -> (CacheKey, CacheValue) {
    build_cache_entry(
        qname,
        qtype,
        qclass,
        0,
        view_id,
        false,
        0,
        resp_bytes,
        min_answer_ttl,
        u64::MAX,
        negative_ttl,
        now_ns,
    )
    .expect("cache entry")
}

/// A positive reply for `name` whose answer section holds one A record for
/// `ip`, so a replay is distinguishable and has bytes beyond the question
/// to copy. hickory emits the question in canonical lowercase; a caller
/// wanting a specific 0x20 case stamps it onto the QNAME wire bytes
/// afterwards.
pub(super) fn positive_response(name: &Name, ip: Ipv4Addr) -> Vec<u8> {
    let mut message = Message::new(CACHED_ID, MessageType::Response, OpCode::Query);
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(RecordType::A);
    message.add_query(query);
    message.add_answer(Record::from_rdata(name.clone(), 60, RData::A(A(ip))));
    message.to_vec().expect("serialize reply")
}

pub(super) fn query_for(name: &Name, id: u16) -> Vec<u8> {
    query_for_class(name, id, DNSClass::IN)
}

pub(super) fn query_for_class(name: &Name, id: u16, class: DNSClass) -> Vec<u8> {
    let mut message = Message::new(id, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(RecordType::A);
    query.set_query_class(class);
    message.add_query(query);
    message.to_vec().expect("serialize query")
}

pub(super) fn query_bytes(name: &str) -> Vec<u8> {
    query_for(&Name::from_str(name).expect("valid name"), CACHED_ID)
}

/// The same question under another opcode (NOTIFY/UPDATE/STATUS): the cache
/// key is name/type/class only, so only the kernel's opcode gate keeps it
/// from replaying a cached QUERY answer.
pub(super) fn query_with_opcode(name: &str, id: u16, opcode: OpCode) -> Vec<u8> {
    let mut message = Message::new(id, MessageType::Query, opcode);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("valid name"));
    query.set_query_type(RecordType::A);
    message.add_query(query);
    message.to_vec().expect("serialize query")
}

/// The same question with an OPT record, so the additional section is not
/// empty and the cache must not answer it.
pub(super) fn query_bytes_with_edns(name: &str, id: u16) -> Vec<u8> {
    query_bytes_with_edns_payload(name, id, 1232)
}

pub(super) fn query_bytes_with_edns_payload(name: &str, id: u16, payload: u16) -> Vec<u8> {
    let mut message = Message::new(id, MessageType::Query, OpCode::Query);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("valid name"));
    query.set_query_type(RecordType::A);
    message.add_query(query);
    let mut edns = Edns::new();
    edns.set_max_payload(payload);
    message.set_edns(edns);
    message.to_vec().expect("serialize EDNS query")
}

/// Append root-owned, empty-RDATA additional records to a serialized query
/// and publish them in ARCOUNT. Only the RR type matters to the kernel
/// admission gates; the bytes pass through unchanged when it passes.
pub(super) fn append_additionals(query: &mut Vec<u8>, records: &[(u16, u16)]) {
    let added = u16::try_from(records.len()).expect("small fixture list");
    let arcount = u16::from_be_bytes([query[10], query[11]]) + added;
    query[10..12].copy_from_slice(&arcount.to_be_bytes());
    for &(rr_type, class) in records {
        query.push(0); // root owner name
        query.extend_from_slice(&rr_type.to_be_bytes());
        query.extend_from_slice(&class.to_be_bytes());
        query.extend_from_slice(&0u32.to_be_bytes()); // TTL
        query.extend_from_slice(&0u16.to_be_bytes()); // empty RDATA
    }
}

/// A cached reply shaped like userspace stores one for a clean EDNS request:
/// the answer carries the echoed OPT (11 bytes, no options) last.
pub(super) fn response_bytes_with_opt(name: &str, payload: u16) -> Vec<u8> {
    let mut message = Message::error_msg(CACHED_ID, OpCode::Query, ResponseCode::NoError);
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("valid name"));
    query.set_query_type(RecordType::A);
    message.add_query(query);
    let mut edns = Edns::new();
    edns.set_max_payload(payload);
    message.set_edns(edns);
    message.to_vec().expect("serialize EDNS reply")
}

pub(super) fn response_for(name: &Name, code: ResponseCode) -> Vec<u8> {
    let mut message = Message::error_msg(CACHED_ID, OpCode::Query, code);
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(RecordType::A);
    message.add_query(query);
    message.to_vec().expect("serialize response")
}

pub(super) fn response_bytes(name: &str, code: ResponseCode) -> Vec<u8> {
    response_for(&Name::from_str(name).expect("valid name"), code)
}

/// An NXDOMAIN or NODATA with the zone SOA in the authority section, the
/// shape userspace stores. `authoritative`/`recursion_available` select the
/// zone-owner and forward-resolver verdicts; a cache hit has to replay the
/// chosen AA/RA and the SOA, not rebuild a bare header from the query.
pub(super) fn negative_response_with_soa(
    name: &Name,
    response_code: ResponseCode,
    authoritative: bool,
    recursion_available: bool,
) -> Vec<u8> {
    let mut message = Message::new(CACHED_ID, MessageType::Response, OpCode::Query);
    message.metadata.authoritative = authoritative;
    message.metadata.recursion_available = recursion_available;
    message.metadata.response_code = response_code;
    let mut query = Query::new();
    query.set_name(name.clone());
    query.set_query_type(RecordType::A);
    message.add_query(query);
    let zone = Name::from_str("example.").expect("zone");
    let admin = Name::from_str("hostmaster.example.").expect("admin");
    message.add_authority(Record::from_rdata(
        zone.clone(),
        60,
        RData::SOA(SOA::new(zone, admin, 1, 3600, 600, 86400, 60)),
    ));
    message.to_vec().expect("serialize response")
}

pub(super) fn nxdomain_response_with_soa(
    name: &Name,
    authoritative: bool,
    recursion_available: bool,
) -> Vec<u8> {
    negative_response_with_soa(
        name,
        ResponseCode::NXDomain,
        authoritative,
        recursion_available,
    )
}

/// Pin path for one test's maps. Unique per test so the ignored suite can
/// run in any order without one test unlinking another's map.
pub(super) fn pin_path(tag: &str, port: u16) -> String {
    format!("/sys/fs/bpf/doggy-dns-test/{tag}-{port}")
}

/// The bpffs file `XdpManager` actually creates for the config path above:
/// the loader appends the cache format version, so every cleanup here has
/// to name that same file or the next run inherits this run's map.
pub(super) fn pinned_file(config_pin_path: &str) -> String {
    versioned_pin_path(config_pin_path)
}

pub(super) fn config_for(pin_path: &str) -> XdpConfig {
    XdpConfig {
        enabled: true,
        interface: "lo".to_string(),
        cache_size: 1024,
        positive_ttl: 30,
        negative_ttl: 30,
        refresh_mode: XdpRefreshMode::Stale,
        refresh_lease_secs: 2,
        attach_mode: XdpAttachMode::Auto,
        pin_path: pin_path.to_string(),
    }
}

/// Pin the calling thread to one CPU for the guard's lifetime.
///
/// The kernel RRL table is per-CPU and the XDP program runs in the
/// loopback softirq of the sending CPU, so two clients only share one
/// bucket when both queries are processed on the same CPU. A test that
/// wants that sharing must not let the scheduler move it between sends.
pub(super) struct OneCpu {
    previous: libc::cpu_set_t,
}

impl OneCpu {
    pub(super) fn pin() -> Self {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        // Safety: both sets are initialised before use, and each call
        // writes at most `size` bytes into the set it is given.
        unsafe {
            let mut previous: libc::cpu_set_t = std::mem::zeroed();
            assert_eq!(
                libc::sched_getaffinity(0, size, &mut previous),
                0,
                "read thread affinity: {}",
                std::io::Error::last_os_error()
            );
            let mut selected: libc::cpu_set_t = std::mem::zeroed();
            let cpu = (0..libc::CPU_SETSIZE as usize)
                .find(|&cpu| libc::CPU_ISSET(cpu, &previous))
                .expect("the test process is allowed on at least one CPU");
            libc::CPU_SET(cpu, &mut selected);
            assert_eq!(
                libc::sched_setaffinity(0, size, &selected),
                0,
                "pin thread to CPU {cpu}: {}",
                std::io::Error::last_os_error()
            );
            Self { previous }
        }
    }
}

impl Drop for OneCpu {
    fn drop(&mut self) {
        // Safety: `previous` was filled by `sched_getaffinity` and has not
        // been modified since.
        unsafe {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &self.previous);
        }
    }
}

/// Receive one datagram, or `None` when nothing arrives before the
/// timeout. XDP answers land on the sending socket within microseconds;
/// a query the kernel passes on has no listener here and yields an ICMP
/// port-unreachable error, which also reports as `None`.
pub(super) fn recv_datagram(socket: &UdpSocket) -> Option<Vec<u8>> {
    recv_datagram_with_timeout(socket, Duration::from_secs(2))
}

/// The leader assertions must not wait the full 2 s timeout: a 2 s lease
/// would expire while the test is still waiting for the absence of a reply.
pub(super) fn recv_datagram_with_timeout(socket: &UdpSocket, timeout: Duration) -> Option<Vec<u8>> {
    socket
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
    let mut buf = [0u8; 2048];
    match socket.recv_from(&mut buf) {
        Ok((len, _)) => Some(buf[..len].to_vec()),
        Err(_) => None,
    }
}

/// Poll the per-CPU counters until `done` holds or two seconds pass, then
/// return the last snapshot. The kernel counts on whichever CPU handled
/// the softirq, which need not be this thread's.
pub(super) fn wait_for_stats(stats: &XdpStatsReader, done: impl Fn(&XdpStats) -> bool) -> XdpStats {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snapshot = stats.snapshot().expect("read stats map");
        if done(&snapshot) || tokio::time::Instant::now() >= deadline {
            return snapshot;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Only one XDP program can be bound to `lo` at a time, and ignored tests
/// run in parallel threads by default: a second attach fails with EBUSY.
/// These tests therefore serialise on this lock, and waiting for it is
/// required — skipping instead would let CI pass without ever exercising
/// the attached program.
static LO_XDP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// An XDP manager attached to `lo`, holding the attach lock for as long as
/// the manager lives.
pub(super) struct LoXdpGuard {
    pub(super) manager: XdpManager,
    pub(super) _shared: std::sync::MutexGuard<'static, ()>,
}

/// Block until this thread may attach to `lo`, then load and attach.
pub(super) fn attach_lo(config: &XdpConfig, port: u16) -> LoXdpGuard {
    attach_lo_with_acl(config, port, &doggy_dns_basic::acl::AclConfig::default())
}

/// [`attach_lo`] with a kernel ACL policy.
pub(super) fn attach_lo_with_acl(
    config: &XdpConfig,
    port: u16,
    acl: &doggy_dns_basic::acl::AclConfig,
) -> LoXdpGuard {
    attach_lo_with_all(config, port, acl, &ViewCatalog::empty())
}

/// [`attach_lo`] with a client-region view catalog.
pub(super) fn attach_lo_with_views(
    config: &XdpConfig,
    port: u16,
    views: &ViewCatalog,
) -> LoXdpGuard {
    attach_lo_with_all(
        config,
        port,
        &doggy_dns_basic::acl::AclConfig::default(),
        views,
    )
}

/// Load and attach `lo` with both kernel-side policies.
pub(super) fn attach_lo_with_all(
    config: &XdpConfig,
    port: u16,
    acl: &doggy_dns_basic::acl::AclConfig,
    views: &ViewCatalog,
) -> LoXdpGuard {
    // A panicking test poisons the lock but still releases it, and this
    // thread re-attaches from scratch, so recover the guard rather than
    // failing on the poison.
    let shared = LO_XDP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match XdpManager::new(
        config,
        port,
        acl,
        &doggy_dns_basic::rrl::RrlConfig::default(),
        views,
    ) {
        Ok(manager) => LoXdpGuard {
            manager,
            _shared: shared,
        },
        Err(error) => panic!("load and attach XDP on port {port}: {error:#}"),
    }
}
