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
zones = ["nacos.local."]
# Optional apex NS set; the first entry becomes the SOA MNAME. Omit to keep
# apex NS queries at NODATA.
nameservers = ["ns1.example.com.", "ns2.example.com."]
# Nacos synthesizes records, so max_ttl is their exact TTL (default 6 s);
# on the resolver kinds the same field is a ceiling (default 300 s).
max_ttl = 6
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
# Optional pre-filter; omit to serve every zone in the database.
#zones = ["example.com.", "internal.example.com."]
#any = "minimal"                      # QTYPE=ANY: one RFC 8482 HINFO by default; "full" expands every RRset
#authoritative = true                 # plugin-level default, used only while a zone's metadata is unloaded;
#                                     # the per-zone zones.authoritative column decides once it loads (see below)
#metadata_refresh_interval_secs = 5   # change-probe interval; default 5
#query_timeout_secs = 3               # default 3
#max_connections = 4                  # default 4
#max_inflight_lookups = 256           # default 256, split across the plugin's lazy zones
#cache_size = 65536                   # default 65536, split across the plugin's lazy zones
#max_cache_bytes = 268435456          # default 256 MiB, split across the plugin's lazy zones
#max_stale_secs = 3600                # default 3600
#min_cache_ttl_secs = 0               # default 0
#negative_cache_ttl_secs = 300        # unset by default: no cap beyond the SOA's own

[[plugins]]
kind = "native"
enabled = true
#zones = ["corp.internal."]   # optional; omit to match every name
cache_size = 65536        # default 65536
min_ttl = 10              # seconds, default 10
max_ttl = 300             # seconds, default 300
authoritative = false     # forward below owns NXDOMAIN/NODATA; a negative is looked up twice

[[plugins]]
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53", "1.1.1.1:53"]   # IP or IP:port; port defaults to 53
#zones = ["."]            # optional; "." is the explicit catch-all
cache_size = 1024
min_ttl = 30
max_ttl = 600             # also caps the negative cache entry TTL and the emitted SOA's TTL
#authoritative = true     # default; false hands NXDOMAIN/NODATA to a later plugin

# Optional: iterative resolution from the root servers. Needs the `recursor`
# build feature (the published images include it) and a root hints file.
#[[plugins]]
#kind = "recursive"
#enabled = false
#roots = "/usr/share/dns/root.hints"   # IANA root hints from dns-root-data; required
#zones = ["."]             # optional; "." is the explicit catch-all
#cache_size = 131072       # response entries; default 65536
#min_ttl = 10              # seconds, default 10
#max_ttl = 300             # seconds, default 300; also caps the negative entry
#max_inflight_lookups = 1024  # in-flight recursion cap; overflow answers SERVFAIL
#worker_threads = 1        # dedicated recursion pool; unset shares the DNS workers
#case_randomization = true # DNS 0x20 anti-spoofing; default true for this kind
#authoritative = true      # default; false hands NXDOMAIN/NODATA to a later plugin

# Choosing between native, forward and recursive, and the topologies each
# implies: [resolvers.md](resolvers.md).

# Optional: client-region views over the SQL zones. See "Views" below.
#[[views]]
#name = "beijing"
#match_clients = ["10.1.0.0/16", "10.2.0.0/16"]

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

# Optional: Response Rate Limiting for authoritative UDP answers. Off by
# default; semantics and limits: "Response Rate Limiting (RRL)" below.
[rrl]
enabled = false
positive_per_second = 5   # per client prefix; 0 = unlimited
nodata_per_second = 5
nxdomain_per_second = 5
referral_per_second = 5
window_secs = 15          # burst capacity is rate * window_secs
slip = 2                  # 0 = drop every over-limit response; N = send
                          # every Nth over-limit response as TC=1, drop the rest
ipv4_prefix_len = 24
ipv6_prefix_len = 56
log_only = false          # count over-limit responses without suppressing them
exempt_clients = []       # CIDRs never limited
max_table_size = 200000   # hard cap on (prefix, category) buckets

# Optional: XDP kernel fast path (Linux, requires `--features xdp` build).
# Usage, semantics and limits: docs/xdp.md
[xdp]
enabled = false
interface = ""              # empty = XDP_INTERFACE env, else default-route interface
cache_size = 65536          # kernel cache entries; applied when the map is created
positive_ttl = 30           # seconds, default 30
negative_ttl = 30           # seconds, default 30
refresh_mode = "stale"      # "stale" replays an expired entry while one query
                            # refreshes it; "off" passes every expired query
refresh_lease_secs = 2      # one refresh leader per entry per lease, seconds
attach_mode = "auto"        # "auto" attaches at startup, "manual" loads only
pin_path = "/sys/fs/bpf/doggy-dns/dns_cache"
                            # the bpffs file is <pin_path>_v3; a restart reuses
                            # that map, so the path must not contain a dot
```

`listen_addr` (`[server]` and `[control]`) takes an IPv4 or IPv6 literal. IPv6 may
be written bare (`::1`, `::`) or bracketed (`[::1]`); `::` listens on all
interfaces. TLS and HTTPS reuse `[server].listen_addr` with their own port.

`cache_size` on `native`/`forward`/`recursive` bounds entries, not bytes:
hickory keeps the resolved messages and has no byte cap (`max_cache_bytes` is a
SQL-zone knob), so size it to the pod's memory. `min_ttl`/`max_ttl` clamp the
answer and negative TTLs.

At least one plugin must be enabled: a config with no `[[plugins]]`, or one whose
entries are all disabled, is rejected at startup. A name every enabled plugin
skips is answered `REFUSED`; the server does not claim it does not exist.
`authoritative = false` makes any plugin hand its negatives on; see
[Non-authoritative overlay zones](#non-authoritative-overlay-zones).

`zones` is the entry's match set; config order is the only precedence, and
matching is a label suffix (`evil-example.com.` is not inside `example.com.`).
Omit it (or use `["."]`) on a resolver to match every name; `nacos` requires a
non-empty list; `sql` uses it only as a pre-filter over the database set. Zone
names are trailing-dot FQDNs, canonicalized to lowercase, and exact duplicate
owner zones are rejected (SQL checks only the configured filter entries). Each
label is letters, digits and `-` (no `_`, `*`, or edge hyphens).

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
[benchmarks/cpu-affinity-report-2026-11-02.md](benchmarks/cpu-affinity-report-2026-11-02.md) insists on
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
the last record and every `A`/`AAAA` record before it, both families in one
tail. The k-th rotated response starts at the k-th address on one process-wide
cursor, so clients that use the first record spread across instances. Everything
ahead keeps its position: a `CNAME` stays ahead of the addresses it points at,
and no other record type is reordered, because only address records form the
interchangeable instance list rotation exists for. A tail shorter than two
records does not rotate and does not advance the cursor; an answer whose last
record is not an address (a trailing `RRSIG`, for example) is left alone. Set it
to `false` for the authority's own order on every query — useful when a client
or a test needs a stable answer set; authoritative deployments usually do.

Rotation happens in the handler, so every authority gets it and negatives and
the apex `SOA` are untouched. With the XDP fast path enabled, a cache hit
replays the order captured when the entry was written until its TTL expires;
startup logs one `warn` when both settings are on. See
[xdp.md](xdp.md#limitations--notes).

## ACL

`[acl]` is a listener-wide, user-space access-control policy. It covers UDP,
TCP, DoT and DoH and every opcode, and runs before the unsupported-opcode and
EDNS-version refusals. Matching order is `deny` → `allow` → `default`;
`action = "refuse"` answers `REFUSED` with `AA=0`/`RA=0`, while
`action = "drop"` sends nothing. A bare address means `/32` or `/128`.

When `[xdp]` is enabled, the policy is also written into the kernel ACL maps:
UDP IPv4/IPv6 queries are filtered before the cache, `drop` becomes `XDP_DROP`,
and a plain-query-shaped packet is answered with a kernel `REFUSED`; that
includes non-`QUERY` opcodes, matching the userspace ACL-first order. EDNS/TSIG
and malformed UDP reach userspace. The kernel copy is rebuilt on every
`set_acl`/`reset`; while it is being rebuilt,
and after a failed map write, `bypass_cache` sends allowed IPv4 and IPv6
traffic to userspace instead of the cache, so the userspace policy gates it (a
WARN is logged). If the very first write (the disable) fails, the kernel keeps
its previous header, so the previous kernel policy stays in force until a later
sync succeeds. Runtime changes through the MCP `set_acl` tool are process state
only: they do not modify this file and do not survive a restart.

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
with both on the kernel copy is what gates UDP before the cache. The policy's
counters (`denied`, `dropped`) count user-space decisions only; kernel
refusals and drops are counted separately as
`dns.xdp.queries{result=acl_refused}` and `{result=acl_dropped}`.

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

## Response Rate Limiting (RRL)

`[rrl]` bounds the amplification an authoritative answer can produce when a
spoofed source address points a flood at a victim. It is opt-in and enforced in
userspace, plus in the kernel for XDP cache hits. It charges the authoritative
UDP response shapes an attacker can
use — positive, NODATA, `NXDOMAIN` and referral — by the masked client prefix
and category, so every client in one `/24` (or `/56`) shares a bucket.

Each bucket holds `rate * window_secs` responses and refills at `rate` per
second. `0` per second means unlimited for that category. Over the limit, `slip = 0`
drops every response; `slip = N` sends a truncated (`TC=1`) response with the
original RCODE and AA/RA flags, empty sections and the request's echoed OPT
for every Nth over-limit response, and drops the rest. A legitimate client
retries over TCP; a spoofed victim gets nothing. The slip counter restarts
when a response is served. `log_only = true` records every over-limit verdict
(and exports `dns.rrl.limited`) without suppressing anything, so rates can be
tuned against real traffic first.

`exempt_clients` is a CIDR list (same syntax and IPv4-mapped rule as `[acl]`);
a client inside one is never charged. `max_table_size` caps the number of
`(prefix, category)` buckets: at the cap one arbitrary bucket is evicted, so a
flood of new spoofed prefixes cannot grow memory without bound. Prefixes,
`window_secs`, `max_table_size` and every exempt CIDR are validated at startup
even when `enabled = false`, and unknown keys are a parse error.

Not covered: TCP, DoT and DoH; recursive (`native`/`forward`/`recursive`) and
overlay answers; early errors (`FORMERR`, `NOTIMP`, `BADVERS`, ACL
`REFUSED`/drops);
and the in-process `flush_cache` refresh. A referral is charged by response
shape, so a delegation served by an overlay zone (`authoritative = false`) is
still charged; only an overlay's positive answer is exempt. A limited response
is never written to the XDP cache, so it cannot be replayed later.

With `[xdp]` enabled, kernel cache hits are charged too, from the policy above.
The entry stores its category at write time (including while RRL is disabled, so
a later `set_rrl` covers existing entries). The kernel keeps a per-CPU bucket
keyed by masked prefix and category, and its bucket map has a fixed cap (a BPF
map cannot be resized), so `max_table_size` bounds the userspace table only. The
two tables are separate (budgets add) and the per-CPU split makes the kernel
rate an approximation. The category is frozen until the entry expires or
`flush_cache` clears it.

`[rrl]` is replaceable at runtime through the MCP `set_rrl` tool (`reset`
restores the startup policy). The change is process state, not the file; it
swaps the userspace limiter and the kernel config/exempt tries in one call. A
failed kernel sync is logged: once the disable write has succeeded the kernel
side stays disabled (cache hits are not throttled) until a later sync succeeds;
if even that write fails the kernel keeps its previous config. Userspace keeps
enforcing every response that reaches it either way.

## SQL zones

`kind = "sql"` serves zones from SQLite, PostgreSQL 15+ or MySQL 8.4, chosen
by `database_url`. The database's `zones` table owns the served set; the
plugin-level `zones` list is only a pre-filter. A new row is served after the
next metadata round; a deleted row's handler is dropped and its names answer
`SERVFAIL` until the row returns. Each row carries the SOA, the zone mode
(`authoritative`, `0`/`1`, default `1`) and `load_mode`; `names`, `rrsets` and
`records` hold the data as hickory wire blobs. Routing uses the longest served
suffix, so neither config nor database row order matters. An authoritative zone
answers an unknown in-zone name with `NXDOMAIN`; a row with `authoritative = 0`
is an overlay and hands negatives on (see "Non-authoritative overlay zones").
`load_mode = "lazy"` reads on a cache miss; `"snapshot"` loads the whole zone
into memory and rebuilds it when the serial moves. A load-mode flip needs a
serial bump like any other zone change.

| Field | Default | Meaning |
|-------|---------|---------|
| `database_url` | required | `sqlite:`/`sqlite://` URL or a file path; `postgres://`/`postgresql://`; `mysql://`. Any other `scheme://` is rejected when the config is parsed, and so is a PostgreSQL/MySQL URL with no database path or one that asks for TLS. Opened read-only |
| `zones` | optional | Pre-filter: only database zones whose origin is listed are served. Omit (or `[]`) to serve every zone in the database. The database's `zones` table remains the authority; a listed origin with no row is ignored with one `warn` |
| `authoritative` | `true` | Plugin-level default, used only for a configured zone whose metadata is not loaded (database unavailable at startup). Once loaded, each zone's own `zones.authoritative` column decides; see "Non-authoritative overlay zones" |
| `metadata_refresh_interval_secs` | 5 | How often the change signal is polled: `PRAGMA data_version` on SQLite, a manifest `SELECT` of every served zone's serial/mode on PostgreSQL/MySQL. A change re-reads every zone's SOA and cut list, and rebuilds a snapshot zone whose serial moved |
| `query_timeout_secs` | 3 | Bound on one lookup source read, including the retry after a serial change. A metadata round gets 30 s and a snapshot build 300 s; both are internal, not configurable |
| `max_connections` | 4 | Read pool size. The refresh task opens one extra dedicated connection for the change probe |
| `max_inflight_lookups` | 256 | Plugin total, split across the lazy zones (see below). A lookup over a zone's share is refused with `SERVFAIL` (counted as `rejectedInflight`), not queued; the connection pool bounds the database itself |
| `cache_size` | 65536 | Entries, plugin total, split across the lazy zones (see below). The default comes from the resolver field, so a multi-zone plugin should set it |
| `max_cache_bytes` | 268435456 | Bytes, plugin total, split across the lazy zones (same shares) |
| `max_stale_secs` | 3600 | Upper bound on serving an expired entry when the database is healthy but a refresh fails. During a confirmed source outage the bound is suspended and cached entries keep serving; see [sql-zones.md](sql-zones.md#availability-during-a-source-outage) |
| `min_cache_ttl_secs` | 0 | Floor on a positive or referral entry's lifetime |
| `negative_cache_ttl_secs` | unset | Cap on `NXDOMAIN`/`NODATA`: the negative TTL is `min(cap, SOA TTL, SOA MINIMUM)`, applied to both the wire SOA and the cache entry. Unset means the SOA's own values bound it |
| `any` | `"minimal"` | How `QTYPE=ANY` is answered at an existing name: `"minimal"` returns one synthesized `HINFO` (`RFC8482`, empty OS, TTL 300), and a CNAME still answers ANY, so a small query cannot expand every RRset; `"full"` expands every RRset at the name (still under the per-lookup caps). A missing name stays `NXDOMAIN` either way |

The three cache/in-flight totals are split evenly across the lazy zones (at
least one unit each). A snapshot zone takes no share, a zone not loaded at
startup counts as lazy, and adding a lazy zone at runtime (or a lazy/snapshot
flip) re-splits every share and rebuilds those handlers, restarting their
caches, epochs and per-zone counters. A deleted zone's tombstone keeps no share.

`nameservers`, `server_addr`, `namespace`, `group` and
`service_pattern` are Nacos fields: validation rejects them on a SQL plugin,
because the apex `NS`/`SOA` are database rows, not config. `any` is the
reverse: only the `sql` kind reads it today, and validation rejects it on a
kind that does not support it. `upstream` is forward-only and `min_ttl` takes
effect only on a resolver (`native`/`forward`/`recursive`); `max_ttl` also
serves as the Nacos record TTL (default 6 s), while `sql` rejects both TTL
knobs. Every kind accepts `zones`.

**Not served.** DNSSEC records are not synthesized or validated, and `AXFR`/`IXFR`
are answered `REFUSED` for every plugin (see "Validation" and
[architecture.md](architecture.md#sql-zones)).

Schemas, read-only access, the writer contract and availability:
[sql-zones.md](sql-zones.md).

## Resolvers (native / forward / recursive)

The three resolver kinds sit at the end of the chain: they never own a zone,
answer `AA=0`/`RA=1`, and take whatever an earlier plugin skips. Choosing one,
the shared negative/failure semantics and the topologies each implies:
[resolvers.md](resolvers.md).

| Field | Default | Meaning |
|-------|---------|---------|
| `upstream` | required on `forward` | One or more `IP` or `IP:port` servers; the port defaults to 53 and both UDP and TCP use it |
| `roots` | required on `recursive` | Path to an IANA root hints file (the `dns-root-data` `named.root`). A missing, unreadable or address-free file aborts startup |
| `case_randomization` | `true` on `recursive` | DNS 0x20 QNAME case randomization, verified on the reply. `false` is the escape hatch for servers that lowercase the question |
| `worker_threads` | unset on `recursive` | Unset runs recursion on the DNS worker runtime; N builds a dedicated N-thread pool (`doggy-dns-recursive`) for that plugin. `cpu_affinity` does not apply to that pool |
| `max_inflight_lookups` | `1024` on `recursive`, `256` on `sql` | Shared with SQL. On `recursive` it is a hard cap with no queue: a lookup over it answers `SERVFAIL` immediately. On `sql` it is a plugin total split across the lazy zones |
| `cache_size` | `65536` | Response entries, not bytes. On `sql` it is a plugin total split across the lazy zones |
| `min_ttl` / `max_ttl` | `10` / `300` s | Clamp positive entries and the negative entry; `max_ttl` also caps the SOA carried on a `forward`/`recursive` negative |
| `zones` | empty (every name) | Optional name scope; `.` is the explicit catch-all |
| `authoritative` | `true` | `false` hands `NXDOMAIN`/`NODATA` to a later plugin instead of answering them |

`recursive` exists only in a binary built with the `recursor` cargo feature
(`cargo build --features recursor`); every published image variant includes
it, and a config with that kind on a binary built without it fails at startup
with an error that names the feature. DNSSEC is not validated and DO is not
forwarded on any resolver kind (see
[resolvers.md](resolvers.md#shared-semantics)).

### Recursive resolver bounds

Hickory's recursion internals add fixed bounds that are not configurable. They
are also the amplification ceiling for one client query:

| Bound | Value |
|-------|-------|
| Per-upstream-request timeout | 5 s |
| Retries per upstream request | 2 |
| Concurrent upstream requests per query | 1 |
| Upstream queries per client query | 200 |
| Recursion depth | 24 |
| CNAME chain | 64 lookups |
| Glueless NS follows | 5 |
| Root NS transport | UDP with TCP fallback |

doggy-dns adds one fixed bound of its own: **one recursive lookup has a 20 s
deadline**, after which the in-flight recursion is aborted and the query
answers provisional `SERVFAIL`. The deadline, not the upstream bounds, is what
caps how long a `max_inflight_lookups` permit can be held.

## Views

BIND-style views: the same SQL zones answer different records depending on the
client's source address. `default` is the implicit baseline; a view stores only
override rows. A non-empty list requires an enabled `sql` plugin.

```toml
[[views]]
name = "beijing"
match_clients = ["10.1.0.0/16", "10.2.0.0/16"]

[[views]]
name = "shanghai"
match_clients = ["10.3.0.0/16"]
```

`name` is `[a-z0-9_-]{1,63}`, unique, with `default` reserved; `match_clients`
takes one or more addresses/CIDRs in `[acl]` syntax, at most 4096 rules in total
across every view. Selection, merging, the XDP cache and `flush_cache`:
[views.md](views.md).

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

The authority keeps no instance cache of its own: every answer is the client's
naming cache. An empty cache read is a miss, not a `NODATA`. A cache entry
loaded from a previous run serves names during a start-up outage;
`emergency_start` lets the process start and bind DNS while the registry is
unreachable. A failed or timed-out lookup answers `SERVFAIL` rather than
`NXDOMAIN`, so an outage is not negative-cached. The source-selection table, the
ledger and the SDK behaviour are in
[architecture.md#nacos-integration](architecture.md#nacos-integration).

`service_pattern` selects which names may reach Nacos. A configured pattern is a
regex wrapped in whole-name anchors (`order-service` therefore cannot match
`legacy-order-service`), matched case-sensitively against the service name as
the query asks for it — a `LowerName` label run, so already lowercase, and a
pattern with capitals in it selects nothing. The service name is everything
above the configured zone, so a dotted service is one joined name. With the field
omitted, the built-in rule
accepts the same names as `[A-Za-z0-9_-]+` (bare application names) without
running a regex; it rejects dotted identifiers (`com.foo.Bar`), non-ASCII names
and the `DEFAULT_GROUP@@order` form. A name the filter rejects is never
subscribed or fetched, and since the authority owns its zone, querying it
answers `NXDOMAIN` rather than falling through to
`native`/`forward`/`recursive`.

The query that first answers a name also subscribes it; later pushes and the
periodic refresh keep the cache current, so a service registered after start
needs no scan. Instance lookups that reach Nacos are bounded at three seconds;
a cache read taken *instead of* a lookup is bounded at 50 milliseconds. A
disconnected initial subscribe fails fast inside the SDK, and the 50 ms bound
still covers a ready connection whose request hangs. Three failures in a row
open a 30-second backoff window: while it is open, an unledgered name is served
from the cache or refused with `SERVFAIL` without waiting on the registry, and
cached names keep serving. These bounds, the threshold and the window are
constants, not config.

Empty-push protection is disabled, so a service losing its last instance
empties the client's cache instead of continuing to answer the old address. A
known service with no healthy/enabled instance also answers `NXDOMAIN`:
`get_all_instances` returns an empty list for both that case and an unknown
name.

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
enabled; plugin rules — at least one enabled plugin (a config with no
`[[plugins]]` at all is rejected, and so is one whose entries are all disabled),
Nacos `server_addr`/`namespace`/`group` present with a
non-empty `zones` list (each a trailing-dot FQDN), optional `nameservers`
syntactically valid,
unique and only on zone-owning plugins, `service_pattern` non-blank when given (its
regex syntax is judged when the plugin is built, which aborts startup before any
Nacos connection), optional `zones` on native/forward/recursive (a root `.` is
allowed there only), exact zone duplicates across enabled owners rejected,
`min_ttl <= max_ttl` for native/forward/recursive, forward
`upstream` entries parse as IP or IP:port, `recursive` `roots` present and
non-blank with `cache_size`, `max_inflight_lookups` and `worker_threads` above
zero when given, a field of another kind rejected on every entry (`upstream`
on a `recursive` entry, `roots`/`case_randomization`/`worker_threads` on
another kind; `max_inflight_lookups` is shared by `sql` and `recursive`, so
both accept it), SQL `database_url` present with an
optional `zones` pre-filter (each a valid name) and no field of another kind,
`cache_size > 0` when given, and every other SQL limit above zero when given
(`min_cache_ttl_secs` defaults to 0 and is allowed; the scheme and the
PostgreSQL/MySQL database path and TLS stance are checked here, and sqlx opens
the database when the plugin is built); observability signal
ranges, profile duration/frequency, log level and endpoint format;
`xdp.cache_size > 0`, `xdp.positive_ttl > 0`, `xdp.negative_ttl > 0`, and
`xdp.refresh_lease_secs` is between 1 and 3600 when the mode is `stale`, when
the fast path is enabled; `xdp.refresh_mode` and `xdp.attach_mode` are serde
enums, so an unknown value fails at parse time rather than here;
`control.listen_addr` is a valid IP literal, `control.endpoints` is non-empty
and contains only `mcp`, `healthz` and `readyz` (no duplicates) when the
control plane is enabled; every `[acl]`
`allow`/`deny` entry parses as an address or CIDR, compiled even when
`enabled = false`; every `[rrl]` prefix length is in range, `window_secs` and
`max_table_size` are above zero, and each `exempt_clients` entry parses as an
address or CIDR, also compiled even when `enabled = false`; every `[[views]]`
entry compiles — name shape and uniqueness, at least one address or CIDR, no
block claimed twice, no reserved or colliding id — and a non-empty `views` needs an enabled
`sql` plugin.

Parse-time strictness: unknown top-level keys and unknown keys inside `[acl]`,
`[rrl]`, `[[plugins]]` and `[[views]]` entries are rejected, so a misspelled
section (for example `[[view]]`) fails to load instead of being silently
ignored.

## Control plane

One HTTP listener whose exposed surface is chosen by `control.endpoints`;
disabled by default. `mcp` nests the JSON-RPC tools at `/mcp` over
Streamable HTTP — `get_status` (instance identity/uptime), `list_plugins`
(authority chain), `get_config` (TOML with secrets redacted) and
`get_runtime_status` (live signals sampled at call time, plus the current log
filter directives and the effective ACL and RRL policies) — plus four runtime
controls. `set_log_level` replaces or
resets the log filter of every enabled output (see
[observability.md](observability.md#runtime-log-level)). `set_acl` replaces or
restores the `[acl]` policy for the user-space path (`policy`, or
`"reset": true`) without touching the file. `set_rrl` does the same for
`[rrl]`, and with XDP on it rewrites the kernel config and exempt tries in the
same call. `flush_cache` purges
the DNS response caches: pass `names` (optionally `record_types`, default
`A/AAAA`, case-sensitive) or `all = true`. `strategy = "clear"` (default)
removes entries plugin-cache-first then XDP; `strategy = "refresh"` (requires
`names`) re-resolves each (name, type) in process to overwrite the entries, and
its optional `view` selects the view to resolve through (see
[views.md#control-plane](views.md#control-plane); omitted is `default`).
Both reach a `sql` plugin's lazy per-zone caches as well as the
`native`/`forward` resolver caches; a snapshot zone holds immutable data, so
`flush_cache` is a no-op there — bump its serial to replace it. A `recursive`
cache is rebuilt only by `all = true`: a name-scoped `clear` or `refresh`
declines to touch it (a targeted flush would cold-start the whole cache), so
the layer is absent from `resolvers_flushed` for a name-scoped call and
present for `all`, and an entry re-resolves when its TTL expires. Nacos' naming
cache is not a response cache and is not touched. The Bearer
token guards this endpoint only. `healthz` is a
trivial liveness probe and `readyz` reports live runtime signals (per-zone Nacos
subscribed-name count, each `sql` plugin's per-zone stats — origin, serial,
mode (`lazy`/`snapshot`), epoch, the mode's nested block (cache/retired
counters or snapshot footprint/build/lookup counters) and the `sourceDown`
flag — each recursive plugin's `recursive[<index>]` block (see
[resolvers.md](resolvers.md#recursive)) and the XDP attach state); both are
plain GET,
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
then call `set_acl` or `set_rrl` (a single `{"policy":{"enabled":false}}`
switches either off) and read the policies and the redacted configuration. Startup is not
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
