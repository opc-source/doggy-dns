# Control and observability

- `/mcp` is the only token-guarded endpoint. `/healthz` and `/readyz` need no
  auth and always answer 200; `readyz` is a report, not a verdict.
- [flush_cache](../../crates/doggy-dns-control/README.md#flush_cache) accepts up to
  1024 distinct names and 1024 distinct (name, type) pairs. `clear` purges
  lazy SQL and native/forward caches across views before XDP. Purge recursive
  only for `all = true` and omit it from targeted purge results.
- `refresh` bypasses ACL and RRL. Clear targeted native/forward entries, then
  resolve up to 16 pairs concurrently per call. Wait for SQL permits within
  the lookup deadline. Clients can share an admitted SQL lookup but must
  fail fast if it is still queued. Replace lazy data only on success in
  the selected view. Overwrite cacheable plain XDP replies only.
  EDNS entries expire independently. Both operations leave SQL snapshots
  and the Nacos naming cache untouched.
- `explain_query` selects the view from `client_ip`, evaluates ACL read-only and
  reports the first matching chain entry. Read-only mode touches no counters,
  caches, LRU order, database/upstream or XDP map and only details `sql` plugins
  (other kinds report `cache_inspectable = false`). `resolve = true` uses the
  admin resolution path (bypasses ACL/RRL, may write caches/XDP) and returns a
  separate `resolution`. Output is nested snake_case; see
  [control README](../../crates/doggy-dns-control/README.md#explain_query).
- `set_log_level` replaces or resets both log filters, affects events only, and
  is not persisted. Outputs that started disabled stay disabled, and an
  `opentelemetry*` target directive is refused.
- `reload_config(dry_run, expected_generation?)` reads only the current source,
  accepts no path/URL/TOML, and returns field-plan/cache/restart details. A dry
  run validates without constructing connections, changing kernel maps or
  persisting LKG. A stale expected generation is rejected before acting, and a
  generation change before publication reports `superseded`. Reload phases are
  time-bounded and never block the management loop indefinitely.
  A queued request whose caller stopped waiting before it starts is skipped.
  `get_reload_status` and `/readyz` under `signals.reload` report source,
  loadedFrom, generation, lastResult, remote success/applied timestamps,
  inProgress, persisted, kernelPending, overrides and lastError. Generation
  starts at 1 and increments on effective baseline publication and runtime
  override changes only; unchanged, failed, rejected, superseded and dry-run
  attempts keep it. `get_config` includes the effective `overrides` list.
- Metric/span names and labels (`dns.*`, `dns.xdp.*`, `dns.rrl.*`, `dns.config.*`,
  `sql.*`, `tokio.runtime.*`) are contracts: see [observability.md](../observability.md).
