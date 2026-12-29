CREATE TABLE zones (
    id              INTEGER PRIMARY KEY,
    -- Canonical form (lowercase, dot-terminated) is part of the writer
    -- contract: lookups bind `LowerName`, so any other spelling can never
    -- match and would answer NXDOMAIN (or, for a cut, SERVFAIL forever).
    -- UNIQUE here is also the origin lookup index.
    name            TEXT NOT NULL UNIQUE
                    CHECK (name = lower(name) AND substr(name, -1) = '.'),
    -- 1 = authoritative zone owner, 0 = overlay: the zone answers the names it
    -- holds and leaves the rest to the plugins after it (AA=0/RA=1 positives).
    authoritative   INTEGER NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
    -- lazy = read SQLite per lookup (the default); snapshot = load the whole
    -- zone once and answer from memory, reading SQLite only at load/refresh.
    load_mode       TEXT NOT NULL DEFAULT 'lazy'
                    CHECK (load_mode IN ('lazy', 'snapshot')),
    soa_mname       TEXT NOT NULL,
    soa_rname       TEXT NOT NULL,
    soa_serial      INTEGER NOT NULL
                    CHECK (soa_serial BETWEEN 0 AND 4294967295),
    soa_refresh     INTEGER NOT NULL,
    soa_retry       INTEGER NOT NULL,
    soa_expire      INTEGER NOT NULL,
    soa_minimum     INTEGER NOT NULL,
    soa_ttl         INTEGER NOT NULL
);

CREATE TABLE names (
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    -- A client-region view. `default` is the implicit baseline every lookup
    -- falls back to; a view row only ever overlays it, so `default` cannot be
    -- deleted by writing a view.
    view        TEXT NOT NULL DEFAULT 'default'
                CHECK (view <> '' AND view = lower(view)),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    is_cut      INTEGER NOT NULL DEFAULT 0,
    weighted    INTEGER NOT NULL DEFAULT 0
                CHECK (weighted IN (0, 1)),
    -- The primary key is the per-(zone, view) name lookup index; `names_cuts`
    -- below serves the cut-list read.
    PRIMARY KEY (zone_id, view, name)
);

-- The cut list is read with the metadata, for every view at once; a partial
-- index keeps that cheap.
CREATE INDEX names_cuts
    ON names(zone_id, view) WHERE is_cut = 1;

-- The primary key leads with `zone_id`, so it cannot serve `name = ?` alone.
-- This index is for operator/management queries that filter by name alone (no
-- shipped runtime statement needs it: each also binds `zone_id`), and it keeps
-- the schema consistent with the PostgreSQL and MySQL backends.
CREATE INDEX names_name
    ON names(name);

CREATE TABLE rrsets (
    id          INTEGER PRIMARY KEY,
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    view        TEXT NOT NULL DEFAULT 'default'
                CHECK (view <> '' AND view = lower(view)),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    record_type INTEGER NOT NULL,
    ttl         INTEGER NOT NULL,
    UNIQUE (zone_id, view, name, record_type)
);

-- UNIQUE already indexes (zone_id, view, name, record_type). The DNSSEC-RRset
-- existence check filters `zone_id` and `record_type` only, so this index leads
-- with `record_type`; `view` trails it for any per-view type scan.
CREATE INDEX rrsets_type_check
    ON rrsets(zone_id, record_type, view);

-- The UNIQUE index leads with `zone_id`, so it cannot serve `name = ?` alone.
-- Same purpose as `names_name`: operator/management queries that filter by name
-- alone, and consistency with the PostgreSQL and MySQL backends.
CREATE INDEX rrsets_name
    ON rrsets(name);

CREATE TABLE records (
    rrset_id     INTEGER NOT NULL REFERENCES rrsets(id),
    ordinal      INTEGER NOT NULL,
    rdata        BLOB NOT NULL,
    weight       INTEGER NOT NULL DEFAULT 1
                 CHECK (weight BETWEEN 0 AND 100),
    PRIMARY KEY (rrset_id, ordinal)
);
