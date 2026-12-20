#![allow(dead_code)]

//! Shared admission differential corpus and model/userspace comparison used by
//! both the host differential test and the Linux kernel integration test.

use doggy_dns_plugin::xdp::{XdpCacheShape, xdp_cache_admission};
use doggy_dns_xdp::cache::make_cache_key;
use doggy_dns_xdp::types::CACHE_SHAPE_EDNS;
use doggy_dns_xdp_abi::admission::{Admission, classify};
use hickory_proto::op::{Edns, Message, MessageType, OpCode, Query};
use hickory_proto::rr::rdata::opt::EdnsOption;
use hickory_proto::rr::{DNSClass, Name, RecordType};
use hickory_server::net::xfer::Protocol;
use hickory_server::server::Request;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;

pub const MAX_KERNEL_MESSAGE: usize = 1500 - 8;

pub fn query_wire(name: &str, qtype: RecordType, qclass: DNSClass, edns: Option<Edns>) -> Vec<u8> {
    let mut message = Message::new(0x4242, MessageType::Query, OpCode::Query);
    message.metadata.recursion_desired = true;
    let mut query = Query::new();
    query.set_name(Name::from_str(name).expect("valid test name"));
    query.set_query_type(qtype);
    query.set_query_class(qclass);
    message.add_query(query);
    if let Some(edns) = edns {
        message.set_edns(edns);
    }
    message.to_vec().expect("serialize query")
}

pub fn clean_edns(payload: u16) -> Edns {
    let mut edns = Edns::new();
    edns.set_max_payload(payload);
    edns
}

#[derive(Debug, PartialEq, Eq)]
pub struct UserspaceAdmission {
    key: doggy_dns_xdp_abi::CacheKey,
    shape: u32,
}

pub fn userspace_classify(wire: &[u8], view_id: u32) -> Option<UserspaceAdmission> {
    let request = Request::from_bytes(
        wire.to_vec(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53000),
        Protocol::Udp,
    )
    .ok()?;
    if request.metadata.message_type != MessageType::Query
        || request.metadata.op_code != OpCode::Query
    {
        return None;
    }
    let info = request.request_info().ok()?;
    if info.query.query_class() != DNSClass::IN {
        return None;
    }
    if matches!(info.query.query_type(), RecordType::AXFR | RecordType::IXFR) {
        return None;
    }
    let admission = xdp_cache_admission(&request)?;
    let shape = match admission.shape {
        XdpCacheShape::Plain => 0u32,
        XdpCacheShape::Edns => CACHE_SHAPE_EDNS,
    };
    let key = doggy_dns_xdp_abi::CacheKey {
        name_hash: admission.name_hash,
        qtype_class: ((admission.qtype as u32) << 16) | admission.qclass as u32,
        question_len: admission.question_len,
        shape,
        view_id,
    };
    let hickory_key = make_cache_key(
        info.query.name(),
        u16::from(info.query.query_type()),
        u16::from(info.query.query_class()),
        shape,
        view_id,
    );
    assert_eq!(
        key, hickory_key,
        "admission-derived key and hickory-derived key must agree"
    );
    Some(UserspaceAdmission { key, shape })
}

pub fn check(label: &str, wire: &[u8], view_id: u32) -> Option<Admission> {
    let kernel = classify(wire);
    let userspace = userspace_classify(wire, view_id);
    match (kernel, userspace) {
        (Some(admission), Some(userspace)) => {
            assert_eq!(
                admission.shape, userspace.shape,
                "{label}: shape mismatch for {wire:02x?}"
            );
            let expected = doggy_dns_xdp_abi::admission::cache_key(&admission, view_id);
            assert_eq!(
                expected, userspace.key,
                "{label}: cache key mismatch for {wire:02x?} (admission {admission:?})"
            );
        }
        (None, None) => {}
        (Some(admission), None) => {
            panic!("{label}: kernel admits but userspace rejects: {wire:02x?} ({admission:?})")
        }
        (None, Some(userspace)) => {
            assert!(
                wire.len() > MAX_KERNEL_MESSAGE,
                "{label}: userspace admits but kernel bypasses within its size bound: \
                 {wire:02x?} ({userspace:?})"
            );
        }
    }

    // The raw parser must never panic on arbitrary bytes.
    if let Some(admission) = kernel {
        assert_admission_invariants(&admission);
    }
    kernel
}

pub fn assert_admission_invariants(admission: &Admission) {
    assert_eq!(admission.qclass, 1);
    assert!(admission.question_len >= 5);
    assert!(admission.question_len <= 259);
    assert!(matches!(admission.shape, 0 | CACHE_SHAPE_EDNS));
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

pub fn base_queries() -> Vec<Vec<u8>> {
    let mut bases = Vec::new();
    bases.push(query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        None,
    ));
    bases.push(query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    ));
    bases.push(query_wire(
        "mail.example.org.",
        RecordType::AAAA,
        DNSClass::IN,
        Some(clean_edns(512)),
    ));
    let mut do_edns = clean_edns(1232);
    do_edns.set_dnssec_ok(true);
    bases.push(query_wire(
        "do.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(do_edns),
    ));
    let mut option_edns = clean_edns(1232);
    option_edns
        .options_mut()
        .insert(EdnsOption::Unknown(65001, vec![9, 9]));
    bases.push(query_wire(
        "opt.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(option_edns),
    ));
    bases
}

pub fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut wire = base.to_vec();
    let rounds = 1 + rng.below(4);
    for _ in 0..rounds {
        match rng.below(12) {
            0 => {
                // Flip a random bit in the header or early bytes.
                if !wire.is_empty() {
                    let idx = rng.below(wire.len());
                    let bit = 1u8 << rng.below(8);
                    wire[idx] ^= bit;
                }
            }
            1 => {
                // Random byte write.
                if !wire.is_empty() {
                    let idx = rng.below(wire.len());
                    wire[idx] = rng.next() as u8;
                }
            }
            2 => {
                // Truncate.
                let cut = rng.below(wire.len() + 1);
                wire.truncate(cut);
            }
            3 => {
                // Append random bytes (possibly past the kernel size bound).
                let count = 1 + rng.below(12);
                for _ in 0..count {
                    wire.push(rng.next() as u8);
                }
            }
            4 => {
                // Force one header field to a small adversarial value.
                if wire.len() >= 12 {
                    let offset = 2 * rng.below(6);
                    let value = rng.next() as u16;
                    wire[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
                }
            }
            5 => {
                // Make the question carry a compression pointer or root.
                if wire.len() >= 14 {
                    wire[12] = [0xC0, 0x00, 0x01, 0xFF][rng.below(4)];
                    wire[13] = rng.next() as u8;
                }
            }
            6 => {
                // Append a structurally clean OPT RR and bump ARCOUNT.
                if wire.len() >= 12 {
                    wire.extend_from_slice(&[0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 0]);
                    let ar = u16::from_be_bytes([wire[10], wire[11]]).wrapping_add(1);
                    wire[10..12].copy_from_slice(&ar.to_be_bytes());
                }
            }
            7 => {
                // Duplicate a slice of the message.
                if wire.len() > 12 {
                    let start = 12 + rng.below(wire.len() - 12);
                    let len = 1 + rng.below(wire.len() - start);
                    let copy = wire[start..start + len].to_vec();
                    wire.extend_from_slice(&copy);
                }
            }
            8 => {
                // Swap two bytes in the question or OPT trailer.
                if wire.len() > 12 {
                    let a = 12 + rng.below(wire.len() - 12);
                    let b = 12 + rng.below(wire.len() - 12);
                    wire.swap(a, b);
                }
            }
            9 => {
                // Zero the tail as if a section was cleared.
                if wire.len() > 12 {
                    let start = 12 + rng.below(wire.len() - 12);
                    for byte in &mut wire[start..] {
                        *byte = 0;
                    }
                }
            }
            10 => {
                // Truncate at the kernel's size boundary neighborhood.
                if wire.len() > 1400 {
                    wire.truncate(1400 + rng.below(120));
                }
            }
            _ => {
                // Splice a random slice out.
                if wire.len() > 14 {
                    let start = 12 + rng.below(wire.len() - 12);
                    let end = start + rng.below(wire.len() - start + 1);
                    wire.drain(start..end);
                }
            }
        }
    }
    if wire.len() > 1600 {
        wire.truncate(1600);
    }
    wire
}
