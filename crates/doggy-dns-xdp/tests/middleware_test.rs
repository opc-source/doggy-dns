#![allow(clippy::disallowed_methods)]

use doggy_dns_xdp::middleware::compute_cache_entry;
use doggy_dns_xdp::types::{
    FLAG_NEGATIVE, MAX_RESPONSE_SIZE, RRL_CATEGORY_NXDOMAIN, RRL_CATEGORY_POSITIVE,
    rrl_category_flag_bits,
};
use hickory_proto::rr::Name;

fn name(s: &str) -> Name {
    Name::from_ascii(s).expect("valid name")
}

#[test]
fn compute_cache_entry_caps_a_positive_ttl() {
    let resp_bytes = vec![0u8; 64];
    let (key, value) = compute_cache_entry(
        &name("example.com."),
        1, // A
        1, // IN
        false,
        RRL_CATEGORY_POSITIVE,
        &resp_bytes,
        Some(300),
        30, // positive_ttl
        60, // negative_ttl
        1_000_000_000,
    );

    assert_eq!(key.qtype_class, (1 << 16) | 1);
    assert_eq!(value.resp_len, 64);
    assert_eq!(value.flags, rrl_category_flag_bits(RRL_CATEGORY_POSITIVE));
    assert_eq!(value.expires_at, 1_000_000_000 + 30 * 1_000_000_000);
    assert_eq!(&value.resp_data[..64], resp_bytes.as_slice());
}

#[test]
fn compute_cache_entry_keeps_a_shorter_answer_ttl() {
    let (_key, value) = compute_cache_entry(
        &name("example.com."),
        1,
        1,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(10),
        30,
        60,
        0,
    );

    assert_eq!(value.expires_at, 10 * 1_000_000_000);
}

#[test]
fn compute_cache_entry_negative_uses_negative_ttl() {
    // NXDOMAIN and NODATA both arrive with `negative = true`; the builder no
    // longer needs the response code to pick the lifetime or the flag.
    let resp_bytes = vec![0u8; 12];
    let (_key, value) = compute_cache_entry(
        &name("nonexistent.example.com."),
        1,
        1,
        true,
        RRL_CATEGORY_NXDOMAIN,
        &resp_bytes,
        None,
        30,
        60,
        2_000_000_000,
    );

    assert_eq!(
        value.flags,
        FLAG_NEGATIVE | rrl_category_flag_bits(RRL_CATEGORY_NXDOMAIN)
    );
    assert_eq!(value.expires_at, 2_000_000_000 + 60 * 1_000_000_000);
}

#[test]
fn compute_cache_entry_positive_without_ttl_falls_back_to_negative_ttl() {
    let (_key, value) = compute_cache_entry(
        &name("empty.example.com."),
        28,
        1,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        None,
        30,
        60,
        0,
    );

    assert_eq!(value.flags, rrl_category_flag_bits(RRL_CATEGORY_POSITIVE));
    assert_eq!(value.expires_at, 60 * 1_000_000_000);
}

#[test]
fn compute_cache_entry_saturates_an_overflowing_negative_ttl() {
    let (_key, value) = compute_cache_entry(
        &name("huge.example.com."),
        1,
        1,
        true,
        RRL_CATEGORY_NXDOMAIN,
        &[],
        None,
        30,
        u64::MAX,
        0,
    );
    assert_eq!(value.expires_at, u64::MAX);
}

#[test]
fn compute_cache_entry_truncates_large_response() {
    let resp_bytes = vec![0xAB; 1024]; // larger than MAX_RESPONSE_SIZE
    let (_key, value) = compute_cache_entry(
        &name("large.example.com."),
        1,
        1,
        false,
        RRL_CATEGORY_POSITIVE,
        &resp_bytes,
        Some(60),
        60,
        30,
        0,
    );
    assert_eq!(value.resp_len as usize, MAX_RESPONSE_SIZE);
}
