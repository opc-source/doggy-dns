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

[Configure views](configuration.md#views) at startup; `[[views]]` can also be
changed by [local reload](configuration.md#local-reload) or Nacos runtime
configuration. ACL and RRL changes leave the catalog intact.

A view ID is the 32-bit FNV-1a hash of its name. The loader rejects collisions
and reserves `0` for `default`. Adding or reordering views keeps pinned XDP
entries associated with the same names. A reload tracks historical id-to-name
mappings so an in-flight request or a pinned entry from a removed view keeps
its original name, and rejects a new view whose id would reinterpret another
name's historical id.

A `match_clients`-only reload swaps the selection rules without touching SQL
data. Adding, removing or renaming a declared view prepares affected SQL
metadata and snapshot data before publication; rows for a newly declared view
are read even when `zones.soa_serial` did not move. Lazy zones keep their
caches for existing view ids, and snapshot zones replace their data at the same
serial; a serial that is not forward (rollback or an exact 2^31 difference) is
rejected and keeps the served data, as in a refresh rebuild. With XDP enabled,
the kernel view tries are rewritten behind the ACL bypass so the userspace and
kernel selection tables switch together.

## Selection

The view is selected once per request, at the start of `dispatch`, from the
client's source address (an IPv4-mapped IPv6 source is normalized to IPv4),
before the ACL gate, and is fixed for the rest of the request. The longest
matching prefix wins; a source that matches no rule is `default`. Because
selection precedes the ACL, even a refused or early-error request's
`dns.request` span carries the view.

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

Lazy reads select the winning RRsets and load their records in one statement
per typed or full `ANY` lookup. Snapshots sort RRsets by numeric type
at build time and merge them on read. Both preserve record order within a type and apply the
[full ANY limits](sql-zones.md#the-writers-contract) after merging.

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
`NODATA` when either does but neither has the requested type.

Snapshot metrics
`sql.snapshot.records` and `sql.snapshot.bytes` include all stored views.

### Writer contract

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
- Weighted A/AAAA mode follows the union: a `names.weighted = 1` row in the
  selected view or `default` enables it for that `(zone, view, name)`, and a
  view cannot cancel `default`'s switch. `records.weight` travels with the
  RRset that wins the per-type merge, and weighted answers are sampled in
  userspace on every response rather than frozen in the lazy cache or XDP.
- Rows under a view the configuration does not declare are invisible to lazy
  reads; a snapshot build skips them and logs one `warn` per undeclared view,
  so a stale or renamed view cannot fail the build on its own data — except
  through the zone-level DNSSEC check, which sees every view. A view with no
  rows anywhere behaves as `default`. A historical view id retained for logs
  resolves to `default` for SQL reads once its name is no longer declared, so
  lazy and snapshot answers stay identical; its cached lazy entries are
  dropped when the declaration changes.

## XDP fast path

Before attachment, userspace seeds `VIEW_V4` and `VIEW_V6` from the shared
catalog. The kernel applies the same longest-prefix and IPv4-mapped rules.
With no configured views it skips the lookup. If the per-CPU scratch key is
unavailable, the packet goes to userspace.

`CacheKey.view_id` isolates hits and refresh leases by view. The rule cap
limits the userspace scan, but a large IPv6 catalog can still exhaust the
kernel tries. A failed seed leaves XDP off and userspace serving all queries.
A runtime reload replaces the tries behind the ACL bypass, inserting or
updating every new rule before deleting stale keys: a client keeps matching
an old or new rule instead of an early missing key that selects `default`,
while stale more-specific old rules can shadow a new rule until old keys are
deleted.

## Control plane

[`flush_cache`](../crates/doggy-dns-control/README.md#flush_cache) with `refresh`
uses the requested view (or `default` when omitted), independent of the synthetic
query's loopback address. A failed SQL refresh preserves the previous entry.
`clear` spans every view of the selected names.

[`explain_query`](../crates/doggy-dns-control/README.md#explain_query) selects
the view from `client_ip` with the same catalog and reports it as `view`; it
never reads the XDP view maps.

## Observability

`dns.view` is a span attribute on `dns.request` and `dns.resolve`, holding the
selected view's name (`default` when no rule matched), and a field on the
`query resolved` / `authority returned negative response` logs. Views add no
metric label.

## Limits and notes

- Removing or renaming a view leaves its rows in the database; they stop
  contributing until a view with that name is declared again. A DNSSEC RRset
  under **any** view, declared or not, still refuses the whole zone, so delete
  such rows before renaming a view that held signatures.
- Each view is cached under its own key in the lazy cache and the XDP map, so
  the footprint scales with the number of views actually queried.
