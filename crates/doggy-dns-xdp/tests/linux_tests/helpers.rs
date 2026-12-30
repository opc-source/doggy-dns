#![allow(clippy::disallowed_methods)]
#![allow(dead_code)]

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

/// The same question with an explicit transaction id.
pub(super) fn query_named(name: &str, id: u16) -> Vec<u8> {
    query_for(&Name::from_str(name).expect("valid name"), id)
}

/// A minimal cached reply whose only record is the echoed question, so tests
/// that only inspect cache plumbing can compare the replayed bytes directly.
pub(super) fn synthetic_reply(len: usize) -> Vec<u8> {
    let mut reply = vec![0u8; len];
    reply[..2].copy_from_slice(&CACHED_ID.to_be_bytes());
    reply[2] = 0x81; // QR=1, RD=1
    reply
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

/// Remove the versioned pin file for one test's config path.
pub(super) fn cleanup(pin: &str) {
    let _ = std::fs::remove_file(pinned_file(pin));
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
        hook_mode: doggy_dns_basic::XdpHookMode::Auto,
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

// ---------------------------------------------------------------------------
// Raw-frame helpers: loopback ignores the MAC addresses, so tests can build
// Ethernet + IP + UDP frames that a normal socket cannot express (fragment
// flags, an IPv4-mapped IPv6 source, an over-claimed UDP length).
// ---------------------------------------------------------------------------

pub(super) const ETH_P_IP: u16 = 0x0800;
pub(super) const ETH_P_IPV6: u16 = 0x86DD;
pub(super) const ETH_P_ALL: u16 = 0x0003;

pub(super) fn loopback_index() -> i32 {
    let name = c"lo";
    // Safety: `name` is a valid NUL-terminated string for the duration.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    assert!(index != 0, "lo must exist");
    index as i32
}

/// Open a non-blocking AF_PACKET tap on `lo` that sees every frame the
/// interface receives (injected queries and XDP_TX replies alike). It is
/// needed because loopback does not deliver an XDP_TX reply to an
/// AF_PACKET-injected query back to a UDP socket: the reply is on the wire
/// (and counted as a hit) but never reaches `recv_from`. Open the tap
/// before sending the query; the caller closes the fd with `libc::close`.
pub(super) fn open_lo_sniffer() -> libc::c_int {
    // Safety: a zeroed sockaddr_ll is a valid initialised value, and the
    // pointers below stay live for the duration of each call.
    unsafe {
        let fd = libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW,
            (libc::ETH_P_ALL as u16).to_be() as i32,
        );
        assert!(
            fd >= 0,
            "open lo sniffer: {}",
            std::io::Error::last_os_error()
        );
        let mut addr: libc::sockaddr_ll = std::mem::zeroed();
        addr.sll_family = libc::AF_PACKET as u16;
        addr.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        addr.sll_ifindex = loopback_index();
        let bound = libc::bind(
            fd,
            &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        );
        assert_eq!(
            bound,
            0,
            "bind lo sniffer: {}",
            std::io::Error::last_os_error()
        );
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        assert!(
            flags >= 0,
            "read sniffer flags: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK),
            0,
            "set sniffer nonblock: {}",
            std::io::Error::last_os_error()
        );
        fd
    }
}

/// Receive one tapped frame, or `None` when none is queued right now.
pub(super) fn recv_tapped_frame(fd: libc::c_int) -> Option<Vec<u8>> {
    let mut buf = [0u8; 2048];
    // Safety: `buf` is live for the call and `fd` is a valid open socket.
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    if n > 0 {
        Some(buf[..n as usize].to_vec())
    } else {
        None
    }
}

/// Inject one raw Ethernet frame on `lo` via AF_PACKET, so fields a UDP socket
/// cannot set reach XDP exactly as built. The frame takes the same loopback
/// receive path as ordinary traffic, which is where the XDP program runs.
pub(super) fn send_frame_on_lo(frame: &[u8], eth_proto: u16) {
    // Safety: a zeroed sockaddr_ll is a valid initialised value, and the
    // pointers below stay live for the duration of each call.
    unsafe {
        let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, eth_proto.to_be() as i32);
        assert!(
            fd >= 0,
            "open AF_PACKET socket: {}",
            std::io::Error::last_os_error()
        );
        let mut addr: libc::sockaddr_ll = std::mem::zeroed();
        addr.sll_family = libc::AF_PACKET as u16;
        addr.sll_protocol = eth_proto.to_be();
        addr.sll_ifindex = loopback_index();
        addr.sll_halen = 6;
        let sent = libc::sendto(
            fd,
            frame.as_ptr() as *const libc::c_void,
            frame.len(),
            0,
            &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        );
        libc::close(fd);
        assert_eq!(
            sent,
            frame.len() as isize,
            "inject frame: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// One's-complement checksum over an IPv4 header whose check field is zero.
pub(super) fn ipv4_header_checksum(header: &[u8]) -> u16 {
    let mut sum = 0u32;
    for pair in header.as_chunks::<2>().0 {
        sum += u16::from_be_bytes(*pair) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Hand-build an Ethernet + IPv4 + UDP frame carrying `payload`, with the
/// IPv4 fragment field set verbatim. The UDP checksum stays zero (optional
/// for IPv4); the IP header checksum is computed so the stack accepts the
/// frame when XDP passes it on.
pub(super) fn fragmented_udp_frame(
    src_port: u16,
    dst_port: u16,
    ip_id: u16,
    frag_off: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let mut frame = vec![0u8; 14 + 20 + udp_len];
    // Ethernet: loopback ignores the addresses; only the type matters.
    frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
    let ip = &mut frame[14..34];
    ip[0] = 0x45; // IPv4, 20-byte header
    ip[2..4].copy_from_slice(&((20 + udp_len) as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&frag_off.to_be_bytes());
    ip[8] = 64; // TTL
    ip[9] = 17; // UDP
    ip[12..16].copy_from_slice(&[127, 0, 0, 1]);
    ip[16..20].copy_from_slice(&[127, 0, 0, 1]);
    let check = ipv4_header_checksum(ip);
    ip[10..12].copy_from_slice(&check.to_be_bytes());
    let udp = &mut frame[34..];
    udp[0..2].copy_from_slice(&src_port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    udp[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    udp[8..].copy_from_slice(payload);
    frame
}

/// An Ethernet + IPv4 + UDP frame carrying `payload` whose UDP header
/// publishes `claimed_udp_len` instead of the truthful datagram length.
pub(super) fn udp_frame_with_claimed_len(
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
    claimed_udp_len: u16,
) -> Vec<u8> {
    let mut frame = fragmented_udp_frame(src_port, dst_port, 0, 0, payload);
    frame[34 + 4..34 + 6].copy_from_slice(&claimed_udp_len.to_be_bytes());
    frame
}

/// An Ethernet/IPv6/UDP frame carrying `dns`. The inbound UDP checksum is
/// left zero: the fast path never validates it, and the reply is the only
/// frame whose checksum this test would care about.
pub(super) fn ipv6_frame(port: u16, src: [u8; 16], dst: [u8; 16], dns: &[u8]) -> Vec<u8> {
    let mut out = vec![0x02, 0, 0, 0, 0, 0x02, 0x02, 0, 0, 0, 0, 0x01];
    out.extend_from_slice(&ETH_P_IPV6.to_be_bytes());

    out.extend_from_slice(&0x6000_0000u32.to_be_bytes()); // version, class, flow
    out.extend_from_slice(&((8 + dns.len()) as u16).to_be_bytes()); // payload len
    out.push(17); // next header: UDP
    out.push(64); // hop limit
    out.extend_from_slice(&src);
    out.extend_from_slice(&dst);

    out.extend_from_slice(&12345u16.to_be_bytes()); // source port
    out.extend_from_slice(&port.to_be_bytes()); // destination port
    out.extend_from_slice(&((8 + dns.len()) as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // UDP checksum
    out.extend_from_slice(dns);
    out
}

/// The DNS payload of a tapped Ethernet + IPv4 + UDP frame, if it is one.
pub(super) fn tapped_dns_payload(frame: &[u8], source: u16, dest: u16) -> Option<&[u8]> {
    if frame.len() < 14 + 20 + 8 {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETH_P_IP {
        return None;
    }
    let ip = &frame[14..];
    if ip[9] != 17 {
        return None;
    }
    let ip_hdr_len = (ip[0] & 0x0f) as usize * 4;
    // The XDP reply can carry a few padding bytes past the datagram (the
    // kernel copies in `COPY_CHUNK` pieces), so trim by the IPv4 total
    // length rather than by the end of the tapped frame.
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    let limit = total_len.min(ip.len());
    if limit < ip_hdr_len + 8 {
        return None;
    }
    let udp = &ip[ip_hdr_len..limit];
    if udp[..2] != source.to_be_bytes() || udp[2..4] != dest.to_be_bytes() {
        return None;
    }
    Some(&udp[8..])
}

/// The same for an Ethernet + IPv6 + UDP frame: the trailing bytes past the
/// datagram are Ethernet padding, so trim by the IPv6 payload length.
pub(super) fn tapped_dns_payload_v6(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < 14 + 40 + 8 {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETH_P_IPV6 {
        return None;
    }
    let ip = &frame[14..54];
    if ip[6] != 17 {
        return None;
    }
    let payload_len = u16::from_be_bytes([ip[4], ip[5]]) as usize;
    let limit = (54 + payload_len).min(frame.len());
    if limit < 54 + 8 {
        return None;
    }
    Some(&frame[62..limit])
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

impl std::ops::Deref for LoXdpGuard {
    type Target = XdpManager;

    fn deref(&self) -> &Self::Target {
        &self.manager
    }
}

impl std::ops::DerefMut for LoXdpGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.manager
    }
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
    let compiled_acl = acl.compile().expect("compile acl");
    let compiled_rrl = doggy_dns_basic::rrl::RrlConfig::default()
        .compile()
        .expect("compile rrl");
    match XdpManager::new(config, port, &compiled_acl, &compiled_rrl, views) {
        Ok(manager) => LoXdpGuard {
            manager,
            _shared: shared,
        },
        Err(error) => panic!("load and attach XDP on port {port}: {error:#}"),
    }
}
