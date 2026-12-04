#!/usr/bin/env python3
"""Verify the SQLite zone fixture generator.

Checks the two properties the scale test relies on:

1. the manifest describes the database it was written with — every per-zone
   count, the totals and the serial match the stored rows, the zone digests are
   taken from real rows, and the rows hold referential integrity the read-only
   source assumes (every RRset's owner is a `names` row, every blob has the
   length its type requires);
2. generation is reproducible — the same seed twice gives the same manifest
   sha256 and the same database contents, and a different seed gives a
   different one.

Usage:

    python3 scripts/test_generate_sql_zone_fixture.py --zones 2 --names 50
"""

import argparse
import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

GENERATOR = Path(__file__).resolve().parent / "generate_sql_zone_fixture.py"

# Filled in by main() before the tests run, so the suite takes the same counts
# a caller asks for (the gate uses --zones 2 --names 50).
OPTIONS = argparse.Namespace(zones=2, names=50, seed=11)

# Record type codes, as the schema stores them.
A = 1
NS = 2
CNAME = 5
MX = 15
TXT = 16
AAAA = 28
SRV = 33
CAA = 257


def generate(out, seed, zones, names):
    # Each run starts from an empty directory: an old zones.db would otherwise
    # be reused and the run would prove nothing.
    subprocess.run(
        [
            sys.executable,
            str(GENERATOR),
            "--out",
            str(out),
            "--seed",
            str(seed),
            "--zones",
            str(zones),
            "--names",
            str(names),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads((Path(out) / "manifest.json").read_text())


def read_manifest(out):
    return json.loads((Path(out) / "manifest.json").read_text())


def read_name(blob, offset):
    """Decode one uncompressed wire-format name; return (name, next offset)."""
    labels = []
    while True:
        if offset >= len(blob):
            raise ValueError("name ran past the end of the RDATA")
        length = blob[offset]
        offset += 1
        if length == 0:
            break
        if length > 63:
            raise ValueError(f"label length {length} is impossible")
        labels.append(blob[offset : offset + length].decode("ascii"))
        offset += length
    return (".".join(labels) + "." if labels else "."), offset


def target_of(record_type, blob):
    """The name a type points at, or None when it points at no name."""
    if record_type in (NS, CNAME):
        name, offset = read_name(blob, 0)
        assert offset == len(blob), "trailing bytes after a name"
        return name
    if record_type == MX:
        name, offset = read_name(blob, 2)
        assert offset == len(blob), "trailing bytes after an MX exchange"
        return name
    if record_type == SRV:
        name, offset = read_name(blob, 6)
        assert offset == len(blob), "trailing bytes after an SRV target"
        return name
    return None


def connect(out):
    # Read-write is fine here: the test only reads, and sqlite opens the file
    # the generator just closed.
    return sqlite3.connect(Path(out) / "zones.db")


class FixtureManifest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.TemporaryDirectory(prefix="doggy-sql-fixture-")
        cls.dir = cls._tmp.name
        cls.manifest = generate(cls.dir, OPTIONS.seed, OPTIONS.zones, OPTIONS.names)

    @classmethod
    def tearDownClass(cls):
        cls._tmp.cleanup()

    def test_manifest_counts_match_the_database(self):
        conn = connect(self.dir)
        try:
            zones = conn.execute("SELECT COUNT(*) FROM zones").fetchone()[0]
            names = conn.execute("SELECT COUNT(*) FROM names").fetchone()[0]
            rrsets = conn.execute("SELECT COUNT(*) FROM rrsets").fetchone()[0]
            records = conn.execute("SELECT COUNT(*) FROM records").fetchone()[0]
            serials = dict(conn.execute("SELECT name, soa_serial FROM zones"))
            modes = dict(conn.execute("SELECT name, authoritative FROM zones"))
        finally:
            conn.close()

        self.assertEqual(zones, self.manifest["totals"]["zones"])
        self.assertEqual(len(self.manifest["zones"]), zones)
        self.assertEqual(names, self.manifest["totals"]["names"])
        self.assertEqual(rrsets, self.manifest["totals"]["rrsets"])
        self.assertEqual(records, self.manifest["totals"]["records"])
        self.assertEqual(
            sum(zone["names"] for zone in self.manifest["zones"]), names
        )
        self.assertEqual(
            sum(zone["rrsets"] for zone in self.manifest["zones"]), rrsets
        )
        self.assertEqual(
            sum(zone["records"] for zone in self.manifest["zones"]), records
        )
        for zone in self.manifest["zones"]:
            self.assertEqual(
                zone["serial"],
                serials[zone["origin"]],
                f"{zone['origin']} serial",
            )
            self.assertEqual(
                int(zone["authoritative"]),
                modes[zone["origin"]],
                f"{zone['origin']} authoritative",
            )
            self.assertIn(modes[zone["origin"]], (0, 1))

    def test_the_fixture_covers_both_zone_modes(self):
        # The scale test reads the same database through one plugin, so the
        # fixture must hold at least one overlay zone; with two or more zones it
        # holds an authoritative one too.
        modes = [zone["authoritative"] for zone in self.manifest["zones"]]
        self.assertIn(False, modes, "no overlay zone in the fixture")
        if OPTIONS.zones >= 2:
            self.assertIn(True, modes, "no authoritative zone in the fixture")

    def test_the_rows_hold_what_the_source_assumes(self):
        conn = connect(self.dir)
        try:
            # Every RRset and every name belongs to a zone that exists.
            orphans = conn.execute(
                "SELECT COUNT(*) FROM rrsets WHERE zone_id NOT IN (SELECT id FROM zones)"
            ).fetchone()[0]
            self.assertEqual(orphans, 0, "RRset without a zone")
            orphan_names = conn.execute(
                "SELECT COUNT(*) FROM names WHERE zone_id NOT IN (SELECT id FROM zones)"
            ).fetchone()[0]
            self.assertEqual(orphan_names, 0, "name without a zone")
            # The source reads an RRset's owner as a name row; an RRset at a
            # name that is not in `names` would be NXDOMAIN on the wire.
            missing_owners = conn.execute(
                "SELECT COUNT(*) FROM rrsets r WHERE NOT EXISTS ("
                "SELECT 1 FROM names n WHERE n.zone_id = r.zone_id AND n.name = r.name)"
            ).fetchone()[0]
            self.assertEqual(missing_owners, 0, "RRset owner without a names row")

            # Address blobs have the fixed width hickory decodes them from.
            widths = {
                A: 4,
                AAAA: 16,
                NS: None,
                CNAME: None,
                MX: None,
                TXT: None,
                SRV: None,
                CAA: None,
            }
            for record_type, width in widths.items():
                if width is None:
                    continue
                wrong = conn.execute(
                    "SELECT COUNT(*) FROM records rec JOIN rrsets r ON rec.rrset_id = r.id "
                    "WHERE r.record_type = ? AND LENGTH(rec.rdata) != ?",
                    (record_type, width),
                ).fetchone()[0]
                self.assertEqual(wrong, 0, f"type {record_type} blob width")

            # Every record type the authority serves is present, and the
            # answer shapes that need explicit rows are there too.
            types = {
                row[0]
                for row in conn.execute("SELECT DISTINCT record_type FROM rrsets")
            }
            self.assertEqual(types, {A, NS, CNAME, MX, TXT, AAAA, SRV, CAA})
            cuts = conn.execute("SELECT COUNT(*) FROM names WHERE is_cut = 1").fetchone()[0]
            self.assertGreater(cuts, 0, "no delegation cut in the fixture")
            wildcards = conn.execute(
                "SELECT COUNT(*) FROM rrsets WHERE name LIKE '*.%'"
            ).fetchone()[0]
            self.assertGreater(wildcards, 0, "no wildcard in the fixture")
            # A cut must own an NS RRset, or the referral read has nothing to
            # return.
            cutless = conn.execute(
                "SELECT COUNT(*) FROM names n WHERE n.is_cut = 1 AND NOT EXISTS ("
                "SELECT 1 FROM rrsets r WHERE r.zone_id = n.zone_id AND r.name = n.name "
                "AND r.record_type = ?)",
                (NS,),
            ).fetchone()[0]
            self.assertEqual(cutless, 0, "cut without an NS RRset")
            # The NXDOMAIN candidates really are absent.
            for zone in self.manifest["zones"]:
                for candidate in zone["nxdomain_candidates"]:
                    present = conn.execute(
                        "SELECT COUNT(*) FROM names n JOIN zones z ON n.zone_id = z.id "
                        "WHERE z.name = ? AND n.name = ?",
                        (zone["origin"], candidate),
                    ).fetchone()[0]
                    self.assertEqual(present, 0, f"{candidate} was written")
        finally:
            conn.close()

    def test_the_wire_encodings_are_well_formed(self):
        # The blobs are what hickory's decoder reads, so a malformed one is a
        # fixture that would turn a query into SERVFAIL. Decode every RDATA that
        # carries a name, and check the fixed-shape types consume their bytes.
        conn = connect(self.dir)
        try:
            for zone in self.manifest["zones"]:
                origin = zone["origin"]
                addresses = set()
                for (name, record_type, blob) in conn.execute(
                    "SELECT r.name, r.record_type, rec.rdata FROM rrsets r "
                    "JOIN records rec ON rec.rrset_id = r.id "
                    "WHERE r.zone_id = ? AND r.record_type IN (?, ?)",
                    (zone["id"], A, AAAA),
                ):
                    addresses.add(name)
                in_zone_targets = set()
                for (name, record_type, blob) in conn.execute(
                    "SELECT r.name, r.record_type, rec.rdata FROM rrsets r "
                    "JOIN records rec ON rec.rrset_id = r.id WHERE r.zone_id = ?",
                    (zone["id"],),
                ):
                    if record_type == TXT:
                        length = blob[0]
                        self.assertEqual(
                            length + 1,
                            len(blob),
                            f"{name} TXT length prefix",
                        )
                        continue
                    if record_type == CAA:
                        tag_length = blob[1]
                        self.assertGreaterEqual(
                            len(blob), 2 + tag_length, f"{name} CAA tag"
                        )
                        continue
                    target = target_of(record_type, blob)
                    if target is None:
                        continue
                    if target.endswith("." + origin) or target == origin:
                        in_zone_targets.add((record_type, name, target))
                # In-bailiwick glue is the point of the fixture: every target of
                # an MX/SRV/NS record inside the zone must have an address.
                for (record_type, name, target) in sorted(in_zone_targets):
                    if record_type == CNAME:
                        continue
                    self.assertIn(
                        target,
                        addresses,
                        f"{name} points at {target} with no address",
                    )
        finally:
            conn.close()

    def test_the_digest_covers_the_zone_rows(self):
        # The per-zone digest is computed from the database, so recomputing it
        # from a fresh read must agree; a digest over generator state alone
        # could drift from the stored rows without any test noticing.
        sys.path.insert(0, str(GENERATOR.parent))
        try:
            import generate_sql_zone_fixture as generator
        finally:
            sys.path.pop(0)
        conn = connect(self.dir)
        try:
            for zone in self.manifest["zones"]:
                self.assertEqual(
                    generator.zone_digest(conn, zone["id"]),
                    zone["sha256"],
                    f"{zone['origin']} digest",
                )
        finally:
            conn.close()


class FixtureReproducibility(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="doggy-sql-fixture-")
        self.root = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)

    def test_the_same_seed_generates_the_same_fixture(self):
        first = generate(
            self.root / "a", OPTIONS.seed, OPTIONS.zones, OPTIONS.names
        )
        second = generate(
            self.root / "b", OPTIONS.seed, OPTIONS.zones, OPTIONS.names
        )
        self.assertEqual(first["sha256"], second["sha256"])
        self.assertEqual(
            [zone["sha256"] for zone in first["zones"]],
            [zone["sha256"] for zone in second["zones"]],
        )
        self.assertEqual(first["totals"], second["totals"])
        manifests_equal = read_manifest(self.root / "a") == read_manifest(
            self.root / "b"
        )
        self.assertTrue(manifests_equal, "the manifests differ only by generation")

    def test_a_different_seed_generates_a_different_fixture(self):
        first = generate(
            self.root / "a", OPTIONS.seed, OPTIONS.zones, OPTIONS.names
        )
        other = generate(
            self.root / "c", OPTIONS.seed + 1, OPTIONS.zones, OPTIONS.names
        )
        self.assertNotEqual(first["sha256"], other["sha256"])


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--zones", type=int, default=OPTIONS.zones)
    parser.add_argument("--names", type=int, default=OPTIONS.names)
    parser.add_argument("--seed", type=int, default=OPTIONS.seed)
    args, rest = parser.parse_known_args(argv[1:])
    OPTIONS.zones, OPTIONS.names, OPTIONS.seed = args.zones, args.names, args.seed
    unittest.main(argv=[argv[0], *rest])
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))