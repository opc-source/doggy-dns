-- Demo zone for examples/deploy/authoritative. The writer's contract applies
-- to your own data too: bump zones.soa_serial forward on every change, or no
-- replica reaches the new rows (docs/sql-zones.md).
--
-- records.rdata is wire format (RData::emit), not text. The NS/A blobs below
-- are pinned by crates/doggy-dns-sql/tests/example_seed_test.rs.
--
-- The inserts are insert-only (`DO NOTHING`), so editing a row here and
-- re-running this file changes nothing. To change the demo, UPDATE the row and
-- bump soa_serial (see README.md, "Editing the demo data"). One transaction:
-- a replica never observes the zones row before the records that go with it.

BEGIN;

INSERT INTO zones (name, authoritative, load_mode, soa_mname, soa_rname,
                   soa_serial, soa_refresh, soa_retry, soa_expire,
                   soa_minimum, soa_ttl)
VALUES ('example.com.', 1, 'lazy',
        'ns1.example.com.', 'hostmaster.example.com.',
        2026120801, 3600, 600, 604800, 300, 300)
ON CONFLICT (name) DO NOTHING;

INSERT INTO names (zone_id, name)
SELECT z.id, v.name
FROM zones z
CROSS JOIN (VALUES
    ('example.com.'),
    ('ns1.example.com.'),
    ('www.example.com.')
) AS v(name)
WHERE z.name = 'example.com.'
ON CONFLICT (zone_id, view, name) DO NOTHING;

INSERT INTO rrsets (zone_id, name, record_type, ttl)
SELECT z.id, v.name, v.record_type, v.ttl
FROM zones z
CROSS JOIN (VALUES
    ('example.com.', 2, 300),      -- NS
    ('ns1.example.com.', 1, 300),  -- A, glue for the apex NS
    ('www.example.com.', 1, 60)    -- A
) AS v(name, record_type, ttl)
WHERE z.name = 'example.com.'
ON CONFLICT (zone_id, view, name, record_type) DO NOTHING;

INSERT INTO records (rrset_id, ordinal, rdata)
SELECT r.id, 0, decode('036e7331076578616d706c6503636f6d00', 'hex')
FROM rrsets r
JOIN zones z ON z.id = r.zone_id
WHERE z.name = 'example.com.'
  AND r.view = 'default'
  AND r.name = 'example.com.' AND r.record_type = 2
ON CONFLICT (rrset_id, ordinal) DO NOTHING;

INSERT INTO records (rrset_id, ordinal, rdata)
SELECT r.id, 0, decode('c0000235', 'hex')
FROM rrsets r
JOIN zones z ON z.id = r.zone_id
WHERE z.name = 'example.com.'
  AND r.view = 'default'
  AND r.name = 'ns1.example.com.' AND r.record_type = 1
ON CONFLICT (rrset_id, ordinal) DO NOTHING;

INSERT INTO records (rrset_id, ordinal, rdata)
SELECT r.id, 0, decode('c0000201', 'hex')
FROM rrsets r
JOIN zones z ON z.id = r.zone_id
WHERE z.name = 'example.com.'
  AND r.view = 'default'
  AND r.name = 'www.example.com.' AND r.record_type = 1
ON CONFLICT (rrset_id, ordinal) DO NOTHING;

COMMIT;
