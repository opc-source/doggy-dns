#![allow(clippy::disallowed_methods)]

use doggy_dns_xdp::cache::{PurgeFilter, fnv1a_64, make_cache_key, matches_filter, name_hash};
use doggy_dns_xdp::types::{CacheKey, CacheValue};
use doggy_dns_xdp_abi::{
    CACHE_SHAPE_EDNS, FLAG_HAS_OPT, FLAG_NEGATIVE, FNV_OFFSET_BASIS, MAX_RESPONSE_SIZE,
    cache_flags_have_opt, fnv1a_word, lower_word,
};
use hickory_proto::rr::Name;
use std::collections::HashSet;
use std::str::FromStr;

fn name(s: &str) -> Name {
    Name::from_ascii(s).expect("valid name")
}

/// Wire form of a QNAME as the eBPF parser sees it: length-prefixed labels,
/// lowercased, terminated by the root label's zero byte.
fn wire_qname(labels: &[&[u8]]) -> Vec<u8> {
    let mut wire = Vec::new();
    for label in labels {
        wire.push(label.len() as u8);
        wire.extend(label.iter().map(u8::to_ascii_lowercase));
    }
    wire.push(0);
    wire
}

#[test]
fn fnv1a_empty_string() {
    assert_eq!(fnv1a_64(b""), 0xcbf29ce484222325);
}

#[test]
fn fnv1a_known_value() {
    // A lone byte is one zero-padded word, so the classic byte-wise FNV-1a
    // constant still applies: FNV-1a of "a" = 0xaf63dc4c8601ec8c.
    assert_eq!(fnv1a_64(b"a"), 0xaf63dc4c8601ec8c);
}

#[test]
fn fnv1a_hashes_eight_byte_words() {
    // One little-endian u64 word: byte-wise FNV-1a of the same input would
    // run eight multiply steps and produce a different value.
    assert_eq!(fnv1a_64(b"abcdefgh"), 0x3919eeb00ee1e68c);
}

#[test]
fn fnv1a_pads_to_whole_words() {
    // Nine bytes are two words: 0x6867666564636261, then 0x69 with the
    // remaining seven bytes zero-padded.
    assert_eq!(fnv1a_64(b"abcdefghi"), 0xe8f77a2949db571f);

    // Padding is to the next whole word, not to a fixed length: four bytes
    // and the same four bytes followed by four zeros hash identically, while
    // eight explicit zeros are a second, extra word.
    assert_eq!(fnv1a_64(b"abcd"), fnv1a_64(b"abcd\0\0\0\0"));
    assert_ne!(fnv1a_64(b"abcd"), fnv1a_64(b"abcd\0\0\0\0\0\0\0\0"));
}

#[test]
fn fnv1a_case_sensitive() {
    let lower = fnv1a_64(b"example.com");
    let upper = fnv1a_64(b"EXAMPLE.COM");
    assert_ne!(lower, upper);
}

#[test]
fn fnv1a_pads_every_partial_word() {
    let bytes = b"abcdefghi";
    // A short tail is the same word as those bytes zero-padded to eight, so
    // every tail length 1..=8 must fold identically.
    for n in 1..=8 {
        let mut padded = bytes[..n].to_vec();
        padded.resize(8, 0);
        assert_eq!(
            fnv1a_64(&bytes[..n]),
            fnv1a_64(&padded),
            "tail of {n} bytes"
        );
    }
    // Nine bytes are two words: the ninth byte cannot be folded into the
    // first word, so the eight-byte prefix hashes differently on its own.
    assert_ne!(fnv1a_64(&bytes[..8]), fnv1a_64(&bytes[..9]));
}

#[test]
fn make_cache_key_hashes_wire_form() {
    let key = make_cache_key(&name("AbC.Example.COM."), 1, 1, 0, 0);
    let wire = wire_qname(&[b"AbC", b"Example", b"COM"]);
    assert_eq!(key.name_hash, fnv1a_64(&wire));
    assert_eq!(key.qtype_class, (1 << 16) | 1);
}

/// `question_len` is the question's wire length, which the eBPF parser counts
/// while scanning the QNAME. It must include the root label's terminator and
/// the four QTYPE/QCLASS bytes; `Name::len()` counts neither the terminator nor
/// QTYPE/QCLASS, so deriving it from `Name::len()` would miss every key.
#[test]
fn make_cache_key_carries_the_question_wire_length() {
    for (text, labels) in [
        (
            "AbC.Example.COM.",
            vec![b"AbC".as_slice(), b"Example", b"COM"],
        ),
        ("example.com.", vec![b"example".as_slice(), b"com"]),
        (".", vec![]),
    ] {
        let wire = wire_qname(&labels);
        let key = make_cache_key(&name(text), 1, 1, 0, 0);
        assert_eq!(
            key.question_len as usize,
            wire.len() + 4,
            "question length for {text:?}"
        );
    }
}

#[test]
fn make_cache_key_is_case_insensitive() {
    assert_eq!(
        make_cache_key(&name("Example.COM."), 1, 1, 0, 0).name_hash,
        make_cache_key(&name("example.com."), 1, 1, 0, 0).name_hash,
    );
}

#[test]
fn make_cache_key_keeps_label_boundaries() {
    assert_ne!(
        make_cache_key(&name("ab.c.example.com."), 1, 1, 0, 0).name_hash,
        make_cache_key(&name("a.bc.example.com."), 1, 1, 0, 0).name_hash,
    );
}

/// A plain and an EDNS request for the same question must not share a slot:
/// their stored replies differ in ARCOUNT and OPT presence.
#[test]
fn make_cache_key_separates_the_edns_shape() {
    let name = name("example.com.");
    let plain = make_cache_key(&name, 1, 1, 0, 0);
    let edns = make_cache_key(&name, 1, 1, CACHE_SHAPE_EDNS, 0);
    assert_eq!(plain.name_hash, edns.name_hash);
    assert_eq!(plain.question_len, edns.question_len);
    assert_ne!(plain.shape, edns.shape);
}

#[test]
fn cache_value_stamps_the_opt_flag() {
    let value = CacheValue::new_positive(&[0; 32], 1, 0, true).expect("fits cache");
    assert_eq!(value.flags, FLAG_HAS_OPT);
    assert!(cache_flags_have_opt(value.flags));
    let plain = CacheValue::new_positive(&[0; 32], 1, 0, false).expect("fits cache");
    assert!(!cache_flags_have_opt(plain.flags));
}

#[test]
fn make_cache_key_separates_names_of_different_wire_length() {
    // `question_len` is what keeps a 64-bit FNV-1a collision from replaying one
    // name's cached reply for another: two names of different wire length can
    // share a hash, and must not share a key.
    let short = make_cache_key(&name("a.b."), 1, 1, 0, 0);
    let long = make_cache_key(&name("a.bb."), 1, 1, 0, 0);
    assert_ne!(short.question_len, long.question_len);
}

#[test]
fn make_cache_key_hashes_wire_form_at_max_length() {
    // The widest name hickory accepts: four labels, 255 wire bytes including
    // the length prefixes and the root terminator. This is the exact input
    // that fills `make_cache_key`'s uninitialised stack buffer.
    let long = "a".repeat(63);
    let tail = "b".repeat(61);
    let name = name(&format!("{long}.{long}.{long}.{tail}."));
    let labels: [&[u8]; 4] = [
        long.as_bytes(),
        long.as_bytes(),
        long.as_bytes(),
        tail.as_bytes(),
    ];
    let wire = wire_qname(&labels);
    assert_eq!(wire.len(), 255);
    assert_eq!(make_cache_key(&name, 1, 1, 0, 0).name_hash, fnv1a_64(&wire));
}

#[test]
fn lower_word_matches_byte_wise_for_every_byte() {
    for b in 0..=u8::MAX {
        assert_eq!(
            lower_word(b as u64),
            b.to_ascii_lowercase() as u64,
            "byte {b:#04x}"
        );
    }
}

#[test]
fn lower_word_folds_every_byte_of_a_mixed_word() {
    // '@' (0x40) and '[' (0x5B) sit just outside 'A'..='Z'; 0xFF already has
    // the high bit set and must pass through untouched.
    let bytes = [b'A', b'z', b'0', b'[', b'@', b'Z', b'a', 0xFF];
    let word = u64::from_le_bytes(bytes);
    let expected = u64::from_le_bytes(bytes.map(|b| b.to_ascii_lowercase()));
    assert_eq!(lower_word(word), expected);
}

#[test]
fn lower_word_leaves_high_bytes_alone() {
    let word = u64::from_le_bytes([0x80, 0x9F, 0xC0, 0xDF, 0xE0, 0xEF, 0xF0, 0xFF]);
    assert_eq!(lower_word(word), word);
}

#[test]
fn fnv1a_word_matches_classic_single_byte() {
    // A lone byte is one zero-padded word: classic FNV-1a of "a".
    assert_eq!(
        fnv1a_word(FNV_OFFSET_BASIS, b'a' as u64),
        0xaf63dc4c8601ec8c
    );
}

#[test]
fn fnv1a_word_folds_one_eight_byte_word() {
    // One word, one multiplication: this is the word-fold, not the classic
    // byte-wise FNV-1a of "abcdefgh" (0x25da8c1836a8d66d).
    let word = u64::from_le_bytes(*b"abcdefgh");
    assert_eq!(fnv1a_word(FNV_OFFSET_BASIS, word), 0x3919eeb00ee1e68c);
}

#[test]
fn cache_value_zeroes_the_tail_beyond_the_payload() {
    let value = CacheValue::new_positive(&[0xAB; 64], 42, 0, false).expect("fits cache");
    assert_eq!(&value.resp_data[..64], &[0xAB; 64]);
    assert!(value.resp_data[64..].iter().all(|&b| b == 0));
    assert_eq!(value.resp_len, 64);
    assert_eq!(value.flags, 0);
    assert_eq!(value.refresh_until_secs, 0);
    assert_eq!(value.expires_at, 42);
}

#[test]
fn cache_value_negative_stamps_the_flag() {
    let value = CacheValue::new_negative(b"\x00\x01", 7, 0, false).expect("fits cache");
    assert_eq!(value.resp_len, 2);
    assert_eq!(value.flags, FLAG_NEGATIVE);
    assert!(value.resp_data[2..].iter().all(|&b| b == 0));
}

#[test]
fn cache_value_rejects_oversized_payloads() {
    let resp = vec![0xCD; MAX_RESPONSE_SIZE + 16];
    assert!(CacheValue::new_positive(&resp, 1, 0, false).is_none());
    assert!(CacheValue::new_negative(&resp, 1, 0, true).is_none());
    assert!(
        CacheValue::new_positive(&resp[..MAX_RESPONSE_SIZE], 1, 0, false).is_some(),
        "exactly the slot size is still cacheable"
    );
}

#[test]
fn name_hash_matches_make_cache_key() {
    for text in [
        "example.com.",
        "Example.COM.",
        "a.b.c.",
        ".",
        "web-app.DEFAULT_GROUP.public.nacos.local.",
    ] {
        let name = Name::from_str(text).expect("valid name");
        let key = make_cache_key(&name, 1, 1, 0, 0);
        assert_eq!(name_hash(&name), key.name_hash, "wire hash for {text}");
    }
}

#[test]
fn name_hash_is_case_insensitive() {
    let lower = Name::from_str("example.com.").expect("valid name");
    // `from_str` goes through IDNA and would lowercase the upper-case side
    // too, so `from_ascii` builds it with its case intact. `Name` equality
    // ignores case by design, so the case is proven with the case-sensitive
    // comparison: only `name_hash`'s own fold can make the two hashes agree.
    let upper = Name::from_ascii("EXAMPLE.COM.").expect("valid name");
    assert!(!lower.eq_case(&upper), "the upper-case name keeps its case");
    assert_eq!(name_hash(&lower), name_hash(&upper));
}

fn filter(names: &[&str], qtypes: &[u16]) -> PurgeFilter {
    PurgeFilter {
        name_hashes: names
            .iter()
            .map(|n| name_hash(&Name::from_str(n).expect("valid name")))
            .collect::<HashSet<_>>(),
        qtypes: qtypes.iter().copied().collect(),
    }
}

#[test]
fn matches_filter_requires_name_and_type() {
    let target = Name::from_str("a.example.com.").expect("valid name");
    let other = Name::from_str("b.example.com.").expect("valid name");
    let f = filter(&["a.example.com."], &[1, 28]);

    assert!(
        matches_filter(&make_cache_key(&target, 1, 1, 0, 0), &f),
        "A IN matches"
    );
    assert!(
        matches_filter(&make_cache_key(&target, 28, 1, 0, 0), &f),
        "AAAA IN matches"
    );
    assert!(
        !matches_filter(&make_cache_key(&target, 15, 1, 0, 0), &f),
        "MX not requested"
    );
    assert!(
        !matches_filter(&make_cache_key(&other, 1, 1, 0, 0), &f),
        "other name excluded"
    );
}

#[test]
fn matches_filter_ignores_query_class() {
    let name = Name::from_str("a.example.com.").expect("valid name");
    let f = filter(&["a.example.com."], &[1]);
    let key: CacheKey = make_cache_key(&name, 1, 3, 0, 0); // CH class
    assert!(matches_filter(&key, &f));
}

#[test]
fn matches_filter_ignores_view() {
    let name = Name::from_str("a.example.com.").expect("valid name");
    let f = filter(&["a.example.com."], &[1]);

    // A per-name purge drops the name in every view, not just `default`.
    assert!(matches_filter(&make_cache_key(&name, 1, 1, 0, 0), &f));
    assert!(matches_filter(&make_cache_key(&name, 1, 1, 0, 7), &f));
}

#[test]
fn matches_filter_with_an_empty_side_matches_nothing() {
    let name = Name::from_str("a.example.com.").expect("valid name");
    let key = make_cache_key(&name, 1, 1, 0, 0);

    // A purge was asked for no names, so no entry qualifies — not even one
    // whose type is listed.
    let no_names = PurgeFilter {
        name_hashes: HashSet::new(),
        qtypes: [1u16].into_iter().collect(),
    };
    assert!(!matches_filter(&key, &no_names), "no names, listed type");

    // Same the other way round: a listed name with no types deletes nothing.
    let no_types = PurgeFilter {
        name_hashes: [name_hash(&name)].into_iter().collect(),
        qtypes: HashSet::new(),
    };
    assert!(!matches_filter(&key, &no_types), "listed name, no types");
}
