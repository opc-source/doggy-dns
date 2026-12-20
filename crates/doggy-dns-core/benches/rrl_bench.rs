//! Steady-state limiter throughput, including contention between DNS workers.

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use doggy_dns_basic::rrl::RrlConfig;
use doggy_dns_core::security::Rrl;
use doggy_dns_plugin::RrlCategory;
use std::hint::black_box;
use std::net::Ipv4Addr;
use std::sync::Barrier;
use tokio::time::Instant;

fn bench_rrl(c: &mut Criterion) {
    const BATCH: u64 = 1024;
    let mut group = c.benchmark_group("rrl");
    for (name, prefixes, rate) in [
        ("shared", 1, 1_000_000),
        ("spread", 1024, 1_000_000),
        ("over_limit", 1, 1),
        ("evict", 65_536, 1_000_000),
    ] {
        for workers in 1..=4 {
            group.throughput(Throughput::Elements(BATCH * workers));
            group.bench_function(BenchmarkId::new(name, workers), |b| {
                b.iter_custom(|batches| {
                    let rrl = Rrl::new(RrlConfig {
                        enabled: true,
                        positive_per_second: rate,
                        window_secs: 60,
                        max_table_size: 4096,
                        slip: 0,
                        ..RrlConfig::default()
                    })
                    .expect("benchmark policy");
                    let ready = Barrier::new(workers as usize);
                    // Keep thread startup and initial table population out of the sample.
                    std::thread::scope(|scope| {
                        let mut tasks = Vec::new();
                        for worker in 0..workers {
                            let rrl = &rrl;
                            let ready = &ready;
                            tasks.push(scope.spawn(move || {
                                let charge = |i| {
                                    let prefix: u64 = (i * 113 + worker * 8191) % prefixes;
                                    let ip =
                                        Ipv4Addr::new(10, (prefix >> 8) as u8, prefix as u8, 1);
                                    black_box(rrl.limit(ip.into(), RrlCategory::Positive));
                                };
                                let warm = 4096;
                                (0..warm).for_each(charge);
                                ready.wait();
                                let start = Instant::now();
                                (warm..warm + batches * BATCH).for_each(charge);
                                start.elapsed()
                            }));
                        }
                        tasks
                            .into_iter()
                            .map(|t| t.join().expect("worker"))
                            .max()
                            .expect("at least one worker")
                    })
                });
            });
        }
    }
    group.finish();

    // Aggregate budgets, log-only accounting and slip truncation take
    // different branches from the plain rate limiter.
    let mut group = c.benchmark_group("rrl_sized");
    for (name, config) in [
        (
            "all_over",
            RrlConfig {
                enabled: true,
                all_per_second: 1,
                positive_per_second: 100_000,
                ..RrlConfig::default()
            },
        ),
        (
            "log_only",
            RrlConfig {
                enabled: true,
                positive_per_second: 1,
                log_only: true,
                ..RrlConfig::default()
            },
        ),
        (
            "slip_one",
            RrlConfig {
                enabled: true,
                positive_per_second: 1,
                slip: 1,
                ..RrlConfig::default()
            },
        ),
    ] {
        let rrl = Rrl::new(config).expect("benchmark policy");
        let ip = Ipv4Addr::new(10, 0, 0, 1).into();
        group.bench_function(name, |b| {
            b.iter(|| black_box(rrl.limit(ip, RrlCategory::Positive)));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_rrl);
criterion_main!(benches);
