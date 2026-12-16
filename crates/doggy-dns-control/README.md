# doggy-dns-control

Node-side service control plane for doggy-dns: one HTTP listener exposing the
MCP (Model Context Protocol) endpoint — introspection tools plus four runtime
controls — and plain health probes backed by live runtime signals.

## Overview

This crate provides the control plane listener. The MCP protocol side serves
tools over Streamable HTTP; all but `set_log_level`, `flush_cache`, `set_acl`
and `set_rrl` are read-only. The health endpoints report live runtime signals sampled at
request time. It is designed for integration with the doggy-dns-console project
and other AI-powered management tools, and as a Kubernetes probe target.

**Key properties:**

- **Disabled by default** — set `[control].enabled = true` to activate.
- **Endpoint selection** — `control.endpoints` decides which routes exist
  (`mcp`, `healthz`, `readyz`); everything else 404s.
- **Four runtime controls** — `set_log_level` retargets the log filters
  (`readOnlyHint = false`, non-destructive, idempotent), `flush_cache`
  purges the DNS response caches (same annotations), `set_acl` replaces or
  restores the listener-wide ACL and, when the XDP fast path is enabled, rebuilds
  the kernel ACL maps in the same call, and `set_rrl` replaces or restores the
  Response Rate Limiting policy in both the userspace limiter and the kernel
  maps (same annotations; neither writes anything to disk, so the change does
  not survive a restart). The other four tools are read-only, and the current
  filters, ACL and RRL policies ride along in `get_runtime_status`.
- **Non-fatal** — if the control plane port is already in use, the DNS server continues running and the bind is retried every 10s until the port frees (see `BIND_RETRY_INTERVAL`). The control port is deliberately *not* in the `SO_REUSEPORT` group the DNS sockets join: two processes answering `/readyz` for one node would look like two instances.
- **Config redaction** — `get_config` recursively replaces sensitive values (`password`, `token`, `secret`, `authorization`, `api_key`, `apikey`, `passwd`, `database_url`) with `"***"`, and masks every value under `observability.headers` because header names are operator-chosen. A SQL plugin's `database_url` is a DSN that can carry a user and password, so the whole value is masked rather than its parts.
- **Optional Bearer auth** — set `[control].token` to require `Authorization: Bearer <token>` on `/mcp`; health endpoints never require it. A listener that serves `mcp` with no token logs one startup `warn`: every mutating tool is then open to any client that can reach the port. `/mcp` also accepts only the `Host` values in `[control].allowed_hosts`, which default to the loopback names (`localhost`, `127.0.0.1`, `::1`); an explicit empty list accepts any `Host`.
- **Discovery** — the node publishes `doggy_dns.ip_addr` and `doggy_dns.control.port` OTel resource attributes so doggy-dns-console can join `http://{ip_addr}:{control_port}/mcp` and discover instances without static configuration. The join still has to pass the `Host` check: `[control].allowed_hosts` defaults to the loopback names, so a wildcard bind reached through its egress IP must list that IP (or set an explicit empty list to disable the check).

## Configuration

```toml
[control]
enabled = true
listen_addr = "127.0.0.1"
port = 19090
token = "change-me"                    # omit for no auth; guards /mcp only
allowed_hosts = ["dns-node-1", "10.0.0.5:19090"]  # default: loopback names
endpoints = ["mcp", "healthz", "readyz"]
```

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | Enable the control plane listener |
| `listen_addr` | `"127.0.0.1"` | Bind address; IPv4 or IPv6 literal (`[::1]` also accepted) |
| `port` | `19090` | Bind port |
| `token` | `None` | Bearer token for `/mcp` |
| `allowed_hosts` | `["localhost", "127.0.0.1", "::1"]` | Allowed `Host` header values for DNS rebinding protection (`/mcp` only). An explicit `[]` accepts any `Host` |
| `endpoints` | `["mcp", "healthz", "readyz"]` | Which routes the listener serves |

## Endpoints

| Route | Method | Auth | Purpose |
|-------|--------|------|---------|
| `/mcp` | POST (JSON-RPC 2.0, optional SSE) | Bearer token when set | MCP tools |
| `/healthz` | GET | none | Liveness; `{"status":"ok"}`, 200 while the process is up |
| `/readyz` | GET | none | Live runtime signals report; always 200 — a report, not a verdict |

The MCP server listens on `http://<listen_addr>:<port>/mcp` using the
**Streamable HTTP** transport.

## Tools

### `get_status`

Returns the instance's identity, version, uptime, and enabled protocols.

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "instanceId": "dns-node-1-4242",
  "host": "dns-node-1",
  "version": "0.1.0",
  "pid": 4242,
  "uptimeSeconds": 3600,
  "startedAt": "2026-10-26T10:00:00+00:00",
  "listenAddr": "0.0.0.0:15353",
  "protocols": ["udp", "tcp", "dot", "doh"],
  "status": "running"
}
```

### `list_plugins`

Returns all configured DNS authority plugins in evaluation order. Each
`details.authoritative` is the effective mode: for `nacos` one plugin-level mode
covering every configured zone, `sql`'s plugin-level default (a loaded zone's
own mode is reported per zone in the live signal), and for
`native`/`forward`/`recursive` whether their negative answer is final (all
default to true). `details.zones`
is the configured match list; an empty array means every name for a resolver,
no pre-filter for `sql`, and is never empty for `nacos`.

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "plugins": [
    {
      "order": 0,
      "kind": "nacos",
      "enabled": true,
      "details": {
        "serverAddr": "127.0.0.1:8848",
        "namespace": "public",
        "group": "DEFAULT_GROUP",
        "zones": ["nacos.local."],
        "nameservers": ["ns1.example.com."],
        "maxTtl": 6,
        "authoritative": true
      }
    },
    {
      "order": 1,
      "kind": "forward",
      "enabled": true,
      "details": {
        "upstream": ["8.8.8.8:53", "1.1.1.1:53"],
        "zones": ["corp.example."],
        "cacheSize": 1024,
        "minTtl": 30,
        "maxTtl": 600,
        "authoritative": true
      }
    }
  ]
}
```

### `get_config`

Returns the doggy-dns configuration as a normalized TOML rendering with
sensitive values redacted. The raw, unexpanded file content is captured once by
`load_config` at startup and parsed through `toml::Value` when the MCP state is
built; the tool never touches the filesystem per call. Comments and ordering
are not preserved, and expanded secrets never leave the process.

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "format": "toml",
  "content": "[server]\nlisten_addr = \"0.0.0.0\"\nport = 15353\n...",
  "redactedKeys": ["observability.basic_auth.password", "observability.headers.stream-name"]
}
```

If the captured content cannot be parsed as TOML (defensive; startup
validation normally prevents this):

```json
{
  "error": {
    "code": "config_parse_error",
    "message": "failed to parse config: ..."
  }
}
```

### `get_runtime_status`

Returns the runtime signals the control plane currently holds — the same
`signals` object `/readyz` serves over GET (the Nacos and XDP probes are
sampled at call time; a `sql` signal reads the collector's last snapshot) —
plus the current log filter directives under `logs` and the effective ACL
policy under `acl`. Only this tool carries `logs` and `acl`: `/readyz` serves
`signals` alone, because it reports whether the instance serves, not how it
filters logs or refuses clients. One signal per registered source:

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "signals": {
    "nacos[0]": {
      "subscribedServices": 42
    },
    "sql[0][example.com.]": {
      "configured": 1,
      "loaded": 1,
      "refreshFailures": 0,
      "pollAgeSecs": 2,
      "sourceDown": false,
      "zones": [
        {
          "origin": "example.com.",
          "serial": 1,
          "authoritative": true,
          "mode": "lazy",
          "epoch": 0,
          "metadataAgeSecs": 2,
          "lazy": {
            "entries": 1,
            "bytes": 123,
            "retiredEntries": 0,
            "retiredBytes": 0,
            "hits": 0,
            "misses": 1,
            "staleHits": 0,
            "outageStaleHits": 0,
            "retiredHits": 0,
            "refreshes": 0,
            "failures": 0,
            "rejectedStale": 0,
            "rejectedInflight": 0,
            "inFlight": 0
          }
        }
      ]
    },
    "xdp": {
      "attached": true
    }
  },
  "logs": {
    "stdout": "info",
    "otlp": "info"
  },
  "acl": {
    "policy": {
      "enabled": true,
      "default": "deny",
      "allow": ["10.0.0.0/8"],
      "deny": [],
      "action": "refuse"
    },
    "denied": 12,
    "dropped": 0
  }
}
```

One Nacos signal is registered per plugin under its chain label
`nacos[<index>]`; the watcher is shared by every configured zone, so
`subscribedServices` counts the names doggy-dns has subscribed across all of
that plugin's zones. Instance data lives in the Nacos client's cache, so the
control plane reports no cache size or push timestamp. A `sql` signal is
registered by the binary per SQL plugin
under that plugin's chain name, `sql[<index>]` when it has no filter or
`sql[<index>][<origins>]` when it does: the `[[plugins]]`
index keeps two plugins listing the same origins apart, and no extra prefix is
added. It is rendered from the collector's last snapshot (one per
`observability.metrics.interval_secs`), which the `sql.*` metrics use too, so
the probe never walks the zone map and both surfaces agree. Its zones are
sorted by origin; a configured zone that has not loaded — the database has not
answered — has no entry, and `configured > loaded` is how it stays visible.
`pollAgeSecs` is how long ago the `data_version` poll last answered (`null`
before the first answer), `metadataAgeSecs` is the same age per loaded zone (the
snapshot's build age for a snapshot zone), and `refreshFailures` counts metadata
rounds that failed, including a round that failed only because a snapshot build
did. `sourceDown` is `true` while the refresh task considers the database
unavailable; the zones
keep serving cached data in that state.
`authoritative` is each zone's own `zones.authoritative` column (`true` = owner,
`false` = overlay), not the plugin-level default; `mode` is its `zones.load_mode`
(`lazy` or `snapshot`). A lazy zone carries a `lazy` block and no `snapshot`
block: `retiredEntries`/`retiredBytes` are the previous generation kept for
outage fallback and are included in `entries`/`bytes`; `outageStaleHits` is a
subset of `staleHits`, and `retiredHits` answers a current miss, so those
lookups also count in `misses`. `rejectedInflight` counts lookups refused
because the zone's `max_inflight_lookups` was already reached, and `inFlight` is
how many hold a permit at snapshot time. A snapshot zone carries a `snapshot`
block instead: `records`, `bytes`, `builds`, `buildFailures`, `lookups`,
`lookupFailures`; its build age is the common `metadataAgeSecs`. A zone never
carries both blocks. The `details` object of a `sql` plugin in
`list_plugins` lists its zones and limits and deliberately omits `database_url`.
`xdp.attached` is only reported by builds with the fast path
wired in; the flag is fixed after startup because dropping the manager detaches
the program.

### `set_log_level`

Replaces or restores the process's log filters (see
[observability.md](../../docs/observability.md#runtime-log-level)); the current
directives are part of `get_runtime_status`. It touches no configuration file,
nothing on disk, and nothing that affects DNS answers; the change does not
survive a restart.

**Input:** exactly one of `directives` and `reset`.

```json
{ "directives": "doggy_dns_nacos=debug,hickory_proto=info" }
```

- `directives` — `EnvFilter`-style string applied to every enabled log output,
  replacing its filter wholesale
- `"reset": true` — restore the filters each output started with
- passing both is rejected; so are passing neither, unparsable directives, and
  directives that name an `opentelemetry*` target (the OTLP output always
  excludes the OTel SDK's own crates), which leave the current filter untouched

**Output:** the directives now in force; `null` means that output is disabled.

```json
{ "stdout": "doggy_dns_nacos=debug,hickory_proto=info", "otlp": "doggy_dns_nacos=debug,hickory_proto=info" }
```

Every filter installed on the OTLP output appends exclusions for the OTel SDK's
own crates, so the bridge never re-exports the SDK's logs.

### `flush_cache`

Purges the DNS response caches — the XDP kernel map and the `forward`/`native`/
`recursive` resolver caches (a `recursive` layer answers only `all: true`: its
recursion cache is dropped whole rather than name by name). Nacos' naming cache
is not a response cache and is untouched.

**Input:** exactly one of `names` and `all`.

```json
{ "names": ["order-service.nacos.local"], "record_types": ["A", "AAAA"] }
```

- `names` — the names to purge, or
- `"all": true` — purge every entry in every layer
- `record_types` — only with `names`; defaults to `A`, `AAAA`. List any other
  types you also want (case-sensitive), e.g. `["A", "AAAA", "TXT"]`. Types not
  listed are not purged: their existing entries stay until their own TTL
  expires. Use `all` to purge every type.
- `strategy` — `"clear"` (default) drops entries; `"refresh"` re-resolves them
  and requires `names`.
- `view` — only with `strategy = "refresh"`: the view the refresh resolves
  through (see [views.md](../../docs/views.md#control-plane)). Any declared view
  name, or an explicit `"default"`; omitted means `default`. An unknown name is
  invalid params, and `clear`/`all` have no view dimension, so combining either
  with `view` is rejected.

Validation rejects `names` together with `all`, neither, an empty `names` or
`record_types` list, `all` with `record_types`, `refresh` with `all`, `view`
without `refresh`, and an unparsable name or record type — all before any
cache is touched. A process
with no purge layer at all (XDP off and no `forward`/`native`/`recursive` or
`sql` plugin) answers `internal_error`; a recursive-only config is a layer for
`clear all` but declines a name-scoped `clear` or `refresh`, whose resolution
then simply refills that cache. When one layer fails mid-call the others have
already run; the tool still answers `internal_error` with the collected errors,
so a failure does not mean nothing was purged.

`clear` removes resolver entries first, then XDP entries: a window miss then
resolves fresh data instead of refilling XDP from a stale resolver cache. A
full purge walks the map best-effort while DNS workers may still be writing, so
stragglers can remain; run it again if needed. `refresh` clears the resolver
entries for the given names, then resolves every (name, type) through the full
request pipeline so the XDP entries are overwritten with fresh answers. It
never deletes an XDP entry, so a failed resolution leaves the old one in place
until its TTL expires; the outcome is reported per (name, type) as `status`,
`answers` and the answer `records` in the response.
A refresh is an ordinary query: it advances the answer-rotation cursor and is
visible in logs and metrics as a normal query. It is internal admin traffic, so
it bypasses the listener ACL — a deny-by-default `[acl]` refuses clients, not
the server's own cache refresh, and a refresh never increments `denied` or
`dropped`. The bypass also means the ACL does not gate what the call returns:
the resolved answers are handed back to the MCP caller in `refreshed`, even on
a listener whose policy allows no clients at all. Both `clear` and `refresh`
reject a call as invalid params when it covers more than 1024 names or more
than 1024 `(name, type)` pairs (`names` × `record_types`, after
de-duplication).

**Output:** snake_case, unlike the camelCase bodies of the other tools.

```json
{"strategy":"clear","record_types":["A","AAAA"],"xdp":{"entries_removed":12},"resolvers":["native[0]","forward[0][8.8.8.8:53]"],"refreshed":[]}
```

```json
{"strategy":"refresh","view":"default","record_types":["A","AAAA"],"xdp":null,"resolvers":["native[0]"],"refreshed":[{"name":"a.example.com.","record_type":"A","status":"NOERROR","answers":1,"records":[{"name":"a.example.com.","record_type":"A","ttl":30,"data":"192.0.2.7"}]}]}
```

`xdp` is `null` when the XDP layer did not run (fast path disabled, or
`refresh`, which never deletes); otherwise it reports `entries_removed`,
which may be 0. `record_types` is the effective set, and `all` reports an
empty list. `view` is the view a refresh resolved through, `default` when the
call named none; it is absent for `clear` and `all`, which purge every view.
Per-name purging matches the FNV64 name hash stored in the key, so
a hash collision could also drop another name's entry
([xdp.md](../../docs/xdp.md)); such an entry refills on the next query. Input
names are echoed FQDN-normalized, so `a.example.com` comes back as
`a.example.com.`. Each `refreshed[]` entry reports the resolution's `status`
(`NOERROR`, `NODATA` for a NOERROR response without answers, `NXDOMAIN`,
`SERVFAIL`, or another RFC mnemonic), the `answers` count, and the answer
`records` as `{name, record_type, ttl, data}` with RDATA in textual form. A
failed resolution is not a tool error — it is simply what the refresh found.

### `set_acl`

Replaces or restores the listener-wide DNS access-control policy. It touches no
configuration file and does not survive a restart.

**Input:** exactly one of `policy` and `reset`.

```json
{
  "policy": {
    "enabled": true,
    "default": "deny",
    "allow": ["10.0.0.0/8"],
    "deny": [],
    "action": "refuse"
  }
}
```

- `policy` — full replacement. `deny` wins, then `allow`, then `default`;
  `action` is `refuse` or `drop`. An omitted field falls back to the
  compiled-in default (`enabled = false`, `default = "deny"`, empty lists,
  `action = "refuse"`), not to the values in the request example above, so send
  the whole object to get the policy you mean. This is a full replacement, not
  a patch: a partial policy such as `{"policy":{"allow":["10.0.0.0/8"]}}`
  leaves `enabled` at `false` and therefore **turns filtering off**, replacing
  the running policy with one that serves everyone.
- `"reset": true` — restore the policy loaded at startup.
- passing both or neither, an invalid CIDR, or an invalid enum is rejected and
  leaves the current policy untouched. An IPv4-mapped IPv6 literal
  (`::ffff:10.0.0.0/104`) is rejected as an invalid CIDR: query sources are
  normalized to IPv4, so such a rule could never match.
- With `[xdp]` enabled, the ACL also runs in the kernel before the cache: a
  denied client is refused or dropped before a cached reply can be replayed.
  `set_acl` rebuilds the kernel maps in the same call.

Unknown fields are rejected, at the top level (`polciy`) and inside `policy`
(`denny`), so a misspelling is an error rather than a call that quietly applies
a weaker policy. The policy covers UDP, TCP, DoT and DoH and every opcode, and
is checked before the opcode and EDNS-version refusals. `denied` and `dropped`
are cumulative since startup; neither `set` nor `reset` clears them.

**Output:** the effective policy and cumulative userspace counters.

```json
{
  "policy": {
    "enabled": true,
    "default": "deny",
    "allow": ["10.0.0.0/8"],
    "deny": [],
    "action": "refuse"
  },
  "denied": 12,
  "dropped": 0
}
```

`set_acl` exists only on the `/mcp` endpoint — `/healthz` and `/readyz` never
expose it — and `/mcp` is guarded only when `[control].token` is set. With no
token configured, any client that can reach the control port can replace or
disable the listener ACL, a single `{"policy":{"enabled":false}}` being enough
to switch filtering off, so set a token whenever that port is reachable by
anything beyond trusted operators.

### `set_rrl`

Replaces or restores the Response Rate Limiting policy. It touches no
configuration file and does not survive a restart. Field names match `[rrl]`
in the configuration file; a partial object falls back to the compiled-in
defaults (including `enabled = false`), so send the whole policy you mean.

**Input:** exactly one of `policy` and `reset`.

```json
{
  "policy": {
    "enabled": true,
    "positive_per_second": 5,
    "nodata_per_second": 5,
    "nxdomain_per_second": 5,
    "referral_per_second": 5,
    "errors_per_second": 5,
    "all_per_second": 0,
    "bytes_per_second": 0,
    "window_secs": 15,
    "slip": 2,
    "ipv4_prefix_len": 24,
    "ipv6_prefix_len": 56,
    "log_only": false,
    "exempt_clients": ["10.0.0.0/8"],
    "max_table_size": 200000
  }
}
```

- `policy` — full replacement. An invalid prefix length, zero `window_secs` or
  `max_table_size`, an invalid exempt CIDR, or an unknown field is rejected and
  leaves the current policy untouched.
- `"reset": true` — restore the policy loaded at startup.
- With `[xdp]` enabled, the same call also rewrites the kernel RRL config and
  exempt LPM tries. The kernel bucket map has a fixed capacity, so
  `max_table_size` bounds the userspace table only. A failed kernel write is
  logged. Until a later success the kernel sends queries to userspace, unless
  the first bypass write failed and left the previous policy active.

**Output:** the effective policy and userspace counters (`candidates`, `exempt`, `overLimit`,
`dropped`, `truncated`, `logged`). Kernel-side limits are exported as
`dns.xdp.queries{result=rrl_dropped|rrl_truncated|rrl_logged}` instead of riding
in this reply.

## Authentication

When `[control].token` is set, requests to `/mcp` must include:

```
Authorization: Bearer <token>
```

`/mcp` requests without a valid token receive `401 Unauthorized`.
`/healthz` and `/readyz` never require auth — kubelets must not hold secrets.

`/mcp` also refuses a request whose `Host` header is not in
`[control].allowed_hosts`, which stops a page rendered in the operator's browser
from driving the control port through DNS rebinding. The list defaults to the
loopback names (`localhost`, `127.0.0.1`, `::1`), matching the default loopback
bind; add the node names or `host:port` values a console reaches the node by. An
explicit `allowed_hosts = []` accepts any `Host` — the opt-out for a deployment
that terminates the `Host` elsewhere.

A listener that serves `mcp` with no token logs one startup `warn`, because the
token is the only guard on the mutating tools: any client that can reach the port
can call `set_acl` (a single `{"policy":{"enabled":false}}` disables filtering),
`set_log_level` and `flush_cache`, and can read the ACL policy and the redacted
configuration. The server still starts — a token-less loopback port is a
supported local setup — so set a token whenever anything beyond trusted operators
can reach the port.

## Contract Stability

The following JSON field names are part of the stable contract and must not be renamed:

- `get_status` → `instanceId`, `host`, `version`, `pid`, `uptimeSeconds`, `startedAt`, `listenAddr`, `protocols`, `status`
- `list_plugins` → `plugins[].order`, `kind`, `enabled`, `details`
- `get_config` → `format`, `content`, `redactedKeys`
- `get_runtime_status` → `signals`, `logs.stdout`, `logs.otlp`, `acl.policy`,
  `acl.denied`, `acl.dropped`, `rrl.policy`, `rrl.candidates`, `rrl.exempt`, `rrl.overLimit`, `rrl.dropped`,
  `rrl.truncated`, `rrl.logged`
- `GET /readyz` → `signals`
- `set_log_level` → `stdout`, `otlp`
- `set_acl` → `policy.enabled`, `policy.default`, `policy.allow`, `policy.deny`,
  `policy.action`, `denied`, `dropped`
- `set_rrl` → `policy.*`, `candidates`, `exempt`, `overLimit`, `dropped`, `truncated`, `logged`
- `flush_cache` → `strategy`, `record_types`, `view`, `xdp.entries_removed`,
  `resolvers`, `refreshed[].name`, `refreshed[].record_type`,
  `refreshed[].status`, `refreshed[].answers`, `refreshed[].records[].name`,
  `record_type`, `ttl`, `data`
- `GET /healthz` → `status`

## Smoke Test

```bash
# Enable the control plane in config/doggy-dns.toml ([control] enabled = true), then:
cargo run -- config/doggy-dns.toml

# Liveness and readiness probes (no auth, always 200)
curl -s http://127.0.0.1:19090/healthz
curl -s http://127.0.0.1:19090/readyz

# Initialize MCP session
curl -s http://127.0.0.1:19090/mcp \
  -H 'content-type: application/json' \
  -H 'accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}'

# List tools
curl -s http://127.0.0.1:19090/mcp \
  -H 'content-type: application/json' \
  -H 'accept: application/json, text/event-stream' \
  -H 'mcp-session-id: <session-id-from-above>' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
```

## Mutating Surface

`set_log_level`, `flush_cache`, `set_acl` and `set_rrl` change process state:
the first replaces the in-memory log filters, the second drops or refills
response-cache entries, and the last two swap the in-memory ACL and RRL
policies (plus their kernel maps when `[xdp]` is on). All four declare
`readOnlyHint = false`, `destructiveHint = false` and `idempotentHint = true`;
the other four tools declare `readOnlyHint = true`. `flush_cache` does not touch
the Nacos naming cache. None of the four modifies configuration on disk,
restarts services or performs a destructive action — purged entries refill from
the next query, and an ACL/RRL change is undone by `"reset": true` or a
restart.
