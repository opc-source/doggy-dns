# Development Guide

Part of [README](../README.md). The same commands and rules are mirrored for
AI agents in [AGENTS.md](../AGENTS.md) — when conventions change, update both.

## Build, test, bench, coverage

```bash
cargo build                                    # Build all crates
cargo test --workspace                         # Run all tests (some need network)
cargo test -p doggy-dns-nacos                 # Test a single crate
cargo test -p doggy-dns-plugin --test authority_chain_test  # Single test file
cargo test -p doggy-dns-basic --test config_test -- parse_full_config  # Single test
cargo clippy --all-features --all-targets -- -D warnings    # Lint (CI uses -D, not -W)
cargo fmt --all -- --check                     # Format check
cargo bench --no-run --workspace               # Verify benchmarks compile
cargo bench --workspace                        # Run all benchmarks
cargo bench -p doggy-dns-core                 # Handler pipeline benchmarks only
cargo bench --bench nacos_bench                # Single benchmark file
cargo bench --bench handler_bench -- handler_pipeline_nacos_hit  # Filter by name
cargo tarpaulin --config tarpaulin.toml        # Coverage (XML + HTML reports)
cargo tarpaulin --workspace --out Stdout       # Coverage quick summary

# Nacos end-to-end (requires a standalone Nacos server; see "CI pipeline")
DOGGY_NACOS_ADDR=127.0.0.1:8848 cargo test --test nacos_e2e_test -- --ignored --nocapture

# SQL scale fixture (generated, gitignored; path must be absolute)
python3 scripts/generate_sql_zone_fixture.py
python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50
DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
    cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
cargo build --release
python3 scripts/sql_e2e_load.py --duration 30 --workers 4   # release binary e2e load (dnsperf)

# PostgreSQL + MySQL backend suites (Podman compose)
podman compose -f scripts/sql-backends-compose.yml up -d
# Without a compose provider, run the two images directly instead and wait
# until they accept connections (`podman exec doggy-sql-pg pg_isready -U
# doggy`, `podman exec doggy-sql-mysql mysqladmin ping -uroot -pdoggy`):
#   podman run -d --name doggy-sql-pg -e POSTGRES_USER=doggy \
#       -e POSTGRES_PASSWORD=doggy -e POSTGRES_DB=doggy -p 5432:5432 postgres:15
#   podman run -d --name doggy-sql-mysql -e MYSQL_ROOT_PASSWORD=doggy \
#       -p 3306:3306 mysql:8.4
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
    cargo test -p doggy-dns-sql --test sql_multi_backend_test --test sql_backend_lifecycle_test -- --ignored --nocapture
podman compose -f scripts/sql-backends-compose.yml down -v
# Direct containers keep the per-run test schemas/databases until removed:
#   podman rm -f doggy-sql-pg doggy-sql-mysql

# Optional allocator (non-musl/non-MSVC targets; off by default; needs a C
# toolchain and make, because jemalloc-sys runs configure+make). On arm64 Linux,
# set JEMALLOC_SYS_WITH_LG_PAGE=16 when the build host's page size is smaller
# than the runtime host's, or the binary aborts there.
cargo build --release --features jemalloc      # jemalloc global allocator

# XDP (optional feature; requires Linux + bpf-linker; see xdp.md for usage)
cargo build --features xdp                     # Root binary with XDP support
cd xdp && cargo build --target bpfel-unknown-none --release  # eBPF program
cargo test -p doggy-dns-xdp                    # XDP userspace crate tests
cargo bench -p doggy-dns-xdp                   # XDP components
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored  # Integration (root)
```

> The `cd xdp && cargo build …` line builds the eBPF crate on its own, for
> inspecting or iterating on it; `doggy-dns-xdp` does not embed that output —
> its `build.rs` runs a nested build into `$OUT_DIR/ebpf` and embeds the ELF
> from there.

> **Note:** `cargo bench` output starts with "running 0 tests" lines from the
> default test harness for each crate. This is normal — the actual criterion
> results follow immediately after. Benchmarks inherit `[profile.release]`
> (`lto = "fat"`, `codegen-units = 1`), so a run is slower to build and its
> numbers are not comparable with runs recorded before that profile existed.

> Component benches and the userspace end-to-end run are separate workflows
> that run on every push to `main` and every pull request to `main`:
> `perf-bench-ci.yml` runs the three criterion benches as parallel jobs (main
> first, PR second) through the shared `perf-bench.yml` template, while
> `perf-e2e-ci.yml` runs two end-to-end dnsperf passes against
> `config/doggy-dns-stress.toml` with `RUST_LOG=warn` — the default build and
> one built `--features jemalloc` — reported side by side as the allocator
> matrix. The allocator arms run sequentially on the
> same runner, so read the pair as a same-run comparison, not an interleaved
> A/B. None of them fails a PR on a performance delta: shared-runner variance
> is not characterised well enough to gate merges, though a build failure or
> the allocator no-op guard still fails the job. The criterion comparison is
> lenient, so a bench ID that is new or renamed on the PR side is measured but
> has no `change:` line. The end-to-end Nacos scenario is absent by necessity —
> the server aborts boot when Nacos is unreachable — so the Nacos paths are
> covered by benches only. `docs/benchmarks/userspace-baseline.md` holds the
> reference numbers, and `docs/benchmarks/xdp-kernel-hot-path.md` holds the XDP
> program's instruction counts and component benchmarks.

> Both end-to-end arms — here and in the `XDP Stress Test` job — are limited by
> dnsperf's `-l` wall clock (30 s), not by `-n`: `-n` only cycles the input
> file, and 10 cycles of 1000 names finish in well under a second, which
> measured warm-up rather than steady state. The stress job reports XDP against
> userspace from one run, not PR against main, so a ratio that moves a few
> percent says nothing about a kernel change; the component benches and the
> instruction counts are the kernel signals.

Reports: `cobertura.xml` (for CI/Codecov) and `tarpaulin-report.html` (local).

## Coding standards

- **Clippy**: `cargo clippy -- -D warnings` (all warnings are errors in CI)
- **Format**: `cargo fmt --check` enforced in CI; `rustfmt.toml`: edition 2024, max width 100
- **Edition**: Rust 2024, stable toolchain

### Disallowed APIs (`.clippy.toml`)

| Disallowed | Use Instead | Reason |
|------------|-------------|--------|
| `std::env::set_var` / `remove_var` | -- | Data race in multi-threaded context |
| `std::thread::sleep` | `tokio::time::sleep` | Blocks the async runtime |
| `.unwrap()` | `.expect("reason")` or `?` | Require descriptive error context |
| `std::time::Instant` | `tokio::time::Instant` | Consistent with tokio runtime |

`.unwrap()` is allowed in test files via `#![allow(clippy::disallowed_methods)]`.

### Error handling

- Use `anyhow::Result` with `.context()` for descriptive errors
- Propagate errors with `?`, never silently swallow
- Validate config at startup (see [configuration.md](configuration.md))

### Immutability

- Cache updates replace the entire `Vec` for a key (never mutate in place)
- Config structs are `Clone` — new configs are built, not mutated
- `Arc<DashMap>` for concurrent read-heavy access

## CI pipeline

| Job | What it does |
|-----|-------------|
| **Lint** | `cargo fmt --check` + `cargo clippy -- -D warnings` |
| **Build & Test** | `cargo build` + `cargo test` |
| **Benchmarks** | `cargo bench --no-run` (compile check) |
| **Perf bench (core/chain/nacos)** | three parallel criterion-bench jobs, base-vs-PR on the same runner |
| **Perf E2E** | two end-to-end dnsperf runs (system and `--features jemalloc`), plus the stress-report renderer suite |
| **Scripts (sql)** | Python suites for the SQL tooling scripts; path-filtered to those files |
| **Coverage** | `cargo-tarpaulin` -> Codecov (target: 60% project, 70% patch) |
| **XDP CI** | fmt, integration tests (`--ignored`, root), component benches vs. base, dnsperf stress |
| **Nacos CI** | standalone Nacos server + `--ignored` end-to-end tests (subscribe → push → DNS answer) |
| **Image** | builds all four container variants (userspace/xdp × system/jemalloc) on native amd64/arm64 runners, smoke-tests each with the expected user and allocator, then publishes multi-arch manifests to ghcr.io |

Every job that compiles Rust caches the dependency build
(`Swatinem/rust-cache@v2`); the format-only checks do not need it, and the Image
job cannot use it because it compiles inside a container.

The Image job is the only workflow that produces artifacts rather than
verdicts; it publishes automatically on a push to `main`. A dispatch from `main`
can publish when `dry_run` is false (it defaults to true); other refs build and
smoke only. [deployment.md](deployment.md) covers the
Dockerfile's build arguments, the `CARGO_EXTRA_ARGS` memory workaround for small
build machines, and how to run the same smoke locally:

```bash
python3 scripts/image_smoke.py --image <tag> --runtime podman          # userspace
python3 scripts/image_smoke.py --image <tag> --runtime podman \
  --expect-allocator jemalloc                                          # jemalloc image
python3 scripts/image_smoke.py --image <tag> --runtime podman --xdp    # + pinned-map reuse
python3 scripts/image_smoke.py --image <tag> --runtime podman \
  --expect-user root --expect-xdp-compiled                             # CI's no-bpffs XDP check
python3 -m unittest scripts.test_image_smoke                          # the script's own tests
```

### Running the Nacos end-to-end tests locally

The cases in `tests/nacos_e2e_test.rs` drive a real `doggy-dns` process against
a live Nacos server, so they are `#[ignore]`d and only run when asked for:

```bash
podman run -d --name doggy-nacos \
  -e MODE=standalone -e JVM_XMS=384m -e JVM_XMX=512m \
  -p 8848:8848 -p 9848:9848 \
  docker.m.daocloud.io/nacos/nacos-server:v2.5.4
DOGGY_NACOS_ADDR=127.0.0.1:8848 \
  cargo test --test nacos_e2e_test -- --ignored --nocapture
```

Points worth knowing before reading a failure:

- **A name is subscribed by its first query.** doggy-dns keeps no instance
  cache of its own: every query reads the Nacos client's naming cache, and the
  first query for a name subscribes it so the client keeps receiving pushes.
  The cases still register every instance before spawning the process so they
  never depend on that first query racing the server's start-up.
- **The client loads its naming cache from disk at start-up.** That copy serves
  queries before the first push arrives; empty pushes are enabled so a service
  losing its last instance empties the client's entry and the next query sees
  the deletion instead of a stale address.
- **A name the registry has never answered this process may be answered from
  that disk copy before any server call** (see `entry_of`). The boot cases
  therefore delete the cache directory first — an entry left by an earlier run
  would answer the positive control on its own — and a process pointed at an
  address that *refuses* the connection binds its DNS port slowly, so those
  cases retry unanswered queries instead of timing out on the first one.
- **Ephemeral instances live and die with the registering client's connection.**
  The test keeps its `NamingService` handle alive for exactly this reason.
- **A batch registration replaces the service's instance list** rather than
  appending to it, so adding an instance means re-registering the whole list.
- `namespaceId=public` and the empty namespace are the same namespace on the
  server, so the config's `namespace = "public"` needs no special handling.

## Test structure

| Test File | Tests | Description |
|-----------|-------|-------------|
| `crates/doggy-dns-basic/tests/config_test.rs` | 81 | Config parsing, defaults, validation (plugins/TLS/HTTPS/remote_config/observability/xdp/control plane, subscription filter, nameservers, SQL `database_url` scheme, required database path, refusal of a TLS-requesting DSN) |
| `crates/doggy-dns-basic/tests/env_test.rs` | 8 | `${ENV_VAR}` expansion across tables and arrays, malformed references |
| `crates/doggy-dns-basic/tests/net_test.rs` | 8 | IPv4/IPv6 listen-address parsing, bracketed literals, rejects hostnames; forward upstream parsing (bare IP defaults to port 53, explicit port kept) |
| `crates/doggy-dns-basic/tests/observability_backend_test.rs` | 1 | Which observability backends support profiles: `Vector` is the only one that does not |
| `crates/doggy-dns-basic/tests/otlp_endpoint_test.rs` | 5 | OTLP base URL guard: rejects `/v1` and `/v1/<signal>` (trailing slash included), query strings and fragments; accepts surrounding whitespace and a trailing slash; caller supplies the message prefix |
| `crates/doggy-dns-core/tests/handler_test.rs` | 41 | Handler pipeline: NoError, NXDomain, NODATA, ServFail, Refused (including all-skip, non-IN QCLASS and an overlay with no resolver), non-QUERY NOTIMP, middleware callbacks, EDNS OPT echo/DO and BADVERS (EDNS bypasses the XDP cache), AA/RA flags, SOA on negatives (apex and forwarded clamped copies to the wire), overlay positive and backend-failure fallthrough, answer rotation (CNAME kept first, mixed A/AAAA tail, non-address tail cursor-neutral, MX untouched) |
| `crates/doggy-dns-core/tests/edns_wire_test.rs` | 1 | UDP round trip: an EDNS 1232 request gets OPT and fits 40 A records without TC; a plain request stays capped at 512 and truncates |
| `crates/doggy-dns-core/tests/log_fields_test.rs` | 1 | The handler's rendered tracing fields: event authority keeps its quoted `&str` form, span authority/protocol/response-code keep their display forms |
| `crates/doggy-dns-core/tests/middleware_test.rs` | 2 | Logging middleware: `before_request` continues, `after_request` completes |
| `crates/doggy-dns-core/tests/server_test.rs` | 2 | UDP/TCP listener binding for bare and bracketed IPv6 addresses |
| `crates/doggy-dns-core/tests/wire_golden_test.rs` | 5 | Golden wire bytes for the Nacos paths: hit (name lowercased), NXDOMAIN, NODATA, apex SOA |
| `crates/doggy-dns-nacos/tests/alloc_guard_test.rs` | 1 | Allocation budget for `NacosAuthority::lookup`: 5 on a hit, 1 on an in-zone miss |
| `crates/doggy-dns-nacos/tests/authority_test.rs` | 31 | Nacos authority: catalog hits and misses, dotted names, NOERROR/NXDOMAIN/NODATA, family filtering, zone boundaries, group and namespace labels, apex SOA/NS (MNAME follows the first nameserver), which queries consult the catalog |
| `crates/doggy-dns-nacos/tests/mapping_test.rs` | 13 | Name-to-service-name mapping (zone boundaries, group and namespace labels, escaped labels), family-filtered record creation |
| `crates/doggy-dns-nacos/tests/watcher_test.rs` | 20 | Service filter (defaults, anchoring, case, Unicode, invalid pattern), usable-instance parsing, failure-backoff window (opens, restarts, expires, reopens, lifts on success, covers exactly its backoff, lifts on a backwards clock step), the whole `entry_of` table (client cache, cache-first boot, server-first, cache-only) and `ever_confirmed`, a cache read answering only when it holds instances, the cache-read bound |
| `crates/doggy-dns-plugin/tests/authority_chain_test.rs` | 21 | Chain resolution: empty, hit, authoritative miss, zone fallthrough, all-skip, Break, error, is_empty, apex-SOA caching, carried non-authoritative negative SOA, per-zone error class |
| `crates/doggy-dns-plugin/tests/zone_authority_test.rs` | 20 | The `ZoneAuthority` adapter: answers/additionals, NODATA and NXDOMAIN negatives, negative-SOA clamping, overlay skip/provisional/referral behaviour, external passthrough |
| `crates/doggy-dns-plugin/tests/forward_test.rs` | 11 | Forward resolver: local mock upstream, configured port, validation, NXDOMAIN/NODATA/SERVFAIL mapping, clamped negative SOA carried out, underscore labels still forwarded |
| `crates/doggy-dns-plugin/tests/naming_test.rs` | 2 | Shared transport/response-code naming: static `udp`/`tcp`, uppercase response-code mnemonics |
| `crates/doggy-dns-plugin/tests/request_outcome_test.rs` | 2 | `RequestOutcome` construction: success, response bytes |
| `crates/doggy-dns-plugin/tests/system_dns_test.rs` | 1 | Native resolver (requires network) |
| `crates/doggy-dns-plugin/tests/wire_query_name_test.rs` | 2 | The wire-name handoff both fallback authorities use: label bytes survive, and the `&str` path's underscore rejection stays a premise |
| `crates/doggy-dns-plugin/tests/zone_handler_test.rs` | 2 | The search handoff the three authorities share: `lookup` receives the request's name, type, forwarded options and request info; TSIG stays absent; a request without exactly one question skips |
| `crates/doggy-dns-sql/tests/backend_test.rs` | 5 | `Backend::from_url`: a bare path and a `sqlite:` URL are SQLite, `postgres://`/`postgresql://` and `mysql://` select their backends, another `scheme://` is rejected, and a remote scheme written without `//` is refused instead of opening a same-named file |
| `crates/doggy-dns-sql/tests/lazy_zone_test.rs` | 60 | `LazyZoneHandler` over a scripted `ZoneSource`: cache hits/eviction/byte budget, singleflight, serve-stale and backoff, serial/epoch invalidation (newer accepted, rollback refused), dropped-leader recovery, purge vs in-flight writes, cache purge, per-zone budgets, the overlay/owner mode carried by the metadata (positive, negative as a fall-through marker, shared marker, provisional failure, a mode flip) |
| `crates/doggy-dns-sql/tests/sql_source_test.rs` | 31 | `SqlZoneSource` over a real SQLite file: exact RRsets, NODATA/NXDOMAIN, empty non-terminals, wildcards (address and CNAME), `ANY`, `CNAME` chains (zone stop, loop, 8 links vs 9, a target below a delegation), `MX`/`SRV`/`NS` in-bailiwick glue, delegation referral, negative TTL clamp, an apex with no `names` row, a DNSSEC row committed after load, metadata mode (`authoritative` default and `0`) |
| `crates/doggy-dns-sql/tests/sql_authority_test.rs` | 41 + 1 ignored | `SqlAuthority`: suffix dispatch, missing zone aborts startup, unreachable database answers SERVFAIL and is installed later, per-zone modes from the database (mixed owner/overlay plugin, plugin-level default for unloaded zones, overlay referral), cache purge per zone, metadata refresh/epoch, snapshot rebuild and failed-rebuild fallback, a failed flip keeping lazy with the new serial, an invalid metadata row and a mode switch without a serial move keeping the handler, an oversized RRset, a later DNSSEC row dropping it, `data_version` task lifetime, TTL caps, stats carry the metadata serial and mode; the ignored case drives the generated 100-zone fixture |
| `crates/doggy-dns-sql/tests/snapshot_test.rs` | 12 | Snapshot loading: lazy/snapshot answer parity, cut routing (a referral at/below the cut, DS NODATA, the handler's `Break`), wildcard parity, a corrupt record and a signed zone refused at load, an out-of-range record type treated as an invalid zone (no endless rebuild), cache purges ignored, a name outside the zone skipped, the negative-TTL cap, `load_mode` read from the column |
| `crates/doggy-dns-sql/tests/sqlite_contract_test.rs` | 10 | The SQLite contract: the source's pooled and dedicated sessions are read-only, the `serial` CHECK rejects 2^32, `PRAGMA data_version` moves on another connection's commit (journal and WAL), names must be canonical, startup loads metadata without reading a corrupt RRset and refuses an invalid row, a name-only lookup uses its index |
| `crates/doggy-dns-sql/tests/sql_multi_backend_test.rs` | 12 ignored (6 per backend) | The contract against live PostgreSQL 15 and MySQL 8.4: the schema rejects non-canonical names, a serial above 2^32 - 1 is rejected by the named `zones_soa_serial_check`, an exact answer, accented names stay distinct, the serial upper bound round-trips, and the source's pooled and dedicated sessions are read-only; a case skips when its `DOGGY_TEST_PG_URL`/`DOGGY_TEST_MYSQL_URL` is unset locally, while an unset URL fails under CI |
| `crates/doggy-dns-sql/tests/sql_backend_lifecycle_test.rs` | 8 ignored (4 per backend) | What a zone writer's change does to a running authority over the same live backends: a snapshot zone rebuilds on a serial bump, the manifest poller sees a bump, an `authoritative` flip moves the zone to overlay, and a deleted `zones` row answers `SERVFAIL`; a case skips when its `DOGGY_TEST_PG_URL`/`DOGGY_TEST_MYSQL_URL` is unset locally, while an unset URL fails under CI |
| `crates/doggy-dns-xdp/tests/*` | 50 + 18 ignored | Userspace cache/interface/middleware/stats; the ignored suite attaches XDP (root + Linux) and includes EDNS/non-IN class bypassing the cache |
| `crates/doggy-dns-control/tests/*` | 50 | Control plane: HTTP contract, endpoint selection, token scoping, live signals, state snapshots, redaction |
| `tests/integration_test.rs` | 3 | End-to-end chain: Nacos hit, outside-zone fallthrough, in-zone miss stays authoritative |
| `tests/runtime_smoke_test.rs` | 2 | Process-level topology (unix): the real binary boots (`/healthz` on the management runtime once every DNS socket is bound), Linux worker thread name `doggy-dns-worker-*`, SIGTERM drains gracefully, and a port held by the test makes the server exit non-zero with the startup error |
| `tests/nacos_e2e_test.rs` | 10 ignored | Live Nacos: boot-time instances, push after start-up, last-instance deletion, in-zone NXDOMAIN, IPv4-only NODATA, `service_pattern` exclusion, unreachable Nacos answers SERVFAIL, a boot cache entry is answered and then converges on the server's current list, a start-up outage answers from the client's cache without waiting on the registry, the backoff window refuses without waiting |

Forward tests run against a local mock upstream, native tests make real
network calls, and the Nacos unit tests use a fake catalog or a `DashMap` as
the catalog (no Nacos server needed); only
`tests/nacos_e2e_test.rs` requires a running server, which
`.github/workflows/nacos-ci.yml` provides.

The SQL tests build their own temp database from
`crates/doggy-dns-sql/schema.sql` per test. The multi-zone scale case is
`#[ignore]`d and reads a generated fixture instead of a committed one:

```bash
python3 scripts/generate_sql_zone_fixture.py        # target/sql-fixture/ (gitignored)
python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50   # generator's own tests
DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
    cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
```

The path must be absolute (or at least correct from the crate directory): a test
binary runs with its own package directory as the working directory, so
`target/sql-fixture/zones.db` would resolve inside `crates/doggy-dns-sql`.
The generator defaults to **100 zones and 1,000,000 names** (`--zones`,
`--names`, `--seed` override); the ignored test samples 50 names at random from
the whole table, so it exercises suffix dispatch and whichever per-zone caches
those names land in rather than every row.
The generator's output is reproducible: the same `--seed` gives the same
manifest `sha256`, which is what `scripts/test_generate_sql_zone_fixture.py`
checks alongside the per-zone counts.

The PostgreSQL/MySQL contract suite is `#[ignore]`d too, so a workspace-wide
`cargo test --workspace` never needs a database server. The cases are split over
two files — `sql_multi_backend_test.rs` (6 per backend) and
`sql_backend_lifecycle_test.rs` (4 per backend) — sharing `tests/common/suite.rs`,
so each backend runs 10 cases and the pair runs 20 in total; a case without its
URL set reports a skip locally, while the suite fails under CI where a silently
skipped case would look like a pass.
`.github/workflows/sql-backends-ci.yml` starts PostgreSQL 15 and MySQL 8.4
service containers and runs both `sql_multi_backend_test.rs` and
`sql_backend_lifecycle_test.rs`;
`scripts/sql-backends-compose.yml` is the local equivalent (see the command
list above).

### SQL e2e load test

`scripts/sql_e2e_load.py` starts the **release** binary on a temporary
`kind = "sql"` config against that fixture and drives DNS traffic for a fixed
duration:

```bash
cargo build --release
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --load-mode snapshot \
    --report target/sql-e2e-snapshot.json
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --load-mode mixed \
    --bump-serial --report target/sql-e2e-mixed.json
```

It samples existing names plus the manifest's NXDOMAIN candidates from the
authoritative zones (so both the positive and negative paths are hot), writes
them to a dnsperf query file, and reports dnsperf's QPS, p50/p95/p99/p999/max
latency, rcode counts, and the server's own per-zone deltas from `/readyz` (the
nested `lazy`/`snapshot` blocks). `--workers` sets the dnsperf clients and
threads (`-c`/`-T`); `--window` is passed to `-q` (maximum outstanding
requests). Overlay zones are not sampled: dnsperf reports aggregate RCODE
counts, so a `REFUSED` cannot be attributed to its name. The generated config
raises `cache_size`/`max_inflight_lookups`/`max_cache_bytes` for the 100-zone
fixture; override them with the matching flags.

`--startup-timeout` bounds the wait for `/healthz` (default 300 s; snapshot
start-up builds every zone before the server answers).
`--load-mode` rewrites `zones.load_mode` in a copy of the fixture (`mixed`
shuffles each authoritative/overlay group with `--seed`, then alternates, so
both modes carry a representative share). `--bump-serial` moves every serial
after the warm-up so the measured pass also covers lazy epoch retirement and
snapshot rebuilds; the script waits up to `--settle-timeout` (default 30 s plus
3 s per zone, at least 60 s) for the new serials to reach `/readyz`. A run
passes only when every configured zone is
loaded, its mode/authoritative/serial match the database, each snapshot block
reports a real footprint (a lazy block only has to be present), a `mixed` run
has a 20–80 % lookup share per mode,
every response is `NOERROR`/`NXDOMAIN` with the sampled NXDOMAIN share, the
rcode table accounts for every completed query, no
query is lost, and the server reports no lookup, build or refresh failure, no
in-flight rejection and no source-down flag — those counters are read at the
end of the run, so a warm-up failure still fails it. A failed run prints one
`FAILED: <check>` line per red check. A passing run removes the temporary
fixture copy;
`--keep-workdir` keeps it and `--keep-running` leaves the server (and its copy)
up.
`--observability-endpoint http://127.0.0.1:5080/api/default` turns on OTLP
metrics (credentials from `OO_USER`/`OO_PASS`), so the `sql.*` series land in
the backend; `--observability-interval` sets the export period and also paces
the `/readyz` collector, so it applies with or without an endpoint.

The JSON report is written to `target/sql-e2e-report.json` by
default. This is a manual run: its own unit tests (`scripts/test_sql_e2e_load.py`)
run in CI. A recorded run on the default fixture, including a Podman
userspace-vs-XDP A/B, is in
[benchmarks/sql-load-report-2026-12-04.md](benchmarks/sql-load-report-2026-12-04.md).

`--xdp` enables `[xdp]` on `lo` (needs root and a `--features xdp` build) and
fails the run unless `/readyz` reports `xdp.attached`. Do not treat the SQL +
XDP combination as a supported production configuration: a committed zone
change is not invalidated in the kernel map.

## Benchmark structure

Benchmarks use [criterion](https://crates.io/crates/criterion) and
parameterize over `worker_threads` 1..4.

| Bench File | Benchmarks | Description |
|------------|------------|-------------|
| `crates/doggy-dns-core/benches/handler_bench.rs` | 3 x 4 | Handler pipeline (nacos hit, nacos nxdomain, empty-chain nxdomain) x worker_threads 1..4 |
| `crates/doggy-dns-nacos/benches/nacos_bench.rs` | 2 x 4 + 4 | Authority lookup (hit, miss) x worker_threads 1..4 + service-name extraction hit/miss/dotted and `to_dns_records` |
| `crates/doggy-dns-plugin/benches/chain_bench.rs` | 2 x 4 | Authority chain (empty, nacos hit) x worker_threads 1..4 |

## Key dependencies

| Library | Purpose |
|---------|---------|
| [hickory-dns](https://github.com/hickory-dns/hickory-dns) | DNS server framework + resolver + protocol types |
| [nacos-sdk](https://crates.io/crates/nacos-sdk) | Nacos service discovery and config client |
| [sqlx](https://crates.io/crates/sqlx) | Runtime-only SQL access (SQLite, PostgreSQL, MySQL) for the `sql` zone source (no macros, no compile-time database) |
| [tokio](https://tokio.rs) | Async runtime |
| [dashmap](https://crates.io/crates/dashmap) | Concurrent hash map for service instance cache |
| [rustls](https://crates.io/crates/rustls) | TLS implementation for DoT/DoH |
| [tracing](https://crates.io/crates/tracing) | Structured logging |
| [opentelemetry](https://crates.io/crates/opentelemetry) | OTLP logs, metrics, traces and profiling resource model |
| [pprof](https://crates.io/crates/pprof) | In-process CPU profiling for OTLP profiles |
| [criterion](https://crates.io/crates/criterion) | Benchmarking |
| [aya](https://aya-rs.dev) | Optional XDP fast path (`--features xdp`, Linux only) |
