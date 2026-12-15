#![allow(clippy::disallowed_methods)]

//! Differential + deterministic mutation fuzzing between the kernel admission
//! model (`doggy_dns_xdp_abi::admission`) and the userspace request classifier
//! (`xdp_cache_shape` + `make_cache_key`).
//!
//! Every wire packet produced here must land on the same side:
//!
//! - admitted by both, with identical cache-key fields and EDNS shape;
//! - bypassed by both (or, only for a message over the kernel's 1492-byte UDP
//!   bound, admitted by userspace and deliberately passed by the kernel).

use doggy_dns_plugin::xdp::{XdpCacheShape, xdp_cache_shape};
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

const MAX_KERNEL_MESSAGE: usize = 1500 - 8;

fn query_wire(name: &str, qtype: RecordType, qclass: DNSClass, edns: Option<Edns>) -> Vec<u8> {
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

fn clean_edns(payload: u16) -> Edns {
    let mut edns = Edns::new();
    edns.set_max_payload(payload);
    edns
}

#[derive(Debug, PartialEq, Eq)]
struct UserspaceAdmission {
    key: doggy_dns_xdp_abi::CacheKey,
    shape: u32,
}

fn userspace_classify(wire: &[u8], view_id: u32) -> Option<UserspaceAdmission> {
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
    let shape = match xdp_cache_shape(&request)? {
        XdpCacheShape::Plain => 0u32,
        XdpCacheShape::Edns => CACHE_SHAPE_EDNS,
    };
    let key = make_cache_key(
        info.query.name(),
        u16::from(info.query.query_type()),
        u16::from(info.query.query_class()),
        shape,
        view_id,
    );
    Some(UserspaceAdmission { key, shape })
}

fn compare(label: &str, wire: &[u8], view_id: u32) {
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
}

fn assert_admission_invariants(admission: &Admission) {
    assert_eq!(admission.qclass, 1);
    assert!(admission.question_len >= 5);
    assert!(admission.question_len <= 259);
    assert!(matches!(admission.shape, 0 | CACHE_SHAPE_EDNS));
}

#[test]
fn structural_corpus_matches_userspace() {
    let names = [
        "www.example.com.",
        "a.b.c.d.e.example.org.",
        "UPPER.CASE.Example.",
        "x.",
        ".",
    ];
    let types = [RecordType::A, RecordType::AAAA, RecordType::TXT];
    let classes = [DNSClass::IN, DNSClass::CH];

    for name in names {
        for qtype in types {
            for qclass in classes {
                for edns in [
                    None,
                    Some(clean_edns(512)),
                    Some(clean_edns(1232)),
                    {
                        let mut edns = clean_edns(1232);
                        edns.set_dnssec_ok(true);
                        Some(edns)
                    },
                    {
                        let mut edns = clean_edns(1232);
                        edns.options_mut()
                            .insert(EdnsOption::Unknown(65001, vec![1, 2, 3]));
                        Some(edns)
                    },
                    {
                        let mut edns = clean_edns(1232);
                        edns.set_version(1);
                        Some(edns)
                    },
                ] {
                    let wire = query_wire(name, qtype, qclass, edns);
                    compare("structural", &wire, 0);
                }
            }
        }
    }

    let base = query_wire("www.example.com.", RecordType::A, DNSClass::IN, None);

    let mut edit = base.clone();
    edit[2] |= 0x80; // QR=1
    compare("qr=1", &edit, 0);

    let mut edit = base.clone();
    edit[2] = (edit[2] & 0x87) | (2 << 3); // opcode NOTIFY
    compare("opcode notify", &edit, 0);

    let mut edit = base.clone();
    edit[4..6].copy_from_slice(&0u16.to_be_bytes()); // QDCOUNT=0
    compare("qdcount=0", &edit, 0);

    let mut edit = base.clone();
    edit[4..6].copy_from_slice(&2u16.to_be_bytes()); // QDCOUNT=2
    compare("qdcount=2", &edit, 0);

    let mut edit = base.clone();
    edit[10..12].copy_from_slice(&2u16.to_be_bytes()); // ARCOUNT=2
    compare("arcount=2", &edit, 0);

    for cut in [0, 5, 11, 12, 13, base.len() - 1] {
        compare("truncated", &base[..cut], 0);
    }

    let mut trailing = base.clone();
    trailing.extend_from_slice(&[0, 0, 0]);
    compare("trailing bytes", &trailing, 0);

    let mut edns_trailing = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    edns_trailing.push(0xFF);
    compare("diagnostic edns trailing byte", &edns_trailing, 0);

    let mut option_edns = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    let len = option_edns.len();
    option_edns[len - 1] = 1; // OPT RDLEN = 1 with no payload bytes
    compare("edns rdlen without options", &option_edns, 0);

    let mut ext_rcode = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    let len = ext_rcode.len();
    ext_rcode[len - 6] = 1; // OPT extended RCODE high byte
    compare("edns ext-rcode high", &ext_rcode, 0);

    let mut do_byte = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    let len = do_byte.len();
    do_byte[len - 4] = 0x80; // DO bit
    compare("edns do=1", &do_byte, 0);

    let mut z_bit = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    let len = z_bit.len();
    z_bit[len - 5] = 0x01; // a Z flag bit
    compare("edns z bit", &z_bit, 0);

    // Non-zero ANCOUNT/NSCOUNT: neither side may admit a QUERY carrying
    // answer/authority records.
    let mut edit = base.clone();
    edit[6..8].copy_from_slice(&1u16.to_be_bytes());
    compare("ancount=1", &edit, 0);
    let mut edit = base.clone();
    edit[8..10].copy_from_slice(&1u16.to_be_bytes());
    compare("nscount=1", &edit, 0);

    // Malformed EDNS option bytes: hickory silently clears its parsed option
    // list, so the raw clean-OPT check is what keeps userspace aligned with
    // the kernel here.
    let mut malformed_opt = query_wire(
        "www.example.com.",
        RecordType::A,
        DNSClass::IN,
        Some(clean_edns(1232)),
    );
    let len = malformed_opt.len();
    malformed_opt[len - 2] = 0;
    malformed_opt[len - 1] = 6;
    malformed_opt.extend_from_slice(&[0xfd, 0xe9, 0, 0, 0, 0]);
    compare("malformed edns option", &malformed_opt, 0);

    // A label holding an embedded zero byte: the kernel's zero scan truncates
    // it and its structural check bypasses it; userspace applies the same raw
    // check so both sides agree.
    let mut embedded_zero = query_wire("abc.example.", RecordType::A, DNSClass::IN, None);
    // abc -> a\0c (3-byte label containing a NUL), keeping the wire length.
    embedded_zero[12] = 3;
    embedded_zero[14] = 0;
    compare("embedded nul label", &embedded_zero, 0);

    for (label, qtype) in [("ixfr", 251u16), ("axfr", 252u16)] {
        let mut transfer = base.clone();
        let qtype_at = transfer.len() - 4;
        transfer[qtype_at..qtype_at + 2].copy_from_slice(&qtype.to_be_bytes());
        compare(label, &transfer, 0);
    }

    // A compression-pointer-looking question: both parsers reject it.
    let mut compressed = base.clone();
    compressed[12] = 0xC0;
    compressed[13] = 0x0C;
    compare("compression pointer", &compressed, 0);

    // Different views must not change admission, only the key field.
    let wire = query_wire("www.example.com.", RecordType::A, DNSClass::IN, None);
    compare("view 0", &wire, 0);
    compare("view custom", &wire, 0x1122_3344);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

fn base_queries() -> Vec<Vec<u8>> {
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

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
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

#[test]
fn mutated_queries_never_diverge_deterministically() {
    let bases = base_queries();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..100_000u32 {
        let base = &bases[rng.below(bases.len())];
        let wire = mutate(&mut rng, base);
        let view = match rng.below(4) {
            0 => 0,
            1 => 0x1122_3344,
            2 => 0x5566_7788,
            _ => rng.next() as u32,
        };
        compare(&format!("fuzz case {case}"), &wire, view);
    }
}
