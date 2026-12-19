//! Host-testable model of the kernel's DNS admission gate.
//!
//! This mirrors the decision `xdp/doggy-dns-xdp-ebpf/src/cache/lookup.rs`
//! makes from the UDP DNS message bytes alone: QR=0, QDCOUNT=1, QUERY, IN,
//! ARCOUNT 0 or one clean OPT, with the question hashed by the same FNV-1a
//! 8-byte-word scheme and the same key fields. It exists so the userspace and
//! kernel classifications can be diffed over a generated corpus on the host;
//! the Linux integration suite feeds a subset of the same corpus through the
//! real eBPF program to catch drift between this model and the verifier-side
//! implementation.

use crate::{CACHE_SHAPE_EDNS, FNV_OFFSET_BASIS, OPT_RR_LEN, OPT_TYPE, fnv1a_word, lower_word};

pub const ADMISSION_DNS_HDR_LEN: usize = 12;
pub const ADMISSION_MAX_QNAME_LEN: usize = 255;
pub const ADMISSION_MAX_PLAIN_QUERY_LEN: usize =
    ADMISSION_DNS_HDR_LEN + ADMISSION_MAX_QNAME_LEN + 4;
pub const ADMISSION_MAX_UDP_DNS_LEN: usize = 1500;
pub const ADMISSION_UDP_HDR_LEN: usize = 8;
pub const ADMISSION_CLASS_IN: u16 = 1;
const DNS_TYPE_IXFR: u16 = 251;
const DNS_TYPE_AXFR: u16 = 252;
const DNS_FLAG_QR: u16 = 0x8000;
const DNS_OPCODE_SHIFT: u16 = 11;

/// The cache-key fields one admitted query produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admission {
    pub name_hash: u64,
    pub qtype: u16,
    pub qclass: u16,
    pub question_len: usize,
    pub shape: u32,
    pub client_payload: u16,
}

fn read_u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
    let hi = *bytes.get(offset)? as u16;
    let lo = *bytes.get(offset + 1)? as u16;
    Some((hi << 8) | lo)
}

/// Classify one UDP DNS message for the XDP cache. `wire` is the message bytes
/// bounded by the UDP length, exactly what the kernel passes as `old_dns_len`.
/// `None` means the kernel passes the packet to userspace (no cache lookup, no
/// kernel answer).
pub fn classify(wire: &[u8]) -> Option<Admission> {
    let len = wire.len();
    if len < ADMISSION_DNS_HDR_LEN {
        return None;
    }
    if len > ADMISSION_MAX_UDP_DNS_LEN - ADMISSION_UDP_HDR_LEN {
        return None;
    }

    let flags = read_u16_be(wire, 2)?;
    if flags & DNS_FLAG_QR != 0 || read_u16_be(wire, 4)? != 1 {
        return None;
    }
    if (flags >> DNS_OPCODE_SHIFT) & 0x0F != 0 {
        return None;
    }
    if read_u16_be(wire, 6)? != 0 || read_u16_be(wire, 8)? != 0 {
        return None;
    }
    let arcount = read_u16_be(wire, 10)?;
    if arcount > 1 {
        return None;
    }

    // Structural label walk per RFC 1035: reject compression pointers and
    // reserved label types, accept labels that contain a zero byte, and stop
    // at the root label — the same shape as the kernel parser.
    let name_start = ADMISSION_DNS_HDR_LEN;
    let mut name_len = 0usize;
    loop {
        if name_len >= ADMISSION_MAX_QNAME_LEN {
            return None;
        }
        let label_len = *wire.get(name_start + name_len)? as usize;
        name_len += 1;
        if label_len == 0 {
            break;
        }
        if label_len > 63 || name_len + label_len > ADMISSION_MAX_QNAME_LEN {
            return None;
        }
        if name_start + name_len + label_len > wire.len() {
            return None;
        }
        // The kernel's zero scan stops inside a label carrying a zero byte and
        // the structural validation rejects the shortened name, so such binary
        // labels bypass the cache.
        let label_start = name_start + name_len;
        if wire.get(label_start..label_start + label_len)?.contains(&0) {
            return None;
        }
        name_len += label_len;
    }

    let name_bytes = &wire[name_start..name_start + name_len];
    let mut hash = FNV_OFFSET_BASIS;
    let (chunks, tail) = name_bytes.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        hash = fnv1a_word(hash, lower_word(word));
    }
    if !tail.is_empty() {
        let mut padded = [0u8; 8];
        padded[..tail.len()].copy_from_slice(tail);
        hash = fnv1a_word(hash, lower_word(u64::from_le_bytes(padded)));
    }

    let qtype_offset = name_start + name_len;
    let qtype = read_u16_be(wire, qtype_offset)?;
    let qclass = read_u16_be(wire, qtype_offset + 2)?;
    let question_len = name_len + 4;
    let question_end = ADMISSION_DNS_HDR_LEN + question_len;
    if question_end > len {
        return None;
    }
    if qclass != ADMISSION_CLASS_IN || qtype == DNS_TYPE_IXFR || qtype == DNS_TYPE_AXFR {
        return None;
    }

    let (shape, client_payload) = if arcount == 0 {
        if question_end != len {
            return None;
        }
        (0u32, 0u16)
    } else {
        let opt_offset = question_end;
        if opt_offset + OPT_RR_LEN != len {
            return None;
        }
        let opt = &wire[opt_offset..opt_offset + OPT_RR_LEN];
        if opt[0] != 0 {
            return None;
        }
        if read_u16_be(opt, 1)? != OPT_TYPE {
            return None;
        }
        let payload = read_u16_be(opt, 3)?;
        if read_u16_be(opt, 5)? != 0 || read_u16_be(opt, 7)? != 0 || read_u16_be(opt, 9)? != 0 {
            return None;
        }
        (CACHE_SHAPE_EDNS, payload)
    };

    Some(Admission {
        name_hash: hash,
        qtype,
        qclass,
        question_len,
        shape,
        client_payload,
    })
}

/// Build the `CacheKey` the kernel would look up for an admitted query.
pub fn cache_key(admission: &Admission, view_id: u32) -> crate::CacheKey {
    crate::CacheKey {
        name_hash: admission.name_hash,
        qtype_class: ((admission.qtype as u32) << 16) | (admission.qclass as u32),
        question_len: admission.question_len as u32,
        shape: admission.shape,
        view_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn query(name_wire: &[u8], qtype: u16, qclass: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; ADMISSION_DNS_HDR_LEN];
        bytes[5] = 1; // QDCOUNT = 1
        bytes.extend_from_slice(name_wire);
        bytes.extend_from_slice(&qtype.to_be_bytes());
        bytes.extend_from_slice(&qclass.to_be_bytes());
        bytes
    }

    #[test]
    fn plain_query_is_admitted_with_the_expected_key_fields() {
        let wire = query(b"\x03www\x07example\x03com\x00", 1, 1);
        let admission = classify(&wire).expect("plain IN query is admitted");
        assert_eq!(admission.qtype, 1);
        assert_eq!(admission.qclass, 1);
        assert_eq!(admission.question_len, 17 + 4);
        assert_eq!(admission.shape, 0);
        assert_eq!(admission.client_payload, 0);
    }

    #[test]
    fn invalid_labels_and_compression_pointers_bypass() {
        let mut pointer = query(b"\x03www\x07example\x03com\x00", 1, 1);
        pointer[12] = 0xC0;
        pointer[13] = 0x0C;
        assert!(classify(&pointer).is_none());

        let mut long_label = query(b"\x03www\x07example\x03com\x00", 1, 1);
        long_label[12] = 0x20; // label runs past the scanned name
        assert!(classify(&long_label).is_none());
    }

    #[test]
    fn embedded_zero_label_bypasses() {
        let mut wire = query(b"\x03abc\x07example\x03com\x00", 1, 1);
        wire[14] = 0; // abc -> a NUL byte inside the 3-byte label
        assert!(classify(&wire).is_none());
    }

    #[test]
    fn answer_authority_counts_and_transfers_bypass() {
        let base = query(b"\x03www\x07example\x03com\x00", 1, 1);
        for (offset, value) in [(6usize, 1u16), (8, 1)] {
            let mut wire = base.clone();
            wire[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
            assert!(classify(&wire).is_none(), "offset {offset}");
        }
        for qtype in [DNS_TYPE_IXFR, DNS_TYPE_AXFR] {
            let wire = query(b"\x03www\x07example\x03com\x00", qtype, 1);
            assert!(classify(&wire).is_none(), "qtype {qtype}");
        }
    }

    #[test]
    fn trailing_bytes_after_the_question_or_opt_bypass() {
        let mut plain = query(b"\x03www\x07example\x03com\x00", 1, 1);
        plain.push(0);
        assert!(classify(&plain).is_none(), "trailing byte after question");

        let mut opt = query(b"\x03www\x07example\x03com\x00", 1, 1);
        opt[11] = 1;
        opt.extend_from_slice(&[0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 0]);
        opt.push(0);
        assert!(classify(&opt).is_none(), "trailing byte after OPT");
    }

    #[test]
    fn malformed_opt_options_bypass() {
        let mut wire = query(b"\x03www\x07example\x03com\x00", 1, 1);
        wire[11] = 1;
        wire.extend_from_slice(&[
            0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 6, 0xfd, 0xe9, 0, 0, 0, 0,
        ]);
        assert!(classify(&wire).is_none());
    }

    #[test]
    fn clean_opt_is_admitted_and_do_or_options_are_not() {
        let mut wire = query(b"\x03www\x07example\x03com\x00", 1, 1);
        wire[11] = 1; // ARCOUNT
        wire.extend_from_slice(&[0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 0]);
        let admission = classify(&wire).expect("clean OPT is admitted");
        assert_eq!(admission.shape, CACHE_SHAPE_EDNS);
        assert_eq!(admission.client_payload, 1232);

        let mut do_wire = wire.clone();
        let do_flags = do_wire.len() - 5;
        do_wire[do_flags] = 0x80; // DO bit in OPT flags
        assert!(classify(&do_wire).is_none(), "DO=1 bypasses");

        let mut options_wire = wire;
        let rdlen = options_wire.len() - 2;
        options_wire[rdlen] = 1; // RDLEN = 1
        assert!(classify(&options_wire).is_none(), "OPT options bypass");
    }
}
