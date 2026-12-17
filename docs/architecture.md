# Architecture

Part of [README](../README.md).

## Crate dependency graph

Arrows show direct workspace dependencies. Names below the binary omit
the `doggy-dns-` prefix. The binary also uses `xdp` on Linux with feature `xdp`.

```text
doggy-dns → core, plugin, nacos, sql, observability, control
core, nacos, sql, observability → basic, plugin
control → basic
xdp → basic, plugin, xdp-abi
testutil (dev only) → plugin
```

`basic` owns configuration and `plugin` owns the chain and built-in resolvers.
`testutil` supplies wire builders, capturing handlers and mock zones.
The separate `xdp/` workspace builds `doggy-dns-xdp-ebpf` for
`bpfel-unknown-none` and shares the `no_std` map layouts in `doggy-dns-xdp-abi`
with userspace.

## Request flow

1. **Dispatch.** Select the [view](#views) once from the source address.
   Check the [ACL](configuration.md#acl), EDNS version and opcode, in order.
   With [XDP](xdp.md#how-it-works), eligible UDP requests can finish in the
   kernel before userspace dispatch.
2. **Admission.** Run `before_request` in order, parse the question and
   admit only `IN` queries other than `AXFR` and `IXFR`. See the
   [early responses and flags](../AGENTS.md#admission-and-response-flags).
3. **Resolution.** Visit `AuthorityHandler` entries in configuration order.
   `Skip` advances to the next entry. The first `Break` wins, otherwise the
   first `Continue` supplies the fallback. All skips yield `REFUSED`.
4. **Response.** The handler derives AA/RA and wire sections from
   [`AuthorityResponse`](../AGENTS.md#chain-and-response-model). On the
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
| Middleware | `Middleware` | Cross-cutting concerns | `LoggingMiddleware`, OTel metrics in `doggy-dns-observability` |
| Authority | `AuthorityHandler` | DNS data sources, one entry per plugin | `ZoneAuthority` over `NativeAuthority`/`ForwardAuthority`/`RecursiveAuthority`, `ZoneScopedAuthority` over any of them, `NacosAuthority`, `SqlAuthority` (its own entry, several zones) |

`ZoneScopedAuthority` checks label suffixes before invoking a resolver.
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

The lazy handler captures the serial, authority mode and cache epoch under
the same read lock as the delegation decision. A newer serial in the source
transaction triggers a fresh check of the merged delegation path, even when
a metadata poll completed between routing and fetching. A change of authority mode fails the read until metadata
catches up. Metadata changes and full purges isolate new flights from pending
queries and referral refreshes in the previous epoch.

An admin refresh can queue for a zone permit. A client miss for that key
fails fast while the refresh is queued. Once admitted, a single lookup
can serve both clients and admin callers, even if the result exceeds the
LRU byte budget. Oversized entries do not evict other names.

When A and AAAA refresh the same NXDOMAIN, the first result consumes the
shared entry. Each refresh removes older NODATA and positive entries for
its own type under the same cache lock, including entries hidden by the
NXDOMAIN. A newer verdict for that question in the same epoch and view
blocks replacement. Failure backoff applies only to the observed revision.

### Answer construction

1. A delegation returns NS and in-zone glue. At the cut, the parent answers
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
The next advance discards that retired generation. See [outage behavior](sql-zones.md#availability-during-a-source-outage)
and [kernel cache visibility](sql-zones.md#xdp-and-sql-zones).

## Nacos integration

Each plugin binds one group and namespace. The service key joins every label
above the longest configured zone. [`service_pattern`](configuration.md#nacos-subscription)
filters the key before the SDK sees it.

| State | First read | Fallback |
|---|---|---|
| Subscribed | SDK naming cache | SDK may fetch on a miss |
| New name, registry has never answered | Disk-loaded naming cache | Confirm with the registry |
| New name, registry previously answered | Registry with `subscribe = false` | Cache if the call fails |
| New name during backoff | Cache only | `SERVFAIL` on a miss |

For a new name, a cache miss alone cannot confirm an unknown service.
After an answer, a background task registers the listener. An in-flight
set prevents duplicate registration. The ledger records successful subscriptions
only. Pushes replace whole instance lists in the SDK cache.

The following deadlines and backoff settings are fixed in code.
Registry calls and subscribed reads have a three-second deadline. Cache-only
reads have 50 ms. Three consecutive failures open a 30-second backoff window.
A registry answer resets the streak. A recently subscribed name can still
trigger a fetch during backoff until the first push or periodic SDK refresh.

## Server protocols

| Protocol | Default Port | Description |
|----------|-------------|-------------|
| UDP | config `port` | Standard DNS |
| TCP | config `port` | Standard DNS over TCP |
| TLS (DoT) | 853 | DNS over TLS, requires `[server.tls]` |
| HTTPS (DoH) | 443 | DNS over HTTPS at `/dns-query`, requires `[server.https]` |

The management and DNS runtimes start in `main`. Recursive plugins can add a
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
| No authority handled query | `INFO` | `query`, `qtype`, `response_code=Refused` |
| Authority returned negative response | `DEBUG` | `query`, `qtype`, `authority`, `response_code=NXDomain/NoError` |
| Authority returned error | `WARN` | `query`, `qtype`, `authority`, `error`, `response_code=ServFail` |
| Middleware short-circuit | `WARN` | `duration_ms`, `response_code=Refused` |
| Request refused before resolution | `WARN` | `request_id`, `reason`, `op_code`, `edns_version`, `client`, `protocol` |
| Unsupported query class | `WARN` | `request_id`, `query`, `qtype`, `qclass`, `client`, `protocol` |
| Configuration loaded | `INFO` | `listen_addr`, `port`, `worker_threads`, `plugin_count`, ... |

Control log level at startup via `RUST_LOG` or `observability.logs.level`, or at
runtime through the control plane's `set_log_level` MCP tool. OTLP export of the
same events is covered in [observability.md](observability.md).
