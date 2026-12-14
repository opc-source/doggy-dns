#![allow(clippy::disallowed_methods)]

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use dashmap::DashMap;
use doggy_dns_nacos::authority::NacosAuthority;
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
    let cache = Arc::new(DashMap::new());
    cache.insert(
        "my-svc".to_string(),
        vec![CachedInstance {
            ip: "10.0.0.1".parse().unwrap(),
            port: 8080,
            healthy: true,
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

criterion_group!(
    benches,
    bench_authority_chain_empty,
    bench_authority_chain_nacos_hit,
);
criterion_main!(benches);
