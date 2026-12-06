# AGENTS.md

This file provides guidance to AI Coding when working with code in this repository.

Human-facing documentation lives in `README.md` and `docs/` (`architecture.md`,
`configuration.md`, `observability.md`, `xdp.md`, `sql-zones.md`,
`development.md`). The
commands and conventions below mirror `docs/development.md`; when rules change,
update both.

## Build & Test Commands

```bash
cargo build                                    # Build all crates
cargo test --workspace                         # Run all tests (some need network)
cargo test -p doggy-dns-nacos                 # Test a single crate
cargo test -p doggy-dns-plugin --test authority_chain_test  # Run a single test file
cargo test -p doggy-dns-basic --test config_test -- parse_full_config  # Run a single test
cargo clippy --all-features --all-targets -- -D warnings    # Lint (CI uses -D, not -W)
cargo fmt --all -- --check                     # Format check
cargo bench --no-run --workspace               # Verify benchmarks compile
cargo bench --workspace                        # Run all benchmarks (release profile: LTO, 1 codegen unit)
cargo bench -p doggy-dns-core                 # Run handler pipeline benchmarks only
cargo bench --bench nacos_bench                # Run a single benchmark file
cargo bench --bench handler_bench -- handler_pipeline_nacos_hit  # Filter by name
cargo tarpaulin --config tarpaulin.toml        # Coverage (XML + HTML reports)
cargo tarpaulin --workspace --out Stdout       # Coverage quick summary
DOGGY_NACOS_ADDR=127.0.0.1:8848 cargo test --test nacos_e2e_test -- --ignored  # Live-Nacos e2e (needs a standalone Nacos server)
cargo build --features xdp                 # Build with XDP support (requires Linux + bpf-linker)
cargo build --release --features jemalloc  # Optional jemalloc (not musl/MSVC; off by default)
cd xdp && cargo build --target bpfel-unknown-none --release  # eBPF crate only; userspace embeds build.rs's $OUT_DIR/ebpf copy
cargo test -p doggy-dns-xdp                # Test XDP userspace crate
cargo bench -p doggy-dns-xdp               # Benchmark XDP components
sudo env "PATH=$PATH" cargo test -p doggy-dns-xdp --test xdp_integration_test -- --ignored  # XDP integration tests (requires root)
```

## Architecture

### Crate Dependency Graph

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
  ├── doggy-dns-basic           (TOML config types, load & validate, wall-clock helpers — serde/toml/anyhow only)
  ├── doggy-dns-plugin          (traits, authority chain, built-in authorities — leaf crate)
  ├── doggy-dns-testutil        (dev-only: wire builder, capturing response handler, zone mocks; publish = false, depends on doggy-dns-plugin, which takes it back as a dev-dependency — no product build sees the edge)
  ├── doggy-dns-sql             (read-only SQL zone source over SQLite/PostgreSQL/MySQL; per-zone lazy handler + cache or in-memory `ZoneSnapshot`, `SqlAuthority`; wired into the binary as `kind = "sql"`, one entry per plugin however many zones it lists; deps: `doggy-dns-plugin`)
  └── doggy-dns-xdp (optional, feature = "xdp")
        ├── doggy-dns-basic
        ├── doggy-dns-plugin
        └── doggy-dns-xdp-abi

xdp/
├── doggy-dns-xdp-abi   (BPF map layouts, no_std; also used by doggy-dns-xdp)
└── doggy-dns-xdp-ebpf  (eBPF program, separate workspace, target = bpfel-unknown-none)
```

### Request Processing Pipeline

DNS query → **ACL** (when enabled) → **Middleware chain** (before_request) → **AuthorityChain** (sequential lookup) → **Middleware chain** (after_request) → DNS response.

`[acl]` is a listener-wide user-space check that runs before the opcode and EDNS
checks on every request: `deny` wins, then `allow`, then `default`; `refuse`
answers `REFUSED` with `AA=0`/`RA=0`, `drop` sends nothing. XDP cache hits are
replayed by the kernel and bypass it. `DoggyDnsHandler::with_acl`
injects it; the MCP `set_acl` tool swaps it at runtime without touching the
config file, and `validate_config` compiles the table even when `enabled = false`
so a bad CIDR fails at startup.

Only the standard `QUERY` opcode is served: `NOTIFY`, `UPDATE`, `STATUS` and
reserved opcodes are answered `NOTIMP` before any middleware or authority runs,
and the response echoes the request's opcode. Requests carrying EDNS get an OPT
record echoed (version 0, the requestor's payload size and DO bit); an
unsupported EDNS version is answered `BADVERS` before resolution. Because cache
entries carry no OPT, queries with any additional section (EDNS, TSIG) bypass
the XDP cache. Only `IN` class data is served: CHAOS, HESIOD, ANY and other
classes are answered `REFUSED` before the authority chain, and non-IN queries
bypass the XDP cache. `AXFR` and `IXFR` are answered `REFUSED` at the same point —
after the middleware chain and the class check, before the authority chain — so
no authority can answer a transfer with `NODATA` or a partial zone.
Errors that never reach a handler (the empty-chain `REFUSED`, `NOTIMP`,
`BADVERS`, `FORMERR`) set `RA=1` only when the chain contains a
`native`/`forward` resolver; an authoritative-only server answers `AA=0`/`RA=0`.
The eBPF fast path applies the same gates before it replays: QR=0, QDCOUNT=1,
ARCOUNT=0, opcode `QUERY` and class `IN`. A positive hit copies the stored reply
verbatim; a negative hit is rebuilt from the query's header and question and
does not replay the stored authority SOA (verifier constraint, documented in
`docs/xdp.md`).

**AuthorityChain** iterates `Vec<(String, Arc<dyn AuthorityHandler>)>` in order; an entry is a whole plugin (possibly several zones: a `sql` plugin owns one zone handler per configured origin, lazy or snapshot), not a zone. Each handler returns `Skip` (try next), `Continue` (provisional), or `Break` (final, stop). The first `Break` wins; if none breaks, the first `Continue` is the fallback; an all-`Skip` chain answers `REFUSED`. A successful result is a `doggy_dns_plugin::response::AuthorityResponse`, whose variant carries the AA/RA pair: `Answer` (`AA=1`, `RA=0`, answers plus additionals), `Negative` (`AA=1`, `RA=0`, a `response_code` plus the SOA fixed when the adapter was built, so the chain never looks an SOA up a second time), `Referral` (`AA=0`, `RA=0`, `NS` in the authority section and glue in the additional one), `Overlay` (`AA=0`, `RA=1`, a non-authoritative zone owner's positive answer) and `External` (`AA=0`, `RA=1`, a native/forward `AuthLookup` kept in hickory's shape). Failures stay on `LookupControlFlow`'s `Err` channel, which has no variant to read a class from, so `AuthorityHandler::is_authoritative_for(name)` decides AA/RA there (its default forwards to the plugin-level `is_authoritative()`, and a handler that owns zones with different modes overrides it). Negatives: `nacos` answers `NXDOMAIN`/`NODATA` as `Negative` with its apex SOA; `forward`'s upstream negative arrives as a `NoRecordsFound` error carrying the upstream's copy (when upstream sends one), clamped (≤ `max_ttl`); `native` and `forward` `Break` with their upstream negative by default (`native` carries no SOA, still `AA=0`/`RA=1`); `authoritative = false` hands it to the next plugin instead; an all-`Skip` chain (e.g. an overlay with no resolver behind it) still answers `REFUSED`. Authorities use `Break` for definitive answers — including authoritative NXDOMAIN/NODATA and a forwarder's upstream verdict. Only a failed external backend, or an **overlay** (below), returns `Continue(SERVFAIL)`, so `native` can fall back to `forward` while an outage still answers `SERVFAIL` when nothing else does. Returns a `ResolveResult` with `outcome` + `handler_name`; the handler maps outcomes to `NoError`, `NXDomain`, `Refused`, or `ServFail`.

**Overlay mode.** A zone-owning plugin (`nacos`, `sql`) is authoritative unless it is configured as an overlay. For `nacos` that is `[[plugins]].authoritative = false`; for `sql` the mode is **per zone**, the `zones.authoritative` column (`0` = overlay, default `1`), and the plugin-level flag is only the default for a configured zone whose metadata has not loaded. An overlay answers the names it knows and leaves the rest to the plugins after it: a positive (or a SQL referral) still `Break`s, but `NXDOMAIN`/`NODATA`/empty answers `Skip`, and a backend failure is `Continue(SERVFAIL)` rather than a verdict. Its positives are `AA=0`/`RA=1` (`AuthorityResponse::Overlay`), and it never answers from the negative cache. A Nacos overlay keeps no response cache, so every unknown name re-enters the chain; a SQL overlay caches the negative only as a fall-through marker shared by concurrent and later lookups (the marker is never served as a verdict; the source is re-read when the entry expires, the epoch moves, or a near-expiry hit spawns a background refresh), and every unknown name still goes through the rest of the chain. An overlay therefore implies a resolver (`forward`/`native`) after it — with none, an unknown name ends the chain as `REFUSED`. Resolvers accept the same flag: `native`/`forward` with `authoritative = false` hand their negatives on instead of breaking. A zone's mode travels in its metadata, so flipping the column takes effect with the next serial bump like any other zone change.

**Middleware** trait (`plugin.rs`): `before_request()` returns `Continue` or `ShortCircuit`; `after_request()` receives elapsed time plus the final outcome (response code, authority, answer count).

**SQL zones** (`kind = "sql"`, `doggy-dns-sql`) answer through a read-only SQL
database (SQLite, PostgreSQL, MySQL) and take no `ZoneAuthority` adapter:
`SqlAuthority` is its own chain entry. `database_url` picks the backend; the
schema files, read-only connection rules, TLS stance and the `query_timeout_secs`
bound are in [docs/sql-zones.md](docs/sql-zones.md).
It dispatches on the longest *configured* suffix (config order is irrelevant) to a
per-zone handler chosen by `zones.load_mode`: a `LazyZoneHandler` (its own bounded
cache plus singleflight, with `cache_size`/`max_cache_bytes`/`max_inflight_lookups`
treated as plugin totals and `LazyZoneConfig::split` across the zones it serves
lazily at startup; a snapshot zone takes no share, and a zone not loaded then
counts as lazy) or a `SnapshotZoneHandler` holding a whole `ZoneSnapshot` in
memory. A configured zone whose metadata is not loaded answers `SERVFAIL` rather
than `NXDOMAIN` (as a `Continue`, not a `Break`, when the plugin-level default is
overlay). Each zone's authority mode is its own `zones.authoritative` column, read
with the metadata, so one plugin can hold an authoritative zone beside an overlay
one; the plugin-level `authoritative` only covers a configured zone whose metadata
is not loaded. While the source is healthy, a cache miss reads `SqlZoneSource`
under `query_timeout_secs`, one read transaction per lookup; a
read carrying a serial **newer** than the cached metadata is accepted (the writer
committed before the poll, and the next poll retires what it cached),
while a rollback or an exact 2^31 difference is retried once and then answers
`SERVFAIL`. A lazy zone's startup reads **metadata only** (the `zones` row's SOA
plus the `is_cut` names); a snapshot zone reads the whole zone in one transaction
and answers only from memory, with the database touched at build/refresh time. A
configured zone with no `zones` row aborts startup, an unreadable database does
not — the zones stay configured but unloaded and `spawn_refresh` installs them
once the database answers. That task runs a change probe — `PRAGMA data_version`
on SQLite, a manifest `SELECT` of the configured `zones` rows on
PostgreSQL/MySQL, where a data change without a serial bump is therefore
invisible — on one dedicated connection (a new connection has no baseline, so
its first round refreshes unconditionally) and re-reads every zone's metadata in
a single transaction when the probe moves; a failed or timed-out round does not
consume the signal and is retried on the next poll. A serial that moved up (RFC 1982)
advances the zone's epoch and retires the previous generation instead of
clearing it; that retired generation is read only when the current one misses
and the source cannot answer, and a second bump drops the older one. Retired
negatives are never served — only positives and referrals fall back, because an
update may have added the name or type. The metadata carries the zone's mode
too, so a serial bump that flips `zones.authoritative` changes the
classification on the next lookup. A snapshot zone rebuilds on a forward serial
move; a failed rebuild keeps the previous snapshot, a signed zone drops the
handler (`SERVFAIL`) while another unrepresentable row keeps the previous
snapshot, and a `load_mode` flip on a serial move replaces the handler with the
other variant — snapshot→lazy immediately, lazy→snapshot once its build
succeeds (a failed flip leaves the lazy handler on the new serial). A failed
build backs off by serial (30 s doubling to 300 s), so
one zone that cannot build does not starve the zones behind it. A zone-local
build failure does not stop the other builds; a build that times out or loses
its connection ends the round (the remaining builds retry on the next poll over
a fresh connection), and a begin/commit failure marks the source down. The poll
runs a round at that deadline even when no change signal moved, and a
zone-local metadata error does not drop the other zones' builds. Snapshot size
has no configurable cap; builds report records and bytes via `sql.snapshot.*`
and `/readyz`. Statistics are mode-typed: lazy reports cache/source, snapshot
reports footprint/build, and `/readyz` nests exactly one of `lazy`/`snapshot`. A
rollback, or a difference of exactly 2^31, keeps the old metadata with a
`warn`. Deleting a zone's `zones` row decommissions it: the handler is removed
and the zone answers `SERVFAIL` instead of serving a decommissioned zone
(remove the child rows with the row on SQLite, where foreign keys are off). The source bounds
one lookup at 128 RRsets per name, 1024 records per RRset, 4096 records for an
`ANY` and 32 additional targets (glue beyond the cap is dropped), rejects
non-canonical (mixed-case or dot-less) names in the schema (a `CHECK` on every
backend), and re-checks for DNSSEC rows on DNSSEC/`ANY` lookups so a signature
committed after load fails closed. The refresh task also marks a plugin-level source-health flag down on a
failed poll, startup metadata read, metadata round timeout or commit (a single
zone's schema/data error is not an outage); while it is down, current
and retired entries keep serving without the `max_stale_secs` bound, and a
current miss does not wait on the source (a name with no cached generation
still answers `SERVFAIL`).
`flush_cache` is the only explicit purge and clears both generations; a snapshot
zone ignores it. The XDP cache is not invalidated by a commit, so do not enable
the fast path for SQL zones.

### Authority Plugin Types

| Kind | Struct | Crate | What it does |
|------|--------|-------|-------------|
| `nacos` | `NacosAuthority` | doggy-dns-nacos | Resolves `<svc>.<group>.<ns>.<zone>` from the Nacos client's naming cache; apex SOA/NS come from config |
| `native` | `NativeAuthority` | doggy-dns-plugin | Forwards to OS system resolver (/etc/resolv.conf) |
| `forward` | `ForwardAuthority` | doggy-dns-plugin | Forwards to explicit upstream servers (e.g., 8.8.8.8) |
| `sql` | `SqlAuthority` | doggy-dns-sql | Serves authoritative zones from a read-only SQL database (SQLite/PostgreSQL/MySQL); SOA/NS are rows, and one entry owns every listed zone |

The first three implement hickory's `ZoneHandler` and reach the chain through the `ZoneAuthority` adapter: `NacosAuthority::into_authority()` wraps a zone owner with its apex SOA (the SOA every `Negative` carries), `ZoneAuthority::external()`/`external_with_authoritative()` wrap the two resolvers as `AA=0`/`RA=1` authorities (the second carries the plugin's `authoritative` bit, which still sets no AA and hands a negative on when `false`) and `ZoneAuthority::overlay()` wraps a non-authoritative zone owner (`authoritative = false`: no SOA; positives and referrals break, negatives skip, a failure is provisional). `SqlAuthority` implements `AuthorityHandler` directly (the adapter is per zone, and it serves several), and carries each zone's SOA row in its metadata, so its `Negative` is just as fixed; each zone handler (lazy or snapshot) reads its mode from the zone metadata (`zones.authoritative`) and applies the same overlay rules, while `SqlAuthority`'s own `is_authoritative()` is the plugin-level default: it decides an unloaded zone's `SERVFAIL`, and `is_authoritative_for(name)` reports the owning zone's mode for the AA bit of an error outcome (the `Err` channel carries no class), so both answers and error classes follow the DB column whenever the zone is loaded. Plugins are evaluated in `[[plugins]]` config order; the first `Break` wins, while a `Continue` is kept only as a fallback.

### Nacos Integration Flow

`NacosServiceWatcher` answers from the Nacos client's naming cache and keeps no
instance data of its own. `NacosAuthority.lookup()` splits the name itself —
zone membership, then the service name, with the group and namespace labels
checked against its own config — and calls
`ServiceCatalog::instances(service)` on every in-zone query; the watcher checks
`ServiceFilter`, then splits on its ledger of subscribed names (a
`DashSet<String>` — the SDK offers no way to ask, and keeps every listener it is
handed). `entry_of(ledgered, ever_confirmed, window_open)` then picks the source:

- a ledger name reads `get_all_instances(..., subscribe = true)`, which the SDK
  answers from its naming cache when it holds a usable snapshot, so the answer is
  the client's current view: a last-instance removal push empties that cache and
  the next query answers `NXDOMAIN`. A cache miss triggers an inline fetch; if it
  fails without a usable snapshot, the SDK preserves the error and DNS answers
  `SERVFAIL`. `hosts: None` is not a usable snapshot; a valid empty one is
  `Some(Arc::new(vec![]))`.
- an unledgered name in a process the registry has never answered (start-up) gets
  that same cache read first — the disk-loaded cache is what answers names during
  a start-up outage. Since nacos-sdk's fail-fast naming subscribe change, the
  initial subscribe fails fast while the connection is not ready and falls back
  to the disk-loaded cache, so the first query can answer from that entry without
  waiting for readiness. The 50 ms bound still cuts off a request on a connection
  that is ready but does not answer; the SDK's redo task restores the
  subscription after reconnect.
- an unledgered name in a process the registry *has* answered is first confirmed
  with `get_all_instances(..., subscribe = false)`, which always reports a failed
  request; a failed confirmation tries the client's cache before answering
  `SERVFAIL`.
- an unledgered name inside an open backoff window gets the cache read and nothing
  else; an empty read is `SERVFAIL`, refused without waiting on the registry.

An empty list is never served from the cache — there it is a miss, not NODATA — so a
name answers either with instances or with the server's own verdict. The ledger
entry appears only after `subscribe` returns, so concurrent first queries can each take
the unledgered path until it lands.

The SDK's naming cache holds one shared snapshot per service and hands it out as an
`Arc<Vec<ServiceInstance>>`, so a cache hit costs a pointer bump rather than a deep
copy of every instance (`ip` string, metadata map and all) per query. The plugin
reads that snapshot through the `Arc` and derives its own `CachedInstance` records
from it — that derivation is the only copy left on the path, and it is the parsed
form the records are built from anyway.

The SDK gives `subscribe` nothing to report back — it registers the
listener and its own retry task, swallows the request error and returns `Ok` — so
the arm that forgets a failed subscribe is defensive, not a live path. A confirmation
or ledgered cache-miss fetch that fails, or one that takes longer than the
watcher's three-second bound (`NACOS_LOOKUP_TIMEOUT`), answers `SERVFAIL` instead
of `NXDOMAIN`, so a Nacos outage is not negative-cached downstream. The cache read
taken *instead of* a call carries its own 50-millisecond bound
(`NACOS_CACHE_READ_TIMEOUT`); the ledgered path keeps the three seconds, because
there the SDK turns a cache miss into a fetch of its own. `FailureBackoff` counts
only failures of calls that reached Nacos:
`NACOS_FAILURE_THRESHOLD` in a row open a `NACOS_FAILURE_BACKOFF` window, which
stays open only while the streak still reaches the threshold — a server-confirmed
answer restarts it even when a concurrent failure had just stamped the window — and
which a clock stepping behind the window's start lifts rather than extends. Inside
it an unledgered name is served from the client's cache or refused with `SERVFAIL`,
never after a wait on the registry, while ledgered names keep reading that cache. A
server-confirmed answer calls `record_success` — closing the window, restarting the
streak, and setting once for the process the `ever_confirmed` flag that turns the
start-up rule into confirm-first; a successful client-cache read calls neither,
because it proves nothing about the server. A failed short cache-first read is
likewise not counted, so repeated queries cannot keep re-stamping an open window.
All four are constants, not config. The separate `subscribe()` registration call is
awaited without a timeout; the bounds above cover instance lookups, not that call.
Known limit: the naming cache is written only by a push or the periodic refresh, so a
ledgered name whose entry has not been written yet re-fetches inline on the
`subscribe = true` path even inside the window. Against a not-ready registry the
initial subscribe now fails fast and the original error reaches DNS, which answers
`SERVFAIL` and counts it. Against a ready registry that hangs it waits out the
three-second bound, answers `SERVFAIL` and counts; a server response error is
preserved the same way.

`ServiceFilter` gates names before any Nacos call (`service_pattern`, a regex
wrapped in whole-name anchors when configured; when omitted, a byte-wise
built-in rule equivalent to `[A-Za-z0-9_-]+` = bare application names). A name
the filter rejects is never cached or subscribed, so it resolves to
authoritative `NXDOMAIN` like any unknown service.

The subscription carries a no-op listener: instance data stays in the client's
cache (written before the SDK notifies anyone), so the listener exists only to
keep the key in the SDK's subscriber registry and silence its "not subscribed"
warning; the control plane reports the subscribed-name count, no push timestamp.
The client is built with `naming_load_cache_at_start(true)` (what a restart reads
back is the previous run's data, and until the registry has answered this process it
is also what a first query for a name reads; both a refused connection and an address
that accepts TCP but never answers leave startup unblocked, because `emergency_start`
makes the SDK connect in the background) and
`naming_push_empty_protection(false)` (a last-instance disappearance must reach
the cache). `NXDOMAIN` covers both an unknown name and a known service with no
usable instance, because `get_all_instances` returns an empty list for both.

DNS name format: `<service>.<group>.<namespace>.<zone_suffix>.` (zone membership by
`Name::zone_of`, service name by `mapping::service_name_from_name`, split from the
right so service names may contain dots and the two labels below it must equal the
configured group and namespace). That function returns a `Cow<str>` and the catalog
is keyed by the service name alone: a single-label name — the shape the default
filter selects — borrows straight out of the `LowerName` instead of
building a key, and one plugin serves one group/namespace pair, so nothing needs to
distinguish them at the key. `CachedInstance.ip` is an `IpAddr`, parsed
when a query reads the list; the authority never lowercases or re-parses per query because
the handler receives a `LowerName`. Only `A`/`AAAA` record types are served, filtered
by query type. The authority owns its whole zone: unknown services return
authoritative `NXDOMAIN` and missing families/types return `NODATA` instead of falling
through to later plugins. With `authoritative = false` it is an overlay instead:
those negatives `Skip` so a later resolver answers them.

### Answer Rotation

`handler::AnswerRotation` (built from `[server] rotate_answers`, default `true`)
cycles the trailing address records of a response — the last record and every
`A`/`AAAA` record before it, both families in one tail — one step per rotated
response on one process-wide cursor, not one per name, so no table grows with
the names seen. Everything ahead of that tail keeps its position: a `CNAME` at
the head of a chain is answer structure and stays first, and no other record
type is reordered, because only address records form the interchangeable
instance list rotation exists for; address order within and between the A/AAAA
RRsets carries no meaning (RFC 4034 §6.3). The scan compares record types only,
not owner names: a compliant answer holds one address RRset at the question's
final name, so an adjacent same-type run of another owner only appears in
non-compliant upstream data. An answer whose last record is not an address — a
trailing `RRSIG` in a signed response, for example — does not rotate at all.
A tail shorter than two records does not rotate and does not advance the cursor.
The cursor is shared by every name and query type. Rotation is applied at the
top of `DoggyDnsHandler`'s `emit`, on the borrowed answer slice, before the
response and the XDP cache payload are built, so all three authorities share one
behaviour and negative answers are untouched. Rotation returns the tail's start
and an offset into it, and the emit path replays that as three borrowed slices,
so it moves and clones nothing — an `AuthLookup::Resolved` answer
(native/forward) is read in place. One copy still sits upstream of it: the
adapter materializes each non-empty authoritative section into its
`Arc<[Record]>` (`AuthorityResponse::Answer`), so an authoritative positive
answer pays one allocation and a record copy per non-empty section before
rotation sees it (spec §5.2 mandates the `Arc<[Record]>`).
`doggy-dns-nacos`'s `alloc_guard_test` budgets one `authority.lookup` call,
which runs upstream of rotation and so cannot move; it pins both shapes of that
call — the plugin's own `ZoneHandler::lookup` and the `into_authority()`
adapter's `AuthorityHandler::lookup` (two allocations higher on a hit — the
materialization plus the outer boxed future — and one higher on a miss — the
boxed future).
Every non-rotation handler test builds its handler with
`AnswerRotation::new(false)`, so order-sensitive assertions — including the
`wire_golden_test` bytes — stay pinned to the authority's own order; if a
rotation change moves those bytes, it changed the response, not the expectation.
The rotation itself is proven by tests that share one handler across several
queries and assert the whole answer sequence: on (the adapter's materialization
path, the record-set clone path, and the borrowed `AuthLookup::Resolved` path),
off, reaching the XDP cache payload rather than only the sent response
(including a tail that starts after a `CNAME`), a `CNAME` staying first while
only its target addresses rotate, a mixed `A`/`AAAA` tail rotating as one, a
non-address tail that neither rotates nor advances the cursor, and `MX` order
left alone. With XDP enabled a cache hit replays the order captured when the
entry was written until its TTL expires (rotation then only spreads misses).

### Server (`core/server.rs`)

`build_server()` binds UDP + TCP on the configured port. Optionally registers TLS (DoT, port 853) and HTTPS (DoH, port 443, path `/dns-query`) when `[server.tls]`/`[server.https]` are enabled. Uses `rustls` for TLS.

Two Tokio runtimes are built in `main()`. The management runtime is
single-threaded on the main thread and runs the control plane, XDP polling,
pprof, signal handling and shutdown orchestration. The DNS runtime is a
`worker_threads` runtime whose workers are named `doggy-dns-worker-{id}`; it
binds every DNS socket and serves it. `cpu_affinity` applies to those DNS
workers only.

## Enforced Coding Rules

### Disallowed APIs (`.clippy.toml`, enforced by `-D warnings` in CI)

- **No `.unwrap()`** — use `.expect("reason")` or `?` with `anyhow`. Exception: test files use `#![allow(clippy::disallowed_methods)]` at crate root.
- **No `std::time::Instant`** — use `tokio::time::Instant`
- **No `std::thread::sleep`** — use `tokio::time::sleep`
- **No `std::env::set_var`/`remove_var`** — data race risk in multi-threaded context

### Formatting

- `rustfmt.toml`: edition 2024, max_width 100
- Rust edition 2024, stable toolchain

### Immutability Pattern

An instance list is replaced wholesale, never mutated in place (the Nacos client's naming cache does this on each push; we keep no copy). Config structs are `Clone`. Use `Arc<DashMap>` / `Arc<DashSet>` for concurrent access.

## Configuration

TOML config at `config/doggy-dns.toml`. Key structs in `crates/doggy-dns-basic` (`doggy_dns_basic`): `DoggyDnsConfig`, `ServerConfig`, `PluginConfig` (flat — fields per kind, plus `authoritative` defaulting to `true` on every kind), `PluginKind` enum (`Nacos`, `Native`, `Forward`, `Sql`), and `AclConfig` (`[acl]`: `enabled`, `default`, `allow`, `deny`, `action`; default `enabled = false`). `doggy-dns-core` re-exports the module as `config`.

`validate_config()` checks: worker_threads > 0, TLS/HTTPS cert files exist when enabled, remote_config fields non-empty when enabled, every `[acl]` `allow`/`deny` entry compiles as a CIDR (compiled even when `enabled = false`, so a bad literal aborts startup), plugin rules (at least one enabled plugin when `[[plugins]]` exists; Nacos connection fields, valid unique zone, optional `nameservers` valid/unique and only on zone-owning plugins, `service_pattern` non-blank when given; `min_ttl <= max_ttl`; forward upstream is IP or IP:port; SQL `database_url` present, non-empty unique `zones` with valid names, no Nacos-only field and the SQL limits above zero when given — the scheme, the PostgreSQL/MySQL database path and the TLS stance are checked here and sqlx opens the database when the plugin is built), observability ranges/URLs (observability enabled, signal ranges, profile duration/frequency, log level, endpoint format), and control-plane rules when `[control]` is enabled (valid `listen_addr`; `endpoints` non-empty, unique, within `mcp|healthz|readyz`). Every config string may use `${ENV_VAR}`; expansion happens in `load_config()` before deserialisation and a missing variable is fatal (the raw, unexpanded file content is what the MCP `get_config` tool sees).

## Test Conventions

- Integration tests in `tests/` and `crates/*/tests/` (not inline `#[cfg(test)]` modules)
- Forward/native tests make real network calls
- Nacos tests use a fake catalog or a DashMap as the catalog (no Nacos server needed)
- SQL tests build a temp SQLite file from `crates/doggy-dns-sql/schema.sql` per test (the backend suites use `schema.postgres.sql`/`schema.mysql.sql`); the multi-zone scale test is `#[ignore]`d and reads a generated fixture instead of a committed one:
  ```bash
  python3 scripts/generate_sql_zone_fixture.py          # target/sql-fixture/ (gitignored)
  python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50   # manifest check
  DOGGY_SQL_FIXTURE=$PWD/target/sql-fixture/zones.db \
      cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
  ```
  the path has to be absolute: a test binary runs with its own package directory
  as the working directory, so `target/...` would resolve inside the crate
- The PostgreSQL/MySQL cases live in
  `crates/doggy-dns-sql/tests/sql_multi_backend_test.rs` and
  `crates/doggy-dns-sql/tests/sql_backend_lifecycle_test.rs`: every case is
  `#[ignore]`d and skips when its `DOGGY_TEST_PG_URL`/`DOGGY_TEST_MYSQL_URL` is
  unset locally (under CI an unset URL fails instead), so `cargo test
  --workspace` needs no database server. The two files share the cases in
  `tests/common/suite.rs`: 6 contract cases in the first file and 4 lifecycle
  cases in the second, so 10 per backend and 20 in total.
  `.github/workflows/sql-backends-ci.yml` starts PostgreSQL 15 and MySQL 8.4
  service containers; locally,
  `podman compose -f scripts/sql-backends-compose.yml up -d` provides the same
  two, or the two images run directly when no compose provider is installed
  (see `docs/development.md`)
- The SQL e2e load test starts the release binary against that fixture and
  drives dnsperf for a fixed duration:
  `python3 scripts/sql_e2e_load.py --duration 30 --workers 4` (manual; its own
  unit tests run in CI via `scripts/test_sql_e2e_load.py`). `--load-mode
  lazy|snapshot|mixed` rewrites `zones.load_mode` in a fixture copy (mixed
  shuffles each group with `--seed`, then alternates); `--bump-serial` moves
  every serial after the warm-up and the run waits for `/readyz` to catch up.
  It samples existing names plus the fixture's NXDOMAIN candidates from
  authoritative zones and fails on an unexpected RCODE, an rcode table that
  does not account for every completed query, a missed NXDOMAIN share, lost
  queries, an unloaded configured zone, a per-zone mode/serial/authoritative
  mismatch, a mode without 20–80% of the lookups in a mixed run, or
  server-reported lookup/build/refresh failures, in-flight rejections or a
  source-down flag (read at the end of the run, so a warm-up failure counts).
  `--xdp` enables the fast path on `lo` (root + `--features xdp`
  build) and requires `/readyz` to report `xdp.attached`.
- Benchmarks in `crates/*/benches/` using criterion 0.8, parameterized over worker_threads 1..4
- Benchmark output starts with "running 0 tests" (from default harness) — this is normal, criterion results follow
