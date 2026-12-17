# SQL zones

See [SQL plugin settings](configuration.md#sql-zones) for connection and cache
limits, and [answer construction](architecture.md#answer-construction) for lookup order.

## Read-only access

SQLite: the file is opened read-only, so `?mode=ro` is redundant and `?mode=rwc`
cannot make it write. PostgreSQL: every connection sets
`default_transaction_read_only=on` and `repeatable read`. MySQL: every pooled
**and the dedicated refresh** connection runs `SET SESSION TRANSACTION READ
ONLY`. On both, the session setting is a second line of defence, not the
guarantee — grant the account only `SELECT` and it is the grant, not the
session, that bounds what a bug can do: a rejected write reports 25006 on
PostgreSQL and 1792 on MySQL 8.4, DDL included. No TLS backend is compiled in,
so a `database_url` that asks for TLS (`sslmode=`/`ssl-mode=` set to anything
but the backend's off spelling — `disable` on PostgreSQL, `disabled` on MySQL —
or a certificate/root/key parameter) is rejected when the config is parsed
rather than silently downgraded to cleartext. sqlx also seeds PostgreSQL's
options from libpq's `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY`
before the URL is applied; the forced disable still wins, and a TLS-requesting
value is logged once when the source is built. For SQLite in WAL mode the reader
still writes the `-shm` file, so that file needs write permission — or
checkpoint the WAL / use a rollback journal.

`query_timeout_secs` is a client-side bound only: no `statement_timeout` is
set, so a read the client abandoned keeps running — and its PostgreSQL
repeatable-read snapshot or MySQL purge point stays open — until that
connection is discarded.

## Provisioning and backup

The service never creates or migrates the schema: apply
`crates/doggy-dns-sql/schema.sql` for SQLite,
`crates/doggy-dns-sql/schema.postgres.sql` for PostgreSQL or
`crates/doggy-dns-sql/schema.mysql.sql` for MySQL before starting it. This
project supports MySQL 8.4 LTS only, while MySQL's `CHECK` enforcement itself
begins at 8.0.16. For SQLite, back up with the backup API or checkpoint the WAL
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
previous metadata in service.

- *Write no DNSSEC RRsets.* A zone holding `DS`/`RRSIG`/`NSEC`/`DNSKEY`/`NSEC3`/
  `NSEC3PARAM` rows in any view is refused at load. A lazy zone re-checks whenever a
  DNSSEC/`ANY` lookup reaches the source, so a cache miss answers `SERVFAIL`
  while the rows exist; a cached answer keeps serving until it is evicted (a
  failed refresh may serve it as stale for up to `max_stale_secs`). A
  snapshot zone reads only memory, but every metadata round checks DNSSEC and
  drops a signed zone's handler even without a serial bump (a signature commit
  moves SQLite's `data_version`; PostgreSQL/MySQL still need the polled manifest
  to change); a later build also refuses the signed zone (`SERVFAIL`). Old
  snapshot data is not retroactively signed.
- *Store canonical names.* `zones.name`, `names.name` and `rrsets.name` must be
  lowercase and dot-terminated (the schema `CHECK` enforces it; lookups bind
  `LowerName`).
- *Stay inside the per-lookup caps.* 128 RRsets per name, 1024 records per RRset
  and 32 glue targets; a `full` `ANY` is additionally capped at 4096 records,
  past which the query answers `SERVFAIL`.
- *Keep the serial as the change signal.* On PostgreSQL/MySQL the poll reads
  only the `zones` rows, so a data change with an unchanged serial is not
  detected; SQLite's `data_version` sees the commit and runs a metadata round,
  but a snapshot zone still rebuilds only when the serial moves.

A lazy lookup can see a newer serial before the poller does. It rechecks
delegation against that read. A rollback fails the lookup unless the retired
generation can supply a positive answer or referral. A serial advance retires
the current generation for every view.

## Views

Store shared records in `default` and only overrides or additions in other
views. The [SQL storage guide](views.md#sql-storage) covers keys, merged reads
and the writer contract. SOA and serial belong to the zone.

## Availability during a source outage

A failed startup read, change probe, zone enumeration, metadata timeout or
transaction commit marks the source down. A zone-local data error affects
only that zone.

| Source state | Lazy cache behavior |
|---|---|
| Healthy, entry expired | Refresh within the lookup deadline. On failure, use the old value only if its age at fallback is still within `max_stale_secs`. Time spent waiting counts. |
| Healthy, entry beyond that limit | The first query attempts a fresh read. Failure returns `SERVFAIL`. |
| Confirmed down | Suspend the age limit. Serve the current entry or a retired positive or referral without waiting for SQL. Otherwise return `SERVFAIL`. |

Recovery restores the age limit. Both generations share the entry and byte
budgets. Retired negatives never answer because the update may have added
the name or type.

## Snapshot zones

Snapshot queries read only memory. Each build reads the whole zone in one
transaction with a 300 s deadline. Startup runs builds serially and rejects
corrupt records and signed zones. There is no size cap. Plan for two copies
plus temporary storage during rebuilds. Check `sql.snapshot.records`,
`sql.snapshot.bytes` and `/readyz` for the installed footprint.

A lazy-to-snapshot switch publishes the new metadata before building.
The snapshot must match or advance that serial. A rollback or an ambiguous
step leaves the lazy handler in service. Replacing an existing snapshot
requires a forward move.

Failed rebuilds retain the last snapshot and increment `sql.snapshot.build_failures`.
Retries back off per serial from 30 s to 300 s. Other zones proceed unless a
build times out or loses its connection. A failed begin or commit marks the
source down. The [DNSSEC rule](#the-writers-contract) also applies during
metadata rounds, even without a serial change.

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
