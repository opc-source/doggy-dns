# Architecture

Part of [README](../README.md).

## Crate dependency graph

- `doggy-dns` (binary) -> `doggy-dns-core`, `doggy-dns-plugin`, `doggy-dns-nacos`, `doggy-dns-observability`, `doggy-dns-control`
- `doggy-dns-core` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-nacos` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-observability` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-control` -> `doggy-dns-basic`
- `doggy-dns-basic` is the config leaf crate (no internal deps)
- `doggy-dns-plugin` is the leaf crate (no internal deps)
- `doggy-dns-testutil` is dev-only (`publish = false`): shared test scaffolding used
  by test targets and benches; no product crate depends on it

## Request flow

1. **Opcode check**: only the standard `QUERY` opcode is served. `NOTIFY`,
   `UPDATE`, `STATUS` and reserved opcodes are answered `NOTIMP` before any
   middleware or authority runs, and the response echoes the request's opcode.
2. **Middleware chain** runs `before_request()` on each middleware in order. If any returns `ShortCircuit`, the request is refused immediately.
3. **Authority chain** iterates handlers sequentially. Only `IN` class queries
   reach it: CHAOS, HESIOD, ANY and other classes are answered `REFUSED` once
   the request has been parsed. Each handler returns one of:
   - `Skip` -- does not handle this query, try the next handler
   - `Break(Ok(records))` -- final answer, return it
   - `Break(Err(e))` -- final failure; the lookup error maps to `NXDOMAIN`
     (`ResponseCode::NXDomain`, or a carried `NoRecordsFound` with that code),
     `NODATA` (`NameExists`, or `NoRecordsFound` with `NoError`), or `SERVFAIL`
     for anything else
   - `Continue` -- provisional: the first one is kept as a fallback while later
     handlers are tried, and returned only if none breaks. External backends use
     `Continue(SERVFAIL)` for a failed lookup, so native → forward fallback
     works without turning an outage into `NXDOMAIN`.
4. If all handlers skip and no provisional result exists, the response is
   `REFUSED`: the server is not authoritative for the name and will not claim it
   does not exist. `REFUSED` carries no SOA and is never XDP-cached.
5. **Response flags and negative caching**: answers from a zone-owning handler
   (`ZoneType::Primary`) set `AA`, clear `RA`, and carry the zone apex `SOA`
   in negative responses so downstream resolvers can cache them (RFC 2308).
   External handlers (forward/native) clear `AA` and set `RA`.
   `forward` negatives instead carry the upstream's own SOA copy with its TTL
   (record and RDATA MINIMUM) clamped to the plugin's `max_ttl`, so downstream
   negative caching runs on our window; an upstream negative without an SOA
   emits none, and `native`'s negatives stay `Skip` by design. Requests carrying
   EDNS get an OPT record echoed (version 0, the requestor's payload size and DO
   bit); an unsupported EDNS version is answered `BADVERS` before resolution.
6. **Answer rotation** (`[server] rotate_answers`, default on) cycles a
   response's trailing address records — the last record and every `A`/`AAAA`
   record before it, both families in one tail — one step per rotated response,
   so clients that use the first record spread across instances. Everything
   ahead of it keeps its place: a `CNAME` stays first, and no other record type
   is reordered, because only address records form the interchangeable instance
   list rotation exists for. It runs in the handler, after the authority chain
   and before both the response and the XDP cache payload are built, so every
   authority gets it and negative and non-address answers are untouched. It
   supplies the tail's start and an offset that the emit path reads as three
   borrowed slices: resolver-owned answers are never cloned or moved.
7. Middleware chain runs `after_request()` with elapsed time and the final outcome (response code, authority, answer count).

## Plugin axes

| Layer | Trait | Purpose | Implementations |
|-------|-------|---------|-----------------|
| Middleware | `Middleware` | Cross-cutting concerns | `LoggingMiddleware`, OTel metrics in `doggy-dns-observability` |
| Authority | `ZoneHandler` | DNS data sources | `NacosAuthority`, `NativeAuthority`, `ForwardAuthority` |

**Authority plugins:**

| Kind | Description |
|------|-------------|
| `nacos` | Resolves service names from the Nacos client's naming cache. Format: `<service>.<group>.<namespace>.<zone>.` |
| `native` | Resolves using the OS system resolver (`/etc/resolv.conf`) |
| `forward` | Resolves using explicit upstream DNS servers. Accepts `IP` or `IP:port` (port defaults to 53) and uses the configured port for both UDP and TCP |

Plugins are evaluated in the order defined in the `[[plugins]]` config array. The first handler that returns `Break` wins; a `Continue` is kept as a fallback in case no later handler breaks.

`ForwardAuthority` keeps upstream semantics: `NXDOMAIN` and `NODATA` responses
are final negatives and every other upstream response code keeps its value, so
neither silently falls through nor turns into `NXDOMAIN`. A negative that
arrives with an SOA is answered with that SOA, TTL-clamped. An upstream
`SERVFAIL` or a transport failure (timeout, I/O) is provisional
(`Continue(SERVFAIL)`): a later plugin may still answer, and the `SERVFAIL` is
used only if none does.
`NativeAuthority` skips `NXDOMAIN`/`NODATA` so a later `forward` can answer, and
answers `Continue(SERVFAIL)` when the resolver itself fails.

## Nacos integration

- Connects to Nacos naming service via `nacos-sdk`
- One rule picks the source per query (`entry_of`): a name this process subscribed
  reads the client's cache; an unledgered name the registry has never answered
  (start-up) reads the cache first and is confirmed by the server only if the cache
  has nothing; an unledgered name in a process the registry *has* answered is
  confirmed first (`get_all_instances` with `subscribe = false`), with the client's
  cache as the fallback if that call failed; and an unledgered name inside the
  backoff window gets the cache read only. Only names the `service_pattern`
  selects get this far. Every answer needs instances: an empty cache read is a miss,
  not a `NODATA`, so no query is served from absence. A cache-miss fetch that fails
  without a usable snapshot returns `SERVFAIL`; `hosts: None` is not a snapshot.
  The ledger entry appears only once `subscribe` returns, so concurrent first
  queries for one name may each take the unledgered path until the entry lands.
- Keeps no instance table of its own: every answer is the Nacos client's naming cache
  (`subscribe = true`), which each push replaces wholesale. `CachedInstance.ip` is an
  `IpAddr`, so a query does its address parsing once per read list.
- Three failed calls to Nacos in a row open a 30-second window (`FailureBackoff`)
  in which an unledgered name is served from the client's cache or refused with
  `SERVFAIL` — never after a wait on the registry; an answer that did come from the
  server closes it. The window needs both the timestamp and the streak. Each instance
  lookup that reaches Nacos is bounded at three seconds; a cache read taken *instead of*
  a call is bounded at 50 milliseconds, while the subscribed path keeps the three seconds
  because the SDK turns a cache miss into its own fetch. The SDK's initial subscribe fails
  fast while disconnected and falls back to cache; the bound still protects against a
  ready connection that accepts a cache-miss request but never answers. The separate
  `subscribe()` registration call is awaited without a timeout.
- The catalog is keyed by the bare service name. One plugin serves one
  group/namespace pair and the authority checks those two labels against its own
  config before asking for it, so the key never has to carry them.
- The apex `SOA` and `NS` records are built once at authority construction.
  A negative answer costs no extra lookup after the first.
- DNS name format: `<service>.<group>.<namespace>.<zone_suffix>.`
- Example: `dig user-service.DEFAULT_GROUP.public.nacos.local A`
- The name is split from the right, so the mapping itself accepts dotted service
  names (`com.example.api.DEFAULT_GROUP.public.nacos.local`) — which the default
  `service_pattern` rejects, so serving one takes a widened pattern
- The authority is authoritative for its whole zone: once a name is inside
  `<zone_suffix>`, a miss never falls through to `native`/`forward`. An unknown
  service returns `NXDOMAIN`; a service with no instance of the requested
  family (or a non-`A`/`AAAA` query type) returns `NODATA`
- `A` queries return only `A` records and `AAAA` queries only `AAAA` records
- The apex answers `SOA` queries with a synthesized record (MNAME = the first
  configured `nameservers` entry, or the zone when none is set; RNAME =
  `hostmaster.<zone>`, minimum TTL = the plugin `ttl`); the same record is
  attached to `NXDOMAIN`/`NODATA` responses. Apex `NS` queries return the
  configured nameservers, or `NODATA` when none are configured

## Server protocols

| Protocol | Default Port | Description |
|----------|-------------|-------------|
| UDP | config `port` | Standard DNS |
| TCP | config `port` | Standard DNS over TCP |
| TLS (DoT) | 853 | DNS over TLS, requires `[server.tls]` |
| HTTPS (DoH) | 443 | DNS over HTTPS at `/dns-query`, requires `[server.https]` |

Two Tokio runtimes are built in `main()`. The management runtime is
single-threaded on the main thread and runs the control plane, XDP polling,
pprof, signal handling and shutdown orchestration. The DNS runtime is a
`worker_threads` runtime whose workers are named `doggy-dns-worker-{id}`; it
binds every DNS socket and serves it. `cpu_affinity` applies to those DNS
workers only.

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
