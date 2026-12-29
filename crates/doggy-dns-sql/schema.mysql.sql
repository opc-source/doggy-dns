-- MySQL 8.4 schema for a doggy-dns SQL zone database.
--
-- Case sensitivity lives in the column collations, and `utf8mb4_0900_as_cs`
-- is why: it compares case- and accent-sensitively, so `münchen.example.` and
-- `munchen.example.` stay distinct in lookups and in the UNIQUE/primary
-- indexes instead of folding under the table's accent-insensitive default.
-- The `_as_cs` suffix is what the columns need; a `_bin` collation would make
-- MySQL report them as VARBINARY, which sqlx refuses to decode into a string.
--
-- Only `zones_name_check` and `zones_soa_serial_check` are named; the
-- `authoritative`/`load_mode` checks keep MySQL's generated `zones_chk_N`
-- names. The two named ones are the ones a probe asserts on, so a violation
-- of either reports the same constraint the PostgreSQL schema declares.
-- The serial bound is a table-level constraint because a column-level
-- `CHECK` takes a generated name on MySQL.

CREATE TABLE zones (
    id              BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    name            VARCHAR(255) COLLATE utf8mb4_0900_as_cs NOT NULL UNIQUE,
    authoritative   BIGINT NOT NULL DEFAULT 1
                    CHECK (authoritative IN (0, 1)),
    load_mode       VARCHAR(16) COLLATE utf8mb4_0900_as_cs NOT NULL DEFAULT 'lazy'
                    CHECK (load_mode IN ('lazy', 'snapshot')),
    soa_mname       VARCHAR(255) NOT NULL,
    soa_rname       VARCHAR(255) NOT NULL,
    soa_serial      BIGINT NOT NULL,
    soa_refresh     BIGINT NOT NULL,
    soa_retry       BIGINT NOT NULL,
    soa_expire      BIGINT NOT NULL,
    soa_minimum     BIGINT NOT NULL,
    soa_ttl         BIGINT NOT NULL,
    CONSTRAINT zones_name_check
        CHECK (name = lower(name) AND right(name, 1) = '.'),
    CONSTRAINT zones_soa_serial_check
        CHECK (soa_serial BETWEEN 0 AND 4294967295)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE names (
    zone_id     BIGINT NOT NULL,
    view        VARCHAR(255) COLLATE utf8mb4_0900_as_cs NOT NULL DEFAULT 'default'
                CHECK (view <> '' AND view = lower(view)),
    name        VARCHAR(255) COLLATE utf8mb4_0900_as_cs NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    is_cut      BIGINT NOT NULL DEFAULT 0,
    weighted    BIGINT NOT NULL DEFAULT 0 CHECK (weighted IN (0, 1)),
    PRIMARY KEY (zone_id, view, name),
    CONSTRAINT names_zone_fk FOREIGN KEY (zone_id) REFERENCES zones(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE INDEX names_cuts ON names(zone_id, is_cut, view);
CREATE INDEX names_name ON names(name);

CREATE TABLE rrsets (
    id          BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    zone_id     BIGINT NOT NULL,
    view        VARCHAR(255) COLLATE utf8mb4_0900_as_cs NOT NULL DEFAULT 'default'
                CHECK (view <> '' AND view = lower(view)),
    name        VARCHAR(255) COLLATE utf8mb4_0900_as_cs NOT NULL
                CHECK (name = lower(name) AND right(name, 1) = '.'),
    record_type BIGINT NOT NULL,
    ttl         BIGINT NOT NULL,
    UNIQUE (zone_id, view, name, record_type),
    CONSTRAINT rrsets_zone_fk FOREIGN KEY (zone_id) REFERENCES zones(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE INDEX rrsets_type_check ON rrsets(zone_id, record_type, view);
CREATE INDEX rrsets_name ON rrsets(name);

CREATE TABLE records (
    rrset_id     BIGINT NOT NULL,
    ordinal      BIGINT NOT NULL,
    rdata        MEDIUMBLOB NOT NULL,
    weight       BIGINT NOT NULL DEFAULT 1 CHECK (weight BETWEEN 0 AND 100),
    PRIMARY KEY (rrset_id, ordinal),
    CONSTRAINT records_rrset_fk FOREIGN KEY (rrset_id) REFERENCES rrsets(id)
        ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
