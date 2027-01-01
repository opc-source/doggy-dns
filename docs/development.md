# Development Guide

Part of [README](../README.md). The command subset for AI agents and the
behavior contract index live in [AGENTS.md](../AGENTS.md), with the contract
itself under [docs/contracts](contracts/); this file is the canonical command
and CI reference.

## Build, test, bench, coverage

The Unix runtime smoke tests use the `openssl` command to issue a temporary
localhost certificate and check both encrypted listeners.

```bash
cargo build                                    # Build all crates
cargo test --workspace                         # Run all tests (hermetic; network cases are #[ignore]d)
cargo test -p doggy-dns-nacos                 # Test a single crate
cargo test -p doggy-dns-plugin --test authority_chain_test  # Single test file
cargo test -p doggy-dns-basic --test config_test -- parse_full_config  # Single test
cargo clippy --workspace --all-features --all-targets -- -D warnings    # Lint (CI uses -D, not -W)
cargo fmt --all -- --check                     # Format check
cargo bench --no-run --workspace               # Verify benchmarks compile
cargo test --workspace --no-default-features   # Workspace tests with default features off (root nacos/otlp/sql drivers off)
cargo check --workspace --no-default-features --all-targets  # Same feature set, compile every target
cargo check --no-default-features --features xdp --all-targets  # Single optional feature (CI matrix)
cargo bench --workspace                        # Run all benchmarks
cargo bench -p doggy-dns-core                 # Handler pipeline benchmarks only
cargo bench -p doggy-dns-nacos --bench nacos_bench  # Single benchmark file
cargo bench -p doggy-dns-core --bench handler_bench -- handler_pipeline_nacos_hit  # Filter by name
cargo bench -p doggy-dns-core --bench rrl_bench  # Shared, spread, over-limit, eviction and budget throughput
cargo bench -p doggy-dns-sql --bench lazy_bench  # Lazy cache hit, NXDOMAIN fallback and miss/insert
cargo tarpaulin --config tarpaulin.toml        # Coverage (XML + HTML reports)
cargo tarpaulin --workspace --out Stdout       # Coverage quick summary
python3 scripts/check_docs_links.py            # Live docs relative Markdown links
python3 -m unittest discover -s scripts -p 'test_*.py'  # Harness/doc script unit tests

# Nacos end-to-end (requires a standalone Nacos server; see "CI pipeline")
DOGGY_NACOS_ADDR=127.0.0.1:8848 cargo test --test nacos_e2e_test -- --ignored --nocapture

# SQL scale fixture (generated, gitignored; path must be absolute)
python3 scripts/generate_sql_zone_fixture.py
python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50
DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
    cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
cargo build --release
python3 scripts/sql_e2e_load.py --duration 30 --workers 4   # release binary e2e load (dnsperf)
python3 scripts/views_e2e.py                                # views e2e (real binary, per-source answers)

# PostgreSQL + MySQL backend suites. Image tags live in scripts/e2e-images.env
# (shared with CI and the compose file):
set -a; . scripts/e2e-images.env; set +a
podman compose -f scripts/sql-backends-compose.yml up -d
# Without a compose provider, run the two images directly instead and wait
# until they accept connections (`podman exec doggy-sql-pg pg_isready -U
# doggy`, `podman exec doggy-sql-mysql mysqladmin ping -uroot -pdoggy`):
#   podman run -d --name doggy-sql-pg -e POSTGRES_USER=doggy \
#       -e POSTGRES_PASSWORD=doggy -e POSTGRES_DB=doggy -p 5432:5432 "$POSTGRES_IMAGE"
#   podman run -d --name doggy-sql-mysql -e MYSQL_ROOT_PASSWORD=doggy \
#       -p 3306:3306 "$MYSQL_IMAGE"
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
    cargo test -p doggy-dns-sql --lib --test sql_multi_backend_test --test sql_backend_lifecycle_test -- --ignored --nocapture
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
cargo check --workspace --features xdp
(cd xdp && cargo build -Z build-std=core,alloc --release --target bpfel-unknown-none)  # eBPF only
cargo test -p doggy-dns-xdp                    # XDP userspace crate tests
(cd xdp && cargo test -p doggy-dns-xdp-abi)    # Shared ABI unit tests
cargo bench -p doggy-dns-xdp                   # XDP components
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored  # Integration (root)
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_acl_test -- --ignored  # Kernel ACL (root)

# Built-in recursive resolver (optional `recursor` feature; see resolvers.md).
cargo build --features recursor                # Root binary with `kind = "recursive"`
cargo test -p doggy-dns-plugin --features recursor          # Recursor unit/chain suites
cargo test --features recursor --test recursive_binary_test  # Binary wiring + /readyz
DOGGY_ROOT_HINTS=/usr/share/dns/root.hints \
    cargo test --features recursor --test recursive_e2e_test -- --ignored  # Live roots

# OTLP CPU profiles (optional `profiles` feature; `otlp` is on by default and
# no longer links pprof; see observability.md). Configuring
# observability.profiles.enabled without the feature fails startup.
cargo build --release --features profiles      # OTLP profiles export
cargo test -p doggy-dns-observability --features profiles

# SQL backend drivers (`sql-postgres` and `sql-mysql` are default features;
# SQLite is always compiled). Drop one to trim the binary and dependencies.
cargo build --no-default-features --features nacos,otlp,sql-postgres
```

> The `cd xdp && cargo build …` line builds the eBPF crate on its own, for
> inspecting or iterating on it; `doggy-dns-xdp` does not embed that output —
> its `build.rs` runs a nested build into `$OUT_DIR/ebpf` and embeds the ELF
> from there. Set `DOGGY_DNS_XDP_ELF` to a non-empty prebuilt ELF path newer
> than the eBPF inputs to skip the nested build (the XDP, image and perf-bundle
> workflows share one build this way); a missing, empty or stale path falls back
> to the normal build with a warning.

> **Note:** `cargo bench` prints "running 0 tests" before criterion's results;
> benchmarks inherit `[profile.release]` (fat LTO, one codegen unit).
> `perf-bench-ci.yml` runs the five criterion benches as parallel base-vs-PR
> jobs, and `perf-e2e-ci.yml` runs two 30-second dnsperf passes (system and
> jemalloc) on the same runner, so read the pair as a same-run comparison.
> Both perf workflows are opt-in on PRs (label `perf`) and otherwise run on
> pushes to `main`, nightly and `workflow_dispatch`; code coverage uses the
> same pattern with the `coverage` label. Correctness stays in `rust.yml`.
> Timing differences are informational. Build failures, allocator mismatches
> and invalid measurements fail CI. Each dnsperf arm waits for TCP and UDP,
> warms all 1,000 names against a local upstream and requires only NOERROR
> replies, zero loss and at least 99% of the requested measurement time.
> Upstream traffic during measurement fails the run. The XDP arm also waits
> for attachment and requires kernel hits for at least half the completions.
> The end-to-end Nacos scenario is absent because the server
> aborts boot when Nacos is unreachable. `XDP Stress Test` compares XDP against
> userspace from one run, not PR against main; `-l` (30 s wall clock), not
> `-n`, bounds both. Reference numbers:
> `docs/benchmarks/userspace-baseline.md` and
> `docs/benchmarks/xdp-kernel-hot-path.md`.

Reports: `cobertura.xml` (for CI/Codecov) and `tarpaulin-report.html` (local).

## XDP kernel tests from macOS

The macOS build exercises userspace and a stub. Podman Machine runs a Linux
kernel that can load and verify eBPF on the container's loopback interface.
Check `podman machine list` and `podman images` first. Start the machine if
needed. Use a rootful connection and a trusted development image with stable
Rust, nightly with rust-src, bpf-linker and cached Cargo dependencies. Docker
with a BPF-capable Linux VM also works.

From the repository root, run the following in a shell with `XDP_IMAGE` set
to that image. The archive includes local edits to tracked files. Stage new
source files first. The container has its own network namespace and build
directory. Only run trusted code in a privileged container.

```bash
set -o pipefail
{ git ls-files -z; if test -f xdp/Cargo.lock; then printf "xdp/Cargo.lock\0"; fi; } |
  tar --no-xattrs -cf - --null -T - |
  podman run --rm -i --privileged --network=none "${XDP_IMAGE:?}" sh -ec '
    export PATH="$HOME/.cargo/bin:$PATH" CARGO_NET_OFFLINE=true
    mkdir /review && cd /review
    tar -xf -
    uname -srmo
    mountpoint -q /sys/fs/bpf || mount -t bpf bpffs /sys/fs/bpf
    test -w /sys/fs/bpf && test -d /sys/class/net/lo || exit 1
    bpf-linker --version
    export CARGO_TARGET_DIR=/review/target
    cargo test --locked -p doggy-dns-xdp
    test -n "$(find "$CARGO_TARGET_DIR/debug/build" -path '*/out/ebpf/*' \
      -name doggy-dns-xdp-ebpf -type f -size +0c -print -quit)"
    cargo test --locked --no-fail-fast -p doggy-dns-xdp \
      --test xdp_integration_test --test xdp_acl_test \
      --test purge_test --test refresh_write_test \
      -- --ignored --nocapture --test-threads=1
  '
```

If offline resolution fails, prepare the image cache for both Cargo
workspaces. The archive includes `xdp/Cargo.lock`. Check for build warnings about a
placeholder or stale ELF and verify that all four suites ran nonzero tests.
This covers the VM kernel and loopback, not physical NIC drivers.

## Coding standards

Follow the [enforced coding rules](../AGENTS.md#enforced-coding-rules).
Use `anyhow::Result` with `.context()` for descriptive errors, propagate
failures with `?` and [validate configuration](configuration.md#validation)
at startup.

## CI pipeline

| Job | What it does |
|-----|-------------|
| **Lint** | `cargo fmt --all -- --check` + `cargo clippy --workspace --all-features --all-targets -- -D warnings` |
| **Build & Test** | `cargo test --workspace`, plus the `recursor` feature tests, the `recursor,jemalloc` check, `cargo test -p doggy-dns-observability --features profiles` and `cargo test --workspace --no-default-features` (including the feature gate tests) |
| **Feature matrix** | workspace check with `--no-default-features`, plus the root binary checked once per single optional feature (`nacos`, `otlp`, `sql-postgres`, `sql-mysql`, `xdp`, `profiles`, `recursor`, `jemalloc`) with `--all-targets` |
| **Build & Test (macOS arm64)** | `cargo build --workspace`, `cargo check --workspace --features xdp` (non-Linux XDP stub), then `cargo test --workspace` on `macos-latest` |
| **Recursive Hermetic E2E** | loopback mock root hierarchy on port 53 (`--ignored`, root); no egress |
| **Benchmarks** | `cargo bench --no-run` (compile check) |
| **Perf bench (core/chain/nacos/rrl/sql)** | five parallel matrix criterion-bench jobs, base-vs-PR on the same runner; `main`/nightly/`workflow_dispatch` or PRs labelled `perf` |
| **Perf E2E** | two end-to-end dnsperf runs (system and `--features jemalloc`); same gating as Perf bench |
| **Perf bundle** | manual/`perf/**` runs that build and package the release binaries and `perf-upstream` that `scripts/perf_ab.py` consumes |
| **Dependency audit** | `rustsec/audit-check` on lockfile changes and weekly for the root and `xdp/` workspaces |
| **Script Unit Tests** | `python3 scripts/check_docs_links.py` for live docs, then `python3 -m unittest discover -s scripts -p 'test_*.py'` across every harness script |
| **Coverage** | `cargo-tarpaulin` -> Codecov (target: 60% project, 70% patch); `main`/nightly/`workflow_dispatch` or PRs labelled `coverage` |
| **XDP CI** | shared ABI unit tests, integration tests (`--ignored`, root), component benches vs. base, dnsperf stress on non-PR runs, and `--xdp` views + SQL load e2e (xdp fmt runs in **Lint**) |
| **Nacos CI** | standalone Nacos server + `--ignored` end-to-end tests (subscribe → push → DNS answer) |
| **SQL backends** | PostgreSQL 15 + MySQL 8.4 containers via `scripts/e2e-local.sh sql` plus the views and SQL load e2e suites (lazy, snapshot, mixed+bump, weighted) |
| **Recursive Live Roots** | scheduled/non-blocking live-root e2e against IANA root hints |
| **Image** | builds all four container variants (userspace/xdp × system/jemalloc, each with the `recursor,profiles` features) on native amd64/arm64 runners, smoke-tests each with the expected user and allocator, then publishes multi-arch manifests to ghcr.io on `main` and creates a GitHub Release plus `:v*` images on tags |

Every job that compiles Rust caches the dependency build
(`Swatinem/rust-cache@v2`); the format-only checks do not need it. The Image
job mounts BuildKit caches for the Cargo registry and both target directories
and shares them through the GitHub Actions cache, so dependency builds survive
source changes.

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
a live Nacos server, so they are `#[ignore]`d and only run when asked for.
`scripts/e2e-local.sh` wraps the container lifecycle for the whole e2e set
(SQL backends, Nacos, and the hermetic recursive case when run as root on
Linux) and also drives the release-binary views and SQL load e2e scripts; it
uses `CONTAINER_RUNTIME` or the first of `podman`/`docker` on PATH. Container
image tags come from `scripts/e2e-images.env`, shared with the compose file and
CI:

```bash
scripts/e2e-local.sh sql
scripts/e2e-local.sh sql-load   # small generated fixture, lazy/snapshot/mixed/weighted
scripts/e2e-local.sh views
scripts/e2e-local.sh nacos
scripts/e2e-local.sh all
```

`sql-load` defaults to a small 4-zone fixture (unequal zone sizes capped at 100
host names each, two authoritative and two overlay) and short runs; override
`SQL_E2E_ZONES`, `SQL_E2E_NAMES`, `SQL_E2E_MAX_ZONE_NAMES`, `SQL_E2E_DURATION`
and `SQL_E2E_LIMIT` to match the full-scale commands below. On other systems
`views` needs the
loopback aliases described under [Views e2e](#views-e2e).

The underlying command is still:

```bash
set -a; . scripts/e2e-images.env; set +a
podman run -d --name doggy-nacos \
  -e MODE=standalone -e NACOS_AUTH_ENABLE=false \
  -e JVM_XMS=512m -e JVM_XMX=512m \
  -p 127.0.0.1:9848:9848 \
  "$NACOS_IMAGE"
DOGGY_NACOS_ADDR=127.0.0.1:8848 \
  cargo test --test nacos_e2e_test -- --ignored --nocapture
DOGGY_NACOS_ADDR=127.0.0.1:8848 \
  cargo test --test runtime_smoke_test nacos_config::live_configuration_subscription -- --ignored
```

The configuration test uses the SDK to publish and delete a disposable document.
It relays only the gRPC connection and drops it to exercise offline restarts
with and without SDK disk snapshots. It also checks validation fallback,
deletion with an existing LKG, source isolation and startup failure when no
valid LKG exists.

The hermetic recursive case (`crates/doggy-dns-plugin/tests/recursive_hermetic_test.rs`)
uses a loopback mock root hierarchy; the recursor hardcodes port 53, so it
needs root or `CAP_NET_BIND_SERVICE` on Linux. The live-root case stays
`#[ignore]`d and runs on the scheduled workflow:

```bash
sudo env "PATH=$PATH" cargo test -p doggy-dns-plugin --features recursor \
  --test recursive_hermetic_test -- --ignored --nocapture
DOGGY_ROOT_HINTS=/usr/share/dns/root.hints \
  cargo test --features recursor --test recursive_e2e_test -- --ignored --nocapture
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

| Area | Key suites |
|------|------------|
| Config | `doggy-dns-basic`: `config_test`, `env_test`, `net_test`, `otlp_endpoint_test` |
| Handler | `doggy-dns-core`: `handler_test`, `wire_golden_test`, `edns_wire_test`, `server_test` |
| Nacos | `doggy-dns-nacos`: `authority_test`, `watcher_test`, `mapping_test`, `alloc_guard_test` |
| Plugin | `doggy-dns-plugin`: `authority_chain_test`, `zone_authority_test`, `forward_test`, `system_dns_test` |
| SQL | `doggy-dns-sql`: `lazy_zone_test`, `sql_source_test`, `sql_authority_test`, `snapshot_test`, `sqlite_contract_test`, `backend_test`; live backends in `sql_multi_backend_test` / `sql_backend_lifecycle_test` |
| XDP / control | `crates/doggy-dns-xdp/tests/*` (incl. `cache_matrix_test` and the host differential fuzzer `admission_diff_test`), `crates/doggy-dns-control/tests/*` |
| Binary / e2e | `tests/integration_test.rs`, `tests/runtime_smoke_test/`, `tests/nacos_e2e_test.rs`, `tests/*_feature_gate_test.rs` (run under `--no-default-features` as applicable) |

Run `cargo test --workspace -- --list` for the current inventory; per-file test
counts drift and are intentionally not maintained here.

Forward tests run against a local mock upstream (including the chain test in
`tests/integration_test.rs`); the one public-network native test is
`#[ignore]`d so the default suite stays hermetic, and the Nacos unit tests use
a fake catalog or a `DashMap` as the catalog (no Nacos server needed); only
`tests/nacos_e2e_test.rs` and the `#[ignore]`d
`nacos_config::live_configuration_subscription` in
`tests/runtime_smoke_test/` require a running server, which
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

### SQL backend tests

The [backend commands](#build-test-bench-coverage) run the ignored schema
and lifecycle suites against PostgreSQL 15 and MySQL 8.4. Use
[the local compose file](../scripts/sql-backends-compose.yml) or
`scripts/e2e-local.sh sql` as [SQL CI](../.github/workflows/sql-backends-ci.yml)
does. Container image tags live in
[scripts/e2e-images.env](../scripts/e2e-images.env).

An unset `DOGGY_TEST_PG_URL` or `DOGGY_TEST_MYSQL_URL` skips that backend
locally and fails in CI. The PostgreSQL lifecycle suite also holds table
locks to test the 30 s startup deadline and a rollback during a mode change.

### SQL e2e load test

`scripts/sql_e2e_load.py` starts the **release** binary on a temporary
`kind = "sql"` config against that fixture and drives DNS traffic with dnsperf:

```bash
cargo build --release
python3 scripts/sql_e2e_load.py --duration 30 --workers 4 --window 32
python3 scripts/sql_e2e_load.py --load-mode snapshot --report target/sql-e2e-snapshot.json
python3 scripts/sql_e2e_load.py --load-mode mixed --bump-serial \
    --report target/sql-e2e-mixed.json
python3 scripts/sql_e2e_load.py --weighted-names-percent 50 \
    --record-weights 5,0,7 --report target/sql-e2e-weighted.json
```

`--weighted-names-percent` deterministically sets `names.weighted = 1` on the
fixture copy for `rowid % 100 < N` (`0..100`, default 0), leaving the source
fixture untouched. `--record-weights` assigns comma-separated weights in
`0..=100` to A/AAAA records by ordinal, repeating the last value for higher
ordinals; other record types keep their stored weight. The report records both
settings and `weighted_queries`, the share of sampled queries whose A/AAAA
answer resolves to a weighted owner or in-zone CNAME endpoint.

It samples existing names plus the manifest's NXDOMAIN candidates from
authoritative zones, writes them to a dnsperf query file, and reports QPS,
latency percentiles, rcode counts and the server's per-zone `/readyz` deltas.
`--workers` sets dnsperf clients/threads (`-c`/`-T`); `--window` is `-q`.
Overlay zones are not sampled because aggregate RCODE counts cannot attribute a
`REFUSED`.

`--load-mode` rewrites `zones.load_mode` in a fixture copy (`mixed` shuffles each
authoritative/overlay group, then alternates). `--bump-serial` moves every
serial after warm-up; the script waits up to `--settle-timeout` (30 s + 3 s per
zone, at least 60 s) for `/readyz`. `--startup-timeout` bounds `/healthz`
(snapshot start-up builds every zone). A run passes only when every configured
zone is loaded with matching mode/authoritative/serial, each snapshot block
reports a real footprint, a mixed run has a 20–80% lookup share per mode, every
response is `NOERROR`/`NXDOMAIN` with the sampled share, the rcode table
accounts for every completed query, no query is lost, and the server reports no
lookup/build/refresh failure, in-flight rejection or source-down flag (read at
the end, so a warm-up failure counts). A failed run prints one
`FAILED: <check>` line per red check.

The JSON report defaults to `target/sql-e2e-report.json`; `--keep-workdir` keeps
the fixture copy and `--keep-running` leaves the server up. Its own unit tests
run in CI. `--observability-endpoint http://127.0.0.1:5080/api/default` exports
the `sql.*` series (credentials from `OO_USER`/`OO_PASS`).
`--xdp` enables the fast path on `lo` (root, `--features xdp`) and requires
`/readyz` to report `xdp.attached`; the kernel map has no invalidation hook for
a committed SQL change, so an entry keeps answering until its own deadline
(`min(smallest answer TTL, positive_ttl)`, or `negative_ttl` for a negative) —
eventual consistency, not immediate.
CI runs the lazy, snapshot, mixed+bump and weighted variants in
[sql-backends-ci.yml](../.github/workflows/sql-backends-ci.yml) against a small
generated fixture, and [xdp-ci.yml](../.github/workflows/xdp-ci.yml) runs the
`--xdp` snapshot and mixed+bump+weighted arms. A recorded run and the
userspace-vs-XDP A/B are in
[benchmarks/sql-load-report-2026-12-04.md](benchmarks/sql-load-report-2026-12-04.md).

### Views e2e

`scripts/views_e2e.py` starts the real binary on a temporary SQLite zone whose
rows carry a `view` column and declares `metro`, `city` and `loop` views plus
`default`. It sends the same questions from different loopback source
addresses, so each source must get its own view's answer:

```bash
cargo build --release
python3 scripts/views_e2e.py                       # lazy and snapshot rounds
python3 scripts/views_e2e.py --load-mode snapshot --report target/views-e2e.json
sudo python3 scripts/views_e2e.py --xdp            # Linux, --features xdp
```

Each round covers the merge rules: a view answer overrides `default`, a name
only one view holds is NXDOMAIN for the other views, a `default` name answers
every view, an IPv4-mapped v4 source selects its v4 view, and a view CNAME is
followed inside that view. Every case runs twice, so the cached reply must
equal the first. `--xdp` also requires `/readyz` to report the program attached
and the second pass to leave the SQL plugin's counters untouched: a
kernel-served hit never reaches userspace, so twelve first-pass queries with
no counter movement between the passes is the e2e proof that the kernel really
answered. A name the cache cannot hold is queried afterwards and must move the
counter, so a frozen `/readyz` snapshot cannot fake that comparison. Its unit
suite (`scripts/test_views_e2e.py`) runs in CI, and the userspace and `--xdp`
variants run in `sql-backends-ci.yml` and `xdp-ci.yml`.

The view's source address must be local: Linux routes all of `127.0.0.0/8` to
`lo`, other systems need aliases (macOS: `sudo ifconfig lo0 alias 127.0.1.2 up`,
same for `127.0.1.3`, plus `127.0.1.0/24` for the prefix view). The server
listens on `::` so one socket serves both families.

## Benchmark structure

Benchmarks use [criterion](https://crates.io/crates/criterion) and
parameterize over `worker_threads` 1..4.

| Bench File | Benchmarks | Description |
|------------|------------|-------------|
| `crates/doggy-dns-core/benches/handler_bench.rs` | 9 x 4 | Handler pipeline including Nacos, empty-chain REFUSED, rotation and XDP payload probes |
| `crates/doggy-dns-core/benches/rrl_bench.rs` | 4 x 4 | Limiter calls across 1–4 concurrent workers sharing one prefix, spreading over 1024, exceeding the rate, or cycling through 65,536 prefixes with a 4096-row cap |
| `crates/doggy-dns-nacos/benches/nacos_bench.rs` | 2 x 4 + 4 | Authority lookup (hit, miss) x worker_threads 1..4 + service-name extraction hit/miss/dotted and `to_dns_records` |
| `crates/doggy-dns-plugin/benches/chain_bench.rs` | 5 x 4 | Empty chain, Nacos hit and cached forward NXDOMAIN with 0, 1 or 2 CNAME links |
| `crates/doggy-dns-xdp/benches/cache_write_bench.rs` | cache write path | Userspace cache-entry write cost without a kernel map |
| `crates/doggy-dns-xdp/benches/xdp_component_bench.rs` | components | Cache key/value packing, admission and stats helpers on the host |

Run `cargo bench -p doggy-dns-plugin --bench chain_bench -- forward_negative_cached`
to measure cached resolver negatives. The fixture warms Hickory via loopback UDP
and checks that timed lookups issue no upstream queries.

## Key dependencies

| Library | Purpose |
|---------|---------|
| [hickory-dns](https://github.com/hickory-dns/hickory-dns) | DNS server framework + resolver + protocol types |
| [nacos-sdk](https://crates.io/crates/nacos-sdk) | Nacos service discovery and config client |
| [sqlx](https://crates.io/crates/sqlx) | Runtime-only SQL access (SQLite, PostgreSQL, MySQL) for the `sql` zone source (no macros, no compile-time database) |
| [tokio](https://tokio.rs) | Async runtime |
| [dashmap](https://crates.io/crates/dashmap) | Concurrent maps for the RRL tables |
| [rustls](https://crates.io/crates/rustls) | TLS implementation for DoT/DoH |
| [tracing](https://crates.io/crates/tracing) | Structured logging |
| [opentelemetry](https://crates.io/crates/opentelemetry) | OTLP logs, metrics, traces and profiling resource model |
| [pprof](https://crates.io/crates/pprof) | In-process CPU profiling for OTLP profiles |
| [criterion](https://crates.io/crates/criterion) | Benchmarking |
| [aya](https://aya-rs.dev) | Optional XDP fast path (`--features xdp`, Linux only) |
