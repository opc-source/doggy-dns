# Views

- Config `[[views]]` (`name`/`match_clients`) requires an enabled `sql`
  plugin; `set_acl`/`reset` do not touch it. A view's id is a stable name hash
  and historical ids stay resolvable, so a pinned XDP entry keeps matching its
  view. Fields and rules: [views.md](../views.md).
- Reload supports `[[views]]` changes: a `match_clients`-only change replaces
  routing rules without rebuilding SQL data; declaration changes (add, remove
  or rename) prepare affected SQL metadata and snapshot data before
  publication, including rows that already exist without a serial bump, then
  replace the shared catalog and kernel view tries. A view-reload snapshot
  replacement may stay at the same serial but must not go backwards; a rollback
  or an exact 2^31 difference keeps the served data ([SQL zones](sql-zones.md)).
  A new view whose id would reinterpret a historical id is rejected.
- Selection is once per request, from the source address (IPv4-mapped
  normalized), before the ACL gate; longest prefix wins and no match is
  `default`. The in-process refresh passes an explicit view instead.
- `default` is the baseline and a view only adds or overrides — no tombstone.
  An RRset is view-first; `names_has`/`is_cut` are unions, so a `default` cut
  applies to every view; `NXDOMAIN` only when neither view has the name.
  The weight switch uses the same union: only the selected view's row (a
  historical id resolved to `default` reads `default`) or the `default` row
  counts, never another declared view's row. Rows of an undeclared view are
  invisible to lazy reads and skipped by a snapshot build, with one `warn` per
  undeclared view. SOA/serial stay per zone.
- XDP selects from the same catalog and keys the cache per view, so a hit never
  crosses views; an expired entry elects one refresh leader per view, and a
  purge has no view dimension. A runtime view-map replacement inserts or
  updates every new rule before deleting stale keys: a client keeps matching
  an old or new rule instead of an early missing key/default, while stale
  more-specific old rules can shadow a new rule until old keys are deleted.
- `flush_cache` `view` is refresh-only (`invalid_params` with `clear`/`all` or
  an unknown name); omitted means `default`, and the outcome echoes it.
- `dns.view` is on the `dns.request`/`dns.resolve` spans and on the
  query-completion and negative logs; views add no metric label. Details:
  [views.md](../views.md).
