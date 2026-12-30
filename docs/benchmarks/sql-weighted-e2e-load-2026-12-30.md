# SQL weighted A/AAAA e2e load (2026-12-30)


A later macOS-local session measured the SQL e2e load harness across load modes
and weighted A/AAAA fixtures for future same-host comparisons.

## Environment

- Branch/commit: `feat/dns-weight` at `f2403df` (PR #140); release binary
  `target/release/doggy-dns`, 27,023,280 B, sha256
  `dc7fd848316d53098f314e39aeca58bd8cddd3b134841a4075b2b6ede0da13d1`.
- Host: Apple M1 (4 performance + 4 efficiency cores), 16 GiB, macOS 27.3
  (Build 26C62), `Darwin 27.3.0 arm64`, dnsperf 2.16.0. Native macOS run, so the
  XDP path is the stub; UDP loopback only.
- Fixture: `target/sql-fixture/zones.db`, 459,755,520 B, sha256
  `7766e8c6856115a112f4f4ba1e0c5c46e75510da71dc659caef06ee184029d82`;
  100 zones, 1,398,651 names, 1,453,878 RRsets, 1,952,904 records. Same 90 %
  existing-name / 10 % NXDOMAIN query mix as
  [sql-load-report-2026-12-04.md](sql-load-report-2026-12-04.md).
- Every row: one 30 s measured pass after a 2 s warm-up, dnsperf `-c 4 -T 4 -q 32`,
  4 DNS workers, `cache_size = 100000`, `max_inflight_lookups = 3200`,
  `max_cache_bytes = 512 MiB`, all 100 zones.
- `--weighted-names-percent N --record-weights 5,0,7` deterministically sets
  `names.weighted = 1` for `rowid % 100 < N` on the fixture copy and assigns
  weights `5,0,7` by A/AAAA record ordinal (last value repeats); the source
  fixture is untouched. `lazy-w50-zero` uses `--record-weights 0`, putting every
  weighted A/AAAA RRset on the all-zero NODATA path.

| Scenario | Mode | Weighted names | Weights | QPS | avg ms | p50 ms | p95 ms | p99 ms | p999 ms | max ms | Weighted queries |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| lazy-base | lazy | 0 % | – | 98,167.77 | 0.297 | 0.271 | 0.415 | 0.639 | 5.887 | 12.117 | 0 / 20,000 (0 %) |
| snapshot-base | snapshot | 0 % | – | 100,547.39 | 0.286 | 0.279 | 0.423 | 0.575 | 0.895 | 19.041 | 0 / 20,000 (0 %) |
| mixed-bump | mixed + `--bump-serial` | 0 % | – | 90,559.58 | 0.324 | 0.279 | 0.463 | 0.655 | 11.263 | 21.256 | 0 / 20,000 (0 %) |
| lazy-w10 | lazy | 10 % | 5,0,7 | 99,943.52 | 0.290 | 0.271 | 0.423 | 0.607 | 4.031 | 27.075 | 755 / 20,000 (3.77 %) |
| lazy-w50 | lazy | 50 % | 5,0,7 | 102,249.68 | 0.284 | 0.271 | 0.407 | 0.543 | 0.879 | 10.373 | 3,747 / 20,000 (18.73 %) |
| lazy-w100 | lazy | 100 % | 5,0,7 | 102,070.44 | 0.285 | 0.279 | 0.399 | 0.527 | 0.991 | 7.714 | 7,631 / 20,000 (38.16 %) |
| snapshot-w50 | snapshot | 50 % | 5,0,7 | 100,278.18 | 0.290 | 0.279 | 0.431 | 0.591 | 0.895 | 10.551 | 3,747 / 20,000 (18.73 %) |
| mixed-bump-w50 | mixed + `--bump-serial` | 50 % | 5,0,7 | 89,271.60 | 0.329 | 0.287 | 0.471 | 0.655 | 11.263 | 20.912 | 3,747 / 20,000 (18.73 %) |
| lazy-w50-zero | lazy | 50 % | 0 | 101,714.70 | 0.287 | 0.279 | 0.407 | 0.559 | 0.879 | 8.190 | 3,747 / 20,000 (18.73 %) |

All nine runs passed (`ok: true`): 100/100 zones loaded with the expected mode,
0 lost, 0 `lazy_failures`, 0 `rejected_inflight`, 0 snapshot lookup/build and
refresh failures, `source_down: false`, only `NOERROR` + `NXDOMAIN` answers, and
the rcode total matched completed queries. Observed NXDOMAIN share was 0.1011 to
0.1012 against 0.1012 expected; `mixed` runs had a lazy lookup share of 0.479.

## Observations

- **Weighted hot path** — lazy 50 % and 100 % are within single-pass noise of the
  lazy baseline (~102.1k vs 98.2k QPS); p99 is 0.543 / 0.527 ms vs 0.639 ms.
  The weighted-query share reflects filtering of NXDOMAIN and non-weighted
  endpoints: 3.77 % at 10 % names, 18.73 % at 50 %, 38.16 % at 100 %.
- **Snapshot with weights** — snapshot 50 % (100.3k QPS) matches snapshot
  baseline (100.5k), so eager weight loading shows no visible regression.
- **Serial bump / rebuild churn** — `mixed + --bump-serial` drops ~9–11 % to
  89–91k QPS with p999 ~11.3 ms while lazy epochs and snapshots rebuild during
  the measured pass; adding weighted 50 % does not change that shape.
- **All-zero weights** — the all-zero NODATA path holds ~101.7k QPS and p99
  0.559 ms with every harness check green.
- Each row is a single 30 s pass on a laptop with the load generator sharing the
  host; differences of a few percent are not meaningful without repeat rounds.
  No XDP arm was measured (native macOS).

Reproduce the matrix (release binary and fixture required):

```bash
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode lazy --report target/sql-e2e-var-lazy-base.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode snapshot --report target/sql-e2e-var-snapshot-base.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode mixed --bump-serial --report target/sql-e2e-var-mixed-bump.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode lazy --weighted-names-percent 10 --record-weights 5,0,7 --report target/sql-e2e-var-lazy-w10.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode lazy --weighted-names-percent 50 --record-weights 5,0,7 --report target/sql-e2e-var-lazy-w50.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode lazy --weighted-names-percent 100 --record-weights 5,0,7 --report target/sql-e2e-var-lazy-w100.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode snapshot --weighted-names-percent 50 --record-weights 5,0,7 --report target/sql-e2e-var-snapshot-w50.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode mixed --bump-serial --weighted-names-percent 50 --record-weights 5,0,7 --report target/sql-e2e-var-mixed-bump-w50.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32 --load-mode lazy --weighted-names-percent 50 --record-weights 0 --report target/sql-e2e-var-lazy-w50-zero.json
```
