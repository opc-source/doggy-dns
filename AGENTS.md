# AGENTS.md

Guidance for AI coding agents. The **Behavior Contract** below is the set of
observable guarantees code and tests must keep; mechanism lives in the linked
docs. Read the linked section before changing behavior, and update the test that
pins a contract when the contract changes. [docs/development.md](docs/development.md) is the canonical
command reference; the subset here covers most tasks.

## Behavior Contract

### Admission and response flags

- Pipeline order: ACL → EDNS version → opcode → `before_request` → request parse
  → class/transfer gate → authority chain → RRL (client UDP) →
  `after_request`. The view is selected from the source address once at the
  start of `dispatch`, before the ACL gate, and is fixed for the request.
- ACL: listener-wide, `deny` wins, then `allow`, then `default`. `refuse`
  answers `REFUSED` with `AA=0`/`RA=0`; `drop` sends nothing. It runs before the
  opcode and EDNS checks. UDP is also enforced in XDP before the cache: `drop`
  is a kernel `XDP_DROP` and a plain-query-shaped packet is answered in kernel
  (non-`QUERY` opcodes included, matching the userspace ACL-first order);
  EDNS/TSIG, a claimed length above a plain query's maximum (`271` bytes) and
  malformed UDP are passed to userspace, where the same policy refuses them.
  While the kernel filter is being rebuilt (or after a failed sync)
  `bypass_cache` routes allowed traffic to userspace, never to the cache.
  Runtime `set_acl`/reset is not persisted; a failed kernel sync is logged and
  the kernel keeps its previous header (or stays disabled) until a later sync
  succeeds, while userspace keeps enforcing for traffic that reaches it.
- Opt-in `[rrl]` checks every client UDP response produced by the handler or
  XDP, including recursive and overlay answers, by masked prefix and category
  (positive, NODATA, NXDOMAIN, referral, error). ACL drop, stream transports
  and in-process refresh spend nothing. Hickory can send a decode failure
  FORMERR before dispatch. Explicit exemptions bypass all budgets. IPv4-mapped
  sources match IPv4 in both limiters. A failed client UDP send reports
  SERVFAIL locally and to middleware, retains its RRL verdict and produces
  no cache entry or second datagram.
  Category `slip = N` sends every Nth excess answer as TC with the original
  flags, RCODE and echoed OPT. Zero slip, errors and exhausted aggregate
  response or byte budgets drop. Drops and slips are never cached.
  In userspace a rate changing from zero to nonzero starts full, preserving
  balances on continuously active budgets. At the table cap the oldest
  admitted prefix is evicted.
  `log_only` sends and caches normally while simulating enforcement. A
  simulated drop spends no aggregate budget and a simulated slip reserves
  the full response size. XDP charges cache hits and plain ACL
  refusals in kernel with separate per-CPU budgets. A changed per-CPU
  aggregate rate resets that budget. A window change or re-enabling RRL
  resets both kernel aggregate budgets. During `set_rrl`/reset
  sync, or after a failed sync, the original query goes to userspace until
  success. If the initial bypass write fails the kernel retains its old policy.
  Rates, window, prefixes and table cap:
  [configuration.md](docs/configuration.md#response-rate-limiting-rrl).
- EDNS: version above 0 answers `BADVERS` before the opcode check. A supported
  request echoes OPT (version 0, the requestor's payload size and DO bit).
  The XDP cache admits a plain query or one clean OPT (version 0, no options,
  DO=0); TSIG, extra additionals, EDNS options, DO=1 and version above 0 bypass
  it. The question must carry structurally valid RFC 1035 labels (no
  compression pointers, reserved label types or embedded zero bytes), a QUERY
  must have ANCOUNT=NSCOUNT=0, and userspace checks the raw QNAME and OPT
  trailer so malformed labels or option bytes its parser would silently accept
  still bypass the cache. A cached
  EDNS reply carries the OPT and its CLASS is patched to the live client's
  advertised payload on every hit.
- Opcode: only `QUERY` is served. `NOTIFY`, `UPDATE`, `STATUS` and reserved
  opcodes answer `NOTIMP` and the response echoes the request's opcode.
- Class/transfers: only `IN` reaches the chain. Other classes and `AXFR`/`IXFR`
  answer `REFUSED` after middleware and before any authority; the XDP cache
  bypasses both.
- Requests that never reach a handler (middleware short-circuit, `NOTIMP`,
  `BADVERS`, `FORMERR`, the empty-chain `REFUSED`) set `RA=1` only when the chain
  contains a `native`/`forward`/`recursive` resolver. ACL refusals are always
  `AA=0`/`RA=0`.
- XDP is four programs (one attached, three tail-call targets):
  `dns_xdp_acl` (attached) dispatches on the EtherType when no ACL is in
  effect, applies the ACL LPM tries (deny first) to parsed IPv4/IPv6 UDP when
  it is, and tail-calls `dns_xdp` (IPv4 cache) or `dns_xdp_v6` (IPv6 cache)
  for allowed traffic; a failed tail call passes the packet.
  `dns_xdp_v6` replays the same cached bytes and tail-calls
  `dns_xdp_v6_finish`, which computes the mandatory IPv6 UDP checksum and
  transmits (a failed finish tail call drops the rewritten frame). `set_acl`
  and `reset` rebuild the maps (disable, rebuild, enable) inside the ACL writer
  lock. Once the disable header has taken effect, and after a later failed
  write, `bypass_cache` sends both families to userspace instead of the cache;
  if the disable write itself fails, the kernel keeps its previous header and
  policy until a later sync succeeds. With no `[acl]` configured, the steady
  state still serves both families from the cache.
- XDP applies the same gates (QR=0, QDCOUNT=1, ANCOUNT=NSCOUNT=0, `QUERY`,
  `IN`, valid RFC 1035 labels, and ARCOUNT=0 or one clean OPT); IPv6 also
  requires a bare UDP next header (extension headers and fragments go to
  userspace). A hit replays the stored reply, including a
  negative reply's AA/RA and SOA. The live query's ID, question, RD and CD are
  kept; an EDNS entry's trailing OPT CLASS is rewritten from the live query. A
  NoError positive reply (answer or referral) is capped by `xdp.positive_ttl`
  when it exposes a TTL; otherwise it falls back to `xdp.negative_ttl`.
  NXDOMAIN and NODATA are cached as negative entries and live
  `xdp.negative_ttl`; a NODATA hit counts as
  `negative_hit`. The replayed record TTLs are not rewritten. With
  `xdp.refresh_mode = "stale"` an expired entry keeps being replayed: one
  expired query per `refresh_lease_secs` lease goes to userspace to refresh it,
  and the rest stay `hit`/`negative_hit` and also count `stale_hit`, while
  `expired` counts only the elected leaders; the leader burst is bounded by CPU
  count, not query rate, and there is no max-stale bound. A failed refresh
  leaves the old entry in service; `"off"` passes every expired query. The key
  also carries the source's view id (`CacheKey.view_id`, `0` = `default`, chosen
  by the `VIEW_V4`/`VIEW_V6` tries from the same catalog), so a hit never
  crosses views. See [docs/xdp.md](docs/xdp.md) and
  [views.md](docs/views.md#xdp-fast-path).

### Chain and response model

- Plugins are evaluated in `[[plugins]]` order. Each entry is first matched
  against its `zones` set (label suffix; empty means every name for a resolver);
  a name outside it is `Skip`, never a side effect of the entry. The first
  `Break` wins, the first `Continue` is the fallback, and an all-`Skip` chain
  answers `REFUSED`. Config order is the only precedence: put a specific zone
  before a catch-all.
- `authoritative` is a plain bool defaulting to `true` on every kind. For a zone
  owner, `false` makes it an overlay; for a resolver, `false` hands
  `NXDOMAIN`/`NODATA` to the next plugin.
- A `native` entry reads the daemon host's `/etc/hosts` before its system
  resolver (`use_hosts_file = Always`); the file is read once at startup, and
  its records keep hickory's fixed TTL. A `forward` entry never reads hosts
  (`Never`).
- `AuthorityResponse` fixes AA/RA:
  - `Answer`: `AA=1`, `RA=0`; answers plus additionals.
  - `Negative`: `AA=1`, `RA=0`; a response code plus the zone SOA fixed when the
    adapter was built.
  - `ChainedNegative`: the same flags and SOA as `Negative`, with the CNAMEs
    in the answer section counted by middleware.
  - `Referral`: `AA=0`, `RA=0`; NS in the authority section and glue in the
    additional one.
  - `Overlay`: `AA=0`, `RA=1`; a non-authoritative zone owner's positive answer.
  - `External`: `AA=0`, `RA=1`; a native/forward/recursive lookup in hickory's
    shape.
- Failures stay on the `Err` channel, which has no class:
  `AuthorityHandler::is_authoritative_for(name)` decides AA/RA there.
- Overlay: positives and referrals `Break`; `NXDOMAIN`/`NODATA`/empty `Skip`; a
  backend failure is `Continue(SERVFAIL)`. An overlay implies a resolver after
  it — with none, an unknown name ends as `REFUSED`. It never answers from a
  negative cache.
- Resolvers: native/forward/recursive negatives are final by default (`Break`,
  `AA=0`/`RA=1`). `forward` and `recursive` carry the upstream SOA clamped to
  `max_ttl`; `native` carries none. `SERVFAIL` and transport failures stay
  provisional `Continue(SERVFAIL)`. With `authoritative = false` a negative
  `Skip`s; a non-negative upstream code (for example `REFUSED`) is still final. An
  authoritative zone owner's backend failure is a final `SERVFAIL`.

### Nacos zone owner

- Owns every `<service>.<zone>.` name for each configured `zones` entry; only
  `A`/`AAAA` are answered. Answers come from the Nacos client's naming cache; the
  authority keeps no instance table. `group`/`namespace` are client config, not
  DNS labels; the zone suffix is matched (longest first) and everything above it
  is the service name.
- Unknown service, or a known service with no usable instance (`get_all_instances`
  returns an empty list), answers authoritative `NXDOMAIN`. A known service
  without the requested family/type answers `NODATA`.
- An empty cache read is a miss, not `NODATA`. A failed or timed-out lookup
  answers `SERVFAIL`, never `NXDOMAIN`, so an outage is not negative-cached.
- The first answer for a name arms its subscription in the background; the
  query path never waits for registration, and the name enters the ledger only
  after `subscribe` succeeds. A name already subscribed or in flight is not
  registered twice.
- A start-up outage answers from the disk-loaded naming cache. After a failure
  streak opens the backoff window, an unledgered name is served from that cache
  or refused with `SERVFAIL` without waiting on the registry. Instance lookups
  are bounded at three seconds, the cache read taken instead of a call at 50 ms;
  three failures open a 30 s window. These are constants, not config.
- `authoritative = false` is an overlay: its negatives `Skip`.
- Mechanism: [architecture.md](docs/architecture.md#nacos-integration); knobs:
  [configuration.md](docs/configuration.md#nacos-subscription).

### SQL zones

- One `kind = "sql"` plugin is one chain entry. The database's `zones` table is
  the authority for the served set; the plugin-level `zones` list is an optional
  pre-filter (a listed origin with no row is ignored with one `warn`). The set is
  re-read every metadata round: a new row is served after that round, and a
  deleted row's handler is dropped while its origin stays a tombstone answering
  `SERVFAIL` until the row returns. Routing inside the plugin uses the longest
  served suffix.
- Mode is per zone: `zones.authoritative` (`1` = owner, `0` = overlay) and
  `zones.load_mode` (`lazy` or `snapshot`). Bump the serial on every change:
  PostgreSQL/MySQL detect only a serial move, and a snapshot zone rebuilds only
  on a forward serial move. A rollback, or an exact 2^31 difference, is refused
  and the old metadata stays. Lazy reads validate delegation against the
  serial used for routing, even across a concurrent metadata poll.
- A configured zone whose metadata is not loaded (database unavailable at
  startup) answers `SERVFAIL` (a `Continue` when the plugin-level default is
  overlay), never `NXDOMAIN`. A filter used as that provisional set is replaced
  by the first successful enumeration: filter entries with no row are dropped
  with one `warn`. A failed set enumeration marks the source down (it is not a
  zone-local error).
- Authoritative negatives `Break`; overlay negatives `Skip`. A retired
  generation serves positives and referrals only, never negatives. Deleting a
  zone's `zones` row decommissions it (`SERVFAIL`).
- A full purge or serial advance isolates pending lazy lookups from new ones.
  Expiry and refresh only modify the cache revision they observed.
- A lazy zone added at runtime, or a lazy/snapshot flip, re-splits the plugin's
  cache and in-flight totals over the current lazy handlers and rebuilds them:
  their caches, epochs and per-zone counters restart. A deleted zone's
  tombstone takes no share and the deletion itself does not re-split.
- Names must be canonical (lowercase, dot-terminated). DNSSEC rows fail closed.
  A metadata round checks DNSSEC for every zone it refreshes and drops a signed
  zone's handler even when its serial did not move; a snapshot build refuses
  signed rows, and old snapshot data is not retroactively signed.
  CNAME chains synthesize the apex SOA when queried for SOA; an absent in-zone
  target returns NXDOMAIN and an existing target without the type returns NODATA,
  both carrying the CNAME chain and zone SOA.
  `ANY` answers one synthesized `HINFO` by default (`any = "full"` expands every
  RRset; a missing name stays `NXDOMAIN`). One lookup is capped at 128 RRsets
  per name, 1024 records per RRset, 4096 records for a full `ANY` and 32
  additional targets.
- `names`/`rrsets` carry a `view` column that is part of their keys; reads merge
  the selected view over `default`. Schema, merged-read rules and the writer
  contract: [views.md](docs/views.md#sql-storage).
- The XDP fast path may be on for SQL zones: a commit does not invalidate the
  kernel cache, but every entry expires on its own deadline
  (`min(smallest answer TTL, xdp.positive_ttl)`, or `xdp.negative_ttl` for a
  negative), so a change converges after one entry lifetime — plus one
  `refresh_lease_secs` lease in `stale` mode, and with no max-stale bound while
  a refresh keeps failing. `flush_cache` `clear` purges the kernel map too; a
  snapshot zone ignores it.
- Mechanism: [architecture.md](docs/architecture.md#sql-zones); writer/ops:
  [sql-zones.md](docs/sql-zones.md); fields:
  [configuration.md](docs/configuration.md#sql-zones).

### Views

- Startup config `[[views]]` (`name`/`match_clients`) requires an enabled `sql`
  plugin; `set_acl`/`reset` do not touch it, and a view's id is stable across
  restarts so a pinned XDP entry keeps matching its view. Fields and rules:
  [views.md](docs/views.md).
- Selection is once per request, from the source address (IPv4-mapped
  normalized), before the ACL gate; longest prefix wins and no match is
  `default`. The in-process refresh passes an explicit view instead.
- `default` is the baseline and a view only adds or overrides — no tombstone.
  An RRset is view-first; `names_has`/`is_cut` are unions, so a `default` cut
  applies to every view; `NXDOMAIN` only when neither view has the name. Rows of
  an undeclared view are invisible to lazy reads and skipped by a snapshot
  build, with one `warn` per undeclared view. SOA/serial stay per zone.
- XDP selects from the same catalog and keys the cache per view, so a hit never
  crosses views; an expired entry elects one refresh leader per view, and a
  purge has no view dimension.
- `flush_cache` `view` is refresh-only (`invalid_params` with `clear`/`all` or
  an unknown name); omitted means `default`, and the outcome echoes it.
- `dns.view` is on the `dns.request`/`dns.resolve` spans and on the
  query-completion and negative logs; views add no metric label. Details:
  [views.md](docs/views.md).

### Recursive resolver

- `kind = "recursive"` exists only in a binary built with the `recursor` cargo
  feature (published images include it); a plain build fails at startup with an
  error naming the feature. It needs `roots`, an IANA root hints file; a
  missing, unreadable or address-free file aborts startup.
- One lookup has a fixed 20 s deadline: the in-flight recursion is aborted and
  the query answers provisional `SERVFAIL` without waiting for cleanup.
  The child keeps the permit until it exits. `max_inflight_lookups` (default
  1024) is a non-queuing cap — a lookup over it answers `SERVFAIL` immediately.
  An empty upstream answer is NODATA (`NameExists`), never a cached positive.
- A failed delegation (`ForwardNS`) is provisional like `SERVFAIL`. DO is not
  forwarded and nothing is validated locally, so an answer carries no RRSIG or
  AD. XDP may replay a cached recursive answer but never recurses, so a miss
  reaches userspace.
- The `. NS` probe starts after the DNS port is bound and retries with backoff.
  It is a readiness signal only, never a warm-up or a gate on serving. Fields:
  [configuration.md](docs/configuration.md#resolvers-native--forward--recursive);
  behavior: [resolvers.md](docs/resolvers.md#recursive).

### Response shaping

- `[server] rotate_answers` (default `true`) rotates only the trailing A/AAAA
  run as one tail, one step per rotated response on one process-wide cursor.
  Everything ahead keeps its position (a `CNAME` stays first); a non-address
  tail neither rotates nor advances the cursor. XDP hits replay the order stored
  when the entry was written until its TTL expires.
- Middleware: `before_request` runs in configured order; `ShortCircuit` answers
  `REFUSED`. `after_request` receives elapsed time plus the final outcome
  (response code, authority, answer count).

### Control and observability

- `/mcp` is the only token-guarded endpoint. `/healthz` and `/readyz` need no
  auth and always answer 200; `readyz` is a report, not a verdict.
- `flush_cache` `clear` purges plugin caches then XDP; `refresh` re-resolves
  and overwrites the plain-shaped XDP entry (the synthetic query has no OPT, so
  an EDNS entry lives out its own deadline). It covers SQL lazy caches and the
  `native`/`forward`/`recursive` resolver caches, but a recursive cache answers
  only `all = true` (a name-scoped call skips it and omits it from
  `resolvers_flushed`); snapshot zones and the Nacos naming cache are
  untouched. Refresh bypasses the ACL. `clear` and `refresh` reject a call
  covering more than 1024 names or more than 1024 `(name, type)` pairs
  (`names` × `record_types`, after de-duplication). `refresh` takes an optional
  `view` (refresh only; omitted means `default`; an unknown name is invalid
  params); `clear` has no view dimension and purges every view.
- `set_log_level` replaces or resets both log filters, affects events only, and
  is not persisted. Outputs that started disabled stay disabled, and an
  `opentelemetry*` target directive is refused.
- Metric/span names and labels (`dns.*`, `dns.xdp.*`, `dns.rrl.*`, `sql.*`,
  `tokio.runtime.*`) are contracts: see [observability.md](docs/observability.md).

## Build & Test Commands

```bash
cargo build                                    # Build all crates
cargo test --workspace                         # All tests (some need network)
cargo test -p <crate>                          # One crate
cargo test -p <crate> --test <file> -- <name>  # One test file or test
cargo clippy --all-features --all-targets -- -D warnings   # Lint gate
cargo fmt --all -- --check                     # Format gate
cargo bench --no-run --workspace               # Verify benchmarks compile
DOGGY_NACOS_ADDR=127.0.0.1:8848 cargo test --test nacos_e2e_test -- --ignored
cargo build --features xdp                     # Requires Linux + bpf-linker
cargo test -p doggy-dns-xdp                    # XDP userspace crate
```

Coverage, SQL backends/fixtures/e2e load, XDP root tests and jemalloc:

```bash
cargo tarpaulin --config tarpaulin.toml
python3 scripts/generate_sql_zone_fixture.py
DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
  cargo test -p doggy-dns-sql --test sql_multi_backend_test \
  --test sql_backend_lifecycle_test -- --ignored
cargo build --release && python3 scripts/sql_e2e_load.py --duration 30 --workers 4
python3 scripts/views_e2e.py
cargo build --release --features jemalloc
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test --test xdp_acl_test -- --ignored
```

Full matrix and caveats: [development.md](docs/development.md).

## Architecture

### Crate dependency graph

```
doggy-dns (binary)
  ├── doggy-dns-core            (server, handler, middleware; config re-exported from basic)
  │     ├── doggy-dns-basic
  │     └── doggy-dns-plugin
  ├── doggy-dns-nacos           (Nacos service discovery backend)
  │     ├── doggy-dns-basic
  │     └── doggy-dns-plugin
  ├── doggy-dns-observability   (OTLP logs/metrics/traces/profiles)
  │     ├── doggy-dns-basic
  │     └── doggy-dns-plugin
  ├── doggy-dns-control         (service control plane: MCP tools + health probes)
  │     └── doggy-dns-basic
  ├── doggy-dns-basic           (TOML config types, load & validate — serde/toml/anyhow only)
  ├── doggy-dns-plugin          (traits, authority chain, built-in authorities — leaf crate)
  ├── doggy-dns-testutil        (dev-only: wire builder, capturing handler, zone mocks; publish = false)
  ├── doggy-dns-sql             (read-only SQL zone source: SQLite/PostgreSQL/MySQL; lazy or snapshot)
  └── doggy-dns-xdp (optional, feature = "xdp")
        ├── doggy-dns-basic
        ├── doggy-dns-plugin
        └── doggy-dns-xdp-abi

xdp/
├── doggy-dns-xdp-abi   (BPF map layouts, no_std; also used by doggy-dns-xdp)
└── doggy-dns-xdp-ebpf  (eBPF program, separate workspace, target = bpfel-unknown-none)
```

### Authority plugin types

| Kind | Struct | Crate | What it does |
|------|--------|-------|-------------|
| `nacos` | `NacosAuthority` | doggy-dns-nacos | Resolves `<svc>.<zone>` for each configured zone (group/namespace are client config); apex SOA/NS come from config |
| `native` | `NativeAuthority` | doggy-dns-plugin | Forwards to the OS system resolver (`/etc/resolv.conf`), consulting `/etc/hosts` first |
| `forward` | `ForwardAuthority` | doggy-dns-plugin | Forwards to explicit upstream servers (for example `8.8.8.8`); never consults `/etc/hosts` |
| `recursive` | `RecursiveAuthority` | doggy-dns-plugin (`recursor` feature) | Resolves iteratively from the root servers; its own response cache, no OS resolver |
| `sql` | `SqlAuthority` | doggy-dns-sql | Serves every zone in the database's `zones` table (an optional plugin `zones` list pre-filters); SOA/NS are rows |

The resolver kinds implement hickory's `ZoneHandler`;
`NativeAuthority`/`ForwardAuthority`/`RecursiveAuthority` reach the chain
through `ZoneAuthority`
(`external()` supplies `AA=0`/`RA=1`, `overlay()` the non-authoritative zone
owner's policy), and `ZoneScopedAuthority` gates any of them on the plugin's
`zones` list. The multi-zone plugins implement `AuthorityHandler` directly
because one entry serves several zones: `NacosAuthority`
(`into_authority(authoritative)` supplies each zone's SOA) and `SqlAuthority`
(each served zone's handler is lazy or snapshot).

### Runtimes

`build_server()` binds UDP + TCP, plus DoT (853) and DoH (443, `/dns-query`)
when `[server.tls]`/`[server.https]` are enabled. The management runtime is
single-threaded on the main thread (control plane, XDP polling, pprof, signals,
shutdown). The DNS runtime is a `worker_threads` runtime whose workers are
`doggy-dns-worker-{id}`; `cpu_affinity` applies to those workers only. A
`recursive` plugin with `worker_threads` set adds its own pool
(`doggy-dns-recursive`), reported under `tokio.runtime.name = "recursive"`.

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

TOML config at `config/doggy-dns.toml`. Structs live in `crates/doggy-dns-basic`
(`DoggyDnsConfig`, `ServerConfig`, `PluginConfig` with `authoritative` on every
kind, `PluginKind`, `AclConfig`, `ViewConfig`/`ViewCatalog`); `doggy-dns-core`
re-exports the module as `config`.

`validate_config()` enforces: a nonzero `server.port`, `worker_threads` and TLS/HTTPS file rules;
remote-config fields; every `[acl]` entry as a CIDR and every `[rrl]` prefix
length, rate, window, table cap and exempt CIDR (both even when disabled; each
RRL response rate is at most 1,000,000 responses/second, and `0` is still unlimited);
plugin rules (at least one enabled plugin — a config with no `[[plugins]]` at
all is rejected, and so is one whose entries are all disabled — Nacos fields
and zone, `nameservers` only on zone owners, `service_pattern` non-blank,
`min_ttl <= max_ttl`, forward `upstream` present and each entry an IP or
IP:port, recursive `roots` and its above-zero limits, SQL `database_url` (a
SQLite URL needs a non-empty database path before `?`/`#`) and unique zones,
Nacos-only fields rejected on SQL, another kind's fields rejected
(`max_inflight_lookups` is shared by `sql` and `recursive`), limits above
zero); every
`[[views]]` entry (name shape/uniqueness, at least one address or CIDR, no
block claimed twice, no reserved or colliding id, at most 4096 rules in total),
with a non-empty list needing an enabled `sql` plugin; observability
ranges/URLs; control-plane `listen_addr`/`endpoints`; XDP config. Every config
string may use `${ENV_VAR}`; expansion happens before deserialisation, including
inside disabled sections, and a missing variable is fatal. The MCP `get_config`
tool returns a normalized TOML rendering of the raw, unexpanded file parsed
through `toml::Value`, so comments and ordering are not preserved.

Full field reference: [configuration.md](docs/configuration.md).

## Test Conventions

- Integration tests live in `tests/` and `crates/*/tests/`, not inline
  `#[cfg(test)]` modules. Native tests make real network calls; forward tests use a local mock
  upstream; Nacos unit tests use a fake catalog (no server needed).
- SQL tests build a temp SQLite file from `crates/doggy-dns-sql/schema.sql` per
  test; the backend suites use `schema.postgres.sql`/`schema.mysql.sql`.
- The multi-zone scale case is `#[ignore]`d and reads a generated fixture. The
  path must be absolute: a test binary runs in its package directory.
  ```bash
  python3 scripts/generate_sql_zone_fixture.py
  DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
      cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
  ```
- The PostgreSQL/MySQL cases are `#[ignore]`d and skip locally when
  `DOGGY_TEST_PG_URL`/`DOGGY_TEST_MYSQL_URL` is unset (under CI an unset URL
  fails). They share `tests/common/suite.rs`: 7 contract cases plus 4 lifecycle
  cases per backend, 22 in total. CI uses `sql-backends-ci.yml`; locally use
  `scripts/sql-backends-compose.yml` or the two images directly.
- The SQL e2e load test starts the release binary against that fixture and drives
  dnsperf. It samples existing names and NXDOMAIN candidates, and fails on an
  unexpected RCODE, an incomplete rcode table, a missed NXDOMAIN share, lost
  queries, an unloaded zone, a mode/serial/authoritative mismatch, a mixed-mode
  share outside 20–80%, or any server-reported lookup/build/refresh failure.
  `--load-mode lazy|snapshot|mixed` rewrites a fixture copy; `--bump-serial`
  moves every serial after warm-up. `--xdp` enables the fast path on `lo`.
  Details: [development.md](docs/development.md).
- The views e2e starts the real binary on a temporary SQL zone with `view` rows
  and a `[[views]]` catalog, sends each question from several loopback source
  addresses, and fails unless every source gets its own view's answer (override,
  union NXDOMAIN, `default` fallback, in-view CNAME) on both passes. With
  `--xdp` the second pass must also leave the SQL plugin's counters untouched,
  proving the kernel cache answered it. Its unit suite runs in CI.
  Details: [development.md](docs/development.md#views-e2e).
- The recursive e2e (`tests/recursive_e2e_test.rs`) is `#[ignore]`d behind the
  `recursor` feature and needs root-server egress plus a hints file
  (`DOGGY_ROOT_HINTS`, else `/usr/share/dns/root.hints`). Details:
  [development.md](docs/development.md).
- Benchmarks live in `crates/*/benches/` and use criterion 0.8, parameterized
  over `worker_threads` 1..4. Benchmark output starts with "running 0 tests"
  from the default harness; criterion results follow.
