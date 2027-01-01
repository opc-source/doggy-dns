#![allow(clippy::disallowed_methods)]

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use doggy_dns_nacos::authority::NacosAuthority;
use doggy_dns_nacos::test_support::TestCatalog;
use doggy_dns_nacos::watcher::CachedInstance;
use doggy_dns_plugin::authority::DEFAULT_VIEW_ID;
use doggy_dns_plugin::authority_chain::AuthorityChain;
use hickory_proto::rr::{LowerName, Name, RecordType};
use std::hint::black_box;
use std::str::FromStr;
use std::sync::Arc;

fn bench_authority_chain_empty(c: &mut Criterion) {
    let chain = AuthorityChain::new(vec![]);
    let name = LowerName::from(Name::from_str("example.com.").unwrap());

    let mut group = c.benchmark_group("authority_chain_empty");
    for threads in 1..=4 {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap();
        group.bench_with_input(BenchmarkId::new("threads", threads), &threads, |b, _| {
            b.to_async(&rt).iter(|| async {
                black_box(
                    chain
                        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
                        .await,
                )
            });
        });
    }
    group.finish();
}

fn bench_authority_chain_nacos_hit(c: &mut Criterion) {
    let cache = Arc::new(TestCatalog::new());
    cache.insert(
        "my-svc".to_string(),
        vec![CachedInstance {
            ip: "10.0.0.1".parse().unwrap(),
            weight: 1000,
            weighted: false,
        }],
    );
    let zone = LowerName::from(Name::from_str("nacos.local.").unwrap());
    let authority = NacosAuthority::new(cache, vec![zone], 60);
    let chain = AuthorityChain::new(vec![("nacos".to_string(), authority.into_authority(true))]);
    let name = LowerName::from(Name::from_str("my-svc.nacos.local.").unwrap());

    let mut group = c.benchmark_group("authority_chain_nacos_hit");
    for threads in 1..=4 {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap();
        group.bench_with_input(BenchmarkId::new("threads", threads), &threads, |b, _| {
            b.to_async(&rt).iter(|| async {
                black_box(
                    chain
                        .resolve(&name, RecordType::A, None, DEFAULT_VIEW_ID)
                        .await,
                )
            });
        });
    }
    group.finish();
}

#[path = "../tests/support/upstream.rs"]
mod upstream;

fn bench_forward_negative(c: &mut Criterion) {
    use doggy_dns_plugin::builtin::forward::ForwardAuthority;
    use hickory_proto::op::ResponseCode;
    use hickory_server::zone_handler::{LookupControlFlow, LookupOptions, ZoneHandler};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let name = LowerName::from(Name::from_ascii("n0.example.com.").unwrap());
    let mut group = c.benchmark_group("forward_negative_cached");
    for threads in 1..=4 {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap();
        for hops in [0, 1, 2] {
            let requests = Arc::new(AtomicUsize::new(0));
            let count = requests.clone();
            let forward = rt.block_on(async {
                let addr =
                    upstream::spawn_mock_dns_with(ResponseCode::NoError, move |response, query| {
                        count.fetch_add(1, Ordering::Relaxed);
                        upstream::alias_response(response, query, hops);
                        true
                    })
                    .await;
                ForwardAuthority::forward_new(
                    vec![addr],
                    128,
                    Duration::ZERO,
                    Duration::from_secs(300),
                )
                .await
                .unwrap()
            });
            let lookup = || forward.lookup(&name, RecordType::A, None, LookupOptions::default());
            let warm = rt.block_on(lookup());
            assert!(matches!(warm, LookupControlFlow::Break(Err(_))));
            let cold = requests.load(Ordering::Relaxed);
            assert_eq!(cold, hops + 1);
            group.bench_function(BenchmarkId::new(format!("{hops}_hops"), threads), |b| {
                b.to_async(&rt).iter(lookup);
            });
            assert_eq!(
                requests.load(Ordering::Relaxed),
                cold,
                "expected warm cache"
            );
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_forward_negative,
    bench_authority_chain_empty,
    bench_authority_chain_nacos_hit,
);
criterion_main!(benches);
