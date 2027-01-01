# doggy-dns-control

Node-side service control plane for doggy-dns: one HTTP listener exposing the
MCP (Model Context Protocol) endpoint — introspection tools, the `explain_query`
diagnostic and runtime controls — and plain health probes backed by live
runtime signals.

## Overview

The optional control listener serves MCP tools over Streamable HTTP and
samples health signals on demand. Only routes in `control.endpoints` exist.
See [listener setup and discovery](../../docs/configuration.md#control-plane)
and the [mutating tools](#mutating-surface) before exposing the port.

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

Returns all configured DNS authority plugins in evaluation order. The stable
`name` identifies a plugin across reloads. Each
`details.authoritative` is the effective mode: for `nacos` one plugin-level mode
covering every configured zone, `sql`'s plugin-level default (a loaded zone's
own mode is reported per zone in the live signal), and for
`native`/`forward`/`recursive` whether their negative answer is final (all
default to true). `details.zones`
is the configured match list; an empty array means every name for a resolver,
no pre-filter for `sql`, and is never empty for enabled `nacos` plugins.
Every `nacos` entry reports the explicitly configured `serverAddr`, `namespace`
and `group`, including disabled entries.

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "plugins": [
    {
      "name": "services",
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
      "name": "fallback",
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
sensitive values redacted. The daemon captures the unexpanded local file or combined bootstrap
and runtime document at startup and on each accepted reload. This tool reads that snapshot
without touching the filesystem. Comments and ordering
are not preserved, and expanded secrets never leave the process.

The tool recursively masks `password`, `token`, `secret`, `authorization`,
`api_key`, `apikey`, `passwd`, the entire `database_url` and every value under
`observability.headers` with `"***"`.

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "format": "toml",
  "content": "[server]\nlisten_addr = \"0.0.0.0\"\nport = 15353\n...",
  "redactedKeys": ["observability.basic_auth.password", "observability.headers.stream-name"],
  "overrides": ["acl"]
}
```

If the captured content cannot be parsed as TOML (defensive; startup
validation normally prevents this), the parser detail is sanitized like a
reload error so URL credentials and sensitive assignments are not echoed:

```json
{
  "error": {
    "code": "config_parse_error",
    "message": "failed to parse config: ..."
  }
}
```

### `reload_config`

Reads the startup configuration source and applies it, or with
`dry_run = true` validates and returns the field plan without building plugin
connections, changing kernel maps, writing the Nacos last-known-good file or
changing the running generation. Arguments: `dry_run` (default `false`) and
`expected_generation`; a stale expected generation returns `invalid_params`
before acting, and one superseded while the candidate is prepared returns
`result: "superseded"`. It does not accept a path, URL or TOML body.

**Output:** `result` (`planned`, `applied`, `unchanged`, `rejected`, `failed`,
`restart_required` or `superseded`), `dryRun`, `generation`, `changes[]`
(`plugin`, `kind`, `action`, `fields`, `cache`), `restartRequired[]`, and an
optional `message`. A generation change between request start and publication
returns `superseded`. Dry-run validation failures do not update `lastResult`.

### `get_reload_status`

Returns the current reload state: `source`, `loadedFrom`, `generation`,
`lastResult`, `lastRemoteSuccess`, `lastApplied`, `inProgress`, `persisted`,
`kernelPending`, `overrides` and `lastError`. The same object is available at
`/readyz` under `signals.reload`. `generation` starts at 1 and increments for
each effective configuration publication and each runtime override change;
unchanged, failed, rejected and dry-run attempts do not increment it.

### `get_runtime_status`

Returns the runtime signals the control plane currently holds — the same
`signals` object `/readyz` serves over GET (the Nacos and XDP probes are
sampled at call time; a `sql` signal reads the collector's last snapshot) —
plus the current log filter directives under `logs`, the effective ACL policy
under `acl` and the effective RRL policy under `rrl`. Only this tool carries
`logs`, `acl` and `rrl`: `/readyz` serves `signals` alone, because it reports
whether the instance serves, not how it filters logs or refuses clients. One
signal per registered source:

**Input:** `{}` (no arguments)

**Output:**

```json
{
  "signals": {
    "nacos[services]": {
      "subscribedServices": 42
    },
    "sql[catalog]": {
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
  },
  "rrl": {
    "policy": {},
    "candidates": 0,
    "exempt": 0,
    "overLimit": 0,
    "dropped": 0,
    "truncated": 0,
    "logged": 0
  }
}
```

One Nacos signal is registered per plugin under its chain label
`nacos[<name>]`; the watcher is shared by every configured zone, so
`subscribedServices` counts the names doggy-dns has subscribed across all of
that plugin's zones. Instance data lives in the Nacos client's cache, so the
control plane reports no cache size or push timestamp. A `sql` signal is
registered by the binary per SQL plugin
under its chain name `sql[<name>]`, independent of the configured origins. It is rendered from the collector's last snapshot (one per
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
`xdp.attached` is always reported; it is `false` outside a build with the
fast path wired in or before the program attaches. The flag is fixed after
startup because dropping the manager detaches the program.

### `explain_query`

Diagnoses how one hypothetical IN/QUERY would be handled: the view selected
from `client_ip`, the ACL verdict, whether XDP is enabled, the first matching
chain entry and, for SQL and Nacos plugins, its read-only detail. Read-only by
default; `resolve = true` also performs a real admin resolution.

**Input:** `name`, `type` and `client_ip` are required; `resolve` is optional
and defaults to `false`.

```json
{"name":"api.example.com.","type":"A","client_ip":"10.0.1.20"}
```

```json
{"name":"api.example.com.","type":"A","client_ip":"10.0.1.20","resolve":true}
```

Names are normalized to a lowercase FQDN as in `flush_cache`, and `client_ip`
is normalized like a query source (IPv4-mapped addresses become IPv4). There is
no `view` override: the view comes only from `client_ip`. `AXFR`/`IXFR`, an
empty or malformed name, type or IP, an unknown field or a non-boolean
`resolve` fail with `invalid_params` before any state changes.

**Output:** nested snake_case, unlike the camelCase bodies of the other tools.
A SQL lazy hit:

```json
{
  "query": { "name": "api.example.com.", "type": "A", "client_ip": "10.0.1.20" },
  "view": "internal",
  "acl": { "decision": "allow", "action": null },
  "xdp": { "enabled": true },
  "route": {
    "plugin": "sql[catalog]",
    "kind": "sql",
    "matched_zone": "example.com.",
    "authoritative": true,
    "sql": {
      "mode": "lazy",
      "cache": { "state": "hit", "remaining_ttl_secs": 25 },
      "soa_serial": 2026121801,
      "result": { "status": "NOERROR", "aa": 1, "ra": 0 }
    }
  },
  "resolution": null,
  "reason": null
}
```

- `view` is the selected view name (`default` when no rule matches), chosen
  from `client_ip` through the same catalog as query dispatch.
- `acl.decision` is `allow` or `deny`; `acl.action` is `null` when allowed and
  `refuse` or `drop` when denied: `refuse` sends the real request a `REFUSED`
  reply and `drop` discards it silently.
- `xdp.enabled` reports only whether the XDP fast path was enabled at startup;
  the kernel cache is never inspected.
- `route` is the first matching chain entry, or `null` when the ACL denies the
  client or no entry matches. `plugin` is the chain label (the labels
  `flush_cache` and `get_runtime_status` report) and `kind` is the plugin kind;
  `matched_zone` is the matched origin (`null` for a resolver with empty
  `zones` or an unknown SQL zone set); `authoritative` is the entry's effective
  mode (`null` when undeterminable).
- `mode`, `cache`, `soa_serial` and `result` belong to `route.sql`.
  `cache.state` is `hit` (with `remaining_ttl_secs`, rounded down), `stale` or
  `miss` for lazy zones and `null` for snapshot zones; `result` is filled only
  when read-only state determines it (`status`, `aa` and `ra` as 0/1).
- `route.nacos` carries `cache` (`hit` or `miss` where local evidence exists,
  `null` for apex answers and local policy decisions; `remaining_ttl_secs` is
  always `null`), `result` (same shape as SQL `result`; `null` on cache miss,
  an overlay-skipped negative or a failure) and `weighted` (`true`/`false` for
  a positive A/AAAA service answer, `null` otherwise). A cache hit with a
  weighted answer looks like:

  ```json
  "nacos": {
    "cache": { "state": "hit", "remaining_ttl_secs": null },
    "result": { "status": "NOERROR", "aa": 1, "ra": 0 },
    "weighted": true
  }
  ```

  A cache miss reports `cache_miss` with `result: null` and `weighted: null`.

  Read-only explain never touches Nacos ledger timestamps, arms subscriptions
  or contacts the registry.
- `native`, `forward` and `recursive` emit their own `route.<kind>` object with
  no cache detail, for example
  `{"forward": {"cache_inspectable": false, "reason": "plugin_not_inspectable"}}`;
  that `plugin_not_inspectable` reason stays nested there and never moves to
  the top-level `reason`.
- `resolution` is `null` unless `resolve = true`; then it carries `status`,
  `aa`, `ra`, `answered_by` (the answering chain label, `null` when every
  entry skipped) and `answers` (answer-section record count). A resolution
  failure such as `SERVFAIL` appears in `resolution.status` and does not fail
  the tool call. `route` still shows the pre-resolution read-only verdict.
- Top-level `reason` explains a `null` route or SQL/Nacos detail, and is `null`
  otherwise — including on an ACL denial, whose verdict is already in `acl`.
  Values: `no_matching_plugin`, `zone_not_loaded`, `zone_tombstoned` (also
  used when a zone is refused for signed rows, since both are held in the same
  blocked set), `zone_set_unknown`, `cache_miss`, `cache_stale`,
  `overlay_negative_skip`, `lookup_error`. `plugin_not_inspectable` is never a
  top-level reason: it appears only as `route.<kind>.reason`.

**Read-only guarantees** (`resolve = false`, the default) and the
**`resolve = true`** admin path follow the
[control contract](../../docs/contracts/control.md#control-and-observability):
read-only mode touches no counters, caches, upstream, database or kernel map;
active resolution bypasses ACL/RRL and may populate plugin caches and
overwrite cacheable plain XDP replies. With an ACL denial the resolution still
runs while `route` stays `null`.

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
- passing both is rejected; so are unknown fields, passing neither, unparsable
  directives, and directives that name an `opentelemetry*` target (the OTLP
  output always excludes the OTel SDK's own crates), which leave the current
  filter untouched

**Output:** the directives now in force; `null` means that output is disabled.

```json
{ "stdout": "doggy_dns_nacos=debug,hickory_proto=info", "otlp": "doggy_dns_nacos=debug,hickory_proto=info" }
```

Every filter installed on the OTLP output appends exclusions for the OTel SDK's
own crates, so the bridge never re-exports the SDK's logs.

### `flush_cache`

Use `clear` (default) to evict entries or `refresh` to resolve names in process.

```json
{"strategy":"refresh","view":"default","names":["a.example.com."],"record_types":["A"]}
```

- Supply either nonempty `names` or `"all": true`; only `clear` supports `all`.
- With `names`, `record_types` defaults to `["A","AAAA"]`; explicit types are
  case-sensitive and must be nonempty.
- Only `refresh` accepts `view`: a [declared view](../../docs/views.md) or
  `default` (also used when omitted).
- Validation and size limits (1024 names / 1024 pairs) follow the
  [control contract](../../docs/contracts/control.md#control-and-observability).

| Layer | `clear` (all views) | `refresh` (one view) |
|---|---|---|
| SQL lazy | Evict from both generations | Bypass hits, wait for a permit within the lookup deadline and replace the observed revision only on success |
| Native and forward | Evict selected entries or all | Evict selected entries before resolution |
| Recursive | Rebuild only for `all` | Resolve through the existing cache |
| SQL snapshot and Nacos naming cache | Unchanged | Unchanged |
| [XDP](../../docs/xdp.md#limitations--notes) | Purge matching keys or the whole map | Overwrite only cacheable plain replies. EDNS entries expire independently |

`clear` runs plugin layers before XDP; concurrent writes can survive a full
purge, and a failed call may already have cleared some entries. It returns
`internal_error` when no purge layer is configured or a layer fails.
`refresh` bypasses ACL and RRL and returns answers to the MCP caller even when
the ACL denies every client; it runs up to 16 pairs concurrently per call with
normal logging, metrics and answer rotation.

**Output:** snake_case, unlike the camelCase bodies of the other tools.

```json
{"strategy":"clear","record_types":["A","AAAA"],"xdp":{"entries_removed":12},"resolvers":["native[system]","forward[fallback]"],"refreshed":[]}
```

```json
{"strategy":"refresh","view":"default","record_types":["A","AAAA"],"xdp":null,"resolvers":["native[system]"],"refreshed":[{"name":"a.example.com.","record_type":"A","status":"NOERROR","answers":1,"records":[{"name":"a.example.com.","record_type":"A","ttl":30,"data":"192.0.2.7"}]}]}
```

- `resolvers` lists layers cleared, including SQL lazy only for `clear`.
  `xdp` reports `entries_removed` (possibly zero), or `null` when disabled
  or refreshing. `record_types` is empty for `all`.
- Only `refresh` echoes `view`. Each `refreshed` item gives the normalized
  FQDN, record type, DNS `status` (`NODATA` for NOERROR without answers),
  answer count and records with textual RDATA. Resolution failures such as
  `SERVFAIL` appear per item and do not fail the tool call.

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
  exempt LPM tries. The kernel bucket map capacity is fixed at load time from
  `ceil(max_table_size / CPUs)` (capped at 16,384 per CPU and at 262,144 rows
  total across CPUs), so changing `max_table_size` at runtime affects the
  userspace table until the next restart. A failed kernel write is logged; until a background retry succeeds
  the kernel sends queries to userspace, unless the first bypass write failed
  and left the previous policy active.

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
`set_rrl`, `set_log_level`, `flush_cache` and `explain_query` (with
`resolve = true`, which bypasses ACL/RRL and may populate caches), and can read
the ACL policy and the redacted configuration. The server still starts — a
token-less loopback port is a supported local setup — so set a token whenever
anything beyond trusted operators can reach the port.

## Contract Stability

The following JSON field names are part of the stable contract and must not be renamed:

- `get_status` → `instanceId`, `host`, `version`, `pid`, `uptimeSeconds`, `startedAt`, `listenAddr`, `protocols`, `status`
- `list_plugins` → `plugins[].name`, `order`, `kind`, `enabled`, `details`
- `get_config` → `format`, `content`, `redactedKeys`, `overrides`
- `reload_config` → `result`, `dryRun`, `generation`, `changes[]`, `restartRequired`, `message`
- `get_reload_status` → `source`, `loadedFrom`, `generation`, `lastResult`,
  `lastRemoteSuccess`, `lastApplied`, `inProgress`, `persisted`,
  `kernelPending`, `overrides`, `lastError`
- `get_runtime_status` → `signals`, `logs.stdout`, `logs.otlp`, `acl.policy`,
  `acl.denied`, `acl.dropped`, `rrl.policy`, `rrl.candidates`, `rrl.exempt`, `rrl.overLimit`, `rrl.dropped`,
  `rrl.truncated`, `rrl.logged`
- `explain_query` → `query.name`, `query.type`, `query.client_ip`, `view`,
  `acl.decision`, `acl.action`, `xdp.enabled`, `route.plugin`, `route.kind`,
  `route.matched_zone`, `route.authoritative`, `route.sql.mode`,
  `route.sql.cache.state`, `route.sql.cache.remaining_ttl_secs`,
  `route.sql.soa_serial`, `route.sql.result.status`, `route.sql.result.aa`,
  `route.sql.result.ra`, `route.nacos.cache.state`,
  `route.nacos.cache.remaining_ttl_secs`, `route.nacos.result.status`,
  `route.nacos.result.aa`, `route.nacos.result.ra`, `route.nacos.weighted`,
  per-kind `route.<kind>.cache_inspectable`,
  `route.<kind>.reason`, `resolution.status`, `resolution.aa`,
  `resolution.ra`, `resolution.answered_by`, `resolution.answers`, `reason`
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

`set_log_level`, `flush_cache`, `set_acl`, `set_rrl`, `explain_query` and
`reload_config` change process state: the first replaces the in-memory log
filters, the second drops or refills response-cache entries, the third and
fourth swap the in-memory ACL and RRL policies (plus their kernel maps when
`[xdp]` is on), `explain_query` with `resolve = true` may populate plugin caches
and overwrite cacheable plain XDP replies, and `reload_config` can publish a new
configuration unless `dry_run = true`. These six declare
`readOnlyHint = false`, `destructiveHint = false` and `idempotentHint = true`;
the other five tools declare `readOnlyHint = true`.
`flush_cache` does not touch the Nacos naming cache. None of these six modifies
configuration on disk, restarts services or performs a destructive action —
purged entries refill from the next query, an ACL/RRL change is undone by
`"reset": true` or a restart, and a resolved explanation leaves no state that
is not refilled or replaced by ordinary queries.
