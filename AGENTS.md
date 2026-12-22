# AGENTS.md

Read the relevant contract and linked docs before changing behavior. When a
guarantee changes, update its regression test, this contract and the affected
docs together. Keep implementation details in the linked guides.

## Behavior Contract

### Admission and response flags

- Select the source view once at dispatch, then run ACL → EDNS version →
  opcode → `before_request` → parse → class/transfer gate → authority chain →
  RRL (client UDP) → `after_request`.
- Listener ACL precedence is deny → allow → default. Drop silently or return
  `REFUSED` with AA=RA=0. XDP enforces UDP ACL before cache lookup, including
  plain non-QUERY refusals. EDNS, TSIG, malformed UDP and claims over 271
  bytes go to userspace for refusal. Without an ACL both families can
  still serve cache hits.
- EDNS versions above 0 get `BADVERS`. Echo supported OPT with version 0,
  advertised size and DO. Non-QUERY opcodes get `NOTIMP` with opcode echoed.
  TSIG-signed queries get `REFUSED` before middleware. Refuse non-IN and
  AXFR/IXFR after middleware but before any authority.
- Except ACL refusals, early replies (including short-circuit, `FORMERR` and
  empty-chain `REFUSED`) set RA only if the chain contains a
  `native`, `forward` or `recursive` resolver.

#### Response rate limiting

- [RRL](docs/configuration.md#response-rate-limiting-rrl) is opt-in. Charge
  every handler or XDP client UDP reply by masked prefix and category
  (positive, NODATA, NXDOMAIN, referral, error), including overlay and resolver
  replies. Normalize IPv4-mapped clients in both limiters. Exempt clients,
  ACL drops, streams and internal refresh spend nothing. Hickory can send
  decode `FORMERR` before dispatch.
- Slip every Nth excess category reply as TC preserving flags, RCODE and OPT.
  Zero slip, errors and exhausted aggregate byte or response budgets drop.
  Never cache drops or slips. A failed UDP send retains the verdict, reports
  `SERVFAIL` locally and to middleware, and neither caches nor retries.
- `log_only` sends and caches normally. Simulated drops spend no aggregate
  budget and simulated slips reserve the full reply size.
- Userspace evicts the oldest admitted prefix at capacity. Newly enabled
  budgets start full and active balances survive rate changes. XDP charges
  hits and plain ACL refusals separately per CPU. An effective aggregate rate
  change resets that budget. A window change or re-enable resets both. The
  kernel rounds a configured byte rate up per CPU, and a per-CPU response
  budget keeps a minimum burst of one reply with fractional refill. Configure
  a byte window that fits at least one expected answer per active CPU.
- Reload updates the configured ACL/RRL baseline while any runtime override
  stays effective; reset restores the latest baseline, not the startup one.
  MCP writes and reload commits serialize through the policy writer, and
  effective policies are re-read under that lock before kernel publication.
  During kernel sync and after failure, pass affected queries to userspace
  until success. A failed map rebuild (override or reload) keeps the bypass
  active and retries the latest effective policies in the background; an
  override's initial bypass failure still leaves the previous kernel policy
  active until a retry succeeds. For a reload, an initial bypass failure
  rejects the whole candidate. Log failures.

#### XDP cache

- Apply the [same wire checks](docs/xdp.md#how-it-works) in both paths.
  Require QR=0, QDCOUNT=1, IN QUERY, ANCOUNT=NSCOUNT=0, no transfers, and either
  ARCOUNT=0 or one clean OPT (v0, DO=0, no options). Check raw QNAME and OPT.
  Bypass TSIG, extra additionals, compression pointers, reserved labels,
  embedded zeroes and malformed trailers. Cache a reply only when it is
  complete (not truncated) and at most 512 bytes.
  IPv6 needs bare UDP. A failed cache tail call passes the packet. Failure
  after rewriting for IPv6 checksum completion drops the frame.
- Preserve cached AA/RA, SOA, record TTLs and order. Replay the live ID,
  question, RD, CD and advertised OPT size. Isolate hits and refresh leases
  by [view](docs/views.md#xdp-fast-path).
- Cap positives and referrals at `positive_ttl` when a TTL is available.
  Otherwise use `negative_ttl`, also used for NXDOMAIN and NODATA. Both
  negative cases count as `negative_hit` on replay.
- `off` passes every expired query. In `stale` mode one leader per
  `refresh_lease_secs` lease refreshes in userspace (racing leaders bounded
  by CPU count). Only leaders count as `expired`. Other replays count as
  `hit` or `negative_hit` plus `stale_hit`. Repeated failures can keep
  stale data in service indefinitely.

### Chain and response model

- Every plugin, including a disabled one, requires a unique, case-sensitive,
  nonblank `name`. Use `kind[name]` for authority and control-plane labels.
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
  `max_ttl`; `native` carries none. `forward` delegates CNAME handling to
  Hickory. It never probes for aliases or rebuilds missing links.
  Transport failures and upstream `SERVFAIL` yield provisional
  `Continue(SERVFAIL)`. With `authoritative = false` a negative
  `Skip`s; a non-negative upstream code (for example `REFUSED`) is still final. An
  authoritative zone owner's backend failure is a final `SERVFAIL`.

### Nacos zone owner

- Every Nacos plugin, including a disabled entry, requires explicit nonblank
  `server_addr`, `namespace` and `group`. The client and MCP use the configured values.
- Match the longest zone suffix. Everything above it is the service name.
  Group and namespace are client settings. Use the SDK naming cache as the
  source of truth; a derived parsed-instance memo is allowed only while bound
  to the exact SDK snapshot and the subscription ledger, and must be dropped
  with an unsubscribed or failed attempt. Serve A/AAAA, with apex SOA/NS from
  config. Prefer healthy enabled instances; when none is healthy and enabled,
  fall back to every parseable instance in the snapshot.
- Unknown service or confirmed empty instance list gives `NXDOMAIN`. A known
  service lacking the type or family gives `NODATA`. Overlay negatives `Skip`.
  A cache miss alone proves neither. Failed or timed-out lookups give `SERVFAIL`.
- Subscribe in the background after the first answer. Deduplicate pending and
  subscribed names. Record success only after registration succeeds.
- Cap the subscription ledger at `max_subscriptions` (default 65536) names.
  Cache probes may trigger an SDK subscription only after reserving a ledger
  slot; once full, skip cache reads and subscriptions for new names and confirm
  them with the server per query. A probe stays unconfirmed until a cache hit
  or server answer backs it; only confirmed names use the client-cache path.
- Sweep the ledger every 60 s and unsubscribe names idle for 15 min (no query
  touches them; touch timestamps update at most once per sweep interval and
  that interval is added as grace), retiring each name while unsubscribe is in
  flight; a later query confirms and subscribes it again. Skip the sweep until
  the ledger holds more than a quarter of `max_subscriptions`, and while Nacos
  is failing (the failure streak is at or past the backoff threshold, until a
  success resets it).
- During startup outages use the disk-loaded cache. During backoff, serve
  unsubscribed names from cache or fail fast with `SERVFAIL`. Allow 3 s per
  instance lookup and 50 ms per cache-only read. Three consecutive failures
  trigger 30 s of backoff. See [lookup paths](docs/architecture.md#nacos-integration)
  and [subscription rules](docs/configuration.md#nacos-subscription).

### SQL zones

- One SQL plugin is one chain entry. Route by longest served suffix. The
  database `zones` table decides membership, ownership and lazy/snapshot mode.
  Plugin `zones` only filters rows. Re-enumerate each metadata round. Add new
  rows and retain deleted origins as `SERVFAIL` tombstones until restored.
- Startup enumeration has 30 s. Until metadata loads, configured origins give
  `SERVFAIL` (provisional for overlay). First successful enumeration replaces
  that provisional set and warns once per missing filter origin. Enumeration
  failure marks the whole source down.
- PostgreSQL and MySQL use read-only REPEATABLE READ transactions on
  pooled and dedicated refresh connections. Read the SOA serial and zone
  data from one snapshot even if the server defaults to READ COMMITTED.
- Bump serial on every change. PostgreSQL/MySQL depend on serial movement.
  Snapshot rebuilds require forward progress. Reject rollback and exact 2^31
  differences, retaining old metadata. Lazy-to-snapshot builds must not trail
  or be incomparable with the served serial. Retry an accepted snapshot
  switch at the same serial after an interrupted metadata round.
  Validate lazy delegations against the routing serial across metadata polls.
  A non-referral for a routed cut fails closed without publishing or purging
  cache entries.
- Owner negatives `Break` and overlay negatives `Skip`. Retired generations
  serve only positives and referrals. With a healthy source, entries beyond
  `max_stale_secs` require an immediate fresh lookup. Check the limit again
  before falling back after a failed lookup. Count `sql.lazy.rejected_stale`
  only when the age limit prevents fallback and the lookup fails.
  [Confirmed outages](docs/sql-zones.md#availability-during-a-source-outage)
  suspend that bound, including outages confirmed during a failed lookup.
- Full purge or metadata serial advance isolates pending lazy lookups.
  Within one epoch, view and name, the newest observed SOA serial wins
  regardless of completion order or LRU eviction during a read. Even the
  leader must reject a read behind or incomparable with the serial known
  for that name when the lookup began. A newer serial invalidates all older
  types for that name. At equal serials, types
  coexist and NXDOMAIN is exclusive. A conflicting refresh must match the
  observed revision. A newly discovered delegation replaces the original
  question until metadata routes by the cut. Retire referrals by their
  actual cut in the same view without resetting their age. Followers of a
  superseded lookup use a fresh current answer or retry once within the
  original deadline. A failed retry cannot use retired data.
  After a failed lookup, recheck the current generation first. Only cold
  misses may fall back to retired data.
- Batch lazy additions and switches to lazy at metadata commit. Reclaim
  shares together after snapshot builds. Each redistribution resets lazy
  caches, epochs and counters and divides cache and in-flight budgets.
  Tombstones take no share. Deletion alone does not redistribute budgets.
- Names must be canonical (lowercase, dot-terminated). DNSSEC rows fail closed.
  A metadata round checks DNSSEC for every zone it refreshes and drops a signed
  zone's handler even when its serial did not move; a snapshot build refuses
  signed rows, and old snapshot data is not retroactively signed.
  CNAME chains synthesize the apex SOA when queried for SOA; an absent in-zone
  target returns NXDOMAIN and an existing target without the type returns NODATA,
  both carrying the CNAME chain and zone SOA.
  `ANY` answers one synthesized `HINFO` by default (`any = "full"` expands every
  RRset; a missing name stays `NXDOMAIN`). One lookup is capped at 128 RRsets
  per name, 1024 records per RRset, 4096 records across a CNAME chain, 4096
  records for a full `ANY`, 4096 additional-section records and 32 additional
  targets. Count the synthesized apex SOA as one RRset and one record in a full
  `ANY` after merging views.
- Include `view` in [names and RRset keys](docs/views.md#sql-storage).
  SQL commits leave XDP entries intact, including unbounded stale replay
  while refresh fails. See [lookup and refresh](docs/architecture.md#sql-zones),
  [writer rules](docs/sql-zones.md) and [fields](docs/configuration.md#sql-zones).

### Views

- Config `[[views]]` (`name`/`match_clients`) requires an enabled `sql`
  plugin; `set_acl`/`reset` do not touch it. A view's id is a stable name hash
  and historical ids stay resolvable, so a pinned XDP entry keeps matching its
  view. Fields and rules: [views.md](docs/views.md).
- Reload supports `[[views]]` changes: a `match_clients`-only change replaces
  routing rules without rebuilding SQL data; declaration changes (add, remove
  or rename) prepare affected SQL metadata and snapshot data before
  publication, including rows that already exist without a serial bump, then
  replace the shared catalog and kernel view tries. A new view whose id would
  reinterpret a historical id is rejected.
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

- `[response] rotate_answers` (default `true`) rotates only the trailing A/AAAA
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
- [flush_cache](crates/doggy-dns-control/README.md#flush_cache) accepts up to
  1024 distinct names and 1024 distinct (name, type) pairs. `clear` purges
  lazy SQL and native/forward caches across views before XDP. Purge recursive
  only for `all = true` and omit it from targeted purge results.
- `refresh` bypasses ACL and RRL. Clear targeted native/forward entries, then
  resolve up to 16 pairs concurrently per call. Wait for SQL permits within
  the lookup deadline. Clients can share an admitted SQL lookup but must
  fail fast if it is still queued. Replace lazy data only on success in
  the selected view. Overwrite cacheable plain XDP replies only.
  EDNS entries expire independently. Both operations leave SQL snapshots
  and the Nacos naming cache untouched.
- `explain_query` selects the view from `client_ip`, evaluates ACL read-only and
  reports the first matching chain entry. Read-only mode touches no counters,
  caches, LRU order, database/upstream or XDP map and only details `sql` plugins
  (other kinds report `cache_inspectable = false`). `resolve = true` uses the
  admin resolution path (bypasses ACL/RRL, may write caches/XDP) and returns a
  separate `resolution`. Output is nested snake_case; see
  [control README](crates/doggy-dns-control/README.md#explain_query).
- `set_log_level` replaces or resets both log filters, affects events only, and
  is not persisted. Outputs that started disabled stay disabled, and an
  `opentelemetry*` target directive is refused.
- `reload_config(dry_run, expected_generation?)` reads only the current source,
  accepts no path/URL/TOML, and returns field-plan/cache/restart details. A dry
  run validates without constructing connections, changing kernel maps or
  persisting LKG. A stale expected generation is rejected before acting, and a
  generation change before publication reports `superseded`. Reload phases are
  time-bounded and never block the management loop indefinitely.
  `get_reload_status` and `/readyz` under `signals.reload` report source,
  loadedFrom, generation, lastResult, remote success/applied timestamps,
  inProgress, persisted, kernelPending, overrides and lastError. Generation
  starts at 1 and increments on effective baseline publication and runtime
  override changes only; unchanged, failed, rejected, superseded and dry-run
  attempts keep it. `get_config` includes the effective `overrides` list.
- Metric/span names and labels (`dns.*`, `dns.xdp.*`, `dns.rrl.*`, `dns.config.*`,
  `sql.*`, `tokio.runtime.*`) are contracts: see [observability.md](docs/observability.md).

## Build & Test Commands

```bash
cargo build
cargo test --workspace
cargo clippy --all-features --all-targets -- -D warnings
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
