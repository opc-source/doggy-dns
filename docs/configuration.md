# Configuration Reference

TOML-based. Default path: `config/doggy-dns.toml` (or pass as CLI arg).
Part of [README](../README.md); see also [observability.md](observability.md),
[architecture.md](architecture.md), and [xdp.md](xdp.md).

## Full reference

```toml
[server]
listen_addr = "0.0.0.0"
port = 15353
tcp_timeout = 10          # seconds, default 10
shutdown_timeout = 5      # seconds, default 5
worker_threads = 1        # default 1 (suitable for DaemonSet, one per node)
#reuseport_listen_num = 1 # UDP receive paths; default 1. Sockets and the TCP
                          # listener bind with SO_REUSEPORT on Linux, so a
                          # restart overlaps the previous process. Above 1 is
                          # Linux-only; recommended: physical core count.
#cpu_affinity = [0, 2, 4, 6] # one core per worker thread; see "CPU affinity".
rotate_answers = true     # default true: cycle the trailing A/AAAA records per response

# Optional: DNS over TLS
#[server.tls]
#enabled = true
#port = 853
#cert_path = "/path/to/cert.pem"
#key_path = "/path/to/key.pem"

# Optional: DNS over HTTPS
#[server.https]
#enabled = true
#port = 443
#cert_path = "/path/to/cert.pem"
#key_path = "/path/to/key.pem"

[middleware]
logging = true

# Optional OTLP export (disabled by default). Per-signal fields, backend
# presets and endpoint precedence: docs/observability.md
[observability]
enabled = false
backend = "openobserve"                  # openobserve | otel-collector | vector | custom
endpoint = "http://127.0.0.1:5080/api/default"
service_name = "doggy-dns"
headers = { "stream-name" = "doggy-dns" }
basic_auth = { username = "root@example.com", password = "${OPENOBSERVE_PASSWORD}" }

[observability.logs]
enabled = true
level = "warn"                        # stdout + OTLP; RUST_LOG overrides
stdout = true

[observability.metrics]
enabled = true
interval_secs = 15

[observability.traces]
enabled = true
sample_ratio = 0.05   # normal traffic; tracing::error! spans are always captured

[observability.profiles]
enabled = false       # CPU only, Linux/macOS, OTLP Profiles Alpha

# Plugins are evaluated in order. First Break wins; Continue is a fallback.
[[plugins]]
kind = "nacos"
enabled = false
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DEFAULT_GROUP"
dns_zone = "nacos.local"
# Optional apex NS set; the first entry becomes the SOA MNAME. Omit to keep
# apex NS queries at NODATA.
nameservers = ["ns1.example.com.", "ns2.example.com."]
ttl = 6
#authoritative = true   # default true. false makes this an overlay: see
#                       # "Non-authoritative overlay zones" below.
# Omit service_pattern for the built-in bare-application-name rule. Setting it to
# "[A-Za-z0-9_-]+" selects the same names but takes the regex path.

# Optional: zones read from SQLite. See "SQL zones" below.
#[[plugins]]
#kind = "sql"
#enabled = false
#database_url = "sqlite:///var/lib/doggy-dns/zones.db"
#zones = ["example.com.", "internal.example.com."]
#authoritative = true                 # plugin-level default, used only while a zone's metadata is unloaded;
#                                     # the per-zone zones.authoritative column decides once it loads (see below)
#metadata_refresh_interval_secs = 5   # default 5
#query_timeout_secs = 3               # default 3
#max_connections = 4                  # default 4
#max_inflight_lookups = 256           # default 256
#cache_size = 65536                   # default 4096, split across the plugin's zones
#max_cache_bytes = 268435456          # default 256 MiB
#max_stale_secs = 3600                # default 3600
#min_cache_ttl_secs = 0               # default 0
#negative_cache_ttl_secs = 300        # unset by default: no cap beyond the SOA's own

[[plugins]]
kind = "native"
enabled = true
cache_size = 4096         # default 4096
min_ttl = 10              # seconds, default 10
max_ttl = 300             # seconds, default 300; also caps the negative (NXDOMAIN/NODATA) cache

[[plugins]]
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53", "1.1.1.1:53"]   # IP or IP:port; port defaults to 53
cache_size = 1024
min_ttl = 30
max_ttl = 600             # also caps the negative cache entry TTL and the emitted SOA's TTL

# Optional: hot-reload config from Nacos config service
[remote_config]
enabled = false
server_addr = "127.0.0.1:8848"
namespace = "public"
group = "DOGGY_DNS"
data_id = "doggy-dns.toml"

# Optional: node-side service control plane (one HTTP listener).
# `endpoints` selects what is exposed: "mcp" (JSON-RPC tools at /mcp, plus
# the runtime controls), "healthz" (liveness probe), "readyz"
# (live runtime signals report).
[control]
enabled = true
listen_addr = "127.0.0.1"
port = 19090
token = "change-me"                    # optional Bearer auth; guards /mcp only
endpoints = ["mcp", "healthz", "readyz"]

# Optional: XDP kernel fast path (Linux, requires `--features xdp` build).
# Usage, semantics and limits: docs/xdp.md
[xdp]
enabled = false
interface = ""              # empty = XDP_INTERFACE env, else default-route interface
cache_size = 65536          # kernel cache entries; applied when the map is created
negative_ttl = 30           # seconds, default 30
attach_mode = "auto"        # "auto" attaches at startup, "manual" loads only
pin_path = "/sys/fs/bpf/doggy-dns/dns_cache"
                            # the bpffs file is <pin_path>_v1; a restart reuses
                            # that map, so the path must not contain a dot
```

`listen_addr` (`[server]` and `[control]`) takes an IPv4 or IPv6 literal. IPv6 may
be written bare (`::1`, `::`) or bracketed (`[::1]`); `::` listens on all
interfaces. TLS and HTTPS reuse `[server].listen_addr` with their own port.

If no `[[plugins]]` are configured, defaults to forwarding to `8.8.8.8` and
`1.1.1.1`. A name every enabled plugin skips is answered `REFUSED`; the server
does not claim it does not exist. `native` skips its negative answers, so a
deployment that must resolve external names keeps a `forward` plugin.

## CPU affinity

`cpu_affinity` gives each DNS worker thread its own core, so a worker keeps that
core's caches for the process lifetime instead of being re-placed wherever the
scheduler finds room. The list must be as long as `worker_threads` with unique core
ids; worker `i` (thread name `doggy-dns-worker-i`) is pinned to `cpu_affinity[i]`.

```text
  cpu_affinity = [0, 2, 4, 6], worker_threads = 4

  kernel scheduler                userspace: doggy-dns process
  ------------------              ------------------------------------
  core 0  ─────────────────────▶  worker #0
  core 1   (no worker here)       free for the load generator / OS
  core 2  ─────────────────────▶  worker #1
  core 3   (no worker here)       free for the load generator / OS
  core 4  ─────────────────────▶  worker #2
  core 5   (no worker here)       free for the load generator / OS
  core 6  ─────────────────────▶  worker #3
  core 7   (no worker here)       free for the load generator / OS
```

On a 4-core / 8-vCPU Linux node with the load generator pinned to the *other*
cores, that is +3.8% ~ +4.6% QPS at `worker_threads = 4`; sharing a core with a
competitor costs 21% ~ 30% — far more than the gain, which is why
[cpu-affinity-report-2026-11-02.md](cpu-affinity-report-2026-11-02.md) insists on
pinning the client too.

Two caveats: a core id is a hard mask on Linux/Android, Windows and the BSDs but
only an L2-placement *hint* on Apple platforms (the Apple Silicon host checked here
rejected the call outright, kern 46), and every unpinned worker says why
(`pinned worker thread to CPU core` on success, `failed to pin worker thread to CPU
core` on failure), so confirm on the target with `taskset -p`/`ps -o psr`. The
management runtime
(control plane, XDP polling, CPU profile collection) is not pinned and can share any
core, including a DNS worker's.

## Answer rotation

`rotate_answers` (default `true`) cycles a response's trailing address records —
the last record and every `A`/`AAAA` record before it, with both families in one
tail. The *k*-th such query, counted across the whole process, starts at the
*k*-th address. A client that follows the usual convention of using the first
record then spreads across the service instead of pinning to whatever the
registry happened to report first. Everything ahead of the tail keeps its
position: a `CNAME` stays ahead of the addresses it points at, and no other
record type is reordered, because only address records form the interchangeable
instance list rotation exists for; address order within and between the A/AAAA
RRsets carries no meaning (RFC 4034 §6.3). The cursor only advances when a tail
with more than one address rotates, and it is shared by every name and query
type. One cursor for the whole process, rather than one per name, costs no
memory and no eviction policy; concurrent traffic on other names only makes a
name's step jump further ahead, which spreads no worse. Set it to `false` to
get the authority's own order on every query — useful when a client or a test
needs a stable answer set.

Only a trailing run of address records rotates: an answer whose last record is
something else — a trailing `RRSIG`, for example — is left in the authority's
order.

Rotation happens in the handler, so `nacos`, `native`, `forward` and `sql` all get
it, and it never touches a single-record answer, a `NODATA`, an `NXDOMAIN` or the
apex `SOA`. With the XDP fast path enabled the kernel answers a cache hit
without consulting userspace again, so a hit replays the order that was captured
when the entry was written until its TTL expires; startup logs one `warn` when
both settings are on. See [xdp.md](xdp.md#limitations--notes).

## SQL zones

`kind = "sql"` serves zones whose data lives in a SQLite database:
the `zones` row carries the SOA and the zone's mode (`authoritative`, `0`/`1`,
default `1`), `names` holds each name and its delegation flag,
`rrsets`/`records` hold the RDATA as hickory wire blobs (schema:
`crates/doggy-dns-sql/schema.sql`). The plugin owns the zones it lists, and each
zone carries its own mode: an authoritative zone answers an unknown name inside
it with `NXDOMAIN` instead of falling through to `native`/`forward`, while a zone
whose row has `authoritative = 0` is an overlay and a negative falls through
(see "Non-authoritative overlay zones"). Routing inside the plugin is by the
longest configured suffix, so the order of the `[[plugins]]` entry's `zones`
does not matter.

| Field | Default | Meaning |
|-------|---------|---------|
| `database_url` | required | SQLite URL (`sqlite:` or `sqlite://`) or a plain file path. Any other `scheme://` is rejected when the config is parsed — sqlx would otherwise treat the DSN as a filename and leave every zone unloaded. Opened read-only |
| `zones` | required | Origins this plugin serves. Non-empty, unique; **every** listed zone must have a `zones` row at startup |
| `authoritative` | `true` | Plugin-level default, used only for a configured zone whose metadata is not loaded (database unavailable at startup). Once loaded, each zone's own `zones.authoritative` column decides; see "Non-authoritative overlay zones" |
| `metadata_refresh_interval_secs` | 5 | How often `PRAGMA data_version` is polled; a moved counter re-reads every zone's SOA and cut list |
| `query_timeout_secs` | 3 | Bound on one source read, including the retry after a serial change |
| `max_connections` | 4 | Read pool size. The refresh task opens one extra dedicated connection for `PRAGMA data_version` |
| `max_inflight_lookups` | 256 | Plugin total; split evenly across the plugin's zones (at least one each). A lookup over a zone's share is refused with `SERVFAIL` (counted as `rejectedInflight`), not queued; the connection pool bounds the database itself |
| `cache_size` | 4096 | Entries, plugin total, split across zones. The default comes from the resolver field, so a multi-zone plugin should set it |
| `max_cache_bytes` | 268435456 | Bytes, plugin total, split across zones |
| `max_stale_secs` | 3600 | Upper bound on serving an expired entry when the database is healthy but a refresh fails. During a confirmed source outage the bound is suspended and cached entries keep serving; see "Availability during a source outage" |
| `min_cache_ttl_secs` | 0 | Floor on a positive or referral entry's lifetime |
| `negative_cache_ttl_secs` | unset | Cap on `NXDOMAIN`/`NODATA`: the negative TTL is `min(cap, SOA TTL, SOA MINIMUM)`, applied to both the wire SOA and the cache entry. Unset means the SOA's own values bound it |

`nameservers`, `dns_zone`, `server_addr`, `namespace`, `group` and
`service_pattern` are Nacos fields: validation rejects them on a SQL plugin,
because the apex `NS`/`SOA` are database rows, not config.

**Read-only access.** The service opens the database with SQLite's read-only flag
itself, so `?mode=ro` in the URL is redundant and `?mode=rwc` will not make it
write. Point `database_url` at a file the service account may only read, and give
the writer its own account: the process never needs write permission on the
database. A write attempted on the service's connection is rejected by SQLite
(covered by `crates/doggy-dns-sql/tests/sqlite_contract_test.rs`).

If the zone database is in WAL mode, SQLite reads it through the `-wal` and
`-shm` companion files the *writer* keeps beside the database. A read-only
reader still has to **write** to the `-shm` file (it holds the read-mark
bookkeeping SQLite needs to see a consistent snapshot), so the service account
needs write permission on the `-shm` file itself, not just read access to it;
the database and `-wal` stay read-only. Checkpointing the WAL fully before a
restart, or a rollback-journal database, avoids the shared-memory file
altogether and leaves the reader with plain read access.

**Provisioning and backup.** The service never creates or migrates the schema:
apply `crates/doggy-dns-sql/schema.sql` with the writer's tooling before starting
it, and apply later changes there too. Back the file up with SQLite's backup API,
or checkpoint the WAL first (`PRAGMA wal_checkpoint(TRUNCATE)`); a copy of
`zones.db` alone can miss committed pages still in `-wal`.

**The writer's contract.** A committed change reaches queries only after the
next metadata poll, and only when the zone's serial moved up:

- *Bump the serial on every change.* The refresh task polls `PRAGMA data_version`,
  which moves on any commit, then re-reads every zone's SOA and cut list. A serial
  that went **up** advances that zone's epoch and retires the previous generation
  instead of clearing it, so the next query reads the new rows while a failed
  read can still fall back to the retired data. An unchanged serial changes nothing; a serial that went
  **backwards** — or differs by exactly 2^31, where RFC 1982 leaves the comparison
  undefined — is refused with a `warn` and the previous metadata stays, so bump
  forward, never reset. A mode flip (`zones.authoritative` `1` → `0` or back) is a
  zone change like any other: bump the serial with it, or the refresh keeps the old
  metadata and the zone keeps its old mode.
- *Keep one increment below 2^31.* Serials are compared with RFC 1982 serial
  arithmetic, which only orders values less than 2^31 apart; the schema's `CHECK`
  bounds a single stored value to `0..=4294967295`.
- *Write no DNSSEC RRsets.* This phase serves unsigned zones only: a zone
  holding `DS`, `RRSIG`, `NSEC`, `DNSKEY`, `NSEC3` or `NSEC3PARAM` rows is
  refused at load — startup fails for it, and the refresh task logs and skips it.
  A signature row committed while the process runs makes every DNSSEC-type and
  `ANY` lookup in that zone answer `SERVFAIL` until the next poll refuses it.
- *Store canonical names.* `zones.name`, `names.name` and `rrsets.name` must be
  lowercase and dot-terminated; the schema's `CHECK` rejects anything else.
  Lookups bind `LowerName`, so a mixed-case row could never match — and a
  mixed-case cut would fail the referral contract on every query.
- *Stay inside the per-lookup caps.* One lookup reads at most 128 RRsets per
  name, 1024 records per RRset and 4096 records for an `ANY`; past that the query
  answers `SERVFAIL`. Glue is attached for at most 32 additional targets, and the
  rest are dropped.

`metadata_refresh_interval_secs` is the upper bound on how long a committed
write takes to matter for a **new** name. A serial bump retires the previous
generation and drops anything older; it does not clear the cache. A lookup
whose read carries a serial **newer** than the cached metadata answers, so a
commit does not open a `SERVFAIL` window between writes; a read that carries a
**rollback** (or a 2^31 difference) answers `SERVFAIL` unless the retired
generation can serve a positive or referral answer, and the writer must still
move the serial forward. `flush_cache` purges both the current and retired
generations.

**Availability during a source outage.** The refresh task marks the plugin's
source down when a `data_version` poll, the startup metadata read, a refresh
round or a commit fails. While it is down, both the current and the retired
generation keep serving: cached entries are not removed, `max_stale_secs` is
suspended, and a current miss falls back to the retired generation without
waiting on the database. Only retired positives and referrals are served — a
retired `NXDOMAIN`/`NODATA` is not, because an update may have added the name
or type, and a false authoritative negative is worse than `SERVFAIL`. A name
that was never cached still answers `SERVFAIL`, and a zone that never loaded at
startup still answers `SERVFAIL` until the database answers. `flush_cache` is
the explicit purge. Both generations share the same `cache_size` /
`max_cache_bytes` budget. When the source recovers, the normal `max_stale_secs`
bound resumes.

**Startup.** A listed zone with no `zones` row aborts startup: the config claims a
zone the database does not hold. An unreadable database does not: the zones start
configured but unloaded, every query inside them answers `SERVFAIL` (never
`NXDOMAIN`) — as a provisional `Continue` when the plugin-level `authoritative` is
`false`, so a later resolver can answer — and the refresh task installs them as
soon as the database answers.

**Keep XDP off for these zones.** Nothing in the SQL path invalidates the kernel
cache, so a committed change can be answered from the XDP map until its TTL
expires. `[server] rotate_answers` does apply (see "Answer rotation").

**Not served.** DNSSEC records are not synthesized or validated, and `AXFR`/`IXFR`
are answered `REFUSED` for every plugin (see "Validation" and
[architecture.md](architecture.md#sql-zones)).

## Non-authoritative overlay zones

Zone-owning plugins (`nacos`, `sql`) are authoritative by default. An **overlay**
— `authoritative = false` on `nacos`, `zones.authoritative = 0` on a `sql` zone —
answers the names it knows and leaves everything else to the plugins listed after
it. For `sql` the switch is **per zone**, so one plugin can hold an authoritative
zone beside an overlay one; the plugin-level `authoritative` is only the default
for a configured zone whose metadata is not loaded yet. Nacos keeps the
plugin-level flag because one plugin serves one zone.

| Result | Authoritative (default) | Overlay |
|--------|-------------------------|-----------------------------------|
| Positive answer | `AA=1`, `RA=0`, `Break` | `AA=0`, `RA=1`, `Break` |
| Referral (SQL delegation) | `AA=0`, `RA=0`, `Break` | `AA=0`, `RA=0`, `Break` |
| `NXDOMAIN` / `NODATA` / empty | `AA=1`, `RA=0`, `Break` | `Skip` — the next plugin answers |
| Backend failure | `Break(SERVFAIL)` | `Continue(SERVFAIL)` — a later resolver may answer; if none does, `SERVFAIL` |

Because an overlay breaks on positives but skips on negatives, it **requires a
resolver behind it** — normally a `forward` (or `native`) plugin listed after
it. Without one, an unknown name inside the overlay's zone reaches the end of
the chain and is answered `REFUSED`, not `NXDOMAIN`. An overlay response is
`AA=0`/`RA=1` on the wire, so a client sees a recursive answer, and the overlay
never answers from its negative cache. A Nacos overlay keeps no response cache,
so every unknown name re-enters the chain. A SQL overlay caches the negative as
correct data, but the entry only marks a fall-through: concurrent and later
lookups share it, so the source is not re-read until the entry expires or the
zone epoch moves. Every query for an unknown name still goes through the rest
of the chain.

`authoritative = false` is rejected on `native` and `forward`, which own no DNS
zone (validation error: "only valid for a plugin that owns a DNS zone").
`nacos` and `sql` accept both values.

## Nacos subscription

The bundled client (nacos-sdk 0.9.0-beta) requires a Nacos server of at least
2.3.0.

The authority keeps no instance cache of its own. Every answer is the Nacos client's
naming cache (`get_all_instances`, `subscribe = true`), which the client's pushes and
periodic refreshes keep current. One table (`entry_of`) picks the source: a name this
process has subscribed reads that cache, and a name it has *not* subscribed is first
confirmed by the server (`subscribe = false`) — outside the backoff window described
below. A cache entry loaded from a previous run, or the absence of one, says nothing
about a name this process never asked the server about. While the registry has
never answered this process, though, that confirmation has nothing to give, so the
cache is read first and the server is asked only when the cache has nothing to
serve. The price of that start-up rule is an answer that can carry the previous
run's address until the client refreshes; the gain is that an outage at boot
resolves names instead of answering `SERVFAIL`. An empty list is never served from
the cache: it is a miss, not a `NODATA`. The confirmed path costs address parsing per
query and one round trip per new name; the instance list itself is shared, not
copied — the SDK hands out the snapshot its cache already holds.

`service_pattern` selects which names may reach Nacos at all. A configured
pattern is a regex wrapped in whole-name anchors (`order-service` therefore
cannot match `legacy-order-service`), matched case-sensitively against the
service label as the query asks for it — a `LowerName` label, so already
lowercase, and a pattern with capitals in it selects nothing. With the field
omitted, the built-in rule accepts the same names as `[A-Za-z0-9_-]+` (bare
application names) without running a regex: it rejects dotted identifiers
(`com.foo.Bar`), non-ASCII names and the `DEFAULT_GROUP@@order` form, so on a
registry whose server does return that prefixed form the filter has to be
widened. A name the filter rejects is never subscribed or fetched, and since
the authority owns its zone, querying it answers `NXDOMAIN` rather than
falling through to `native`/`forward`.

The query that first answers a name also subscribes it — once per name, because the
SDK keeps every listener it is handed. A service registered after doggy-dns started
needs no scan: its first query confirms it and subscribes it, and thereafter the
client's own push/refresh keeps the cache current. A name answered from the client's
cache has to subscribe itself too: `get_all_instances` returns a cached entry before a
new subscribe request is sent, so without that call a disk-loaded entry would never be
refreshed and the name would stay out of the ledger. `subscribe` reports no failure to
us: it registers the listener and its own retry task, swallows the request error and
returns `Ok`. `get_all_instances` is the call that can fail: with nacos-sdk's
fail-fast naming subscribe change, its initial subscribe request fails fast while the
connection is not ready and falls back to a usable cache snapshot; without one it
returns the original error. The retry task restores the subscription after reconnect.

`naming_load_cache_at_start` makes the client load its naming cache from disk, which
is what a start-up outage reads (see the entry rule above). `emergency_start` lets the
SDK connect in the background, so the process still starts and binds the DNS port when
the registry refuses connections or accepts TCP but never answers. Without a usable
cached snapshot, lookups against such an endpoint answer `SERVFAIL` within their bound.

Every instance lookup that reaches Nacos is bounded to three seconds; the cache read taken
*instead of* a lookup is bounded to 50 milliseconds, so the instance-lookup part of a
query that tries the cache and then the server waits 3.05 seconds at most. A disconnected
initial subscribe now fails fast inside the SDK; the 50 ms bound still covers a ready
connection whose request hangs. A confirmation or ledgered cache-miss fetch that fails or
exceeds its bound answers `SERVFAIL` rather than `NXDOMAIN`, so the client retries instead
of caching "this name does not exist" past the end of the outage. Three such failures in a
row open a 30-second backoff window: while it is open, a name the client's cache does not
hold is refused with `SERVFAIL` after that one 50-millisecond read and no wait on the
registry, and any name the cache holds keeps being served from it. An answer
that did come from the server closes the window, restarts the count, and is the reply
that makes later queries ask the server first. A successful read of the client's
cache counts as neither, because it says nothing about whether the server is up. A
failed short cache-first read is not counted either, so it cannot keep re-stamping an
open window. A window whose count has restarted is closed, so a failure counted beside a
confirmed answer cannot keep it open, and a clock stepping behind the window's start
lifts it instead of extending it by the whole jump. One failure after a window expires
reopens it — the outage is already proven. The separate `subscribe()` registration call
is awaited without a timeout; the bounds above cover instance lookups, not that call.
The bounds, the threshold and the window are constants, not config knobs:
`NACOS_LOOKUP_TIMEOUT` and `NACOS_CACHE_READ_TIMEOUT` in
`crates/doggy-dns-nacos/src/watcher.rs`, `NACOS_FAILURE_THRESHOLD` and
`NACOS_FAILURE_BACKOFF` in `crates/doggy-dns-nacos/src/backoff.rs`.

One limit follows from the SDK rather than this design: the naming cache is written
only by a push or the periodic refresh, so a name subscribed moments ago can still miss
and the SDK re-fetches it inline on the `subscribe = true` path even inside the window.
A failed fetch falls back to a usable cached snapshot, or returns its original error
when there is none; DNS answers `SERVFAIL` and counts that ledgered failure. A valid
empty snapshot is distinct from `hosts: None`, which is never treated as cached data.

Empty-push protection is disabled, so a service losing its last instance empties the
client's cache instead of continuing to answer the old address.

A service Nacos knows but with no healthy/enabled instance also answers
`NXDOMAIN`: `get_all_instances` returns an empty list for both that case and an
unknown name, and the client cache carries no presence flag to tell them apart.
(The authority itself still distinguishes them: a catalog that reports the
service with an empty list gets `NODATA`, which is the answer a future catalog
with a presence flag will be able to give.)

`nameservers` gives the zone a public apex: `NS` queries at the apex return the
configured set, and the first entry becomes the SOA MNAME. Glue belongs to the
parent zone; doggy-dns does not synthesize address records for nameserver
targets. With the field omitted, the apex `NS` query stays `NODATA`, which is
fine for a privately addressed service zone but not for a delegated one.

## Endpoint formats

The base endpoint is `<host>/api/<org>` for OpenObserve and `http://host:4318`
for Collector/Vector; doggy-dns appends `/v1/<signal>`.

## Environment expansion

Every string value may reference the environment as `${NAME}`. References are
resolved when the config is loaded; a missing variable aborts startup and the
error names the offending key (e.g. `observability.basic_auth.password`).
Expansion happens before deserialisation, so numeric fields cannot be sourced
from the environment (`port = "${PORT}"` fails to parse). The MCP `get_config`
tool returns the file as written, so expanded secrets never leave the process.

## Validation

Startup validation (`validate_config()`) checks: `worker_threads > 0`;
`reuseport_listen_num >= 1`, and only above 1 on Linux; `cpu_affinity` non-empty
when given, its length equal to `worker_threads`, its core ids unique (one outside
the available set aborts startup when the runtime is built); TLS and HTTPS cert
files exist when enabled; `remote_config` fields non-empty when
enabled; plugin rules — at least one enabled plugin when `[[plugins]]` is
present, Nacos `server_addr`/`namespace`/`group`/`dns_zone` present with a
syntactically valid and unique zone, optional `nameservers` syntactically valid,
unique and only on zone-owning plugins, `service_pattern` non-blank when given (its
regex syntax is judged when the plugin is built, which aborts startup before any
Nacos connection), `authoritative = false` only on a plugin that owns a DNS zone
(nacos/sql), `min_ttl <= max_ttl` for native/forward, forward
`upstream` entries parse as IP or IP:port, SQL `database_url` present with a
non-empty unique `zones` list (each a valid name) and no Nacos-only field,
`cache_size > 0`, and every other SQL limit above zero when given
(`min_cache_ttl_secs` defaults to 0 and is allowed; the scheme is checked
here, and sqlx opens the file when the plugin is built); observability signal
ranges, profile duration/frequency, log level and endpoint format;
`xdp.cache_size > 0`, `xdp.negative_ttl > 0` and `xdp.attach_mode` is `auto` or
`manual` when the fast path is enabled; `control.listen_addr` is a valid IP
literal, `control.endpoints` is non-empty and contains only `mcp`, `healthz`
and `readyz` (no duplicates) when the control plane is enabled.

## Control plane

One HTTP listener whose exposed surface is chosen by `control.endpoints`;
disabled by default. `mcp` nests the JSON-RPC tools at `/mcp` over
Streamable HTTP — `get_status` (instance identity/uptime), `list_plugins`
(authority chain), `get_config` (TOML with secrets redacted) and
`get_runtime_status` (live signals sampled at call time, plus the current log
filter directives) — plus two runtime controls. `set_log_level` replaces or
resets the log filter of every enabled output (see
[observability.md](observability.md#runtime-log-level)). `flush_cache` purges
the DNS response caches: pass `names` (optionally `record_types`, default
`A/AAAA`, case-sensitive) or `all = true`. `strategy = "clear"` (default)
removes entries plugin-cache-first then XDP; `strategy = "refresh"` (requires
`names`) re-resolves each (name, type) in process to overwrite the entries.
Both reach a `sql` plugin's per-zone caches as well as the `native`/`forward`
resolver caches. Nacos' naming cache is not a response cache and is not touched. The Bearer
token guards this endpoint only. `healthz` is a
trivial liveness probe and `readyz` reports live runtime signals (per-zone Nacos
subscribed-name count, each `sql` plugin's per-zone stats — origin, serial,
epoch, cache size, retired-generation size, counters and the `sourceDown`
flag — and the XDP attach state); both are plain GET,
never require auth and always answer 200 — `readyz` is a report, not a verdict,
so deciding what counts as "not ready" stays with the operator or
doggy-dns-console. Full
contract: [crates/doggy-dns-control/README.md](../crates/doggy-dns-control/README.md).

A restart overlaps its predecessor on the DNS port, because every DNS socket
binds with `SO_REUSEPORT` (see `reuseport_listen_num`). The control port is not
in that group — two processes answering `/readyz` would report two instances of
one node — so a successor that finds it held keeps trying every 10s until the
predecessor releases it, and DNS serves alone in the meantime.

When observability is enabled, the node publishes `doggy_dns.ip_addr` — a
concrete bind address as-is, loopback for a loopback bind, or the egress
interface IP for a wildcard bind — plus `doggy_dns.dns.port` and
`doggy_dns.control.port` whenever the control plane is enabled, regardless of
which endpoints it serves (TLS/HTTPS ports are included when those listeners
are enabled). doggy-dns-console joins
`http://{ip_addr}:{control_port}/mcp`, so no static endpoint list is needed.
If the console reaches nodes through a different address (NAT, reverse proxy),
configure `MCP_ENDPOINTS` there.
