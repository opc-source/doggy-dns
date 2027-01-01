# AGENTS.md

Read the relevant contract and linked docs before changing behavior. When a
guarantee changes, update its regression test, the contract file and the
affected docs together. Keep implementation details in the linked guides.

## Behavior Contract

Each area's contract lives under `docs/contracts/`. Read the contract file for
every area you touch; this is the index.

| Area | Contract | Guides |
|------|----------|--------|
| Admission, response flags, RRL | [admission.md](docs/contracts/admission.md) | [configuration.md](docs/configuration.md#acl), [configuration.md](docs/configuration.md#response-rate-limiting-rrl) |
| XDP cache | [xdp-cache.md](docs/contracts/xdp-cache.md) | [xdp.md](docs/xdp.md#how-it-works) |
| Chain, response model, shaping | [chain-response.md](docs/contracts/chain-response.md), [response-shaping.md](docs/contracts/response-shaping.md) | [architecture.md](docs/architecture.md#request-flow) |
| Nacos zone owner | [nacos.md](docs/contracts/nacos.md) | [architecture.md](docs/architecture.md#nacos-integration), [configuration.md](docs/configuration.md#nacos-subscription) |
| SQL zones | [sql-zones.md](docs/contracts/sql-zones.md) | [sql-zones.md](docs/sql-zones.md), [architecture.md](docs/architecture.md#sql-zones) |
| Views | [views.md](docs/contracts/views.md) | [views.md](docs/views.md) |
| Recursive resolver | [recursive.md](docs/contracts/recursive.md) | [resolvers.md](docs/resolvers.md#recursive), [configuration.md](docs/configuration.md#resolvers-native--forward--recursive) |
| Control and observability | [control.md](docs/contracts/control.md) | [control README](crates/doggy-dns-control/README.md), [observability.md](docs/observability.md) |

## Build & Test Commands

```bash
cargo build
cargo test --workspace
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo fmt --all -- --check
cargo bench --no-run --workspace
```

See [development.md](docs/development.md#build-test-bench-coverage) for
targeted tests, fixtures, coverage, feature builds and platform requirements.

## Architecture

- [Crate graph](docs/architecture.md#crate-dependency-graph) and
  [request flow](docs/architecture.md#request-flow). Keep dispatch and
  middleware in `doggy-dns-core`, traits and resolvers in `doggy-dns-plugin`.
- [Plugin adapters](docs/architecture.md#plugin-axes). Wrap resolver
  `ZoneHandler` implementations in `ZoneAuthority` and gate by suffix with
  `ZoneAuthority::in_zones`. Multi-zone SQL and Nacos implement `AuthorityHandler`
  directly in their own crates.
- [Runtimes](docs/architecture.md#server-protocols). Keep management on the
  main thread. CPU affinity applies only to DNS workers. Recursive plugins
  can have a dedicated pool.

## Enforced Coding Rules

### Disallowed APIs (`.clippy.toml`, enforced by `-D warnings` in CI)

- **No `.unwrap()`** — use `.expect("reason")` or `?` with `anyhow`. Exception:
  test files use `#![allow(clippy::disallowed_methods)]` at crate root.
- **No `std::time::Instant`** — use `tokio::time::Instant`.
- **No `std::thread::sleep`** — use `tokio::time::sleep`.
- **No `std::env::set_var`/`remove_var`** — data race risk.

### Formatting and style

- `rustfmt.toml`: edition 2024, max width 100; Rust edition 2024, stable toolchain.
- An instance list is replaced wholesale, never mutated in place. Config structs
  are `Clone`. Use `Arc<DashMap>`/`Arc<DashSet>` for concurrent access.

## Configuration

`doggy-dns-basic` loads and validates `config/doggy-dns.toml`. Core re-exports
`config`. Follow the [field and validation rules](docs/configuration.md#validation).
Reject unknown fields at every configuration level. Each plugin kind deserializes
into its own field set, so a field belonging to another kind is unknown.
Require an enabled plugin and validate ACL/RRL even when disabled. Expand
`${ENV_VAR}` before deserialization everywhere. Missing variables are fatal.
MCP `get_config` returns normalized, redacted TOML from the unexpanded source.

[Nacos Config](docs/configuration.md#nacos-runtime-configuration) owns only
the complete runtime document. Use only SDK `ConfigService` for Nacos Config.
Read before subscribing and share one service for both operations. Use SDK
environment precedence and load its disk cache by default. Let the SDK
parse server addresses and resolve its own overrides. Key the LKG by the exact
expanded bootstrap `server_addr`, namespace, group and data ID. Recheck the SDK
snapshot after registration, on notification and before publication.
SIGHUP reads the startup source. Never modify the bootstrap. At cold start,
validate the SDK document even on a disk hit. On any read failure, timeout or
invalid content, revalidate a same-source LKG of any age; fail startup only
when no valid LKG exists. Persist unexpanded documents after DNS bind or
successful publication. A live failure preserves memory.

[SIGHUP reload](docs/configuration.md#local-reload) publishes one snapshot
for new requests and query-facing MCP calls. Reject the whole candidate on
validation, construction or unsupported changes. Preserve unaffected plugin
resources, ACL/RRL overrides, rotation cursor and XDP cache. ACL/RRL/Views
changes publish through a coordinated kernel bypass. Reschedule SQL polls from
the last completion without interrupting the current round.

## Test Conventions

- Put integration tests in `tests/` or `crates/*/tests/`. Use a mock upstream
  for forward, a fake Nacos catalog and a fresh SQLite schema per SQL test.
  Native tests use loopback mocks; the public-network case is ignored by
  default. See [test structure](docs/development.md#test-structure).
- Use absolute SQL fixture paths. Follow [backend setup](docs/development.md#sql-backend-tests),
  [SQL load tests](docs/development.md#sql-e2e-load-test) and
  [views e2e](docs/development.md#views-e2e) for real-server checks.
- Recursive e2e needs `recursor`, root hints and root-server egress. Verify
  kernel XDP behavior on Linux with the required privileges.
- Keep Criterion benchmarks in `crates/*/benches/` and vary `worker_threads`
  from 1 to 4. See [benchmarks](docs/development.md#benchmark-structure).
