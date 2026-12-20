#![allow(clippy::disallowed_methods)]

//! Lazy SQL cache hits, NXDOMAIN fallback and miss/insert throughput across
//! worker counts.

use async_trait::async_trait;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use doggy_dns_basic::view::ViewCatalog;
use doggy_dns_plugin::authority::{AuthorityHandler, DEFAULT_VIEW_ID};
use doggy_dns_plugin::response::AuthorityResponse;
use doggy_dns_sql::lazy::{LazyZoneConfig, LazyZoneHandler};
use doggy_dns_sql::{LoadMode, LookupResult, SourceHealth, ZoneMetadata, ZoneSource};
use hickory_proto::op::ResponseCode;
use hickory_proto::rr::rdata::{A, SOA};
use hickory_proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::zone_handler::LookupOptions;
use std::collections::HashMap;
use std::hint::black_box;
use std::net::Ipv4Addr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const ZONE: &str = "example.com.";

struct BenchSource;

fn soa() -> SOA {
    let origin = Name::from_str(ZONE).expect("zone");
    let admin = Name::from_str("hostmaster.example.com.").expect("admin");
    SOA::new(origin, admin, 1, 3600, 600, 86400, 60)
}

impl BenchSource {
    fn response(name: &LowerName, record_type: RecordType) -> AuthorityResponse {
        if name.to_string().starts_with("nx.") {
            return AuthorityResponse::Negative {
                response_code: ResponseCode::NXDomain,
                soa: Arc::new(Record::from_rdata(
                    Name::from_str(ZONE).expect("zone"),
                    60,
                    RData::SOA(soa()),
                )),
            };
        }
        if record_type == RecordType::A {
            AuthorityResponse::Answer {
                answers: vec![Record::from_rdata(
                    Name::from_str(&name.to_string()).expect("owner"),
                    60,
                    RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
                )]
                .into(),
                additionals: Vec::new().into(),
            }
        } else {
            AuthorityResponse::Negative {
                response_code: ResponseCode::NoError,
                soa: Arc::new(Record::from_rdata(
                    Name::from_str(ZONE).expect("zone"),
                    60,
                    RData::SOA(soa()),
                )),
            }
        }
    }
}

#[async_trait]
impl ZoneSource for BenchSource {
    async fn lookup(
        &self,
        _origin: &LowerName,
        _view: u32,
        name: &LowerName,
        record_type: RecordType,
    ) -> anyhow::Result<LookupResult> {
        Ok(LookupResult {
            serial: 1,
            response: Self::response(name, record_type),
        })
    }
}

fn lower(text: &str) -> LowerName {
    LowerName::from(Name::from_str(text).expect("name"))
}

fn handler(config: LazyZoneConfig) -> LazyZoneHandler {
    LazyZoneHandler::new(
        lower(ZONE),
        Arc::new(BenchSource),
        ZoneMetadata::new(
            Name::from_str(ZONE).expect("zone"),
            60,
            soa(),
            Arc::new(HashMap::new()),
            true,
            LoadMode::Lazy,
        ),
        config,
        Arc::new(SourceHealth::default()),
        Arc::new(ViewCatalog::empty()),
    )
}

fn bench_hit(c: &mut Criterion) {
    let handler = handler(LazyZoneConfig::default());
    let query = lower("www.example.com.");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let flow = handler
            .lookup(
                &query,
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await;
        assert!(matches!(
            flow,
            hickory_server::zone_handler::LookupControlFlow::Break(Ok(_))
        ));
    });
    let mut group = c.benchmark_group("sql_lazy_hit");
    for threads in 1..=4 {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .expect("runtime");
        group.bench_with_input(BenchmarkId::new("threads", threads), &threads, |b, _| {
            b.to_async(&rt).iter(|| async {
                black_box(
                    handler
                        .lookup(
                            &query,
                            RecordType::A,
                            None,
                            LookupOptions::default(),
                            DEFAULT_VIEW_ID,
                        )
                        .await,
                )
            });
        });
    }
    group.finish();
}

fn bench_nxdomain_fallback(c: &mut Criterion) {
    let handler = handler(LazyZoneConfig::default());
    let query = lower("nx.example.com.");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let _ = handler
            .lookup(
                &query,
                RecordType::A,
                None,
                LookupOptions::default(),
                DEFAULT_VIEW_ID,
            )
            .await;
    });
    let mut group = c.benchmark_group("sql_lazy_nxdomain_fallback");
    for threads in 1..=4 {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .expect("runtime");
        group.bench_with_input(BenchmarkId::new("threads", threads), &threads, |b, _| {
            b.to_async(&rt).iter(|| async {
                black_box(
                    handler
                        .lookup(
                            &query,
                            RecordType::AAAA,
                            None,
                            LookupOptions::default(),
                            DEFAULT_VIEW_ID,
                        )
                        .await,
                )
            });
        });
    }
    group.finish();
}

fn bench_miss_insert(c: &mut Criterion) {
    let handler = handler(LazyZoneConfig {
        cache_size: 1,
        ..LazyZoneConfig::default()
    });
    let names: Vec<LowerName> = (0..1024)
        .map(|i| lower(&format!("host-{i}.example.com.")))
        .collect();
    let next = AtomicUsize::new(0);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut group = c.benchmark_group("sql_lazy_miss_insert");
    group.bench_function("single", |b| {
        b.to_async(&rt).iter(|| async {
            let index = next.fetch_add(1, Ordering::Relaxed) % names.len();
            black_box(
                handler
                    .lookup(
                        &names[index],
                        RecordType::A,
                        None,
                        LookupOptions::default(),
                        DEFAULT_VIEW_ID,
                    )
                    .await,
            )
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_hit,
    bench_nxdomain_fallback,
    bench_miss_insert
);
criterion_main!(benches);
