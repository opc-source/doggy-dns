use doggy_dns_basic::rrl::RrlConfig;

use doggy_dns_basic::view::{ViewCatalog, ViewConfig};

use doggy_dns_basic::{XdpConfig, XdpRefreshMode};

use doggy_dns_xdp::cache::make_cache_key;

use doggy_dns_xdp::cache::now_ktime_ns;

use doggy_dns_xdp::middleware::compute_cache_entry as build_cache_entry;

use doggy_dns_xdp::types::{CACHE_SHAPE_EDNS, CacheKey, RRL_CATEGORY_POSITIVE};

use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query, ResponseCode};

use hickory_proto::rr::{
    DNSClass, Name, RData, Record, RecordType,
    rdata::{A, opt::EdnsOption},
};

use std::net::{Ipv4Addr, UdpSocket};

use std::str::FromStr;

use std::time::Duration;

#[path = "../../linux_tests/helpers.rs"]
mod helpers;

use helpers::*;

/// Recompute an IPv6/UDP checksum from a tapped Ethernet frame.
fn ipv6_checksum_status(frame: &[u8]) -> Option<(u16, u16)> {
    if frame.len() < 62 || u16::from_be_bytes([frame[12], frame[13]]) != 0x86DD {
        return None;
    }
    let ip = &frame[14..54];
    if ip[6] != 17 {
        return None;
    }
    let udp_len = u16::from_be_bytes([frame[58], frame[59]]) as usize;
    if frame.len() < 62 + udp_len - 8 {
        return None;
    }
    let mut datagram = frame[54..54 + udp_len].to_vec();
    let wire = u16::from_be_bytes([datagram[6], datagram[7]]);
    datagram[6] = 0;
    datagram[7] = 0;
    // Pseudo-header: addresses, 32-bit upper-layer length, next header.
    let mut payload = Vec::with_capacity(40 + datagram.len());
    payload.extend_from_slice(&ip[8..24]);
    payload.extend_from_slice(&ip[24..40]);
    payload.extend_from_slice(&(udp_len as u32).to_be_bytes());
    payload.extend_from_slice(&[0, 0, 0, 17]);
    payload.extend_from_slice(&datagram);
    if payload.len() % 2 != 0 {
        payload.push(0);
    }
    let mut sum: u32 = payload
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_be_bytes(*chunk) as u32)
        .sum();
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let computed = (!sum) as u16;
    Some((wire, if computed == 0 { 0xFFFF } else { computed }))
}

/// Run one negative-hit replay case. `authoritative`/`recursion_available`
/// are the cached verdict's flags; the live query always asks for RD.
fn negative_replay_case(port: u16, tag: &str, authoritative: bool, recursion_available: bool) {
    let pin = pin_path(tag, port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("nx.example.").expect("name");
    let cached = nxdomain_response_with_soa(&name, authoritative, recursion_available);
    let (key, value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NXDomain,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert negative entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query_id: u16 = 0x8888;
    let mut query = query_for(&name, query_id);
    // RD is not part of the cache key, so a hit must echo the live query's
    // RD rather than the cached reply's.
    query[2] |= 0x01;
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query");

    // A negative hit replays the stored reply: the live query's ID, question
    // and RD, plus the cached flags, counts and authority section.
    let reply = recv_datagram(&socket).expect("nxdomain reply not answered in time");
    let mut expected = cached.clone();
    expected[0..2].copy_from_slice(&query_id.to_be_bytes());
    expected[2] |= 0x01;
    assert_eq!(
        reply, expected,
        "an NXDOMAIN hit must replay the stored authority section"
    );

    let message = Message::from_vec(&reply).expect("reply parses");
    assert_eq!(message.metadata.response_code, ResponseCode::NXDomain);
    assert_eq!(
        message.metadata.authoritative, authoritative,
        "the replay must keep the cached AA"
    );
    assert_eq!(
        message.metadata.recursion_available, recursion_available,
        "the replay must keep the cached RA"
    );
    assert!(
        message.metadata.recursion_desired,
        "the replay must echo the live query's RD"
    );
    assert_eq!(message.authorities.len(), 1);
    assert_eq!(message.authorities[0].record_type(), RecordType::SOA);

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

/// Run one CD-overlay case. `cached_cd` seeds the stored reply, `live_cd`
/// seeds the query; the replay must take the live bit in both directions.
fn positive_cd_case(port: u16, tag: &str, cached_cd: bool, live_cd: bool) {
    let pin = pin_path(tag, port);
    let _ = std::fs::remove_file(pinned_file(&pin));

    let mut attach = attach_lo(&config_for(&pin), port);
    let mut cache = attach.manager.take_cache();

    let name = Name::from_str("cd.example.").expect("name");
    let mut cached = positive_response(&name, Ipv4Addr::new(203, 0, 113, 9));
    if cached_cd {
        cached[3] |= 0x10;
    }
    assert_eq!(
        cached[3] & 0x10,
        if cached_cd { 0x10 } else { 0 },
        "the cached reply's CD setup"
    );
    let (key, value) = fixture_entry(
        &name,
        1,
        1,
        ResponseCode::NoError,
        &cached,
        Some(60),
        30,
        now_ktime_ns(),
    );
    cache.insert(&key, &value).expect("insert positive entry");

    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let query_id: u16 = 0x6666;
    let mut query = query_for(&name, query_id);
    if live_cd {
        query[3] |= 0x10;
    }
    socket
        .send_to(&query, ("127.0.0.1", port))
        .expect("send query");

    // CD is client-owned and, like RD, not part of the cache key.
    let reply = recv_datagram(&socket).expect("positive reply not answered in time");
    let mut expected = cached.clone();
    expected[0..2].copy_from_slice(&query_id.to_be_bytes());
    expected[3] = (expected[3] & !0x10) | (query[3] & 0x10);
    assert_eq!(reply, expected, "the replay must overlay only the live CD");
    assert_eq!(
        reply[3] & 0x10,
        if live_cd { 0x10 } else { 0 },
        "the replay must echo the live query's CD"
    );
    let message = Message::from_vec(&reply).expect("reply parses");
    assert_eq!(message.metadata.checking_disabled, live_cd);
    assert_eq!(message.answers.len(), 1);

    drop(cache);
    drop(attach);
    let _ = std::fs::remove_file(pinned_file(&pin));
}

mod admission;
mod edns;
mod lifecycle;
mod negative_flags;
mod rrl;
mod stale;
mod v4_v6;
mod views;
