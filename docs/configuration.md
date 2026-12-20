# Configuration Reference

TOML-based. Default path: `config/doggy-dns.toml` (or pass as CLI arg).
Part of [README](../README.md); see also [observability.md](observability.md),
[architecture.md](architecture.md), and [xdp.md](xdp.md).

## Full reference

```toml
[server]
listen_addr = "0.0.0.0"
port = 15353              # 1..65535, shared by UDP, TCP and XDP
tcp_timeout = 10          # seconds, default 10
shutdown_timeout = 5      # seconds, default 5
worker_threads = 1        # default 1 (suitable for DaemonSet, one per node)
#reuseport_listen_num = 1 # UDP receive paths; default 1. Sockets and the TCP
                          # listener bind with SO_REUSEPORT on Linux, so a
                          # restart overlaps the previous process. Above 1 is
                          # Linux-only; recommended: physical core count.
#cpu_affinity = [0, 2, 4, 6] # one core per worker thread; see "CPU affinity".

[response]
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

# Optional OTLP export. See docs/observability.md for per-signal settings.
[observability]
#log_format = "text"      # stdout log format: "text" (default) or "json"
enabled = false

# Plugins are evaluated in order. First Break wins; Continue is a fallback.
[[plugins]]
name = "services"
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
#name = "catalog"
#kind = "sql"
#enabled = false
# Pick one DSN: SQLite (opened read-only), PostgreSQL, or MySQL 8.4 LTS.
#database_url = "sqlite:///var/lib/doggy-dns/zones.db"
#database_url = "postgres://doggy:doggy@127.0.0.1:5432/doggy"
#database_url = "mysql://doggy:doggy@127.0.0.1:3306/doggy"
# Optional pre-filter; omit to serve every zone in the database.
#zones = ["example.com.", "internal.example.com."]
#any = "minimal"
# See the SQL zones table below for cache, TTL and concurrency settings.

[[plugins]]
name = "system"
kind = "native"
enabled = true
#zones = ["corp.internal."]   # optional; omit to match every name
cache_size = 65536        # default 65536
min_ttl = 10              # seconds, default 10
max_ttl = 300             # seconds, default 300
authoritative = false     # forward below owns NXDOMAIN/NODATA; a negative is looked up twice

[[plugins]]
name = "fallback"
kind = "forward"
enabled = true
upstream = ["8.8.8.8:53", "1.1.1.1:53"]   # IP or IP:port; port defaults to 53
#zones = ["."]            # optional; "." is the explicit catch-all
cache_size = 1024
min_ttl = 30
max_ttl = 600             # also caps the negative cache entry TTL and the emitted SOA's TTL
#authoritative = true     # default; false hands NXDOMAIN/NODATA to a later plugin

# Optional: iterative resolution from the root servers.
#[[plugins]]
#name = "iterative"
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

# Optional: [[views]] requires an enabled SQL plugin. See Views below.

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

# Optional: Response Rate Limiting for client UDP answers. Off by
# default; semantics and limits: "Response Rate Limiting (RRL)" below.
[rrl]
enabled = false
positive_per_second = 5   # per client prefix; 0 = unlimited; max 1,000,000
nodata_per_second = 5
nxdomain_per_second = 5
referral_per_second = 5
errors_per_second = 5
all_per_second = 0
bytes_per_second = 0
window_secs = 15          # burst capacity is rate * window_secs
slip = 2                  # 0 = drop every over-limit response; N = send
                          # every Nth over-limit response as TC=1, drop the rest
ipv4_prefix_len = 24
ipv6_prefix_len = 56
log_only = false          # count over-limit responses without suppressing them
exempt_clients = []       # CIDRs never limited
max_table_size = 200000   # cap on prefix rows; XDP sizes its map at load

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
                            # The loader adds _vN (cache format version).
                            # bpffs paths must not contain a dot.
```

`listen_addr` (`[server]` and `[control]`) takes an IPv4 or IPv6 literal. IPv6 may
be written bare (`::1`, `::`) or bracketed (`[::1]`); `::` listens on all
interfaces. `server.port` must be nonzero because UDP, TCP and XDP share the
configured port. `control.port = 0` lets the OS select a management port.
TLS and HTTPS reuse `[server].listen_addr` with their own port.

Give every `[[plugins]]` entry a unique, nonblank `name`, including disabled
entries. Names are case-sensitive and remain stable when entries move.
For example, `name = "fallback"` on a forward resolver produces the authority
label `forward[fallback]` in logs, metrics, diagnostics and cache results.
Use stable names to keep metric series bounded. When upgrading, add names to
existing configurations and update dashboards that used numeric indices.

Enable at least one `[[plugins]]` entry. A query skipped by every entry
returns `REFUSED`. See [overlay policy](#non-authoritative-overlay-zones).

`zones` is the entry's match set; config order is the only precedence, and
matching is a label suffix (`evil-example.com.` is not inside `example.com.`).
Omit it (or use `["."]`) on a resolver to match every name; `nacos` requires a
non-empty list; `sql` uses it only as a pre-filter over the database set. Zone
names are trailing-dot FQDNs, canonicalized to lowercase, and exact duplicate
owner zones are rejected (SQL checks only the configured filter entries). Each
label is letters, digits and `-` (no `_`, `*`, or edge hyphens).

For migration, move `server.rotate_answers` to `response.rotate_answers` and
`middleware.log_format` to `observability.log_format`. Remove the former
`[remote_config]` block.

## Nacos runtime configuration

Use `[config] source = "nacos"` for a locally managed bootstrap and one
complete runtime document from Nacos Config. The default source is `"local"`.
This setting is independent of `kind = "nacos"`, which uses Nacos Naming for DNS data.

1. Publish [runtime.toml](../examples/deploy/nacos-config/runtime.toml) as
   `doggy-runtime.toml` in group `DNS` and namespace `public`.
2. Mount [bootstrap.toml](../examples/deploy/nacos-config/bootstrap.toml) locally.
   Set `NACOS_SERVER_ADDR` (for example `127.0.0.1:8848`) and `DNS_UPSTREAM`
   (for example `10.0.0.53:53`) in the daemon environment.
3. Give each instance an absolute, private, persistent `cache_dir` (0700).
   Start `doggy-dns /path/to/bootstrap.toml`. Keep the same file path and
   state volume across restarts.

| File | Allowed top-level keys |
|---|---|
| Local bootstrap | `config`, `server`, `control`, `observability`, `xdp` |
| Nacos runtime | `response`, `middleware`, `acl`, `rrl`, `views`, `plugins` |

Cross-boundary fields fail even when set to defaults. All five example
`[config.nacos]` fields are required. The SDK parses `server_addr`. For example, use
`nacos-a:8848,nacos-b:8848` for two servers. Specify the Nacos base port
(usually 8848). Allow the SDK to reach its gRPC port (base + 1000, usually
9848). Configuration access uses only the Nacos SDK `ConfigService`.
Use a trusted network with a server that allows unauthenticated SDK access.
The runtime document limit is 8 MiB. Nacos configuration and Nacos plugins
require a binary built with the default `nacos` cargo feature.

Like Nacos Naming, Config uses the SDK's environment-first settings and
loads its disk cache at startup by default. Keep the SDK cache private.
`NACOS_CLIENT_CACHE_DIR` selects its location independently of the LKG
directory. The SDK can persist rejected documents, including secrets.
`NACOS_CLIENT_CACHE_KIND=none` disables SDK disk storage for both services.

The daemon initializes observability from the local bootstrap before the first
Nacos request, so SDK connection and timeout logs reach the configured log
outputs. It validates the first document returned by `get_config`. This can
be an older disk snapshot even when Nacos is reachable. After binding DNS it
registers a listener on the same SDK `ConfigService` and reads again.
Notifications, SIGHUP and the SDK's own periodic reconciliation update the
running version with the latest document visible to that service. Once subscribed, reads
can use the SDK's in-memory snapshot while the gRPC connection recovers.
Changing the bootstrap requires restart. The [local reload](#local-reload)
field matrix applies online, including restart-only ACL, RRL and view changes.
Omitted runtime fields return to their defaults. Rejection preserves the
running version and the last-known-good file.

### Restart and recovery

A valid SDK document takes precedence, including a rollback. At cold start,
any read failure, timeout, empty or oversized document, TOML parse error,
failed environment expansion or configuration validation error triggers a
second attempt with the same source's last-known-good document (LKG), with
**no age limit**. It must pass validation against the current bootstrap.
Startup stops when no valid LKG exists or plugin construction fails. Online
failures preserve the running version and bootstrap.

The LKG directory under `cache_dir` is keyed by the exact bootstrap values
of `server_addr`, namespace, group and data ID after `${ENV_VAR}` expansion.
Reordering addresses or changing case or spacing selects a different LKG.
The SDK resolves its own environment overrides independently.
Changing only `NACOS_CLIENT_SERVER_ADDRESS`, `NACOS_CLIENT_ENDPOINT` or
`NACOS_CLIENT_NAMESPACE` leaves the LKG key unchanged. If an override
switches clusters or tenants, update the bootstrap or use a separate
`cache_dir` to avoid loading the previous source's configuration.

The 0600 file `last-known-good.toml` starts with `format_version`, `source_id`,
`applied_at` and `content_hash` lines, a `---` marker line, then the accepted
unexpanded runtime TOML, which may include literal credentials. Environment
references resolve again at startup. A missing or corrupt LKG cannot be used.
Integrity hashes detect damage and provide no authentication.

An asynchronous writer saves only accepted versions. A crash before the
atomic replacement can leave an older LKG. Keep the volume private and check
`/readyz` under `signals.config` for `available`, `rejected`, `lkgActive`
and `persisted`. The `available` flag reports whether the last SDK read
succeeded. It can remain true during a disconnect when the SDK serves a
snapshot. Offline nodes cannot observe revocations. During emergency
revocation also secure their state volumes and network access.

## Local reload

Replace the local TOML file atomically and send `kill -HUP <pid>`. The daemon
reads the path supplied at startup, expands environment references and
validates the entire file. Check the log for `configuration reload applied`,
`unchanged`, `rejected` (invalid, unbuildable or unsupported candidate) or
`failed` (a remote source read or subscription error). An invalid, unbuildable
or unsupported change leaves the previous configuration active, including its
MCP representation.
Fix the file before restarting. There is no automatic file watcher.

| Change | Effect |
|---|---|
| Plugin order | Reuse named instances and their caches in the new order |
| `response.rotate_answers`, `middleware.logging` | Replace the query policy and keep the rotation cursor |
| Native and forward entries | Add, remove, enable, disable or replace them. Changes to upstream, TTL bounds or cache size replace only the affected resolver |
| Resolver `zones` or `authoritative` | Update routing and negative handling while keeping the resolver |
| Nacos `zones`, `authoritative`, `nameservers`, `max_ttl` | Keep the naming client, subscriptions and backoff |
| SQL `metadata_refresh_interval_secs` | Adjust the existing poller from its last completion, preserving connections, caches and zone state |
| `acl`, `rrl` | Validate and publish the new baseline. Runtime `set_acl`/`set_rrl` overrides stay active; reset restores the latest baseline. Kernel maps rebuild behind a bypass |
| `views` | Recompile source rules. A `match_clients`-only change keeps view IDs and SQL data; declared view changes prepare affected SQL metadata/snapshots before publication and rebuild the kernel view tries |

Renaming an active plugin counts as removal and addition. Active SQL, Nacos
and recursive backends must keep their names and kinds. Other changes to
these backends, listeners, logging format, observability, control and XDP
settings require restart. Existing runtime overrides survive reload.

With XDP enabled, an ACL, RRL or view change installs a kernel bypass before
the new userspace snapshot is published. A failed initial bypass write rejects
the whole reload and keeps the previous policy. A map rebuild failure after
publication leaves traffic on the userspace path and retries the latest policy
in the background.

The authenticated MCP `reload_config` tool triggers the same source read with
`dry_run = true` to inspect the field plan and `expected_generation` to reject a
stale commit. The expected generation is checked before acting and again before
publication; a change during preparation, such as an override write, reports
`superseded` without publishing. Local reads, candidate preparation, MCP waits
and kernel policy writes are time-bounded, and one reload attempt has an
overall budget across remote retry rounds, so one slow backend cannot stall the
single reload loop indefinitely. `get_reload_status` and `/readyz` under
`signals.reload` report
source, loaded-from, generation, last result, remote success/applied time,
in-progress, persisted, kernel-pending, effective overrides and the last
redacted error. Generation starts at 1 and increases only on an effective
publication or runtime override change.

A query in progress may finish with the old chain. XDP entries, including
late writes from those queries, keep their normal TTL and stale behavior.
Repeated refresh failures may retain stale answers indefinitely. To remove
old entries promptly, let earlier queries finish and use
[`flush_cache`](../crates/doggy-dns-control/README.md#flush_cache).

## CPU affinity

Set one unique core ID per DNS worker. For example, `worker_threads = 4`
and `cpu_affinity = [0, 2, 4, 6]` put workers 0–3 on the even-numbered cores.
The management runtime and dedicated recursion pools remain unpinned.

Linux, Android, Windows and BSD enforce a core mask. Apple platforms treat
affinity as a placement hint and may reject it. Check startup logs and verify
placement on Linux with `taskset -p` or `ps -o psr`. Keep the load generator on
separate cores when [benchmarking affinity](benchmarks/cpu-affinity-report-2026-11-02.md).

## Answer rotation

`rotate_answers = true` (default) rotates the trailing run of A and AAAA
records together by one position per response on a process-wide cursor.
Earlier records such as CNAME stay in place. A tail shorter than two addresses
leaves the order and cursor unchanged. Set `false` to keep authority order.

[XDP hits](xdp.md#limitations--notes) repeat the order captured at insertion.
Startup warns when both features are enabled.

## ACL

`[acl]` is a listener-wide, user-space access-control policy. It covers UDP,
TCP, DoT and DoH and every opcode, and runs before the unsupported-opcode and
EDNS-version refusals. Matching order is `deny` → `allow` → `default`;
`action = "refuse"` answers `REFUSED` with `AA=0`/`RA=0`, while
`action = "drop"` sends nothing. A bare address means `/32` or `/128`.

Write IPv4 rules as IPv4. The server normalizes mapped client addresses to
IPv4 and rejects mapped IPv6 rules such as `::ffff:10.0.0.0/104`. Use
`10.0.0.0/8` instead. [Validation](#validation) also covers disabled policies.

[`set_acl`](../crates/doggy-dns-control/README.md#set_acl) replaces the entire
policy until restart or reset. Include `enabled = true` to enforce it.
[XDP](xdp.md#how-it-works) filters UDP before cache lookup and counts kernel
decisions separately. A failed initial disable write leaves the previous
kernel policy active. After a successful disable, allowed traffic goes to
userspace until synchronization succeeds.

### ACL limits

UDP source addresses can be spoofed. Use [RRL](#response-rate-limiting-rrl)
and network controls as well. Behind a proxy, enforce client rules there
because the DNS listener sees the proxy address.

Hickory can send `FORMERR` for undecodable packets before dispatch. For
requests reaching the handler, `drop` sends no DNS reply. UDP times out,
TCP and DoT stay open until timeout, and DoH resets the HTTP/2 stream.

Internal [cache refresh](../crates/doggy-dns-control/README.md#flush_cache)
bypasses the ACL and exposes its answers to the MCP caller.

## Response Rate Limiting (RRL)

Enable `[rrl]` to limit outgoing client UDP responses by masked source prefix.
Authoritative, overlay and resolver answers share the same positive, NODATA,
NXDOMAIN and referral buckets. A CNAME chain uses the target verdict. Protocol
errors, refusals (including ACL), unhandled queries and SERVFAIL share
`errors_per_second` (default 5). Excess errors drop without a TCP retry hint.

Two additional limits default to zero (off). `all_per_second` covers every
category including those with an unlimited category rate. `bytes_per_second`
accepts a u32 DNS payload rate, excluding IP and UDP headers. Userspace measures
the candidate only when this budget is enabled. It counts the wire fields
directly for empty responses and simple address answers, and uses the DNS
encoder when compression affects the length. Both paths reserve
the full candidate size even for a slip. A suppressed reply spends no aggregate
budget. Exhausting either aggregate budget drops the response even with slip.
A configured byte window must fit at least one expected answer per active CPU
on the kernel path. Rates apply independently in kernel and userspace.

Each bucket holds `rate * window_secs` responses and refills at `rate` per
second. `0` per second means unlimited for that category, and a configured rate
above 1,000,000 responses per second fails validation. For non-error category limits, `slip = 0`
drops every response; `slip = N` sends a truncated (`TC=1`) response with the
original RCODE and AA/RA flags, empty sections and the request's echoed OPT
for every Nth over-limit response, and drops the rest. A legitimate client
can retry over TCP. The slip counter restarts
when a response is served. `log_only = true` records every over-limit verdict
(and exports `dns.rrl.limited`) without suppressing anything, so rates can be
tuned against real traffic first. Both limiters simulate enforcement when
charging aggregate budgets. A simulated drop spends neither responses nor
bytes, and a simulated slip reserves one response and its full original size.

`exempt_clients` is a CIDR list (same syntax and IPv4-mapped rule as `[acl]`);
a client inside one is never charged. `max_table_size` caps the number of
prefix rows. At the cap the oldest admitted prefix is evicted, so a
flood of new spoofed prefixes cannot grow memory without bound. Configured
rates, prefixes, `window_secs`, `max_table_size` and every exempt CIDR are
validated at startup even when `enabled = false`, and unknown keys are a parse
error.

TCP, DoT, DoH, ACL silent drops and internal refreshes spend no UDP budget.
Hickory can send a header-only FORMERR for undecodable messages before the
project handler runs. Those replies are outside this limiter. A dropped or
slipped answer never enters the cache. For shared resolvers, tune the prefix
and rates under `log_only` before enforcing, and restrict recursion with ACLs.

With `[xdp]` enabled, kernel cache hits are charged too, from the policy above.
The entry stores its category at write time (including while RRL is disabled, so
a later `set_rrl` covers existing entries). The kernel keeps one row per
masked prefix and CPU, with separate category and aggregate budgets. Its BPF
map has a fixed capacity of `ceil(max_table_size / CPUs)` rows per CPU, set at
load time; a new prefix that finds the table full falls back to userspace
instead of evicting a row. The two tables are separate (budgets add) and the
per-CPU split makes the kernel rate an approximation. The category is frozen
until the entry expires or `flush_cache` clears it.

`[rrl]` is replaceable at runtime through the MCP `set_rrl` tool (`reset`
restores the startup policy). In userspace, changing a rate from zero to
nonzero starts that budget full. Other active budgets keep their balances.
In XDP, a change to an effective per-CPU aggregate rate resets only that
budget. A window change or re-enabling RRL resets both aggregate budgets.
Reapplying an identical policy preserves both deadlines.
The change is process state, not the file; it
swaps the userspace limiter and the kernel config/exempt tries in one call. A
failed sync leaves the kernel forwarding untouched queries to the userspace
limiter and retries the latest policy in the background. If the initial bypass
write fails the previous kernel policy remains active until a retry succeeds.
Cache hits and kernel ACL refusals
otherwise use kernel budgets, including both aggregate limits. Rates in bytes
are rounded up to whole bytes per CPU. Response budgets permit a minimum
burst of one reply per CPU and refill at the fractional per-CPU rate.

## SQL zones

`database_url` selects SQLite, PostgreSQL 15+ or MySQL 8.4. Each row of
`zones` selects ownership and `load_mode` (`lazy` or `snapshot`). See the
[SQL guide](sql-zones.md) for schema, serial updates and recovery.

| Field | Default | Meaning |
|-------|---------|---------|
| `database_url` | required | `sqlite:`/`sqlite://` URL or a file path; `postgres://`/`postgresql://`; `mysql://`. Any other `scheme://` is rejected when the config is parsed, and so is a PostgreSQL/MySQL URL with no database path, a SQLite URL with no database path before `?`/`#` (a query-only DSN), or one that asks for TLS. Opened read-only |
| `zones` | optional | Pre-filter: only database zones whose origin is listed are served. Omit (or `[]`) to serve every zone in the database. The database's `zones` table remains the authority; a listed origin with no row is ignored with one `warn` |
| `authoritative` | `true` | Plugin-level default, used only for a configured zone whose metadata is not loaded (database unavailable at startup). Once loaded, each zone's own `zones.authoritative` column decides; see "Non-authoritative overlay zones" |
| `metadata_refresh_interval_secs` | 5 | Polling interval for the [database change signal](sql-zones.md#the-writers-contract). A change triggers a [metadata round](architecture.md#metadata-and-refresh) |
| `query_timeout_secs` | 3 | Bound on one lookup source read, including the retry after a serial change. A metadata round gets 30 s and a snapshot build 300 s; both are internal, not configurable |
| `max_connections` | 4 | Read pool size. The refresh task opens one extra dedicated connection for the change probe |
| `max_inflight_lookups` | 256 | Plugin total. A client lookup over a zone's share is refused with `SERVFAIL` (counted as `rejectedInflight`), not queued. Admin refresh may wait for a permit within the query deadline |
| `cache_size` | 65536 | Entries per plugin. Multi-zone plugins share this budget |
| `max_cache_bytes` | 268435456 | Bytes per plugin |
| `max_stale_secs` | 3600 | Maximum age past expiry for fallback after a failed lookup. Suspended during a [confirmed outage](sql-zones.md#availability-during-a-source-outage) |
| `min_cache_ttl_secs` | 0 | Floor on a positive or referral entry's lifetime |
| `negative_cache_ttl_secs` | unset | Cap on `NXDOMAIN`/`NODATA`: the negative TTL is `min(cap, SOA TTL, SOA MINIMUM)`, applied to both the wire SOA and the cache entry. Unset means the SOA's own values bound it |
| `any` | `"minimal"` | How `QTYPE=ANY` is answered at an existing name: `"minimal"` returns one synthesized `HINFO` (`RFC8482`, empty OS, TTL 300), and a CNAME still answers ANY, so a small query cannot expand every RRset; `"full"` expands every RRset at the name (still under the per-lookup caps). A missing name stays `NXDOMAIN` either way |

Lazy zones split `cache_size`, `max_cache_bytes` and `max_inflight_lookups`
evenly, with a minimum of one unit each. Unloaded startup zones count as
lazy. Snapshots and tombstones take no share.

Each redistribution resets lazy caches, epochs and per-zone counters.
A mixed round can do this twice, once at metadata commit for additions
and switches to lazy, then once after successful switches to snapshot.
Deletion alone leaves other caches intact.

SQL rejects the Nacos fields `nameservers`, `server_addr`, `namespace`,
`group` and `service_pattern`, and the resolver fields `upstream`, `min_ttl`
and `max_ttl` at deserialization; they are unknown for this kind. Only SQL
accepts `any`. See [DNSSEC restrictions](sql-zones.md#the-writers-contract)
and [transfer handling](architecture.md#request-flow).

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
| `min_ttl` / `max_ttl` | `10` / `300` s | Both bounds apply to positive entries. Only `max_ttl` caps negative entries and the SOA returned by `forward` or `recursive` |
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
answers provisional `SERVFAIL`.

## Views

Declare views at startup with at least one enabled SQL plugin.

```toml
[[views]]
name = "beijing"
match_clients = ["10.1.0.0/16", "10.2.0.0/16"]

[[views]]
name = "shanghai"
match_clients = ["10.3.0.0/16"]
```

Use unique names matching `[a-z0-9_-]{1,63}`. The implicit `default` is
reserved. Each view needs at least one address or CIDR in [ACL](#acl) syntax.
A block can belong to only one view. The catalog accepts up to 4096 views
and 4096 rules in total. See [view IDs, selection and merging](views.md).

## Non-authoritative overlay zones

Set `authoritative = false` on Nacos or `zones.authoritative = 0` on a SQL
zone. SQL uses the plugin flag only until it loads the zone's metadata.

| Result | Authoritative (default) | Overlay |
|--------|-------------------------|-----------------------------------|
| Positive answer | `AA=1`, `RA=0`, `Break` | `AA=0`, `RA=1`, `Break` |
| Referral (SQL delegation) | `AA=0`, `RA=0`, `Break` | `AA=0`, `RA=0`, `Break` |
| `NXDOMAIN` / `NODATA` / empty | `AA=1`, `RA=0`, `Break` | `Skip` — the next plugin answers |
| Backend failure | `Break(SERVFAIL)` | `Continue(SERVFAIL)` — a later resolver may answer; if none does, `SERVFAIL` |

Place a resolver after an overlay. Otherwise an all-skip query ends in
`REFUSED`. SQL can cache a negative as a fall-through marker. Nacos keeps
no response cache. For `authoritative = false` on a resolver, see
[resolver semantics](resolvers.md#shared-semantics).

## Nacos subscription

Every `kind = "nacos"` entry requires explicit `server_addr`, `namespace` and
`group`, even when disabled. Startup and SIGHUP reject missing, empty or
whitespace-only values after environment expansion. To use the public namespace
and default group, set `namespace = "public"` and `group = "DEFAULT_GROUP"`.

The bundled client (nacos-sdk 0.9.1) requires a Nacos server of at least
2.3.0.

The SDK's disk cache can serve a startup outage. See [Nacos integration](architecture.md#nacos-integration)
for lookup order, subscription timing and backoff.

`max_subscriptions` caps the names a plugin keeps subscribed (default 65536,
must be greater than 0). Every subscription holds an SDK listener, a polling
updater and a retry task, so a process that queries many never-registered
names must not grow them without bound. Cache reads that may subscribe through
the SDK reserve a ledger slot first. Once the cap is reached, new names are
still confirmed against the server for each query but are neither subscribed
nor read through the client cache; the first refusal logs a warning. A
probe subscription stays unconfirmed until a cache hit or server answer backs
it, so a miss does not enter the client-cache path. A background sweep runs
every 60 s once the ledger holds more than a quarter of `max_subscriptions`,
and unsubscribes names not queried for 15 min (touch timestamps update at most
once per sweep interval, which is added as grace, so retirement can follow up
to one interval later; removing a name from the ledger lets a later query
confirm and subscribe it again); it pauses while Nacos is in a failure streak
at or past the backoff threshold, until a success resets it.
Changing `max_subscriptions` requires a restart.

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

Empty-push protection is disabled. Losing the last usable instance clears
the old addresses. An authoritative zone returns `NXDOMAIN` for an unknown
service or a confirmed empty list. Failed lookups without cached data return
`SERVFAIL`.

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
Expansion happens before deserialisation, including inside sections whose
feature is disabled (`enabled = false`), so a `${...}` reference there must
still resolve; numeric fields cannot be sourced from the environment
(`port = "${PORT}"` fails to parse). The MCP `get_config` tool returns a
normalized TOML rendering of the raw, unexpanded file after parsing through
`toml::Value`: expanded secrets never leave the process, but comments and
ordering are not preserved.

## Validation

Startup validates the field tables above and [XDP settings](xdp.md#xdp-configuration).
Invalid ACL and RRL entries fail validation even in disabled sections.

- `server.worker_threads` must be positive. Each enabled TLS or HTTPS
  listener needs existing certificate and key paths.
- Each plugin `kind` accepts only its own fields: a field from another kind
  fails deserialization as unknown. Only Nacos accepts configured `nameservers`;
  its optional `service_pattern` must contain non-whitespace and its optional
  `max_subscriptions` must be greater than 0. SQL reads apex records from the
  database.
- Resolver TTLs must satisfy `min_ttl <= max_ttl`. Every configured
  `cache_size` must be greater than 0; recursive `worker_threads` and both SQL
  and recursive `max_inflight_lookups` must also be positive.

Startup and reload reject unknown fields in all configuration sections.
A typo such as `server.rotate_answer` rejects the entire candidate and leaves
the running generation unchanged.

## Control plane

`[control]` is disabled by default. Select the HTTP routes with `endpoints`.

| Endpoint | Access | Purpose |
|---|---|---|
| `mcp` | Optional Bearer token and Host allowlist | [Streamable HTTP tools](../crates/doggy-dns-control/README.md#tools), including [cache operations](../crates/doggy-dns-control/README.md#flush_cache) |
| `healthz` | Public GET | Liveness, always HTTP 200 |
| `readyz` | Public GET | [Runtime signals](../crates/doggy-dns-control/README.md#get_runtime_status), always HTTP 200. The caller evaluates readiness. |

Set `token` whenever untrusted clients can reach the port. Without a token
the server warns at startup and reachable clients with an accepted Host can
change ACL and RRL policies and read redacted configuration.

`allowed_hosts` defaults to `localhost`, `127.0.0.1` and `::1`. Add the names
or `host:port` values used by the console. An explicit empty list disables
Host checking. See [authentication](../crates/doggy-dns-control/README.md#authentication).

The control listener retries a busy port every 10 s while DNS keeps serving.
With observability enabled, doggy-dns-console discovers the MCP endpoint
from `doggy_dns.ip_addr` and `doggy_dns.control.port`. A wildcard bind
advertises the egress IP, which must also be allowed. For NAT or a reverse
proxy, set `MCP_ENDPOINTS` on the console.
