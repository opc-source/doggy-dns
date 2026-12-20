#![allow(clippy::disallowed_methods)]

//! Differential + deterministic mutation fuzzing between the kernel admission
//! model (`doggy_dns_xdp_abi::admission`) and the userspace request classifier
//! (`xdp_cache_admission` + `make_cache_key`).
//!
//! Every wire packet produced here must land on the same side:
//!
//! - admitted by both, with identical cache-key fields and EDNS shape;
//! - bypassed by both (or, only for a message over the kernel's 1492-byte UDP
//!   bound, admitted by userspace and deliberately passed by the kernel).

mod common;

use common::{Rng, base_queries, check as compare, clean_edns, mutate, query_wire};
use hickory_proto::rr::rdata::opt::EdnsOption;
use hickory_proto::rr::{DNSClass, RecordType};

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
