#![allow(clippy::disallowed_methods)]

use doggy_dns_xdp::middleware::{compute_cache_entry, payload_ends_with_clean_opt};
use doggy_dns_xdp::types::{
    CACHE_SHAPE_EDNS, FLAG_HAS_OPT, FLAG_NEGATIVE, MAX_RESPONSE_SIZE, RRL_CATEGORY_NXDOMAIN,
    RRL_CATEGORY_POSITIVE, rrl_category_flag_bits,
};
use doggy_dns_xdp_abi::{OPT_RR_LEN, OPT_TYPE};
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
        0, // plain
        0, // default view
        false,
        RRL_CATEGORY_POSITIVE,
        &resp_bytes,
        Some(300),
        30, // positive_ttl
        60, // negative_ttl
        1_000_000_000,
    )
    .expect("cache entry");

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
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(10),
        30,
        60,
        0,
    )
    .expect("cache entry");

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
        0,
        0,
        true,
        RRL_CATEGORY_NXDOMAIN,
        &resp_bytes,
        None,
        30,
        60,
        2_000_000_000,
    )
    .expect("cache entry");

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
        0,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        None,
        30,
        60,
        0,
    )
    .expect("cache entry");

    assert_eq!(value.flags, rrl_category_flag_bits(RRL_CATEGORY_POSITIVE));
    assert_eq!(value.expires_at, 60 * 1_000_000_000);
}

#[test]
fn compute_cache_entry_saturates_an_overflowing_negative_ttl() {
    let (_key, value) = compute_cache_entry(
        &name("huge.example.com."),
        1,
        1,
        0,
        0,
        true,
        RRL_CATEGORY_NXDOMAIN,
        &[],
        None,
        30,
        u64::MAX,
        0,
    )
    .expect("cache entry");
    assert_eq!(value.expires_at, u64::MAX);
}

/// The selected view is part of the key: two clients that match different
/// views must never replay each other's cached reply.
#[test]
fn cache_key_carries_the_view_id() {
    let (default_key, _value) = compute_cache_entry(
        &name("www.example.com."),
        1, // A
        1, // IN
        0, // plain
        0, // default view
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(60),
        300,
        60,
        0,
    )
    .expect("cache entry");
    assert_eq!(default_key.view_id, 0);

    let (city_key, _value) = compute_cache_entry(
        &name("www.example.com."),
        1,           // A
        1,           // IN
        0,           // plain
        0x1234_5678, // another view
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(60),
        300,
        60,
        0,
    )
    .expect("cache entry");
    assert_eq!(city_key.view_id, 0x1234_5678);
    assert_ne!(default_key, city_key, "the view must separate the keys");
}

/// An EDNS shape separates the key and flags the stored reply as ending with
/// an OPT the kernel must patch.
#[test]
fn compute_cache_entry_stamps_the_edns_shape() {
    let (key, value) = compute_cache_entry(
        &name("edns.example.com."),
        1,
        1,
        CACHE_SHAPE_EDNS,
        0,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(60),
        30,
        60,
        0,
    )
    .expect("cache entry");
    assert_eq!(key.shape, CACHE_SHAPE_EDNS);
    assert_eq!(value.flags & FLAG_HAS_OPT, FLAG_HAS_OPT);
}

#[test]
fn payload_must_end_with_a_clean_opt_to_claim_the_flag() {
    let mut bytes = vec![0xAAu8; 32];
    let start = bytes.len() - OPT_RR_LEN;
    bytes[start] = 0;
    bytes[start + 1..start + 3].copy_from_slice(&OPT_TYPE.to_be_bytes());
    bytes[start + 5..start + 11].fill(0);
    assert!(payload_ends_with_clean_opt(&bytes));

    bytes[start + 9] = 1; // RDLEN: options present
    assert!(!payload_ends_with_clean_opt(&bytes));
    bytes[start + 9] = 0;

    bytes[start + 5] = 1; // version 1
    assert!(!payload_ends_with_clean_opt(&bytes));
    bytes[start + 5] = 0;

    bytes[start + 2] = 0; // not OPT
    assert!(!payload_ends_with_clean_opt(&bytes));
    assert!(!payload_ends_with_clean_opt(&bytes[..OPT_RR_LEN - 1]));
}

#[test]
fn compute_cache_entry_rejects_large_response() {
    let resp_bytes = vec![0xAB; 1024]; // larger than MAX_RESPONSE_SIZE
    assert!(
        compute_cache_entry(
            &name("large.example.com."),
            1,
            1,
            0,
            0,
            false,
            RRL_CATEGORY_POSITIVE,
            &resp_bytes,
            Some(60),
            60,
            30,
            0,
        )
        .is_none()
    );

    let mut edns = vec![0xCD; MAX_RESPONSE_SIZE + 1];
    let start = edns.len() - OPT_RR_LEN;
    edns[start] = 0;
    edns[start + 1..start + 3].copy_from_slice(&OPT_TYPE.to_be_bytes());
    edns[start + 5..start + 11].fill(0);
    assert!(
        compute_cache_entry(
            &name("large-edns.example.com."),
            1,
            1,
            CACHE_SHAPE_EDNS,
            0,
            false,
            RRL_CATEGORY_POSITIVE,
            &edns,
            Some(60),
            60,
            30,
            0,
        )
        .is_none(),
        "an oversized EDNS reply must never be stored truncated"
    );
}
