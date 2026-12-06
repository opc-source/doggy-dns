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

# Optional: zones read from a SQL database (SQLite/PostgreSQL/MySQL). See
# "SQL zones" below.
#[[plugins]]
#kind = "sql"
#enabled = false
# Pick one DSN: SQLite (opened read-only), PostgreSQL, or MySQL 8.4 LTS.
#database_url = "sqlite:///var/lib/doggy-dns/zones.db"
#database_url = "postgres://doggy:doggy@127.0.0.1:5432/doggy"
#database_url = "mysql://doggy:doggy@127.0.0.1:3306/doggy"
#zones = ["example.com.", "internal.example.com."]
#authoritative = true                 # plugin-level default, used only while a zone's metadata is unloaded;
#                                     # the per-zone zones.authoritative column decides once it loads (see below)
#metadata_refresh_interval_secs = 5   # change-probe interval; default 5
#query_timeout_secs = 3               # default 3
#max_connections = 4                  # default 4
#max_inflight_lookups = 256           # default 256, split across the plugin's lazy zones
#cache_size = 65536                   # default 4096, split across the plugin's lazy zones
#max_cache_bytes = 268435456          # default 256 MiB, split across the plugin's lazy zones
#max_stale_secs = 3600                # default 3600
#min_cache_ttl_secs = 0               # default 0
#negative_cache_ttl_secs = 300        # unset by default: no cap beyond the SOA's own

[[plugins]]
kind = "native"
enabled = true
cache_size = 4096         # default 4096
min_ttl = 10              # seconds, default 10
max_ttl = 300             # seconds, default 300; also caps the negative (NXDOMAIN/NODATA) cache
authoritative = false     # forward below owns NXDOMAIN/NODATA; a negative is looked up twice

[[plugins]]
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53", "1.1.1.1:53"]   # IP or IP:port; port defaults to 53
cache_size = 1024
min_ttl = 30
max_ttl = 600             # also caps the negative cache entry TTL and the emitted SOA's TTL
#authoritative = true     # default; false hands NXDOMAIN/NODATA to a later plugin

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
allowed_hosts = ["localhost", "127.0.0.1", "::1"]
                                       # Host header /mcp accepts; this list is
                                       # the default. An explicit [] accepts any
                                       # Host (DNS-rebinding protection off).
endpoints = ["mcp", "healthz", "readyz"]

# Optional: listener-wide user-space ACL. deny wins, then allow, then default.
# Runtime changes through set_acl are not persisted.
[acl]
enabled = false
default = "deny"          # allow | deny
allow = ["10.0.0.0/8"]
deny = []
action = "refuse"         # refuse | drop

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
does not claim it does not exist. `authoritative = false` makes any plugin hand
its negatives on; see
[Non-authoritative overlay zones](#non-authoritative-overlay-zones).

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
needs a stable answer set. Authoritative deployments usually set it to `false`
and let the zone's order stand; the default `true` is tuned for service
discovery, where the address records are interchangeable instances.

Only a trailing run of address records rotates: an answer whose last record is
something else — a trailing `RRSIG`, for example — is left in the authority's
order.

Rotation happens in the handler, so `nacos`, `native`, `forward` and `sql` all get
it, and it never touches a single-record answer, a `NODATA`, an `NXDOMAIN` or the
apex `SOA`. With the XDP fast path enabled the kernel answers a cache hit
without consulting userspace again, so a hit replays the order that was captured
when the entry was written until its TTL expires; startup logs one `warn` when
both settings are on. See [xdp.md](xdp.md#limitations--notes).

## ACL

`[acl]` is a listener-wide, user-space access-control policy. It covers UDP,
TCP, DoT and DoH and every opcode, and runs before the unsupported-opcode and
EDNS-version refusals. Matching order is `deny` → `allow` → `default`;
`action = "refuse"` answers `REFUSED` with `AA=0`/`RA=0`, while
`action = "drop"` sends nothing. A bare address means `/32` or `/128`.

XDP cache hits are replayed by the kernel and bypass this policy; the ACL
protects the user-space handler and its Nacos/SQL backends. Runtime changes
through the MCP `set_acl` tool are process state only: they do not modify this
file and do not survive a restart.

The lists are matched exactly as written, so use plain IPv4/IPv6 forms: only the
query source address is normalized, never the literal. An IPv4-mapped IPv6 literal
(`::ffff:10.0.0.0/104`) is therefore **rejected** — every IPv4 source is
normalized to an IPv4 address, which an IPv6 block never covers, so such a rule
could never match and would turn a deny list into a silent fail-open. The error
tells the operator to write the IPv4 block (`10.0.0.0/8`) instead. A client that
reaches the listener over IPv4-mapped IPv6 is matched as its IPv4 address.

A malformed entry fails loudly. `validate_config` compiles `[acl]` even when
`enabled = false`, so a bad CIDR in a dormant table still aborts startup rather
than surfacing the day the policy is switched on. An unknown key inside `[acl]`
is a parse error as well — a misspelled `denny` would otherwise leave the deny
list empty and silently weaken the policy — while an omitted field keeps its
documented default.

`set_acl` takes exactly one of `policy` (a full replacement) and `reset`
(restore the startup policy); passing both or neither is rejected, and an
unknown field in the arguments or in `policy` is an error rather than a
silently weaker policy. A replacement is not a patch: every omitted field takes
its default, so `{"policy":{"allow":["10.0.0.0/8"]}}` installs a **disabled**
policy — one that serves everyone — not an enabled one with that rule added. The
tool's contract is in
[crates/doggy-dns-control/README.md](../crates/doggy-dns-control/README.md#set_acl).

There is no ACL × XDP mutual-exclusion rule: a deployment may enable both, and
a kernel cache hit is served even to a client the ACL would refuse. The
policy's counters (`denied`, `dropped`) count user-space decisions only.

### ACL limits

This is admission control, not authentication. A UDP source address is
spoofable, so a rule set decides which sources the server spends work on, not
who is entitled to an answer; reflection and amplification remain RRL and
network concerns. Behind a reverse proxy, DoT and DoH connections arrive from
the proxy's address, so the ACL decides for the proxy rather than the client
and per-client policy degenerates — apply it at the proxy instead, or keep the
listener reachable only by the proxy. `drop` silences the packets that reach
the handler; a malformed or undecodable packet is answered `FORMERR` by hickory
before the ACL runs, and `drop` is not flood-proof: the datagram has already
been received and parsed by the time the policy sees it. On the stream
transports `drop` is not silent to the client either: a UDP query just times
out, while a TCP or DoT connection is left hanging open until it, or the
client, times out — and a DoH request never gets its response headers, so the
HTTP/2 stream is reset when the handler returns and the client sees an immediate
stream error rather than waiting out the HTTP timeout.

The `flush_cache` refresh resolves through an internal in-process path that
bypasses this policy, so a deny-by-default listener can still overwrite its own
XDP entries and the refresh traffic is not counted in `denied` or `dropped`. The
bypass covers the tool's result too: the resolved answers are returned to the MCP
caller in `refreshed`, so a listener that refuses every client still reports what
its own refresh resolved. No other user-space path skips it: every client request,
on every transport, is checked before the opcode and EDNS gates (an XDP cache hit
is still replayed above the whole user-space pipeline).

## SQL zones

`kind = "sql"` serves zones whose data lives in a SQL database: SQLite,
PostgreSQL 15+ or MySQL 8.4, chosen per plugin by `database_url`. The `zones`
row carries the SOA and the zone's mode (`authoritative`, `0`/`1`, default `1`)
plus its load mode (`load_mode`, `lazy` by default or `snapshot`), `names` holds
each name and its delegation flag, and `rrsets`/`records` hold the RDATA as
hickory wire blobs. The plugin owns the zones it lists, and each zone carries
its own mode: an authoritative zone answers an unknown
name inside it with `NXDOMAIN` instead of falling through to `native`/`forward`,
while a zone whose row has `authoritative = 0` is an overlay and a negative falls
through (see "Non-authoritative overlay zones"). Routing inside the plugin is by
the longest configured suffix, so the order of the `[[plugins]]` entry's `zones`
does not matter. `zones.load_mode` selects how the zone is read: `lazy` reads
the database on a cache miss, `snapshot` loads the whole zone into memory at
startup and whenever its serial moves, so queries never touch the database. A
load-mode flip is a zone change like any other and needs a serial bump.

| Field | Default | Meaning |
|-------|---------|---------|
| `database_url` | required | `sqlite:`/`sqlite://` URL or a file path; `postgres://`/`postgresql://`; `mysql://`. Any other `scheme://` is rejected when the config is parsed, and so is a PostgreSQL/MySQL URL with no database path or one that asks for TLS. Opened read-only |
| `zones` | required | Origins this plugin serves. Non-empty, unique; **every** listed zone must have a `zones` row at startup |
| `authoritative` | `true` | Plugin-level default, used only for a configured zone whose metadata is not loaded (database unavailable at startup). Once loaded, each zone's own `zones.authoritative` column decides; see "Non-authoritative overlay zones" |
| `metadata_refresh_interval_secs` | 5 | How often the change signal is polled: `PRAGMA data_version` on SQLite, a manifest `SELECT` of the configured zones' serial/mode on PostgreSQL/MySQL. A change re-reads every zone's SOA and cut list, and rebuilds a snapshot zone whose serial moved |
| `query_timeout_secs` | 3 | Bound on one lookup source read, including the retry after a serial change. A metadata round gets 30 s and a snapshot build 300 s; both are internal, not configurable |
| `max_connections` | 4 | Read pool size. The refresh task opens one extra dedicated connection for the change probe |
| `max_inflight_lookups` | 256 | Plugin total; split evenly across the plugin's lazy zones (at least one each); a snapshot zone takes no share and a zone not loaded at startup counts as lazy. A lookup over a zone's share is refused with `SERVFAIL` (counted as `rejectedInflight`), not queued; the connection pool bounds the database itself |
| `cache_size` | 4096 | Entries, plugin total, split across the plugin's lazy zones (a snapshot zone takes no share; a zone not loaded at startup counts as lazy). The default comes from the resolver field, so a multi-zone plugin should set it |
| `max_cache_bytes` | 268435456 | Bytes, plugin total, split across the plugin's lazy zones (same shares) |
| `max_stale_secs` | 3600 | Upper bound on serving an expired entry when the database is healthy but a refresh fails. During a confirmed source outage the bound is suspended and cached entries keep serving; see [sql-zones.md](sql-zones.md#availability-during-a-source-outage) |
| `min_cache_ttl_secs` | 0 | Floor on a positive or referral entry's lifetime |
| `negative_cache_ttl_secs` | unset | Cap on `NXDOMAIN`/`NODATA`: the negative TTL is `min(cap, SOA TTL, SOA MINIMUM)`, applied to both the wire SOA and the cache entry. Unset means the SOA's own values bound it |

`nameservers`, `dns_zone`, `server_addr`, `namespace`, `group` and
`service_pattern` are Nacos fields: validation rejects them on a SQL plugin,
because the apex `NS`/`SOA` are database rows, not config.

**Not served.** DNSSEC records are not synthesized or validated, and `AXFR`/`IXFR`
are answered `REFUSED` for every plugin (see "Validation" and
[architecture.md](architecture.md#sql-zones)).

Schemas, read-only access, the writer contract and availability:
[sql-zones.md](sql-zones.md).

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
lookups share it, so the marker is never served as a verdict and the source is
re-read when the entry expires, the zone epoch moves, or a near-expiry hit
spawns a background refresh. Every query for an unknown name still goes through
the rest of the chain.

Every plugin kind accepts `authoritative`. On a resolver, `false` hands upstream
`NXDOMAIN`/`NODATA` to the next plugin instead of answering it, so the name is
looked up by both; the response class stays external (`AA=0`, `RA=1`), a
non-negative upstream code such as `REFUSED` is still final, and a `native`
negative carries no SOA. Every kind defaults to `true`; `authoritative = false`
is the explicit opt-out. A chain no plugin answers still ends as `REFUSED`.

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
Nacos connection), `min_ttl <= max_ttl` for native/forward, forward
`upstream` entries parse as IP or IP:port, SQL `database_url` present with a
non-empty unique `zones` list (each a valid name) and no Nacos-only field,
`cache_size > 0`, and every other SQL limit above zero when given
(`min_cache_ttl_secs` defaults to 0 and is allowed; the scheme and the
PostgreSQL/MySQL database path and TLS stance are checked here, and sqlx opens
the database when the plugin is built); observability signal
ranges, profile duration/frequency, log level and endpoint format;
`xdp.cache_size > 0`, `xdp.negative_ttl > 0` and `xdp.attach_mode` is `auto` or
`manual` when the fast path is enabled; `control.listen_addr` is a valid IP
literal, `control.endpoints` is non-empty and contains only `mcp`, `healthz`
and `readyz` (no duplicates) when the control plane is enabled; every `[acl]`
`allow`/`deny` entry parses as an address or CIDR, compiled even when
`enabled = false`.

## Control plane

One HTTP listener whose exposed surface is chosen by `control.endpoints`;
disabled by default. `mcp` nests the JSON-RPC tools at `/mcp` over
Streamable HTTP — `get_status` (instance identity/uptime), `list_plugins`
(authority chain), `get_config` (TOML with secrets redacted) and
`get_runtime_status` (live signals sampled at call time, plus the current log
filter directives and the effective ACL policy) — plus three runtime controls.
`set_log_level` replaces or
resets the log filter of every enabled output (see
[observability.md](observability.md#runtime-log-level)). `set_acl` replaces or
restores the `[acl]` policy for the user-space path (`policy`, or
`"reset": true`) without touching the file. `flush_cache` purges
the DNS response caches: pass `names` (optionally `record_types`, default
`A/AAAA`, case-sensitive) or `all = true`. `strategy = "clear"` (default)
removes entries plugin-cache-first then XDP; `strategy = "refresh"` (requires
`names`) re-resolves each (name, type) in process to overwrite the entries.
Both reach a `sql` plugin's lazy per-zone caches as well as the
`native`/`forward` resolver caches; a snapshot zone holds immutable data, so
`flush_cache` is a no-op there — bump its serial to replace it. Nacos' naming
cache is not a response cache and is not touched. The Bearer
token guards this endpoint only. `healthz` is a
trivial liveness probe and `readyz` reports live runtime signals (per-zone Nacos
subscribed-name count, each `sql` plugin's per-zone stats — origin, serial,
mode (`lazy`/`snapshot`), epoch, the mode's nested block (cache/retired
counters or snapshot footprint/build/lookup counters) and the `sourceDown`
flag — and the XDP attach state); both are plain GET,
never require auth and always answer 200 — `readyz` is a report, not a verdict,
so deciding what counts as "not ready" stays with the operator or
doggy-dns-console. Full
contract: [crates/doggy-dns-control/README.md](../crates/doggy-dns-control/README.md).

`/mcp` accepts only the `Host` headers listed in `control.allowed_hosts`, so a
web page the operator's browser loads cannot drive the control port through DNS
rebinding. The default is the loopback set — `localhost`, `127.0.0.1` and `::1` —
because the listener binds loopback by default; add the node names or
`host:port` values a console reaches the node by. An **explicit**
`allowed_hosts = []` disables the check and accepts any `Host`; that is the
documented opt-out, not what an omitted field means. `control.token` is the only
guard on the mutating tools: when `[control]` serves `mcp` without a token the
server logs one startup `warn`, because any client that can reach the port can
then call `set_acl` (a single `{"policy":{"enabled":false}}` switches filtering
off) and read the ACL policy and the redacted configuration. Startup is not
refused — a loopback-only port with no token is a supported local setup — so set
a token whenever anything beyond trusted operators can reach the port.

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
The console's `Host` header must also be admitted by `[control].allowed_hosts`:
the default list is the loopback names, so a wildcard bind seen through its
egress IP needs that IP added (or an explicit empty list, which disables the
`Host` check). If the console reaches nodes through a different address (NAT,
reverse proxy), configure `MCP_ENDPOINTS` there.
