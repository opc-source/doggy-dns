use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use doggy_dns_xdp::cache::{fnv1a_64, make_cache_key};
use doggy_dns_xdp::middleware::compute_cache_entry;
use doggy_dns_xdp::types::CacheValue;
use doggy_dns_xdp_abi::admission::classify;
use hickory_proto::rr::Name;

fn bench_fnv1a_hash(c: &mut Criterion) {
    let short = "svc-1.nacos.default.doggy.test";
    // 255 bytes: the longest name hickory accepts, four 63-byte labels.
    let long = {
        let label = "a".repeat(63);
        format!("{label}.{label}.{label}.{label}")
    };
    assert_eq!(long.len(), 255);

    c.bench_function("fnv1a_64_short", |b| {
        b.iter(|| fnv1a_64(black_box(short.as_bytes())))
    });

    c.bench_function("fnv1a_64_long", |b| {
        b.iter(|| fnv1a_64(black_box(long.as_bytes())))
    });
}

fn bench_make_cache_key(c: &mut Criterion) {
    let name = Name::from_ascii("svc-1.nacos.default.doggy.test.").expect("valid benchmark name");

    c.bench_function("make_cache_key", |b| {
        b.iter(|| {
            make_cache_key(
                black_box(&name),
                black_box(1),
                black_box(1),
                black_box(0),
                0,
            )
        })
    });
}

fn bench_cache_value_construction(c: &mut Criterion) {
    let resp_data = vec![0u8; 128];

    c.bench_function("cache_value_positive", |b| {
        b.iter(|| {
            CacheValue::new_positive(
                black_box(resp_data.as_slice()),
                black_box(1_000_000_000),
                0,
                false,
            )
            .expect("fits cache")
        })
    });

    c.bench_function("cache_value_negative", |b| {
        b.iter(|| {
            CacheValue::new_negative(
                black_box(resp_data.as_slice()),
                black_box(1_000_000_000),
                0,
                false,
            )
            .expect("fits cache")
        })
    });
}

fn bench_admission_classify(c: &mut Criterion) {
    // Minimal plain and clean-EDNS queries matching what dnsperf sends.
    let mut plain = vec![0u8; 12];
    plain[5] = 1; // QDCOUNT = 1
    plain.extend_from_slice(b"\x05svc-1\x05local\x00");
    plain.extend_from_slice(&[0, 1, 0, 1]); // A IN
    let mut edns = plain.clone();
    edns[11] = 1; // ARCOUNT = 1
    edns.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);

    c.bench_function("admission_classify_plain", |b| {
        b.iter(|| classify(black_box(&plain)))
    });
    c.bench_function("admission_classify_edns", |b| {
        b.iter(|| classify(black_box(&edns)))
    });
}

fn bench_compute_cache_entry(c: &mut Criterion) {
    let name = Name::from_ascii("svc-1.local.").expect("valid benchmark name");
    let positive = vec![0u8; 128];
    let negative = vec![0u8; 64];

    c.bench_function("compute_cache_entry_positive", |b| {
        b.iter(|| {
            compute_cache_entry(
                black_box(&name),
                1,
                1,
                0,
                0,
                false,
                0,
                black_box(&positive),
                Some(60),
                60,
                30,
                0,
            )
        })
    });
    c.bench_function("compute_cache_entry_negative", |b| {
        b.iter(|| {
            compute_cache_entry(
                black_box(&name),
                1,
                1,
                0,
                0,
                true,
                1,
                black_box(&negative),
                None,
                60,
                30,
                0,
            )
        })
    });
}

criterion_group!(
    benches,
    bench_fnv1a_hash,
    bench_make_cache_key,
    bench_cache_value_construction,
    bench_admission_classify,
    bench_compute_cache_entry,
);
criterion_main!(benches);
