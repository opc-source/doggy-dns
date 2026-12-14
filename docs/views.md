# Views

BIND-style views let one SQL zone answer different records depending on the
client's source address. Views apply to `kind = "sql"` zones only; `nacos`,
`native`, `forward` and `recursive` ignore the selected view. `default` is the
implicit baseline: it is never declared, holds the rows every client sees, and
answers any source that matches no rule.

```mermaid
flowchart TD
    Q[query] --> S[source address]
    S --> C[ViewCatalog::select<br/>longest prefix, 0 = default]
    C --> H[view fixed for the request<br/>dns.view on the span]
    H --> A[authority chain]
    A -->|sql| M[merged read: view over default]
    A -->|nacos / native / forward / recursive| X[view ignored]
    C -. same catalog .-> K[XDP VIEW_V4 / VIEW_V6<br/>id into CacheKey.view_id]
```

## Configuration

```toml
[[views]]
name = "beijing"
match_clients = ["10.1.0.0/16", "10.2.0.0/16"]

[[views]]
name = "shanghai"
match_clients = ["10.3.0.0/16"]
```

- `[[views]]` is startup configuration: views are not read from the database
  and `set_acl`/`reset` do not touch them, so adding, removing or renaming one
  needs a restart. A non-empty list requires at least one enabled `sql` plugin.
- `name` must match `[a-z0-9_-]{1,63}` and be unique; `default` is reserved and
  at most 4096 views are accepted.
- `match_clients` takes at least one address or CIDR, in the same syntax as
  `[acl]`. An `::ffff:a.b.c.d` block is rejected because a source is normalized
  to IPv4 and the rule could never match, and the same block may not be claimed
  by two views. The rules across every view are capped at 4096: each request
  scans the list once, so an unbounded list would cost every query. The cap
  bounds rules, not the kernel tries' node count: a legal IPv6 catalogue can
  still exhaust the kernel view tables, which leaves the fast path off
  (userspace serves every query, as on any other attach failure).
- A view's id is the FNV-1a 32-bit hash of its name. `0` is reserved for
  `default`, and a name hashing to `0` or to another view's id is rejected. Ids
  stay stable when views are added or reordered, so an entry pinned in an XDP
  map keeps matching its view across a restart.
- A view has no SOA, serial, `authoritative` or `load_mode` of its own; those
  stay per zone.

## Selection

The view is selected once per request, at the start of `dispatch`, from the
client's source address (an IPv4-mapped IPv6 source is normalized to IPv4),
before the ACL gate, and is fixed for the rest of the request. The longest
matching prefix wins; a source that matches no rule is `default`. Because
selection precedes the ACL, even a refused or early-error request's
`dns.request` span carries the view.

The in-process refresh used by `flush_cache` `strategy = "refresh"` supplies an
explicit view instead of a source address; omitted means `default`.

## SQL storage

`names` and `rrsets` carry a `view` column (`TEXT NOT NULL DEFAULT 'default'`;
`VARCHAR(255) COLLATE utf8mb4_0900_as_cs` on MySQL) that is part of their keys.
`view` must be canonical lowercase (`CHECK (view = lower(view))`): it is
compared byte-for-byte with the configured view name, and a spelling the
catalog cannot declare would otherwise vanish from every read.

| Table | Keys |
|-------|------|
| `names` | `PRIMARY KEY (zone_id, view, name)`, plus `names_cuts` on `(zone_id, view) WHERE is_cut = 1` (MySQL: a plain `(zone_id, is_cut, view)` index, so the zone's cut list is ranged, not scanned) |
| `rrsets` | `UNIQUE (zone_id, view, name, record_type)`, plus `(zone_id, record_type, view)` |

`zones` is unchanged: SOA, serial, `authoritative` and `load_mode` stay per
zone. `records` hangs off `rrset_id` and has no view. Writing the baseline may
omit `view`, which defaults to `default`. A view stores only its override rows,
never a copy of the baseline.

### Merged read

One lookup binds `view IN (V, 'default')` and merges in the same transaction:

| Method | Rule |
|--------|------|
| `rrset(owner, type)` | V's RRset wins; `default`'s answers when V has none |
| `all_rrsets(owner)` | merged by `record_type`; V wins over `default` per type |
| `names_has(name)` | V **or** `default` holds the name |
| `is_cut(name)` | V's cut **or** `default`'s |
| `has_dnssec()` | zone-level, view-independent |

`V = default` reads one row set. An RRset row with no records is treated as
absent, so it cannot blank out `default`; the `default` row answers instead.
Negatives follow the union: `NXDOMAIN` only when neither view holds the name,
`NODATA` when either does but neither has the requested type. The negative SOA
and its TTL come only from the `zones` row, so every view answers with the same
SOA and serial.

The lazy and snapshot stores merge identically; a snapshot keeps only the
override rows and its `sql.snapshot.records`/`bytes` count every view.

### Writer contract

`default` is the baseline; a view row only adds or overrides.

- No tombstone: a view cannot delete a `default` name or type. To withhold a
  record, change `default`, or move the client to a different zone.
- A name that needs wildcard/`ANY` existence semantics in a view needs its own
  `names` row in that view. An `rrsets`-only row still answers an exact query,
  but existence is the union with `default`.
- A `default` cut applies to every view; a view can override the cut's `NS`
  data but cannot cancel the cut.
- A view must not CNAME a name that `default` also holds another type at: the
  per-type merge answers a type `default` has directly, before probing for a
  CNAME, so only the view's missing types would follow the alias, and
  `any = "full"` would mix a CNAME with other types.
- Bump `zones.soa_serial` on every change as usual: one serial covers every
  view, and a snapshot rebuild reloads all of them together.
- Rows under a view the configuration does not declare are invisible to lazy
  reads; a snapshot build skips them and logs one `warn` per undeclared view,
  so a stale or renamed view cannot fail the build on its own data — except
  through the zone-level DNSSEC check, which sees every view. A view with no
  rows anywhere behaves as `default`.

## XDP fast path

With `[xdp]` on, the kernel selects the view itself from the same compiled
catalog: `VIEW_V4`/`VIEW_V6` are LPM tries keyed by the parsed source address,
where the longest prefix wins and a missing key is `0` (`default`), matching
`ViewCatalog::select`. An IPv4-mapped IPv6 source is looked up in `VIEW_V4`
through the same normalization the userspace catalog applies. With no
`[[views]]`, the runtime config tells the kernel to skip the lookup and key
`default`, so a deployment without views pays nothing on the cache path. If the
per-CPU key scratch cannot be read, the packet goes to userspace instead of
being keyed `default`, so the kernel never guesses a view.

The id is folded into `CacheKey.view_id` (`0` = `default`), so a hit never
crosses views: a client cannot replay another view's reply, and an expired
entry elects one refresh leader per view. `CacheKey.view_id` occupies the
structure's former trailing padding, so the entry layout and
`CACHE_FORMAT_VERSION` (`3`) are unchanged.

- Seeding happens before the program is attached, from the same `Arc` catalog
  the handler selects with, so the kernel id and the userspace verdict for one
  client cannot disagree. A failed write aborts XDP initialization: the fast
  path stays off and userspace serves every query.
- `set_acl` and `set_rrl`/reset rebuild only their own maps and never touch the
  two view tries.
- A purge has no view dimension: a per-name purge drops the name's entry in
  every view and `clear` empties the map. `refresh` names one view (omitted
  means `default`) and overwrites only that view's entry; the refresh query
  carries no OPT, so an EDNS-shaped entry lives out its own deadline.
- Nothing in the SQL path invalidates the kernel cache: a committed change
  lands after the entry's own deadline, plus one `refresh_lease_secs` lease in
  `stale` mode. Mechanics: [xdp.md](xdp.md).

## Control plane

`flush_cache` accepts `view` only with `strategy = "refresh"`. The value must be
a declared view name or the explicit `"default"`; omitted means `default`. An
unknown name, and `view` combined with `clear` or `all`, is `invalid_params`. A
refresh outcome echoes the view it resolved through; `clear` has no view
dimension. Refresh covers the SQL lazy caches and the resolver caches; a
snapshot zone ignores `flush_cache` and waits for its next serial bump.

## Observability

`dns.view` is a span attribute on `dns.request` and `dns.resolve`, holding the
selected view's name (`default` when no rule matched), and a field on the
`query resolved` / `authority returned negative response` logs. Views add no
metric label.

## Limits and notes

- Views are static configuration; every change needs a restart.
- Removing or renaming a view leaves its rows in the database; they stop
  contributing until a view with that name is declared again. A DNSSEC RRset
  under **any** view, declared or not, still refuses the whole zone, so delete
  such rows before renaming a view that held signatures.
- Each view is cached under its own key in the lazy cache and the XDP map, so
  the footprint scales with the number of views actually queried.