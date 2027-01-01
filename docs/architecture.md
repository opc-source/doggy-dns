# Architecture

Part of [README](../README.md).

## Crate dependency graph

Arrows show direct workspace dependencies. Names below the binary omit
the `doggy-dns-` prefix. The runtime crate also uses `xdp` on Linux with feature
`xdp`.

```text
doggy-dns → runtime
runtime → basic, plugin, nacos, sql, observability, control, core
core, nacos, sql, observability → basic, plugin
plugin → xdp-abi
control → basic
xdp → basic, plugin, xdp-abi
testutil (dev only) → plugin
```

`basic` owns configuration and the dependency-free compiled policy matchers, while `plugin` owns the chain and built-in resolvers.
`runtime` holds the management loop, reload coordinator and control adapters, so
the binary crate keeps only allocator wiring and the entry point.
`testutil` supplies wire builders, capturing handlers and mock zones.
The separate `xdp/` workspace builds `doggy-dns-xdp-ebpf` for
`bpfel-unknown-none` and shares the `no_std` map layouts in `doggy-dns-xdp-abi`
with userspace.

## Configuration publication

The management task serializes [local reloads](configuration.md#local-reload)
and [Nacos configuration delivery](configuration.md#nacos-runtime-configuration).
The Nacos adapter builds one SDK `ConfigService` in its async constructor
and shares it across startup reads and the long-lived gRPC subscription.
The startup `get_config` precedes `add_listener` and may return a disk snapshot. The SDK persists received
documents before application validation. Failed reads and invalid documents
trigger a separate, validated LKG lookup during startup. The coordinator reads
again after registration to cover changes since startup. Callbacks coalesce
into a wakeup so delayed payloads cannot roll back an update. Before expensive
preparation and again before commit, the coordinator compares the candidate
with the current SDK snapshot and discards it if it has changed. Updates still
in transit trigger another pass.

A separate single writer coalesces accepted documents, syncs the temporary
file, replaces the source-specific LKG atomically and syncs its directory.
The Nacos Naming SDK cache has no role in this recovery path.

The coordinator also serves `reload_config`, `get_reload_status` and the
`/readyz` `reload` signal. Requests cross into the single management loop
through a bounded channel, so MCP triggers, SIGHUP, Nacos notifications and
shutdown serialize on the same coordinator. A shared generation counter covers
both baseline publications and runtime overrides.

The coordinator owns the current validated configuration.
It prepares the chain against an index of named resources and publishes the
handler and MCP adapters through one `ArcSwap`. Each DNS message pins a handler
before dispatch. A cache flush or query explanation holds its selected
adapters until completion. Existing calls release old resources naturally.
SQL interval changes wake the existing poller after publication. A reload
does not replace the listener, the shared ACL/RRL handles, the view catalog
handle or the XDP manager; baselines, overrides and catalog contents update in
place.

## Request flow

1. **Dispatch.** Select the [view](#views) once from the source address.
   Check the [ACL](configuration.md#acl), EDNS version and opcode, in order.
   With [XDP](xdp.md#how-it-works), eligible UDP requests can finish in the
   kernel before userspace dispatch.
2. **Admission.** Run `before_request` in order, parse the question and
   admit only `IN` queries other than `AXFR` and `IXFR`. See the
   [early responses and flags](contracts/admission.md#admission-and-response-flags).
3. **Resolution.** Visit `AuthorityHandler` entries in configuration order.
   `Skip` advances to the next entry. The first `Break` wins, otherwise the
   first `Continue` supplies the fallback. All skips yield `REFUSED`.
4. **Response.** The handler derives AA/RA and wire sections from
   [`AuthorityResponse`](contracts/chain-response.md#chain-and-response-model). On the
   error path, `is_authoritative_for(name)` determines the class.
5. **Delivery.** [RRL](configuration.md#response-rate-limiting-rrl) classifies
   client UDP replies before emission. [Answer rotation](configuration.md#answer-rotation)
   uses borrowed slices of the trailing address records. The wire response
   and XDP payload use the same order. A failed UDP send preserves the RRL
   verdict, reports `SERVFAIL` locally and skips both retry and cache insertion.
6. **Completion.** `after_request` receives elapsed time and the final outcome.

## Views

`main` compiles one `ViewCatalog` and shares it with dispatch, SQL and XDP.
The selected ID travels with the lookup and cache key. Other plugins ignore it.
See [selection and merged reads](views.md#selection).

## Plugin axes

| Layer | Trait | Purpose | Implementations |
|-------|-------|---------|-----------------|
| Middleware | `Middleware` | Cross-cutting concerns | `LoggingMiddleware`, OTel metrics in `doggy-dns-observability`, `XdpCacheMiddleware` in `doggy-dns-xdp` (feature `xdp`) |
| Authority | `AuthorityHandler` | DNS data sources, one entry per plugin | `ZoneAuthority` over `NativeAuthority`/`ForwardAuthority`/`RecursiveAuthority`, `ZoneAuthority::in_zones` over any of them, `NacosAuthority`, `SqlAuthority` (its own entry, several zones) |

`ZoneAuthority::in_zones` checks label suffixes before invoking a resolver.
`ZoneAuthority` adapts Hickory's `ZoneHandler` to the plugin chain and applies
the [resolver policy](resolvers.md#shared-semantics).

Nacos and SQL implement `AuthorityHandler` directly because one entry can
serve several zones. Nacos builds each apex SOA once and shares a plugin-wide
ownership policy. SQL reads ownership per zone. See the
[owner and overlay comparison](configuration.md#non-authoritative-overlay-zones).

## SQL zones

`SqlAuthority` routes to the longest served suffix. Both modes use the same
answer algorithm over different stores. The [SQL guide](sql-zones.md) covers
database setup, writer rules and recovery.

```text
SqlAuthority::lookup(name, type, view)
├─ unloaded zone → SERVFAIL (provisional for an overlay)
├─ snapshot → read the installed ZoneSnapshot
└─ lazy → capture routing metadata and epoch
   ├─ delegation → referral cached per cut, except parent-side DS
   ├─ fresh entry → answer, optionally refresh in the background
   ├─ expired entry, source healthy → refresh
   │  └─ failure → stale only within max_stale_secs
   ├─ miss, source healthy → coalesce lookups and read one transaction
   └─ source down → current entry, retired positive/referral, or SERVFAIL
```

### Lazy cache consistency

The handler captures the delegation, serial, authority mode and epoch under
one read lock. A full purge or metadata change isolates pending lookups from
new ones. If SQL returns a newer serial than routing saw, the lookup rechecks
the delegation path even if a poll has since caught up. An authority mode
change blocks the read until metadata catches up.

Only a known cut shares a referral across its subtree. A newly discovered
referral replaces the original question's cache entry in that view. Clearing
the cut removes these entries too. Before publishing new routes, retirement
moves referrals to their NS owner per view, preserves expiry and resolves
duplicates by SOA serial.

The LRU and per-name index share one lock, released before SQL I/O. Within
an epoch and view, the index retains a name's serial until both its last
entry and its last pending read are gone. Eviction therefore cannot let a
slow read overwrite newer data.

- A newer serial invalidates all older types at that name. At equal serials,
  positive answers and NODATA occupy one slot per type. NXDOMAIN occupies
  the whole name. A conflicting refresh must match the observed revision;
  concurrent cold misses that both return NXDOMAIN at that serial may replace
  each other's shared NXDOMAIN slot.
- A read checks the name's serial at admission and zone metadata at completion.
  A sibling that overtakes it can prevent publication even when the original
  caller can still use the result.
- Followers recheck the epoch and serial on wakeup. They can use a fresh
  entry or retry once within the original deadline. A failed retry returns
  SERVFAIL. Only a cold miss can fall back to retired data, after rechecking
  the current generation. See [outage behavior](sql-zones.md#availability-during-a-source-outage).

Clients fail fast while an admin refresh waits for a permit. Once admitted,
the lookup can serve both, even when its result exceeds the byte budget.
Oversized results bypass the LRU without evicting other names.

### Answer construction

1. A delegation returns NS and in-zone glue. If a lazy NS lookup at a cut
   produces a non-referral, the leader and followers return SERVFAIL before
   any cache write. At the cut, the parent answers
   `DS` with NODATA from metadata. See [DNSSEC restrictions](sql-zones.md#the-writers-contract).
2. Synthesize apex SOA from `zones`. Ignore stored SOA RRsets with a warning.
3. Apply the [ANY policy](configuration.md#sql-zones). A full apex answer
   starts with the synthesized SOA.
4. Prefer an exact RRset and include in-bailiwick addresses for MX, SRV and
   NS targets. Exact matches can still answer if a writer omitted the
   `names` row that ANY, CNAME targets and name-existence checks depend on.
5. Follow up to eight in-zone CNAME links, including links to the apex SOA.
   A loop or ninth link yields `SERVFAIL`. Stop at an external target or a
   direct CNAME question. For a missing target or type, return the links
   and SOA with NXDOMAIN or NODATA respectively. Lazy negative chains are
   keyed by query type and expire at the shortest link or negative TTL.
6. An existing name without the type yields NODATA. Otherwise try wildcard
   address or CNAME synthesis at the closest encloser, then NXDOMAIN.

### Metadata and refresh

The poller gives each dedicated connection attempt and each change probe
its own 30 s deadline. Its first round reads the zone set
and metadata in one transaction. Later rounds follow the database
[change signal](sql-zones.md#the-writers-contract). Only a completed round
advances the baseline. A lost connection forces a fresh baseline on reconnect.

Each queued [snapshot build](sql-zones.md#snapshot-zones) runs in a separate
transaction. Per-zone backoff allows other builds to proceed. A retry deadline
can trigger a round even without a new database change.

A serial advance retires the current lazy generation across all views.
The next advance discards that retired generation.
[Kernel entries](sql-zones.md#xdp-and-sql-zones) have a separate lifetime.

## Nacos integration

Each plugin binds one group and namespace. The service key joins every label
above the longest configured zone. [`service_pattern`](configuration.md#nacos-subscription)
filters the key before the SDK sees it.

| State | First read | Fallback |
|---|---|---|
| Subscribed | SDK naming cache | SDK may fetch on a miss |
| New name, registry has never answered | Disk-loaded naming cache | Confirm with the registry |
| New name, registry previously answered | Registry with `subscribe = false` | Cache if the call fails |
| Unsubscribed name during backoff | Refused without cache or registry access | `SERVFAIL` |

For a new name, a cache miss alone cannot confirm an unknown service.
After an answer (or an armed cache probe), a background task registers the
listener. An in-flight
set prevents duplicate registration. The ledger records successful subscriptions
only. Pushes replace whole instance lists in the SDK cache. Usable instances are
parsed from the SDK `Arc` snapshot and memoized per name only while that exact
allocation is returned; the memo is not consulted for unledgered names, and
the idle sweep or a failed/cancelled subscribe drops it. Each parsed instance
keeps its address, scaled weight and `dns.weighted` metadata flag. Healthy
enabled instances are preferred; an all-unhealthy or all-disabled snapshot
falls back to every parseable instance. Any usable instance flagged
`dns.weighted = "true"` makes A/AAAA answers weighted; see the
[Nacos contract](contracts/nacos.md). Read-only query explanation probes that
memo and ledger state without mutation, so it never arms a subscription or
contacts Nacos.

The following deadlines and backoff settings are fixed in code.
SDK client construction has a ten-second timeout. Registry calls and
subscribed reads have a three-second deadline. Cache-only reads have 50 ms.
Three consecutive failures open a 30-second backoff window.
A registry answer resets the streak. A recently subscribed name can still
trigger a fetch during backoff until the first push or periodic SDK refresh.

## Server protocols

| Protocol | Default Port | Description |
|----------|-------------|-------------|
| UDP | config `port` | Standard DNS |
| TCP | config `port` | Standard DNS over TCP |
| TLS (DoT) | 853 | DNS over TLS, requires `[server.tls]` |
| HTTPS (DoH) | 443 | DNS over HTTPS at `/dns-query`, requires `[server.https]` |

The management and DNS runtimes start in `doggy-dns-runtime::run`, called from
the thunk `main`. Recursive plugins can add a
[dedicated pool](resolvers.md#concurrency-and-execution).

```text
main thread ── block_on: current_thread runtime (management)
                 ├─ control plane (axum/rmcp, /healthz /readyz /mcp)
                 ├─ XDP stats poller / kernel-log drain
                 ├─ pprof (spawn_blocking collection, process-wide sampling)
                 └─ signals + shutdown orchestration

worker threads ── multi_thread runtime (DNS)
                 ├─ doggy-dns-worker-{id} → cpu_affinity[id] when configured
                 └─ hickory UDP / TCP / DoT / DoH
```

## Logging events

Structured logging via `tracing`. Key log events:

| Event | Level | Fields |
|-------|-------|--------|
| Query resolved | `INFO` | `query`, `qtype`, `authority`, `answers`, `duration_ms`, `response_code` |
| Query received (logging middleware) | `INFO` | `request_id`, `src`, `query_name`, `query_type`, `protocol` |
| Query completed (logging middleware) | `INFO` | `request_id`, `query_name`, `duration_ms`, `response_code`, `authority`, `answers` |
| No authority handled query | `INFO` | `query`, `qtype`, `response_code=Refused` |
| Authority returned negative response | `DEBUG` | `query`, `qtype`, `authority`, `response_code=NXDomain/NoError` |
| Authority returned error | `WARN` | `query`, `qtype`, `authority`, `error`, `response_code=ServFail` |
| Middleware short-circuit | `WARN` | `duration_ms`, `response_code=Refused` |
| Request refused before resolution | `DEBUG` | `request_id`, `reason`, `op_code`, `edns_version`, `client`, `protocol` |
| Request refused after middleware | `DEBUG` | `request_id`, `reason`, `query`, `qtype`, `qclass`, `client`, `protocol` |
| Failed to parse request info | `DEBUG` | `request_id`, `error` |
| Configuration loaded | `INFO` | `listen_addr`, `port`, `worker_threads`, `plugin_count`, ... |

Control log level at startup via `RUST_LOG` or `observability.logs.level`, or at
runtime through the control plane's `set_log_level` MCP tool. OTLP export of the
same events is covered in [observability.md](observability.md).
