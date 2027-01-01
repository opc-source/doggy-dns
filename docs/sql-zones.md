# SQL zones

See [SQL plugin settings](configuration.md#sql-zones) for connection and cache
limits, and [answer construction](architecture.md#answer-construction) for lookup order.

## Read-only access

SQLite opens the file read-only even with `?mode=rwc`. In WAL mode the
reader needs write access to `-shm`. Alternatively, checkpoint the WAL and
use a rollback journal.

PostgreSQL and MySQL use read-only `REPEATABLE READ` transactions on both
pooled and dedicated refresh connections. Each transaction sees one snapshot
of the serial, cuts and records even if the server defaults to `READ COMMITTED`.

Grant the account only `SELECT` on both servers. The read-only session
setting adds a second safeguard.

PostgreSQL and MySQL connections negotiate TLS through the DSN with sqlx's
rustls backend (aws-lc-rs, matching the DNS listeners). PostgreSQL accepts
`sslmode`/`ssl-mode` (`disable`, `prefer`, `require`, `verify-ca`,
`verify-full`; sqlx treats `allow` as plaintext, so validation rejects it)
plus `sslrootcert`/`ssl-root-cert`/`ssl-ca`, `sslcert`/`ssl-cert`
and `sslkey`/`ssl-key`. MySQL accepts `sslmode`/`ssl-mode` (`disabled`,
`preferred`, `required`, `verify_ca`, `verify_identity`) plus
`sslca`/`ssl-ca`, `sslcert`/`ssl-cert` and `sslkey`/`ssl-key`. Parameter names
are lowercase as sqlx parses them; unsupported or uppercase `ssl*` parameters,
malformed escapes, repeated TLS settings, invalid modes or empty paths fail
configuration validation instead of silently falling back to cleartext.
Omitted mode parameters keep sqlx's defaults (`prefer` for PostgreSQL,
`preferred` for MySQL), which may use cleartext if the server declines TLS;
set `sslmode=require`/`verify-full` or `ssl-mode=required`/`verify_identity` to
require it. Only DSN parameters are validated: PostgreSQL honours sqlx's libpq environment
variables (`PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`, `PGSSLKEY`) when the DSN
omits them, but sqlx ignores an invalid `PGSSLMODE` and falls back to `prefer`
(cleartext permitted). The server logs a warning for an invalid or `allow`
value; set `sslmode` in the DSN for a guaranteed mode. The read-only session
settings still apply on TLS connections.

The client deadline
(`query_timeout_secs`) does not set a server-side statement timeout. A query
can keep its snapshot open after the client stops waiting.

## Provisioning and backup

The service never creates or migrates the schema: apply
`crates/doggy-dns-sql/schema.sql` for SQLite,
`crates/doggy-dns-sql/schema.postgres.sql` for PostgreSQL or
`crates/doggy-dns-sql/schema.mysql.sql` for MySQL before starting it.

For SQLite, back up with the backup API or checkpoint the WAL
first (`PRAGMA wal_checkpoint(TRUNCATE)`); a copy of `zones.db` alone can miss
pages still in `-wal`. PostgreSQL/MySQL backup is the operator's normal
tooling. Deleting a `zones` row decommissions the zone: its handler is dropped
while the origin stays a tombstone answering `SERVFAIL` until the row returns.
PostgreSQL/MySQL cascade the child rows, while SQLite (foreign keys off by
default) needs the children removed with it.

A row carrying an unknown `load_mode` is invalid data: a refresh round keeps the
zone's previous metadata and logs a warning, while startup aborts.

## The writer's contract

Commit each change with a forward serial increment, including changes to
`zones.authoritative` and `load_mode`. Use unsigned 32-bit serials and steps
smaller than 2^31 (RFC 1982). A rollback or a step of exactly 2^31 leaves the
previous metadata in service. PostgreSQL and MySQL poll the `zones` manifest.
SQLite detects commits via `PRAGMA data_version`, but a SQL-triggered snapshot
replacement still requires a serial advance, except retrying a failed build at
the served serial (see [Snapshot zones](#snapshot-zones)). A view-declaration
reload may replace data at the same serial; see [views.md](views.md).

- *Record weights are opt-in per owner name.* `names.weighted` (0/1, default
  0) turns weighted A/AAAA selection on for that `(zone, view, name)`; a view
  or `default` row both count, and views cannot cancel a `default` switch.
  `records.weight` is an integer in `0..=100`, default 1: weighted mode
  selects one positive-weight record per response, `0` excludes a record, and
  an all-zero RRset answers NODATA. Apex needs its own `names` row to carry
  the switch. Invalid values fail closed like other corrupt records: a lazy
  A/AAAA lookup for that name fails, and a snapshot build refuses the zone.
  Lazy reads validate `records.weight` only where a weighted A/AAAA answer
  consumes it; lazy full `ANY`, glue and referral reads ignore the column,
  while a snapshot build still validates every row in a declared view
  (stored SOA RRsets are still ignored).
  Lower `rrsets.ttl` when enabling weight mode so clients re-query quickly; the
  service does not clamp TTL. Lazy caches keep all candidates and selection
  happens on every userspace response, while XDP caching is bypassed for
  weighted answers.
- *Write no DNSSEC RRsets.* `DS`, `RRSIG`, `NSEC`, `DNSKEY`, `NSEC3` or
  `NSEC3PARAM` in any view prevent loading the zone. Each metadata round
  drops signed handlers even at an unchanged serial. Until then, installed
  snapshots and cached answers can still serve. Lazy DNSSEC and `ANY` reads
  that reach SQL check again and fail with `SERVFAIL` on a miss.
- *Store canonical names.* `zones.name`, `names.name` and `rrsets.name` must be
  lowercase and dot-terminated (the schema `CHECK` enforces it; lookups bind
  `LowerName`).
- *Stay inside the per-lookup caps.* 128 RRsets per name, 1024 records per RRset,
  4096 records across a CNAME chain, 4096 additional-section records and 32 glue
  targets. A full `ANY` allows 4096 records. At the apex the
  synthesized SOA uses one RRset and one record, leaving room for 127
  RRsets and 4095 records after merging views. Exceeding either limit
  makes the full `ANY` return `SERVFAIL`.
- For view-specific rows, follow the [view writer rules](views.md#writer-contract).

Before the next poll, a lazy read can already observe a change. For example,
an AAAA lookup that discovers a deletion invalidates the cached A address
for that name and view. Other names and views keep their entries until the
poll retires the generation. See [lazy cache consistency](architecture.md#lazy-cache-consistency)
for delegation changes and concurrent reads.

## Availability during a source outage

A failed startup read, change probe, zone enumeration, metadata timeout or
transaction commit marks the source down. A zone-local data error affects
only that zone.

| Source state | Lazy cache behavior |
|---|---|
| Healthy, entry expired | Refresh within the lookup deadline. On failure, use the old value only if its age at fallback is still within `max_stale_secs`. Time spent waiting counts. |
| Healthy, entry beyond that limit | The first query attempts a fresh read. Failure returns `SERVFAIL`. |
| Confirmed down | Suspend the age limit. Serve the current entry or a retired positive or referral without waiting for SQL. Otherwise return `SERVFAIL`. |

If the source goes down while a client waits for a failed read, that same
request can use the answer still in cache. A concurrent purge or replacement
takes effect before fallback. An explicit refresh still reports failure.
Recovery restores the age limit. Both generations share the entry and byte
budgets. Retired negatives never answer because the update may have added
the name or type.

## Snapshot zones

Snapshot queries read only memory. Each build reads the whole zone in one
transaction with a 300 s deadline. Startup runs builds serially and rejects
corrupt records and signed zones. There is no size cap. Plan for two copies
plus temporary storage during rebuilds. Check `sql.snapshot.records`,
`sql.snapshot.bytes` and `/readyz` for the installed footprint;
`sql.snapshot.bytes` counts record and name payloads and is an estimate that
omits collection and allocation overhead.

A lazy-to-snapshot switch publishes the new metadata before building.
If the metadata round stops before the build starts, the next round can
retry the accepted switch without another serial bump.
The snapshot must match or advance that serial. A rollback or an ambiguous
step leaves the lazy handler in service. Replacing an existing snapshot
requires a forward move, except retrying a failed build at that serial when a
writer repairs the row without a bump.

Failed rebuilds retain the last snapshot and increment `sql.snapshot.build_failures`.
Retries back off per serial from 30 s to 300 s; a retry at the served serial
installs the repaired data once its backoff elapses. Other zones proceed unless
a build times out or loses its connection. A failed begin or commit marks the
source down.

The MCP [`explain_query`](../crates/doggy-dns-control/README.md#explain_query)
tool peeks the lazy cache without promoting LRU entries or changing counters
and can read snapshot zones in memory without counting lookups.

## Startup

The initial `zones` enumeration has a 30 s deadline. On failure the poller
retries in the background. With a configured filter, only its origins start
unloaded. Without one the plugin returns `SERVFAIL` for every name until it
knows the served set. Overlay failures remain provisional.

The first successful enumeration replaces the provisional set. Filter entries
without rows are ignored with a warning. New rows become visible after a
metadata round. Within the plugin the longest served suffix wins.

## XDP and SQL zones

SQL commits and snapshot rebuilds leave kernel entries intact. With stale
replay enabled, a failing refresh can keep an old answer in service indefinitely,
even after SQL has recovered. See [XDP expiry](xdp.md#limitations--notes).

To discard cached answers, use [`flush_cache`](../crates/doggy-dns-control/README.md#flush_cache)
with `clear`. This reaches both lazy generations and the kernel cache.
A snapshot must first load the new serial or the next miss can refill XDP
from the old snapshot.
