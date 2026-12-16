# Architecture

Part of [README](../README.md).

## Crate dependency graph

- `doggy-dns` (binary) -> `doggy-dns-core`, `doggy-dns-plugin`, `doggy-dns-nacos`, `doggy-dns-sql`, `doggy-dns-observability`, `doggy-dns-control`
- `doggy-dns-core` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-nacos` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-sql` -> `doggy-dns-plugin` (SQL zone source over SQLite/PostgreSQL/MySQL,
  lazy per-zone cache or in-memory snapshot and `SqlAuthority`, wired into the
  binary as `kind = "sql"`)
- `doggy-dns-observability` -> `doggy-dns-basic`, `doggy-dns-plugin`
- `doggy-dns-control` -> `doggy-dns-basic`
- `doggy-dns-basic` is the config leaf crate (no internal deps)
- `doggy-dns-plugin` is the leaf crate (no internal deps)
- `doggy-dns-testutil` is dev-only (`publish = false`): shared test scaffolding used
  by test targets and benches. It depends on `doggy-dns-plugin`, which takes it
  back as a dev-dependency, so no product build sees the edge

## Request flow

0. **ACL check**: the listener-wide policy runs before the opcode and EDNS
   checks. `deny` wins, then `allow`, then `default`; `refuse` answers
   `REFUSED` with `AA=0`/`RA=0`, `drop` sends nothing. For UDP the same policy
   is mirrored into XDP: `dns_xdp_acl` drops or refuses before the cache and
   tail-calls the family's cache program (`dns_xdp` or `dns_xdp_v6`) for
   allowed traffic only while the filter is in force; once the rebuild's
   disable header takes effect, and after a later failed write, it passes IPv4
   and IPv6 to userspace. If the disable write itself fails, the previous
   kernel policy stays in force. EDNS and malformed UDP
   still reach userspace; a non-`QUERY` packet with the plain-query shape is
   refused in kernel, matching the userspace ACL-first order. The policy can be
   replaced through the control-plane `set_acl` tool, which also rebuilds the
   kernel maps.
1. **EDNS and opcode checks**: an EDNS version above 0 is answered `BADVERS`
   before the opcode check. A supported request echoes OPT (version 0, the
   requestor's payload size and DO bit). Only the standard `QUERY` opcode is
   served. `NOTIFY`, `UPDATE`, `STATUS` and reserved opcodes are answered
   `NOTIMP` before any middleware or authority runs, and the response echoes the
   request's opcode.
2. **Middleware chain** runs `before_request()` on each middleware in order. If
   any returns `ShortCircuit`, the request is refused immediately. A request
   that fails to parse is answered `FORMERR` after middleware and before the
   class gate.
3. **Authority chain** iterates plugin-level handlers sequentially. Each entry is
   one `AuthorityHandler` -- a whole plugin, which may own several zones (a SQL
   plugin does, one zone handler per served origin, lazy or snapshot).
   Only `IN` class
   queries reach it: CHAOS,
   HESIOD, ANY and other classes are answered `REFUSED` once the request has been
   parsed, and `AXFR`/`IXFR` are answered `REFUSED` the same way, before any
   authority is asked, so no handler can turn a transfer into `NODATA` or a
   partial answer. Each handler returns one of:
   - `Skip` -- does not handle this query, try the next handler
   - `Break(Ok(AuthorityResponse))` -- final answer, return it (see step 5)
   - `Break(Err(e))` -- final failure; the lookup error maps to `NXDOMAIN`
     (`ResponseCode::NXDomain`, or a carried `NoRecordsFound` with that code),
     `NODATA` (`NameExists`, or `NoRecordsFound` with `NoError`), or `SERVFAIL`
     for anything else
   - `Continue` -- provisional: the first one is kept as a fallback while later
     handlers are tried, and returned only if none breaks. External backends use
     `Continue(SERVFAIL)` for a failed lookup, so native → forward fallback
     works without turning an outage into `NXDOMAIN`; a non-authoritative
     overlay keeps only a backend failure provisional the same way — its
     negatives are `Skip`, not provisional (covered below).
4. If all handlers skip and no provisional result exists, the response is
   `REFUSED`: the server is not authoritative for the name and will not claim it
   does not exist. `REFUSED` carries no SOA and is never XDP-cached. Errors that
   never reach a handler (this `REFUSED`, a middleware short-circuit, `NOTIMP`,
   `BADVERS`, `FORMERR`) set `RA=1` only when the chain contains a
   `native`/`forward`/`recursive` resolver; an authoritative-only server answers
   `AA=0`/`RA=0`.
5. **Response model, flags and negative caching**: a successful result is an
   `AuthorityResponse`, and its variant states the `AA`/`RA` pair:
   - `Answer { answers, additionals }` -- `AA=1`, `RA=0`; both record sets reach
     the wire, so an `MX` keeps the glue it returned.
   - `Negative { response_code, soa, .. }` -- `AA=1`, `RA=0`, `NXDOMAIN` or
     `NODATA`. The SOA is part of the result, fixed when the adapter was built,
     so a negative costs no second lookup and cannot be assembled from a newer
     zone serial (RFC 2308). For `nacos` that is the zone apex SOA; for `sql` it
     is the zone's row, re-read with the metadata.
   - `ChainedNegative` carries the same flags and SOA as `Negative`. Middleware
     counts the CNAMEs in the answer section. RRL uses the target verdict even
     when it suppresses the chain.
   - `Referral { authorities, additionals }` -- `AA=0`, `RA=0`: a delegation is
     neither an answer nor an authoritative negative, so the `NS` set lands in
     the authority section and its glue in the additional section.
   - `Overlay { answers, additionals }` -- `AA=0`, `RA=1`: a non-authoritative
     zone owner (a `nacos` plugin with `authoritative = false`, or a `sql` zone
     whose `zones.authoritative` column is `0`) answered a
     name it knows. Only an overlay's positive answer reaches this variant;
     referrals stay `Referral`, and an overlay's `NXDOMAIN`/`NODATA`/empty
     answer is a `Skip`, so a later resolver answers it. A SQL overlay caches
     those negatives internally (they are correct data) but never answers from
     them: the entry only marks a fall-through and is shared by concurrent and
     later lookups, so the marker is never served as a verdict and the source is
     re-read when the entry expires, the zone epoch moves, or a near-expiry hit
     spawns a background refresh. A Nacos overlay has no response cache at all,
     so every
     unknown name re-enters the chain. A backend failure is a provisional
     `Continue(SERVFAIL)`.
     This is why an overlay implies a resolver after it in the chain.
   - `External(AuthLookup)` -- `AA=0`, `RA=1`: a native/forward/recursive
     answer, kept in hickory's own shape so a `Resolved` lookup is still read
     in place.

   The `Err` channel keeps its lookup errors and has no variant to read a class
   from, so `AuthorityHandler::is_authoritative_for(name)` decides `AA`/`RA` for
   an error response (its default forwards to the plugin-level
   `is_authoritative()`). A `forward` negative arrives there as a `NoRecordsFound` error
   carrying the upstream's own SOA copy, with its TTL (record and RDATA MINIMUM)
   clamped to the plugin's `max_ttl`, so downstream negative caching runs on our
   window; an upstream negative without an SOA emits none. A `native` negative
   `Break`s with the upstream code and no SOA (`AA=0`, `RA=1`) unless
   `authoritative = false` hands it to a later plugin; a non-authoritative
   `forward` does the same.

   Before emission, opt-in `[rrl]` checks client UDP candidates, including
   resolver, overlay and error replies. Error and aggregate excess drops.
   Other categories can slip a TC response. Neither drops nor slips populate
   the XDP cache. Streams, ACL drops and internal refreshes spend no budget.
   A failed client UDP send records SERVFAIL locally and in middleware.
   It preserves the RRL verdict, skips XDP caching and never retries the datagram.
   With XDP enabled, plain ACL refusals and
   kernel cache hits are charged from the same policy using a per-CPU bucket
   keyed by the masked prefix and the category frozen into the entry; the
   kernel and userspace tables keep separate budgets. `set_rrl`/reset swaps both
   at runtime (process state only).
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
   borrowed slices: resolver-owned answers are never cloned or moved. Tuning and
   the XDP interaction are in
   [configuration.md#answer-rotation](configuration.md#answer-rotation).
7. Middleware chain runs `after_request()` with elapsed time and the final
   outcome (response code, authority, answer count).

## Views

Client-region views answer the same SQL zones with different records per source
address ([views.md](views.md)). The policy is compiled once in `main`
(`ViewCatalog::compile`) and shared as one `Arc` by the handler, the SQL plugin
and the XDP initialization, so all three select the same view for one client.
The id is recorded as `dns.view`, handed to the authority chain, and reused for
the XDP cache key; `nacos`/`native`/`forward`/`recursive` ignore it. Selection,
merging and cache semantics: [views.md](views.md).

## Plugin axes

| Layer | Trait | Purpose | Implementations |
|-------|-------|---------|-----------------|
| Middleware | `Middleware` | Cross-cutting concerns | `LoggingMiddleware`, OTel metrics in `doggy-dns-observability` |
| Authority | `AuthorityHandler` | DNS data sources, one entry per plugin | `ZoneAuthority` over `NativeAuthority`/`ForwardAuthority`/`RecursiveAuthority`, `ZoneScopedAuthority` over any of them, `NacosAuthority`, `SqlAuthority` (its own entry, several zones) |

The resolver kinds answer through hickory's `ZoneHandler`; `ZoneAuthority` is the
adapter that turns one into a chain entry and supplies what the plugin-level result
needs: the apex SOA for a zone owner (a negative answer carries only the SOA, whose
own TTL is the negative TTL), `AA=0`/`RA=1` for an external resolver.
`ZoneAuthority::external()` is the resolver-backed wrapper and
`ZoneAuthority::overlay()` the non-authoritative zone owner (`authoritative =
false`: no SOA, positives and referrals break, negatives fall through).
`NacosAuthority` implements `AuthorityHandler` directly, because one entry serves
several zones and each needs its own apex SOA; `into_authority(authoritative)`
sets the owner or overlay policy and hands the type to the chain. `ZoneScopedAuthority`
gates any of these on the plugin's `zones` list before the lookup reaches it (empty
list = every name). `SqlAuthority` implements `AuthorityHandler` directly, because
one entry serves several zones and the adapter is per zone; each zone handler (lazy
or snapshot) takes its mode from its own zone's `zones.authoritative` column, and
the plugin-level default only covers a zone whose metadata has not loaded.

**Authority plugins:**

| Kind | Description |
|------|-------------|
| `nacos` | Resolves service names from the Nacos client's naming cache. Format: `<service>.<zone>.` for every configured zone suffix (longest match); `group`/`namespace` are client config, not DNS labels |
| `native` | Resolves using the OS system resolver (`/etc/resolv.conf`), consulting `/etc/hosts` first |
| `forward` | Resolves using explicit upstream DNS servers. Accepts `IP` or `IP:port` (port defaults to 53) and uses the configured port for both UDP and TCP; never consults `/etc/hosts` |
| `recursive` | Resolves iteratively from the IANA root servers named by `roots`; exists only in a build with the `recursor` feature. See [resolvers.md](resolvers.md#recursive) |
| `sql` | Serves authoritative zones from a read-only SQL database (SQLite/PostgreSQL/MySQL); see [SQL zones](#sql-zones) |

Plugins are evaluated in the order defined in the `[[plugins]]` config array. The first handler that returns `Break` wins; a `Continue` is kept as a fallback in case no later handler breaks.

`ForwardAuthority` keeps upstream semantics: `NXDOMAIN` and `NODATA` responses
are final negatives by default and every other upstream response code keeps its
value, so neither silently falls through nor turns into `NXDOMAIN`. A negative
that arrives with an SOA is answered with that SOA, TTL-clamped;
`authoritative = false` hands it to a later plugin instead. An upstream
`SERVFAIL` or a transport failure (timeout, I/O) is provisional
(`Continue(SERVFAIL)`): a later plugin may still answer, and the `SERVFAIL` is
used only if none does.
`NativeAuthority` breaks with the upstream `NXDOMAIN`/`NODATA` and no SOA by
default; `authoritative = false` hands it to a later plugin. A resolver failure
answers `Continue(SERVFAIL)`.

## SQL zones

`doggy-dns-sql` serves authoritative zones from a read-only SQL database —
SQLite, PostgreSQL 15+ or MySQL 8.4, chosen per plugin by `database_url`;
[sql-zones.md](sql-zones.md) covers the schemas, connection rules and the writer
contract. One `kind = "sql"` plugin is one chain entry (`SqlAuthority`) serving
every zone found in the database's `zones` table; the plugin-level `zones` list
is only an optional pre-filter (a listed origin with no row is ignored with one
`warn`), and each zone is its own handler — a `LazyZoneHandler` with
its own cache and singleflight group, or a `SnapshotZoneHandler` holding the
zone in memory — and the plugin-level `cache_size`/`max_cache_bytes`/
`max_inflight_lookups` are totals divided evenly across the lazy zones it
serves (`LazyZoneConfig::split`, at least one unit each). A lazy zone added at
runtime, or a lazy/snapshot flip, re-splits the totals over the current lazy
zones and rebuilds every lazy handler (caches, epochs and per-zone counters
restart); a deleted zone's tombstone is not a lazy zone and its share is only
reclaimed by a later re-split, never by the deletion itself. A `snapshot` zone
takes no share. At startup a zone whose mode could not be read counts as lazy.
The mode is **per zone**: the `zones.authoritative` column (`1` = owner,
`0` = overlay) travels in the zone's metadata, so one plugin can hold an
authoritative zone beside an overlay one. `zones.load_mode` is per zone too: a
`snapshot` zone replaces the lazy branch below with a full in-memory
`ZoneSnapshot`; queries read only that snapshot, and the database is read only
at startup, when the poll sees a forward serial move, when an unloaded zone is
installed, and on a backoff retry. The two modes share the same answer
algorithm, so wildcard, CNAME, delegation, glue and negative semantics do not
fork. `[[plugins]].authoritative` is only the default for a configured zone
whose metadata is not loaded (database unavailable at startup): authoritative
breaks on that `SERVFAIL`, overlay keeps it provisional. On the `Err` channel —
which carries no class — AA follows the owning zone's column once it is loaded,
and this default only while it is not; answers follow the per-zone column.

```text
query ──▶ SqlAuthority::lookup
          │  longest served suffix decides the owner (config order is irrelevant)
          ├─ zone not loaded yet ─────────────────────────────▶ SERVFAIL
          └─ zone handler (one per zone: lazy or snapshot)
               ├─ at/below a delegation cut (from metadata) ──▶ referral: cached per cut,
               │                                                  source read on a miss
               ├─ cache hit, key = NXDOMAIN | NODATA(name,type) | positive(name,type)
               │     fresh ─▶ answer from the entry
               │     expired but within max_stale ─▶ refresh it, or serve it stale
               │     past max_stale, source healthy ─▶ SERVFAIL
               │     source confirmed down ─▶ serve it without a staleness bound
               └─ miss ─▶ source confirmed down? ─▶ retired generation, or SERVFAIL
                          else singleflight leader ─▶ SqlZoneSource::lookup_routed
                              (one read transaction)
                              ─▶ read fails ─▶ retired generation, or SERVFAIL
                              ─▶ serial must not lag the metadata serial
                                 (a newer read answers); a rollback or a 2^31
                                 difference retries once, then SERVFAIL
                              ─▶ answer cached under the epoch it was validated against
```

The lazy handler captures the serial, authority mode and cache epoch under
the same read lock as the delegation decision. A newer serial in the source
transaction triggers a fresh check of the merged delegation path, even when
a metadata poll completed between routing and fetching. A change of authority mode fails the read until metadata
catches up. Metadata changes and full purges isolate new flights from pending
queries and referral refreshes in the previous epoch. Singleflight followers
receive the leader's result for that epoch even if it exceeds the LRU byte
budget. Oversized entries do not evict other names.
A refresh can replace or back off only the cache revision it read. This also
protects a shared NXDOMAIN entry when two query types refresh it concurrently.

**What the source answers**, in this order, all from one read transaction that
also returns the serial the answer was derived from:

1. the name is a delegation cut and the query is `NS` → `Referral` (`AA=0`): the
   cut's `NS` RRset plus glue for its in-zone targets. Every name at or below the
   cut is routed here, so the parent never serves its own copy of a child record;
2. `SOA` at the apex → the record synthesized from the `zones` row (owner = the
   origin, TTL = the row's `soa_ttl`). That row is the only SOA source, so a
   stored `SOA` RRset is ignored with a `warn`;
3. `ANY` → one synthesized `HINFO` at a name that exists, so one small query
   cannot expand every RRset; a wildcard match synthesizes it at the qname and a
   CNAME still answers as the link. `any = "full"` instead expands every RRset
   (at the apex the synthesized `SOA` leads it), and a name that does not exist
   stays `NXDOMAIN` under either policy;
4. the exact queried type → that RRset plus in-bailiwick additionals for its
   `MX`/`SRV`/`NS` targets (tried before the chain; a compliant node never
   holds a CNAME beside other data, so the order only decides what a
   non-canonical node answers. A name whose RRsets exist without its `names`
   row also answers here — the writer contract requires the row, and `ANY`,
   CNAME targets and NODATA still key on it);
5. an in-zone `CNAME` chain is chased to the queried type (at most 8 links; a
   loop or the ninth link is an error → `SERVFAIL`). The apex SOA is synthesized
   from the zone row when reached through a chain. An absent in-zone target
   returns `NXDOMAIN` with the CNAMEs and zone SOA; an existing target without
   the type returns `NODATA` with the same sections. A target outside the zone
   ends it with the link this zone owns; a `CNAME` query itself answers the link
   alone, because following it would answer something the client did not ask;
6. the name exists but none of the above applied → `NODATA`;
7. the name does not exist → wildcard synthesis from the closest encloser
   (address or CNAME, the latter chased like an exact one); no wildcard →
   `NXDOMAIN`.

`NXDOMAIN`/`NODATA` carry the zone's SOA, whose TTL is
`min(negative_cache_ttl_secs, SOA TTL, SOA MINIMUM)`. With the cap unset (the
default), this is `min(SOA TTL, SOA MINIMUM)`. Lazy cache entries for a chain
are scoped to the query type and expire at the shortest CNAME or negative TTL.
Requests for `DS` at a cut are answered `NODATA` from
metadata without a source read, since the parent owns that name but this phase
serves no DNSSEC RRsets: a zone containing `DS`, `RRSIG`, `NSEC`, `DNSKEY`,
`NSEC3` or `NSEC3PARAM` RRsets is refused at load, so the process does not start
for it, and the refresh task logs and skips it. A signature row committed after
load makes a lazy zone's DNSSEC-type or `ANY` lookup that reaches the source
answer `SERVFAIL` while the rows exist (a cached answer, stale ones within
`max_stale_secs` included, keeps serving until it is evicted). A metadata round
checks DNSSEC for every zone it refreshes and drops a signed zone's handler even
when its serial did not move; a snapshot build also refuses signed rows. Old
snapshot data is not retroactively signed.

**Metadata and refresh.** Startup enumerates the served set from the database's
`zones` table (a plugin-level `zones` list narrows it; an entry without a row is
ignored with one `warn`), then reads each zone's row (SOA) and cut list under a
30-second metadata budget (`query_timeout_secs` bounds one lookup). A zone whose
row vanished between the two reads is skipped; a permanent data condition (a
signed zone, an unrepresentable value) fails startup. An unreadable database
leaves the pre-filtered zones unloaded (`SERVFAIL`), or — without a pre-filter
— the set unknown, so every name answers `SERVFAIL` until the first successful
enumeration. A snapshot zone is installed only after its whole zone has been
read in one transaction; a failed rebuild keeps the previous snapshot. A signed
zone is refused (startup fails; a metadata round drops the handler), while another
unrepresentable row keeps the previous snapshot. Snapshot size is unbounded by
config; builds report records and estimated bytes so capacity alerts come from
monitoring.

The refresh task polls a change signal on one dedicated connection — `PRAGMA
data_version` on SQLite (per connection), or a manifest `SELECT` of every
`zones` row (serial and mode, narrowed by the pre-filter when there is one) on
PostgreSQL/MySQL, where only a serial bump is a change — and re-enumerates the
served set plus every zone's metadata in one transaction when the signal moves,
so one round sees one database snapshot. A new row is installed after that
round; a deleted row's handler is dropped while its origin stays a tombstone
answering `SERVFAIL` until the row returns. This also covers a row lost between
startup enumeration and metadata loading. A snapshot
build then runs in its own transaction with a 300-second budget. A connection
holds no baseline until a round completes, so a new connection refreshes
unconditionally on its first round. A failed build backs off by serial (30 s
doubling to 300 s), so one broken zone cannot starve the others; a zone-local
build failure does not stop the other builds, and a zone-local metadata error
does not drop them. A round that fails (error, a failed build or a metadata
timeout) does not consume the signal; a lost connection ends
the round and retries over a fresh one on the next poll. The poll still runs a
round at the backoff deadline even without a change signal.

A serial that moved up (RFC 1982) advances that zone's epoch and retires the
previous generation instead of clearing it; the retired generation answers a
current miss while the source is down, and a second bump drops the older one.
Retired negatives are never served — an update may have added the name or type,
and a false authoritative `NXDOMAIN`/`NODATA` is worse than `SERVFAIL`. The
metadata carries the zone's mode, so a serial bump that flips
`zones.authoritative` takes effect on the next lookup. An unchanged serial
changes nothing; a rollback or an exact 2^31 difference is refused with a
`warn` and the old metadata stays. Serial rules, caps, canonical names and
DNSSEC are the writer contract in [sql-zones.md](sql-zones.md).

The refresh task marks the plugin's source down when a poll, the startup
metadata read, a set enumeration, a metadata timeout or a commit fails (a single zone's schema/data
error is not an outage). While down, current and retired entries keep serving
without the `max_stale_secs` bound, and a current miss falls back to the retired
generation without waiting on the database; a never-cached name still answers
`SERVFAIL`. Recovery resumes the normal staleness bound.

**Caches and the fast path.** `flush_cache` purges both generations; a snapshot
zone ignores it. The XDP cache has no invalidation hook for a committed change,
but every kernel entry expires on its own deadline — `min(smallest answer TTL,
xdp.positive_ttl)` for a positive one, `xdp.negative_ttl` for a negative — so
the fast path may stay on for SQL-served zones and a change converges after one
entry lifetime (plus one `refresh_lease_secs` lease in `stale` mode, and with no
max-stale bound while a refresh keeps failing); the in-process refresh strategy
repopulates it, and `flush_cache` `clear` purges the kernel map. Answer rotation
applies as it does to every other authority. See
[sql-zones.md](sql-zones.md#xdp-and-sql-zones).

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
  The subscription is armed in a spawned background task after a server or cache
  answer, so the query path does not await it; the ledger entry appears only
  once `subscribe` succeeds. Concurrent first queries for one name may each take
  the unledgered path until the entry lands, while the in-flight set keeps them
  from spawning duplicate registrations.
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
  ready connection that accepts a cache-miss request but never answers. The
  separate `subscribe()` registration is armed in the background after an answer,
  so it never blocks a query.
- The catalog is keyed by the bare service name. `group`/`namespace` are client
  configuration, not DNS labels: every label above the matched zone is the service
  name, and the client only ever asks the one group/namespace pair it was built
  with, so the key never has to carry them.
- The apex `SOA` and `NS` records are built once at authority construction.
  A negative answer costs no extra lookup after the first.
- Known SDK limit: the naming cache is written only by a push or the
  periodic refresh, so a name subscribed moments ago can still miss and the
  SDK re-fetches it inline on the `subscribe = true` path even inside the
  window. A failed fetch falls back to a usable snapshot or returns the
  original error.
- Name format, `service_pattern`, apex behavior and the authoritative/overlay
  choice are in
  [configuration.md#nacos-subscription](configuration.md#nacos-subscription).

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
