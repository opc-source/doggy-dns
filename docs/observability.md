# Observability (OTLP → OpenObserve / OTel Collector / Vector)

doggy-dns exports logs, metrics, traces, and CPU profiles over **OTLP/HTTP
(protobuf)**. OpenObserve is the default backend; OTel Collector and Vector use
the same `/v1/<signal>` paths, so only the endpoint (and optionally
authentication) changes.

> Export is disabled by default. Enable it with `[observability] enabled = true`.

## Signals

| Signal | Endpoint | Default | Notes |
|--------|----------|---------|-------|
| Logs | `/v1/logs` | enabled, level `info` | stdout uses the same level |
| Metrics | `/v1/metrics` | enabled, 15s interval | DNS-aware histogram buckets |
| Traces | `/v1/traces` | enabled, 5% sampling | `dns.request` / `dns.resolve` / `dns.native` / `dns.forward` / `dns.recursive` spans |
| Profiles | `/v1/profiles` | disabled | CPU only, Linux/macOS, needs the `profiles` cargo feature, OTLP Profiles Alpha |

## Runtime log level

Both filters start from the same directives: `RUST_LOG` when it parses,
`observability.logs.level` otherwise (default `info`). On a running instance the
control plane's `set_log_level` MCP tool replaces both with one `EnvFilter`-style
directive string, e.g. `doggy_dns_nacos=debug,hickory_proto=info`;
`get_runtime_status` reports the current directives under `logs`, and `reset`
restores the startup ones. Outputs that started disabled (`logs.stdout = false`,
`logs.enabled = false`) stay disabled. The switch affects events only — trace
span sampling is unchanged — and does not persist: a restart starts from the
configured levels. Every filter installed on the OTLP output appends exclusions
for the OTel SDK's own crates, so the bridge never re-exports the SDK's logs;
directives naming an `opentelemetry*` target are refused (and such a `RUST_LOG`
is ignored), because `EnvFilter` picks the longest matching target and a more
specific one would out-rank those exclusions. Each change emits one `INFO`
event (fields `change` and `directives`) before the new filters take effect, so
the record is governed by the filters being replaced.

## Quick start: OpenObserve

Start OpenObserve (or use an existing deployment):

```bash
podman run -d --name openobserve -p 5080:5080 \
  -e ZO_ROOT_USER_EMAIL=root@example.com \
  -e ZO_ROOT_USER_PASSWORD='Complexpass#123' \
  public.ecr.aws/zinclabs/openobserve:latest
```

Configure doggy-dns with the minimal enabled block, then export the password
(never commit it) and run:

```toml
[observability]
enabled = true
backend = "openobserve"
endpoint = "http://127.0.0.1:5080/api/default"
basic_auth = { username = "root@example.com", password = "${OPENOBSERVE_PASSWORD}" }
```

```bash
export OPENOBSERVE_PASSWORD='Complexpass#123'
cargo run --release -- config/doggy-dns.toml
```

Signal toggles, intervals, sampling and per-signal endpoint overrides are in
[Configuration reference](#configuration-reference).

In OpenObserve, open **Logs / Metrics / Traces / Profiles** and select the
`doggy-dns` stream (or `default` if `stream-name` is not set). OpenObserve
sanitizes stream names: a `stream-name` of `doggy-dns` appears as
`doggy_dns`. Metrics are flattened into one stream per metric
(`dns_queries`, `dns_query_duration_bucket`, `dns_query_duration_count`,
`dns_query_duration_sum`, ...).

The endpoint is the OpenObserve **base** URL, `http://<host>:5080/api/<org>`;
doggy-dns appends `/v1/<signal>`. Do not put a trailing slash or a `/v1` suffix
in `[observability] endpoint` — use the per-signal `endpoint` for a full URL
(trailing slashes there are normalized). OTLP/HTTP protobuf is the only
supported protocol; there is no `protocol` config field, and non-empty
`OTEL_EXPORTER_OTLP_*_PROTOCOL` values other than `http/protobuf` are ignored
with a warning.

## Configuration reference

```toml
[observability]
enabled = false
log_format = "text"            # stdout log format: text (default) or json
backend = "openobserve"        # openobserve | otel-collector | vector | custom
endpoint = ""                  # empty: env var, then backend default
#service_name = "dns-edge"     # omit for OTEL_SERVICE_NAME / resource attributes / doggy-dns
environment = ""               # deployment.environment.name
timeout_secs = 10
headers = {}                   # values support ${ENV_VAR}
#basic_auth = { username = "root@example.com", password = "${OPENOBSERVE_PASSWORD}" }
resource_attributes = {}

[observability.logs]
enabled = true
level = "info"                 # stdout + OTLP; RUST_LOG overrides; trace|debug|info|warn|error
stdout = true
endpoint = ""                  # full URL override

[observability.metrics]
enabled = true
interval_secs = 15
temporality = "cumulative"     # cumulative | delta
per_zone_sql = true            # one series per SQL zone; the plugin total is always exported
endpoint = ""

[observability.traces]
enabled = true
sample_ratio = 0.05            # tracing::error! spans are always captured
max_queue_size = 8192
max_export_batch_size = 512
scheduled_delay_ms = 2000
endpoint = ""

[observability.profiles]
enabled = false                # requires a binary built with `--features profiles`
interval_secs = 60
duration_secs = 10
frequency_hz = 99
endpoint = ""
```

### Backend presets

| `backend` | Default endpoint | Profiles |
|-----------|------------------|----------|
| `openobserve` | `http://127.0.0.1:5080/api/default` | supported (Alpha) |
| `otel-collector` | `http://127.0.0.1:4318` | requires feature gate + pipeline |
| `vector` | `http://127.0.0.1:4318` | **not supported** |
| `custom` | must set `endpoint` | depends on the receiver |

Presets only supply defaults and startup warnings; the endpoint path logic is
always `<base>/v1/<signal>`.

### Endpoint precedence

1. per-signal `endpoint` (full URL)
2. `[observability] endpoint` (base URL)
3. `OTEL_EXPORTER_OTLP_<SIGNAL>_ENDPOINT` (full URL)
4. `OTEL_EXPORTER_OTLP_ENDPOINT` (base URL)
5. backend preset default

Headers merge from `OTEL_EXPORTER_OTLP_HEADERS`, then config headers (config
wins). Values from `OTEL_EXPORTER_OTLP_HEADERS` and
`OTEL_RESOURCE_ATTRIBUTES` are percent-decoded (`%20`, `%2C`, ...).
`basic_auth` adds `Authorization: Basic ...` only when no `Authorization`
header is configured.

Resource attributes merge from `OTEL_RESOURCE_ATTRIBUTES`, then
`resource_attributes` (config wins). `service.name` is resolved from
`service_name` → `OTEL_SERVICE_NAME` → resource attributes → `doggy-dns`.

`host.name` defaults to `HOSTNAME`/`COMPUTERNAME`, then the OS hostname, and
`service.instance.id` is `<host.name>-<pid>`; an explicitly configured
`host.name` drives both. Alongside it, doggy-dns publishes
`doggy_dns.ip_addr` (the reachable node address) and its listener ports
(`doggy_dns.dns.port`, `doggy_dns.control.port` whenever the control plane is
enabled, and TLS/HTTPS ports when enabled) so centralized consoles can discover
and join instances from telemetry alone. See
[configuration.md](configuration.md#control-plane).

## OTel Collector

Point doggy-dns at the Collector's OTLP/HTTP receiver:

```toml
[observability]
enabled = true
backend = "otel-collector"
endpoint = "http://127.0.0.1:4318"
```

Collector pipeline (OpenObserve exporter):

```yaml
receivers:
  otlp:
    protocols:
      http:
        endpoint: 0.0.0.0:4318

exporters:
  otlphttp/openobserve:
    endpoint: http://openobserve:5080/api/default
    headers:
      Authorization: Basic <base64(email:password)>
      stream-name: doggy-dns

service:
  pipelines:
    logs:
      receivers: [otlp]
      exporters: [otlphttp/openobserve]
    metrics:
      receivers: [otlp]
      exporters: [otlphttp/openobserve]
    traces:
      receivers: [otlp]
      exporters: [otlphttp/openobserve]
```

For profiles, start the Collector with
`--feature-gates=+service.profilesSupport`, add `profiles_endpoint` to the
exporter, and add a `profiles` pipeline (OpenObserve's OTLP profiles support is
Alpha). If the Collector is not configured for profiles, leave
`observability.profiles.enabled = false`.

## Vector

Vector's `opentelemetry` source accepts OTLP/HTTP and OTLP/gRPC. doggy-dns uses
HTTP:

```toml
[observability]
enabled = true
backend = "vector"
endpoint = "http://127.0.0.1:4318"
```

```yaml
sources:
  doggy_dns:
    type: opentelemetry
    http:
      address: 0.0.0.0:4318
    decoding:
      codec: otlp
```

Vector receives logs/metrics/traces (not profiles) and forwards them to
OpenObserve or another backend with its own sinks, so doggy-dns stays a
single-target OTLP producer. Keep `observability.profiles.enabled = false`.

## Metrics

### Configuration reload metrics

When OTLP metrics are enabled, configuration publication records low-cardinality
instruments without version, path, digest, error or service labels:

| Metric | Kind | Meaning |
|---|---|---|
| `dns.config.reload` | counter | Reload and dry-run outcomes, with `dns.config.result` limited to `applied`, `unchanged`, `planned`, `rejected`, `failed`, `restart_required`, `superseded` |
| `dns.config.reload.duration` | histogram (ms) | Time spent reading and applying a reload candidate, including dry-run attempts |
| `dns.config.generation` | gauge | Current accepted generation, including runtime override changes |
| `dns.config.remote.available` | gauge | Whether the last Nacos remote read succeeded (Nacos source only) |
| `dns.config.lkg.active` | gauge | Whether the running configuration came from LKG |
| `dns.config.lkg.age` | gauge (s) | Seconds since the active LKG configuration's persisted `applied_at`, sampled live at scrape time; exported only while an LKG is active |
| `dns.config.lkg.persist_failures` | counter | Failed LKG writes |

| Metric | Type | Unit | Attributes |
|--------|------|------|------------|
| `dns.queries` | counter | `1` | `dns.question.type`, `network.protocol.name`, `dns.response.code`, `dns.authority` |
| `dns.query.duration` | histogram | `ms` | same |
| `dns.queries.in_flight` | up/down counter | `1` | — |
| `dns.rrl.limited` | counter | `1` | `dns.rrl.category` (`positive`, `nodata`, `nxdomain`, `referral`, `error`), `dns.rrl.action` (`drop`, `truncate`), `dns.rrl.log_only` (`true`, `false`) |
| `dns.xdp.queries` | counter | `1` | `dns.xdp.result` (`hit`, `negative_hit`, `stale_hit`, `miss`, `expired`, `drop`, `acl_refused`, `acl_dropped`, `rrl_dropped`, `rrl_truncated`, `rrl_logged`) |
| `sql.zones` | gauge | `1` | `dns.authority`, `sql.state` (`loaded`, `unloaded`) |
| `sql.lazy.entries`, `sql.lazy.bytes`, `sql.lazy.retired_entries`, `sql.lazy.retired_bytes` | gauge | `1`, `By`, `1`, `By` | `dns.authority`, `dns.zone` |
| `sql.lazy.in_flight` | gauge | `1` | same |
| `sql.snapshot.records`, `sql.snapshot.bytes` | gauge | `1`, `By` | same |
| `sql.snapshot.builds`, `sql.snapshot.build_failures` | counter | `1` | same |
| `sql.snapshot.lookups`, `sql.snapshot.lookup_failures` | counter | `1` | same |
| `sql.poll.age` | gauge | `s` | `dns.authority` |
| `sql.source.down` | gauge | `1` | `dns.authority` |
| `sql.zone.age` | gauge | `s` | `dns.authority`, `dns.zone`, `sql.zone.load_mode` (`lazy`, `snapshot`); the plugin total carries only `dns.authority` |
| `sql.lazy.hits`, `sql.lazy.misses`, `sql.lazy.stale_hits`, `sql.lazy.outage_stale_hits`, `sql.lazy.retired_hits` | counter | `1` | same |
| `sql.lazy.lookup_failures`, `sql.lazy.rejected_stale`, `sql.lazy.rejected_inflight` | counter | `1` | same |
| `sql.lazy.refreshes` | counter | `1` | same |
| `sql.refresh.failures` | counter | `1` | `dns.authority` |
| `tokio.runtime.workers` | gauge | `1` | `tokio.runtime.name` (`dns`, `recursive`) |
| `tokio.runtime.alive_tasks` | gauge | `1` | same |
| `tokio.runtime.global_queue_depth` | gauge | `1` | same |

`sql.lazy.rejected_stale` counts lookups that fail because the fallback is
too old. A successful refill leaves the counter unchanged.

`sql.lazy.outage_stale_hits` is a subset of `sql.lazy.stale_hits`, and
`sql.lazy.retired_hits` answers a current miss, so those lookups also count in
`sql.lazy.misses`. `sql.lazy.entries`/`bytes` include the retired generation,
with `retired_*` as its subset. Do not sum these series as disjoint.
`sql.snapshot.lookup_failures` is likewise a subset of `sql.snapshot.lookups`,
which counts every lookup the snapshot served — an overlay negative that fell
through to a later plugin included. Each zone's per-zone points belong to
exactly one family, while both plugin totals (no
`dns.zone` attribute) are recorded every sample: a family with no zone reports
zero gauges instead of freezing at its last value (its counters simply stop; a
later flip back starts from the new handler's totals). A zone that flips
`load_mode` or disappears has the abandoned family's memory gauges recorded as
zero. `sql.zone.age` is the shared view-freshness gauge (metadata
read age for lazy, snapshot build age for snapshot); its per-zone points carry
`sql.zone.load_mode` and its plugin total is the stalest zone across both modes.
The age series of a zone that left a family is not re-recorded, so filter
per-zone age by `sql.zone.load_mode` (or by the zone's current `mode` in
`/readyz`). The plugin-total age is likewise skipped when the plugin has no
loaded zone: it keeps its last value while `sql.zones{sql.state="unloaded"}` is the
live signal. Snapshot size has no config cap, so alert on
`sql.snapshot.records`/`sql.snapshot.bytes` per zone (and the matching `/readyz`
fields) to catch a zone growing past its host's memory budget.

Buckets: `0.1, 0.25, 0.5, 1, 2.5, 5, 10, 25, 50, 100, 250, 500, 1000, 2500,
5000` ms. Query names and client IPs are intentionally **not** metric
attributes (cardinality); use logs/traces for those. Numeric-only unknown
QTYPE/RCODE labels (`RecordType::Unknown(_)`, `ResponseCode::Unknown(_)`) are
collapsed to `UNKNOWN` in metrics for bounded cardinality; named variants keep
their spelling, and logs/spans still carry the detailed value.

The `tokio.runtime.*` gauges come from Tokio's stable `RuntimeMetrics` API and
are read by the metric reader at each export, so a point is a snapshot taken at
the `interval_secs` tick rather than a continuously updated value. The DNS
runtime and every dedicated recursion pool are instrumented; the management
runtime's tasks are not represented. A `recursive` plugin with
`worker_threads` set contributes its own series under
`tokio.runtime.name = "recursive"`, and every such pool shares that one label,
so two recursive plugins are indistinguishable there (use `/readyz` to tell
them apart). A plugin without `worker_threads` adds no series: it runs on the
`dns` runtime. A recursive entry appears as `recursive[<name>]` in
`dns.authority` (the same label `/readyz` uses); recursion adds no metric
*names* of its own.

`acl_refused` counts kernel-generated `REFUSED` replies and `acl_dropped` counts
kernel drops; refusals and drops that reach userspace are not included.

`dns.rrl.limited` counts over-limit outcomes observed by userspace middleware,
including log-only verdicts. Early errors before middleware admission appear
in MCP `rrl.overLimit` only. With RRL enabled, `rrl.candidates` counts client
UDP candidates reaching the handler, including `rrl.exempt`. ACL drops are
excluded. These are policy decisions, not send confirmations. XDP reports
kernel decisions via `dns.xdp.queries{result=rrl_dropped|rrl_truncated|rrl_logged}`.

The `dns.xdp.queries` instrument is created whenever metrics are enabled, but
only emits data points when `xdp.enabled` is also true on Linux with the `xdp`
feature built in. `negative_hit` covers both NXDOMAIN and NODATA entries;
`hit` is a positive answer. Kernel-served answers never appear in `dns.queries`,
so total demand is `dns.queries` plus
`dns.xdp.queries{result=hit|negative_hit}`; do not add `miss`/`expired`,
which also appear in `dns.queries`. With `xdp.refresh_mode = "stale"`,
`hit`/`negative_hit` also include replayed expired entries and `stale_hit` is
their stale subset (do not add it to the demand total), while `expired` counts
only the refresh leaders passed to userspace. Values come from a per-CPU map polled once
per `interval_secs`, so they lag by up to one poll plus
one export interval but are exact counts, not a sample, unless the program was
reloaded (a counter that went backwards starts fresh, so deltas stay
non-negative while the counts since the last poll are lost). Kernel-side
failure records are logs, not metrics: they arrive under the
`doggy_dns_xdp::kernel` target at `warn`/`error` level. See
[xdp.md](xdp.md) for the kernel side.

The `sql.*` instruments come from a collector that samples every `sql` plugin
once per `interval_secs` and shares that snapshot with `/readyz`, so a
readiness probe never walks the zone map and both surfaces report the same
instant. Per-zone series carry `dns.zone` and are on by default; set
`metrics.per_zone_sql = false` to drop that attribute and keep only the plugin
total (the same instruments sum the zones, taking the stalest metadata age).
Counters report the increment since the previous sample — a first sample
reports the totals so far, and a total that goes backwards (a rebuilt zone
handler) is reported as its new total, so the restarted counter does not stall.
The plugin total is the sum of the per-zone increments, so a zone that
disappears cannot add the remaining total again. Gauges are point-in-time;
`sql.zone.age` takes the stalest zone and grows until the next change is read
or snapshot rebuilt (a static database looks old by design); the
`sql.zone.load_mode` label separates the two. `sql.zones{sql.state="unloaded"}`
exposes a zone that is not loading; `sql.poll.age` is the change-probe
heartbeat (`PRAGMA data_version` on SQLite, a manifest query on
PostgreSQL/MySQL) — it only grows while that probe keeps failing, so a database
that stops answering trips it while a static one does not.
`sql.refresh.failures` counts metadata rounds that failed, including a round
that failed only because a snapshot build did — so it overlaps
`sql.snapshot.build_failures`, and a zone-local build problem is not a database
outage. `/readyz` reads the same snapshot, so its SQL section is at most one
`interval_secs` old even when metric export is off. Zone names are
high-cardinality on a deployment with many zones, which is why per-zone output
can be turned off.

`/readyz` (and the MCP `get_runtime_status`) reports each `recursive` plugin
under `recursive[<name>]`: `pool`
(`shared` when it runs on the DNS runtime, `dedicated` with its own threads),
`workerThreads`, `primed` (the root-reachability probe last succeeded),
`lastError` and `lastSuccessAgeSecs`. The probe re-runs after `clear all`; it is
a readiness signal only and never affects a client lookup, and `/readyz` still
answers 200.

## Traces

| Span | Attributes |
|------|------------|
| `dns.request` | `request_id`, `dns.question.name`, `dns.question.type`, `network.protocol.name`, `client.address`, `client.port`, `dns.acl.action` (denials only), `dns.view`, `dns.response.code`, `dns.authority`, `dns.answers.count`, `dns.duration_ms`, `otel.kind=server` |
| `dns.resolve` | `dns.question.name`, `dns.question.type`, `dns.view`, `dns.authority`, `dns.answers.count` |
| `dns.forward` | `dns.question.name`, `dns.question.type`, `dns.upstream.count`, `dns.answers.count`, `otel.status_code`, `otel.kind=client` |
| `dns.native`, `dns.recursive` | `dns.question.name`, `dns.question.type`, `dns.answers.count`, `otel.status_code`, `otel.kind=client` |
| `dns.error` | `error.message`, `error.target`, `code.filepath`, `code.lineno`, `otel.status_code=ERROR`, `doggy.force_sample=true` |

Sampling is parent-based trace-ID ratio for normal traffic.

`dns.view` is the selected view's name (`default` when no rule matched), chosen
once per request before the ACL gate, so even a refused or early-error request
carries it. It is a span field and a field on the `query resolved` /
`authority returned negative response` logs. Views add no metric label. See
[views.md](views.md#observability).

**Every `tracing::error!` event is eligible for force capture** as a dedicated
`dns.error` span (attributes in the table above), regardless of `sample_ratio` —
even at `0`. The bridge caps these spans at 16 per second so an upstream outage
cannot flood the trace queue; excess errors still appear in logs. Each span is a
child of the current request span, so it keeps the original `trace_id` even when
head sampling dropped the root; outside any span it becomes a root span. OTel
SDK internal ERROR logs are excluded to avoid an export feedback loop.

> This is driven by `tracing::error!`, not by DNS response codes. Authority
> paths that log at `WARN` do not trigger it: the `forward` and `recursive`
> authorities log upstream lookup failures (including deadline hits) at `WARN`,
> and `recursive` negatives at `DEBUG`, so those do not force-sample. A failed
> client reply send logs at `ERROR` and does trigger capture.

## Profiles

Profiles are CPU-only, collected with `pprof` on Linux/macOS, and exported to
`/v1/profiles` using the OTLP `profiles.v1development` dictionary layout.
`sample_type` is `cpu/nanoseconds`; values are `sample_count * period`.

Profiles are compiled behind the `profiles` cargo feature: build with
`cargo build --release --features profiles` (the default `otlp` feature no
longer links `pprof`; published container images include `profiles`). With
`observability.enabled = true`, enabling `observability.profiles.enabled = true`
in a binary without the feature fails startup with
``observability.profiles.enabled requires a binary built with the `profiles`
cargo feature``.

Requirements and caveats:

- OpenObserve profiles support is **Alpha**. Verified on the OpenObserve
  **v1.1.2** open-source build: an active CPU profile is stored as a
  `stream_type=profiles` stream and is queryable. List it with
  `GET /api/<org>/streams?type=profiles&offset=0&limit=10`; the stream may not
  appear until the first non-empty profile is flushed.
- The Collector needs the profiles feature gate and pipeline (see above);
  Vector cannot receive profiles at all.
- Release builds keep their symbol table for useful function names: the
  workspace release profile uses `strip = "debuginfo"`, which drops DWARF but
  keeps `.symtab`; do not switch it to `strip = "symbols"`.
- Collection windows with no CPU samples are skipped (no empty profile is sent),
  which is why the signal is off by default along with its sampling overhead.

## Operational notes

- Export never blocks DNS serving; OTel batch processors drop on queue
  overflow. Increase `max_queue_size` or lower `sample_ratio` under high QPS.
- Both outputs default to `info`, so the per-query `query resolved` (handler)
  line is on by default. With `middleware.logging = true`, the logging
  middleware adds `dns query received` and `dns query completed`; all three are
  very chatty at DNS QPS. Set `level = "warn"` in production, and consider
  `middleware.logging = false`.
- On shutdown, providers are flushed with `timeout_secs`; the profile task is
  aborted.
- Secrets in `basic_auth` are redacted from `Debug`; headers are never logged.
  Prefer `${ENV_VAR}` for passwords.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| `401 Unauthorized` | Check `basic_auth` / `Authorization` header; OpenObserve needs Basic auth |
| `404` on all signals | Endpoint must be the base (`.../api/default`), not a full `/v1/...` URL |
| No profiles in OpenObserve | Build with `--features profiles` (or use a published image), generate CPU load (empty collection windows are skipped), enable `profiles.enabled`, then check `GET /api/<org>/streams?type=profiles&offset=0&limit=10` |
| Traces missing under load | Lower `sample_ratio` or increase `max_queue_size`; `tracing::error!` spans are force-sampled and should still appear |
| Logs missing | Log level defaults to `info` for both outputs; set `observability.logs.level` or `RUST_LOG` |
| Collector rejects profiles | Start with `--feature-gates=+service.profilesSupport` and add a profiles pipeline |

## Alerting starting points

These are starting points, not hard contracts; tune thresholds against your own
traffic. All series carry the labels documented in
[Metrics](#metrics).

| Signal | Watch for | Why it matters |
|--------|-----------|----------------|
| `dns.xdp.*` hit/miss/expired and `dns.rrl.*` drops | Sudden miss or drop ratio change after a deploy | Cache bypass, policy sync failure or rate policy mismatch |
| `sql.source.down`, `sql.refresh.failures`, `sql.poll.age` | `source.down = 1` or polling age growing | SQL zones are serving stale or failing lookups |
| `sql.lazy.rejected_stale` / `sql.lazy.in_flight` | Sustained non-zero | Lookups are hitting the stale or in-flight guards |
| `dns.config.reload` (`dns.config.result` = failed/rejected) and `dns.config.generation` | Failures increasing or generation stuck | Bad config candidate or failed kernel publication |
| `/readyz` `reload.kernelPending` | Stuck `true` | Kernel maps did not accept the latest policy; bypass remains active |
| `tokio.runtime.*` worker metrics | `global_queue_depth` sustained near saturation or `alive_tasks` growing without bound | DNS workers are under-provisioned or blocked |

For incident triage, use `explain_query` with `resolve = false` for a read-only
view/ACL/route diagnosis, then `get_reload_status` and `/readyz` for
configuration publication state.
