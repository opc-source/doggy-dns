use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use doggy_dns_xdp::cache::{fnv1a_64, make_cache_key};
use doggy_dns_xdp::types::CacheValue;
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
        })
    });
}

criterion_group!(
    benches,
    bench_fnv1a_hash,
    bench_make_cache_key,
    bench_cache_value_construction,
);
criterion_main!(benches);
