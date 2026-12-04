CREATE TABLE zones (
    id              INTEGER PRIMARY KEY,
    -- Canonical form (lowercase, dot-terminated) is part of the writer
    -- contract: lookups bind `LowerName`, so any other spelling can never
    -- match and would answer NXDOMAIN (or, for a cut, SERVFAIL forever).
    name            TEXT NOT NULL UNIQUE
                    CHECK (name = lower(name) AND substr(name, -1) = '.'),
    -- 1 = authoritative zone owner, 0 = overlay: the zone answers the names it
    -- holds and leaves the rest to the plugins after it (AA=0/RA=1 positives).
    authoritative   INTEGER NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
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
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    is_cut      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (zone_id, name)
);

-- The cut list is read with the metadata; a partial index keeps that cheap.
CREATE INDEX names_cuts
    ON names(zone_id) WHERE is_cut = 1;

CREATE TABLE rrsets (
    id          INTEGER PRIMARY KEY,
    zone_id     INTEGER NOT NULL REFERENCES zones(id),
    name        TEXT NOT NULL
                CHECK (name = lower(name) AND substr(name, -1) = '.'),
    record_type INTEGER NOT NULL,
    ttl         INTEGER NOT NULL,
    UNIQUE (zone_id, name, record_type)
);

-- UNIQUE already indexes (zone_id, name, record_type); this one serves the
-- startup DNSSEC-RRset existence check and per-zone type scans.
CREATE INDEX rrsets_type_check
    ON rrsets(zone_id, record_type);

CREATE TABLE records (
    rrset_id     INTEGER NOT NULL REFERENCES rrsets(id),
    ordinal      INTEGER NOT NULL,
    rdata        BLOB NOT NULL,
    PRIMARY KEY (rrset_id, ordinal)
);