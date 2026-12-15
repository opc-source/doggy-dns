# SQL zones

The plugin's configuration fields are in [configuration.md](configuration.md),
section "SQL zones".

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

A committed change reaches queries after the next poll, and only when the serial
moved up.

- *Bump the serial forward on every change*, including a `zones.authoritative`
  or `load_mode` flip. An unchanged serial changes nothing; a rollback or a 2^31
  difference is refused with a `warn` and the old metadata stays.
- *Keep one increment below 2^31*: RFC 1982 arithmetic only orders values less
  than 2^31 apart (the schema bounds a value to `0..=4294967295`).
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

A lookup whose read carries a serial newer than the cached metadata answers, so a
commit opens no `SERVFAIL` window; a rollback answers `SERVFAIL` unless the
retired generation has a positive or referral answer. `flush_cache` purges both
generations.

## Views

`names` and `rrsets` carry a `view` column that is part of their keys; `zones`
and `records` stay view-independent. One lookup merges the selected view over
`default` per type, with `names`/cut unions, and answers a negative only when
neither view holds the name. Lazy and snapshot stores merge identically, with
the same writer contract: `default` is the baseline and a view only adds or
overrides. Rows of an undeclared view are invisible to lazy reads and skipped
by a snapshot build.

Schema keys, merged-read rules, writer contract and XDP interaction:
[views.md](views.md).

## Availability during a source outage

The source is down when a change-signal poll (`PRAGMA data_version` or the
manifest query), the startup metadata read, a metadata round timeout or a commit
fails (a single zone's schema/data error is not an outage). While down, both
generations keep serving, `max_stale_secs` is suspended, and a current miss
falls back to the retired generation without waiting on the database. Retired
negatives are never served. A never-cached name and a never-loaded zone still
answer `SERVFAIL` until the database answers. Both generations share the
`cache_size`/`max_cache_bytes` budget; recovery resumes the normal bound.

## Snapshot zones

With `load_mode = 'snapshot'` the whole zone is loaded in one read transaction
at startup and rebuilt in one when its serial moves forward. The answer
algorithm is the lazy one, but queries read only memory. A failed rebuild keeps
the previous snapshot, counts `sql.snapshot.build_failures` and backs off by
serial (30 s doubling to 300 s); a zone-local failure does not stop the other
builds, while a build timeout or lost connection ends the round and a
begin/commit failure marks the source down. A corrupt record or signed zone
fails startup for that zone. Builds run serially before DNS starts (300 s each),
there is no size cap, and `sql.snapshot.records`/`bytes` plus `/readyz` report
the footprint; a rebuild peaks near twice the reported size (plus
intermediates). A rebuild — and only a serial bump triggers one — is also the
only way the zone sees ordinary rows committed after its load; until then it
keeps answering its previous data, and `flush_cache` has nothing to purge. A
metadata round checks DNSSEC and drops a signed handler without a serial bump,
and old snapshot data is not retroactively signed. The XDP fast path adds no
invalidation of its own either: a kernel entry
expires on its own deadline and then reads whatever the snapshot holds (see
[XDP and SQL zones](#xdp-and-sql-zones)).

## Startup

The served set comes from the database's `zones` table. The plugin-level `zones`
list is only a pre-filter: it narrows the set, and a listed zone with no row is
ignored with a warning (the database is the authority). An unreadable database
does not fail startup: with a pre-filter, the listed zones start unloaded; with
none, the set stays unknown, so every name answers `SERVFAIL` (never
`NXDOMAIN`; a provisional `Continue` for an overlay). The refresh task installs
the real set once the database answers. A lazy zone reads only metadata; a
snapshot zone reads the whole zone.

## XDP and SQL zones

The fast path may be enabled for SQL zones. Nothing in the SQL path invalidates
the kernel cache, so a committed change is not visible at the moment it
commits — but every kernel entry carries its own deadline, so the two converge:

- A positive entry (an answer or a referral) lives `min(smallest answer TTL,
  xdp.positive_ttl)`; a negative one (NXDOMAIN or NODATA) lives
  `xdp.negative_ttl`. The replayed record TTLs are not rewritten.
- With `refresh_mode = "off"` every expired query is passed to userspace, so a
  committed change is visible after at most one entry lifetime.
- With `refresh_mode = "stale"` (the default) an expired entry keeps being
  replayed while one query per `refresh_lease_secs` lease refreshes it, so the
  change lands after about one entry lifetime plus one lease.
- There is no max-stale bound: while userspace keeps failing to refresh — the
  database is down, say — the expired entry keeps serving the old answer. A
  `flush_cache` with `clear` purges the kernel map as well as the plugin caches
  and forces convergence at once; `refresh` re-resolves the named entries in
  process, which overwrites them. A snapshot zone ignores both, since its own
  rebuild is what it waits for.
- Each view is cached under its own entry, so a change to one view leaves
  another's entry until its own deadline. A serial bump retires the zone's lazy
  entries for every view; a purge spans every view and `refresh` names one. See
  [views.md](views.md#xdp-fast-path).

So the fast path costs at most one entry lifetime of staleness on top of what
the zone already does: a lazy zone's own cache and serve-stale window, or a
snapshot zone's wait for the next serial bump (DNSSEC rows are checked
separately by metadata rounds). `[server] rotate_answers` does apply (see
[Answer rotation](configuration.md#answer-rotation)).
