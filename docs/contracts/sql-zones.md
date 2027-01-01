# SQL zones

- One SQL plugin is one chain entry. Route by longest served suffix. The
  database `zones` table decides membership, ownership and lazy/snapshot mode.
  Plugin `zones` only filters rows. Re-enumerate each metadata round. Add new
  rows and retain deleted origins as `SERVFAIL` tombstones until restored.
- Startup enumeration has 30 s. Until metadata loads, configured origins give
  `SERVFAIL` (provisional for overlay). First successful enumeration replaces
  that provisional set and warns once per missing filter origin. Enumeration
  failure marks the whole source down.
- PostgreSQL and MySQL use read-only REPEATABLE READ transactions on
  pooled and dedicated refresh connections. Read the SOA serial and zone
  data from one snapshot even if the server defaults to READ COMMITTED.
  TLS follows the DSN (`sslmode`/`ssl-mode` and root/client certificate
  parameters); validation rejects invalid or unsupported `ssl*` parameters
  instead of downgrading, including uppercase or malformed parameter names,
  malformed escapes and repeated TLS settings. The same read-only session
  settings apply on TLS connections.
- Bump serial on every change. PostgreSQL/MySQL depend on serial movement.
  Snapshot rebuilds require forward progress, except retrying a failed build at
  the serial it failed so a repaired row installs without a serial bump.
  Reject rollback and exact 2^31 differences, retaining old metadata.
  Lazy-to-snapshot builds must not trail or be incomparable with the served
  serial. Retry an accepted snapshot switch at the same serial after an
  interrupted metadata round.
  Validate lazy delegations against the routing serial across metadata polls.
  A non-referral for a routed cut fails closed without publishing or purging
  cache entries.
- Owner negatives `Break` and overlay negatives `Skip`. Retired generations
  serve only positives and referrals. With a healthy source, entries beyond
  `max_stale_secs` require an immediate fresh lookup. Check the limit again
  before falling back after a failed lookup. Count `sql.lazy.rejected_stale`
  only when the age limit prevents fallback and the lookup fails.
  [Confirmed outages](../sql-zones.md#availability-during-a-source-outage)
  suspend that bound, including outages confirmed during a failed lookup.
- Full purge or metadata serial advance isolates pending lazy lookups.
  Within one epoch, view and name, the newest observed SOA serial wins
  regardless of completion order or LRU eviction during a read. Even the
  leader must reject a read behind or incomparable with the serial known
  for that name when the lookup began. A newer serial invalidates all older
  types for that name. At equal serials, types coexist and NXDOMAIN is
  exclusive. A conflicting refresh must match the observed revision;
  concurrent cold misses that both return NXDOMAIN at that serial may replace
  each other's shared NXDOMAIN slot. A newly discovered delegation replaces the
  original question until metadata routes by the cut. Retire referrals by their
  actual cut in the same view without resetting their age. Followers of a
  superseded lookup use a fresh current answer or retry once within the
  original deadline. A failed retry cannot use retired data.
  After a failed lookup, recheck the current generation first. Only cold
  misses may fall back to retired data.
- Batch lazy additions and switches to lazy at metadata commit. Reclaim
  shares together after snapshot builds. Each redistribution resets lazy
  caches, epochs and counters and divides cache and in-flight budgets.
  Tombstones take no share. Deleting a database zone row alone does not
  redistribute budgets, while pruning a provisional configured filter origin
  reclaims its startup share.
- Names must be canonical (lowercase, dot-terminated). DNSSEC rows fail closed.
  A metadata round checks DNSSEC for every zone it refreshes and drops a signed
  zone's handler even when its serial did not move; a snapshot build refuses
  signed rows, and old snapshot data is not retroactively signed.
  CNAME chains synthesize the apex SOA when queried for SOA; an absent in-zone
  target returns NXDOMAIN and an existing target without the type returns NODATA,
  both carrying the CNAME chain and zone SOA.
  `ANY` answers one synthesized `HINFO` by default (`any = "full"` expands every
  RRset; a missing name stays `NXDOMAIN`). One lookup is capped at 128 RRsets
  per name, 1024 records per RRset, 4096 records across a CNAME chain, 4096
  records for a full `ANY`, 4096 additional-section records and 32 additional
  targets. Count the synthesized apex SOA as one RRset and one record in a full
  `ANY` after merging views.
  A/AAAA answers follow the owner name's weight switch: when the selected
  view's row or the `default` row for the stored owner has `weighted = 1`, the
  SQL layer returns every candidate record with its weight as a weighted
  answer. The userspace handler selects one positive-weight record per
  response; an all-zero RRset answers NODATA (through the CNAME chain with its
  SOA). With no such row, every record returns unchanged and `weight` is
  ignored. Only
  the queried A/AAAA answer is weighted: full `ANY`, additional glue and
  referrals keep all stored records, including `weight = 0`. Wildcards and
  CNAME chains test the stored RRset owner. Weighted answers bypass the XDP
  cache. The service keeps `rrsets.ttl`; operators/control planes lower it
  when enabling weight mode. A corrupt `names.weighted` value fails closed:
  a lazy A/AAAA lookup for that name fails, and a snapshot build of the zone
  fails. A corrupt `records.weight` also fails closed where consumed: a lazy
  A/AAAA answer validates it, lazy full `ANY`, glue and referral reads ignore
  the column, and a snapshot build validates every row in a declared view
  (stored SOA RRsets are still ignored).
- A poisoned SQL authority, lazy state, cache or singleflight lock is recovered
  instead of panicking for every later lookup.
- Include `view` in [names and RRset keys](../views.md#sql-storage).
  SQL commits leave XDP entries intact, including unbounded stale replay
  while refresh fails. See [lookup and refresh](../architecture.md#sql-zones),
  [writer rules](../sql-zones.md) and [fields](../configuration.md#sql-zones).
