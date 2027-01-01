# Control and observability

- `/mcp` is the only token-guarded endpoint. `/healthz` and `/readyz` need no
  auth and always answer 200; `readyz` is a report, not a verdict.
- [flush_cache](../../crates/doggy-dns-control/README.md#flush_cache) accepts up to
  1024 distinct names and 1024 distinct (name, type) pairs. With explicit names,
  `record_types` defaults to `A`/`AAAA`; other stored types stay cached.
  Invalid combinations, names, types or views fail with `invalid_params` before
  any change. `clear` purges lazy SQL and native/forward caches across views
  before XDP, so concurrent writes can survive a full purge and a failed call
  may already have cleared earlier layers; no configured purge layer or a layer
  failure returns `internal_error`. Purge recursive only for `all = true` and
  omit it from targeted purge results.
- `refresh` bypasses ACL and RRL. Clear targeted native/forward entries, then
  resolve up to 16 pairs concurrently per call. Wait for SQL permits within
  the lookup deadline. Clients can share an admitted SQL lookup but must
  fail fast if it is still queued. Replace lazy data only on success in
  the selected view. Overwrite cacheable plain XDP replies only.
  EDNS entries expire independently. Both operations leave SQL snapshots
  and the Nacos naming cache untouched.
- `explain_query` selects the view from `client_ip`, evaluates ACL read-only and
  reports the first matching chain entry. Read-only mode touches no counters,
  caches, LRU order, database/upstream or XDP map, runs no middleware, emits no
  request span or metric, does not count ACL denials, and only details `sql`
  and `nacos` plugins (other kinds report `cache_inspectable = false`). Nacos
  detail reports cache state where local evidence exists, the result fixed by
  read-only evidence and whether a positive address answer is weighted; a cache
  miss proves neither a negative nor a failure and reports `cache_miss`, and
  the probe never touches ledger timestamps, arms subscriptions or contacts
  Nacos. `resolve = true`
  uses the admin resolution path (bypasses ACL/RRL, may write caches/XDP, and
  applies normal logging, metrics and answer rotation) and returns a separate
  `resolution`; with an ACL denial resolution still runs while `route` stays
  `null`. Output is nested snake_case; see
  [control README](../../crates/doggy-dns-control/README.md#explain_query).
- `set_log_level` replaces or resets both log filters, affects events only, and
  is not persisted. Unknown fields are rejected. Outputs that started disabled
  stay disabled, and an `opentelemetry*` target directive is refused.
  `set_log_level`, `set_acl` and `set_rrl` wait boundedly for an active reload
  commit and return `internal_error` without applying the override when that
  wait expires. If an override already began applying when the outer task
  bound fires, the error reports that it may still complete.
- `reload_config(dry_run, expected_generation?)` reads only the current source,
  accepts no path/URL/TOML, and returns field-plan/cache/restart details. A dry
  run validates without constructing connections, changing kernel maps or
  persisting LKG. A stale expected generation is rejected before acting, and a
  generation change before publication reports `superseded`. Reload phases are
  time-bounded and never block the management loop indefinitely. Queue admission
  and the reply wait share one MCP timeout, so a full request queue times out
  instead of blocking the caller. A queued request whose caller stopped waiting
  before it starts is skipped.
  `get_reload_status` and `/readyz` under `signals.reload` report source,
  loadedFrom, generation, lastResult, remote success/applied timestamps,
  inProgress, persisted, kernelPending, overrides and lastError. Generation
  starts at 1 and increments on effective baseline publication and runtime
  override changes only; unchanged, failed, rejected, superseded and dry-run
  attempts keep it. `get_config` includes the effective `overrides` list.
- A periodic Nacos poll that finds no effective change refreshes the
  remote-success timestamp and availability without changing `lastResult`,
  setting `inProgress` or recording a reload outcome (a comment-only edit is
  still persisted as LKG); explicit SIGHUP and listener notifications still
  record `unchanged` normally.
- `get_config` parse errors keep the `config_parse_error` code and
  `failed to parse config: ` prefix; the parser detail is sanitized like a
  reload error, so URL credentials and sensitive assignments never appear in
  the response.
- Metric/span names and labels (`dns.*`, `dns.xdp.*`, `dns.rrl.*`, `dns.config.*`,
  `sql.*`, `tokio.runtime.*`) are contracts: see [observability.md](../observability.md).
- A binary without the `otlp` feature refuses `observability.enabled`; with
  observability enabled, a binary without `profiles` refuses
  `observability.profiles.enabled`. Startup fails instead of silently dropping
  the configured output, and the `profiles` feature implies `otlp`.
- A poisoned internal lock never latches a control-plane failure: policy
  writers, RRL admission, the admin resolution sink/observer locks, the XDP
  policy/purge locks and the recursive prime state behind `/readyz` recover the
  guard, and a `json_text` tool response body that cannot be serialized returns
  `internal_error` instead of panicking.
