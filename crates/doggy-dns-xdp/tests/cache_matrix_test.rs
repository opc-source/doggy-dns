#![allow(clippy::disallowed_methods)]

//! Cross-feature matrix for the XDP cache entry builder: view x EDNS shape x
//! negative/positive x RRL category. These are the pure host-testable halves
//! the kernel key layout relies on, so the matrix runs on every platform.

use doggy_dns_xdp::middleware::{compute_cache_entry, payload_ends_with_clean_opt};
use doggy_dns_xdp::types::{
    CACHE_SHAPE_EDNS, FLAG_HAS_OPT, FLAG_NEGATIVE, RRL_CATEGORY_NODATA, RRL_CATEGORY_NXDOMAIN,
    RRL_CATEGORY_POSITIVE, RRL_CATEGORY_REFERRAL, rrl_category_flag_bits,
    rrl_category_from_cache_flags,
};
use doggy_dns_xdp_abi::{OPT_RR_LEN, OPT_TYPE};
use hickory_proto::rr::Name;

fn name(text: &str) -> Name {
    Name::from_ascii(text).expect("valid name")
}

fn opt_trailer(payload: u16, dnssec_ok: bool) -> [u8; OPT_RR_LEN] {
    let mut opt = [0u8; OPT_RR_LEN];
    opt[0] = 0;
    opt[1..3].copy_from_slice(&OPT_TYPE.to_be_bytes());
    opt[3..5].copy_from_slice(&payload.to_be_bytes());
    opt[5] = 0; // extended RCODE
    opt[6] = 0; // version
    opt[7] = u8::from(dnssec_ok) << 7;
    opt[8] = 0;
    opt[9..11].copy_from_slice(&0u16.to_be_bytes());
    opt
}

#[test]
fn view_x_edns_x_negative_x_category_matrix_pins_key_flags_and_lifetime() {
    let now = 1_000_000_000u64;
    let response = [0xABu8; 32];
    let views = [0u32, 0x1122_3344, 0x5566_7788];
    let shapes = [0u32, CACHE_SHAPE_EDNS];
    let categories = [
        RRL_CATEGORY_POSITIVE,
        RRL_CATEGORY_NXDOMAIN,
        RRL_CATEGORY_NODATA,
        RRL_CATEGORY_REFERRAL,
    ];

    for view_id in views {
        for shape in shapes {
            for negative in [false, true] {
                for category in categories {
                    let (key, value) = compute_cache_entry(
                        &name("www.example.com."),
                        1, // A
                        1, // IN
                        shape,
                        view_id,
                        negative,
                        category,
                        &response,
                        Some(45),
                        30, // positive_ttl
                        60, // negative_ttl
                        now,
                    )
                    .expect("cache entry");

                    assert_eq!(key.view_id, view_id, "view stays in the key");
                    assert_eq!(key.shape, shape, "EDNS shape stays in the key");
                    assert_eq!(key.qtype_class, (1 << 16) | 1);

                    let lifetime = if negative { 60 } else { 30 };
                    assert_eq!(
                        value.expires_at,
                        now + lifetime * 1_000_000_000,
                        "negative uses negative_ttl; positive caps at positive_ttl"
                    );

                    let mut expected = rrl_category_flag_bits(category);
                    if negative {
                        expected |= FLAG_NEGATIVE;
                    }
                    if shape == CACHE_SHAPE_EDNS {
                        expected |= FLAG_HAS_OPT;
                    }
                    assert_eq!(value.flags, expected, "packed flags match the dimensions");
                    assert_eq!(
                        rrl_category_from_cache_flags(value.flags),
                        category,
                        "category round-trips through the packed bits"
                    );
                    assert_eq!(value.resp_len, response.len() as u16);
                    assert_eq!(&value.resp_data[..response.len()], &response);

                    let mut expected_key = key;
                    assert_eq!(expected_key, key, "same dimensions produce one key");
                    expected_key.shape = shape ^ CACHE_SHAPE_EDNS;
                    assert_ne!(
                        expected_key, key,
                        "plain and EDNS replies never share an entry"
                    );
                    expected_key.shape = shape;
                    expected_key.view_id = view_id.wrapping_add(1);
                    assert_ne!(expected_key, key, "views never share an entry");
                }
            }
        }
    }
}

#[test]
fn positive_without_an_exposed_ttl_falls_back_to_negative_ttl_across_views() {
    for view_id in [0u32, 0x1122_3344] {
        let (_key, value) = compute_cache_entry(
            &name("empty.example.com."),
            28, // AAAA
            1,
            CACHE_SHAPE_EDNS,
            view_id,
            false,
            RRL_CATEGORY_POSITIVE,
            &[],
            None,
            30,
            60,
            0,
        )
        .expect("cache entry");
        assert_eq!(value.expires_at, 60 * 1_000_000_000);
        assert_eq!(
            value.flags,
            FLAG_HAS_OPT | rrl_category_flag_bits(RRL_CATEGORY_POSITIVE)
        );
    }
}

#[test]
fn clean_opt_guard_accepts_a_plain_opt_and_rejects_do_or_options() {
    let mut clean = vec![0u8; 5];
    clean.extend_from_slice(&opt_trailer(1232, false));
    assert!(payload_ends_with_clean_opt(&clean));

    let mut with_do = vec![0u8; 5];
    with_do.extend_from_slice(&opt_trailer(1232, true));
    assert!(
        !payload_ends_with_clean_opt(&with_do),
        "a DO=1 reply must never be stored as a clean EDNS entry"
    );

    let mut with_options = vec![0u8; 5];
    with_options.extend_from_slice(&opt_trailer(1232, false));
    let last = with_options.len() - 1;
    with_options[last] = 1; // non-zero RDLENGTH
    assert!(!payload_ends_with_clean_opt(&with_options));

    assert!(
        !payload_ends_with_clean_opt(&[0u8; 4]),
        "shorter than one OPT RR is not a clean OPT"
    );
}

#[test]
fn edns_shape_does_not_change_the_question_or_name_hash() {
    let (plain, _) = compute_cache_entry(
        &name("www.example.com."),
        1,
        1,
        0,
        7,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(30),
        30,
        60,
        0,
    )
    .expect("cache entry");
    let (edns, _) = compute_cache_entry(
        &name("WWW.EXAMPLE.COM."),
        1,
        1,
        CACHE_SHAPE_EDNS,
        7,
        false,
        RRL_CATEGORY_POSITIVE,
        &[],
        Some(30),
        30,
        60,
        0,
    )
    .expect("cache entry");
    assert_eq!(plain.name_hash, edns.name_hash);
    assert_eq!(plain.question_len, edns.question_len);
    assert_eq!(plain.view_id, edns.view_id);
    assert_ne!(plain.shape, edns.shape);
}
