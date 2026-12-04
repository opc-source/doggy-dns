#!/usr/bin/env python3
"""Generate a SQLite zone fixture for the `doggy-dns-sql` scale tests.

The fixture is a real database written through the Phase 3 schema
(`crates/doggy-dns-sql/schema.sql`), so it exercises exactly what the runtime
reads: the read-only zone source, the lazy per-zone cache and the metadata
refresh. Nothing here is imported by the server.

The zone *contents* are shaped to cover the answer paths the authority has to
handle from real rows:

- tiny / small / medium / large zones, so per-zone budgets and cache sizes are
  exercised unevenly;
- every served record type (``A``, ``AAAA``, ``CNAME``, ``MX``, ``TXT``,
  ``SRV``, ``NS``, ``CAA``) in its hickory wire encoding;
- exact RRsets, `NODATA` (a name that exists without the queried type),
  empty non-terminals (a name with no RRset of its own and a child that has
  one), wildcards (address and `CNAME`), in-zone `CNAME` chains of 1..3 links
  ending at an address, in-bailiwick glue for `MX`/`SRV`/`NS` targets, and
  delegation cuts (`names.is_cut = 1` plus an `NS` RRset and its glue);
- `NXDOMAIN` candidates: names the generator deliberately never writes, listed
  per zone in the manifest;
- an alternating per-zone `authoritative` mode (1 = zone owner, 0 = overlay),
  so the fixture exercises both chain behaviours from the same database.

Output (under a gitignored path by default):

    target/sql-fixture/zones.db      the database
    target/sql-fixture/manifest.json per-zone counts, serial and a content sha256

The manifest is the reproducibility contract: the same ``--seed`` produces the
same sha256, because the generator consumes one seeded RNG in a fixed order and
the digest is taken from the rows that are actually stored.

Usage:

    python3 scripts/generate_sql_zone_fixture.py --zones 2 --names 50
    python3 scripts/generate_sql_zone_fixture.py --out target/sql-fixture

    DOGGY_SQL_FIXTURE=target/sql-fixture/zones.db \\
        cargo test -p doggy-dns-sql --test sql_authority_test -- --ignored
"""

import argparse
import hashlib
import ipaddress
import json
import random
import sqlite3
import struct
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCHEMA_PATH = REPO_ROOT / "crates" / "doggy-dns-sql" / "schema.sql"

# Record type codes, as the schema stores them.
A = 1
NS = 2
CNAME = 5
MX = 15
TXT = 16
AAAA = 28
SRV = 33
CAA = 257

# Relative zone sizes: tiny, small, medium, large. Assigned round-robin, then
# scaled so the whole fixture holds roughly `--names` host names.
CLASS_WEIGHTS = (8, 40, 400, 2400)
CLASS_NAMES = ("tiny", "small", "medium", "large")


# --- hickory wire encodings -------------------------------------------------
#
# RDATA is stored as a standalone wire-format blob: names inside it are written
# uncompressed, because a compression pointer would only be valid relative to
# the buffer it was written into.


def wire_name(name):
    name = name.rstrip(".")
    if not name:
        return b"\x00"
    out = bytearray()
    for label in name.split("."):
        encoded = label.encode("ascii")
        if not 0 < len(encoded) < 64:
            raise ValueError(f"label out of range in {name!r}")
        out.append(len(encoded))
        out += encoded
    out.append(0)
    return bytes(out)


def rdata_a(address):
    return ipaddress.IPv4Address(address).packed


def rdata_aaaa(address):
    return ipaddress.IPv6Address(address).packed


def random_aaaa(rng):
    """A documentation-range (2001:db8::/32) address from the seeded RNG."""
    groups = [rng.getrandbits(16) for _ in range(4)]
    return rdata_aaaa("2001:db8::" + ":".join(f"{group:x}" for group in groups))


def rdata_txt(text):
    encoded = text.encode("ascii")
    if len(encoded) > 255:
        raise ValueError("a TXT character-string is at most 255 bytes")
    return bytes([len(encoded)]) + encoded


def rdata_mx(preference, exchange):
    return struct.pack("!H", preference) + wire_name(exchange)


def rdata_srv(priority, weight, port, target):
    return struct.pack("!HHH", priority, weight, port) + wire_name(target)


def rdata_caa(flags, tag, value):
    encoded_tag = tag.encode("ascii")
    return bytes([flags, len(encoded_tag)]) + encoded_tag + value.encode("ascii")


# --- one zone ---------------------------------------------------------------


class ZoneWriter:
    """Collects one zone's rows, then inserts them in four batches."""

    def __init__(self, rng, conn, zone_id, origin, next_rrset):
        self.rng = rng
        self.conn = conn
        self.zone_id = zone_id
        self.origin = origin
        self.next_rrset = next_rrset
        self.names = {}
        self.rrsets = []
        self.records = []

    def add_name(self, name, cut=False):
        # A name added twice keeps its cut flag once any caller set it.
        previous = self.names.get(name, 0)
        self.names[name] = 1 if (cut or previous) else 0

    def add_rrset(self, name, record_type, ttl, rdatas):
        self.add_name(name)
        rrset_id = self.next_rrset
        self.next_rrset += 1
        self.rrsets.append((rrset_id, self.zone_id, name, record_type, ttl))
        for ordinal, rdata in enumerate(rdatas):
            self.records.append((rrset_id, ordinal, sqlite3.Binary(rdata)))
        return rrset_id

    def address(self):
        # 10.x.y.z, drawn from the seeded RNG so a record is reproducible.
        return f"10.{self.rng.randrange(256)}.{self.rng.randrange(256)}.{self.rng.randrange(1, 255)}"

    def flush(self):
        self.conn.executemany(
            "INSERT INTO names (zone_id, name, is_cut) VALUES (?, ?, ?)",
            [(self.zone_id, name, cut) for name, cut in self.names.items()],
        )
        self.conn.executemany(
            "INSERT INTO rrsets (id, zone_id, name, record_type, ttl) VALUES (?, ?, ?, ?, ?)",
            self.rrsets,
        )
        self.conn.executemany(
            "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, ?, ?)",
            self.records,
        )


def build_zone(rng, conn, zone_id, origin, host_count, next_rrset, authoritative):
    """Write one zone's rows and return the next free RRset id."""
    writer = ZoneWriter(rng, conn, zone_id, origin, next_rrset)
    serial = rng.randrange(1, 2**31)
    soa_ttl = 3600
    conn.execute(
        "INSERT INTO zones (id, name, authoritative, soa_mname, soa_rname, soa_serial, "
        "soa_refresh, soa_retry, soa_expire, soa_minimum, soa_ttl) "
        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        (
            zone_id,
            origin,
            1 if authoritative else 0,
            f"ns1.{origin}",
            f"hostmaster.{origin}",
            serial,
            3600,
            600,
            86400,
            300,
            soa_ttl,
        ),
    )

    # Apex: NS with in-bailiwick glue, MX with glue, TXT, CAA, and an SRV that
    # points at a name in this zone.
    writer.add_name(origin)
    ns1 = f"ns1.{origin}"
    ns2 = f"ns2.{origin}"
    writer.add_rrset(origin, NS, soa_ttl, [wire_name(ns1), wire_name(ns2)])
    for target in (ns1, ns2):
        writer.add_rrset(
            target, A, soa_ttl, [rdata_a(f"192.0.2.{rng.randrange(1, 255)}")]
        )
        writer.add_rrset(
            target,
            AAAA,
            soa_ttl,
            [random_aaaa(rng)],
        )
    mail = f"mail.{origin}"
    writer.add_rrset(origin, MX, soa_ttl, [rdata_mx(10, mail)])
    writer.add_rrset(mail, A, soa_ttl, [rdata_a(f"198.51.100.{rng.randrange(1, 255)}")])
    writer.add_rrset(origin, TXT, 600, [rdata_txt("doggy-dns sql fixture")])
    writer.add_rrset(origin, CAA, soa_ttl, [rdata_caa(0, "issue", "ca.example")])
    sip = f"sip.{origin}"
    writer.add_rrset(f"_sip._tcp.{origin}", SRV, 600, [rdata_srv(0, 5, 5060, sip)])
    writer.add_rrset(sip, A, soa_ttl, [rdata_a(f"203.0.113.{rng.randrange(1, 255)}")])

    for index in range(host_count):
        host = f"host{index}.{origin}"
        ttl = rng.choice((60, 300, 3600))
        roll = rng.random()
        if roll < 0.50:
            # An exact address RRset (1..3 records), sometimes with AAAA and an
            # MX that needs glue.
            writer.add_rrset(
                host,
                A,
                ttl,
                [rdata_a(writer.address()) for _ in range(rng.randint(1, 3))],
            )
            if rng.random() < 0.30:
                writer.add_rrset(
                    host,
                    AAAA,
                    ttl,
                    [random_aaaa(rng)],
                )
            if rng.random() < 0.05:
                writer.add_rrset(host, MX, ttl, [rdata_mx(10, mail)])
        elif roll < 0.62:
            # AAAA only: an `A` query for this name is NODATA.
            writer.add_rrset(
                host, AAAA, ttl, [random_aaaa(rng)]
            )
        elif roll < 0.72:
            # An in-zone CNAME chain of 1..3 links that ends at an address.
            links = rng.randint(1, 3)
            chain = [f"c{index}-{step}.{origin}" for step in range(links - 1)]
            endpoint = f"target{index}.{origin}"
            chain.append(endpoint)
            previous = host
            for target in chain:
                writer.add_rrset(previous, CNAME, ttl, [wire_name(target)])
                previous = target
            writer.add_rrset(endpoint, A, ttl, [rdata_a(writer.address())])
        elif roll < 0.78:
            # An empty non-terminal: this name has no RRset of its own, the
            # child below it does.
            writer.add_name(host)
            writer.add_rrset(f"deep.{host}", A, ttl, [rdata_a(writer.address())])
        elif roll < 0.84:
            # A wildcard: address, or (sometimes) a CNAME that has to be chased.
            if rng.random() < 0.30:
                wildcard = f"*.c{index}.{origin}"
                endpoint = f"wc{index}.{origin}"
                writer.add_rrset(wildcard, CNAME, ttl, [wire_name(endpoint)])
                writer.add_rrset(endpoint, A, ttl, [rdata_a(writer.address())])
                writer.add_name(f"c{index}.{origin}")
            else:
                wildcard = f"*.w{index}.{origin}"
                writer.add_rrset(wildcard, A, ttl, [rdata_a(writer.address())])
                writer.add_name(f"w{index}.{origin}")
        elif roll < 0.90:
            # A delegation: the cut name, its NS RRset and the in-bailiwick glue
            # for the target.
            cut = f"sub{index}.{origin}"
            nameserver = f"ns1.{cut}"
            writer.add_name(cut, cut=True)
            writer.add_rrset(cut, NS, ttl, [wire_name(nameserver)])
            writer.add_rrset(nameserver, A, ttl, [rdata_a(writer.address())])
        else:
            # A name that exists with only a TXT: the query type that is not
            # TXT is NODATA, not NXDOMAIN.
            writer.add_rrset(host, TXT, ttl, [rdata_txt("nodata")])

    writer.flush()
    return writer.next_rrset, serial


# --- whole fixture ----------------------------------------------------------


def zone_digest(conn, zone_id):
    """sha256 over the zone's stored rows, in a fixed order.

    Taken from the database, not from the generator's own lists, so the digest
    cannot drift from what a reader will actually see.
    """
    digest = hashlib.sha256()
    row = conn.execute(
        "SELECT name, authoritative, soa_mname, soa_rname, soa_serial, soa_refresh, "
        "soa_retry, soa_expire, soa_minimum, soa_ttl FROM zones WHERE id = ?",
        (zone_id,),
    ).fetchone()
    digest.update(("zone|" + "|".join(str(value) for value in row) + "\n").encode())
    for name, is_cut in conn.execute(
        "SELECT name, is_cut FROM names WHERE zone_id = ? ORDER BY name", (zone_id,)
    ):
        digest.update(f"name|{name}|{is_cut}\n".encode())
    for name, record_type, ttl, ordinal, rdata in conn.execute(
        "SELECT r.name, r.record_type, r.ttl, rec.ordinal, rec.rdata "
        "FROM rrsets r JOIN records rec ON rec.rrset_id = r.id "
        "WHERE r.zone_id = ? ORDER BY r.name, r.record_type, r.id, rec.ordinal",
        (zone_id,),
    ):
        digest.update(
            f"rrset|{name}|{record_type}|{ttl}|{ordinal}|{bytes(rdata).hex()}\n".encode()
        )
    return digest.hexdigest()


def zone_counts(conn, zone_id):
    names = conn.execute(
        "SELECT COUNT(*) FROM names WHERE zone_id = ?", (zone_id,)
    ).fetchone()[0]
    rrsets = conn.execute(
        "SELECT COUNT(*) FROM rrsets WHERE zone_id = ?", (zone_id,)
    ).fetchone()[0]
    records = conn.execute(
        "SELECT COUNT(*) FROM records WHERE rrset_id IN "
        "(SELECT id FROM rrsets WHERE zone_id = ?)",
        (zone_id,),
    ).fetchone()[0]
    return {"names": names, "rrsets": rrsets, "records": records}


def host_counts(rng, zones, names, max_zone_names):
    """How many host names each zone gets, by class weight and total budget."""
    if zones <= 0:
        return []
    weights = [CLASS_WEIGHTS[index % len(CLASS_WEIGHTS)] for index in range(zones)]
    scale = names / sum(weights)
    counts = []
    for weight in weights:
        counts.append(max(1, min(int(weight * scale), max_zone_names)))
    return counts


def generate(out_dir, seed, zones, names, max_zone_names):
    """Write the database and its manifest; return the manifest dict."""
    if zones < 1 or names < 1:
        raise ValueError("zones and names must each be at least 1")
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    db_path = out_dir / "zones.db"
    if db_path.exists():
        db_path.unlink()

    rng = random.Random(seed)
    conn = sqlite3.connect(db_path)
    # Autocommit mode: the generator owns the one explicit transaction below.
    conn.isolation_level = None
    try:
        # A fixture is written once and then only read: no journal, no fsync.
        conn.executescript("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        conn.executescript(SCHEMA_PATH.read_text())
        conn.execute("BEGIN")
        counts = host_counts(rng, zones, names, max_zone_names)
        next_rrset = 1
        zone_entries = []
        for index in range(zones):
            zone_id = index + 1
            origin = f"zone{index}.test."
            # Alternate the per-zone mode so the fixture exercises both a zone
            # owner and an overlay, whatever the zone count.
            authoritative = index % 2 == 1
            next_rrset, serial = build_zone(
                rng, conn, zone_id, origin, counts[index], next_rrset, authoritative
            )
            zone_entries.append(
                {
                    "id": zone_id,
                    "origin": origin,
                    "class": CLASS_NAMES[index % len(CLASS_NAMES)],
                    "authoritative": authoritative,
                    "host_names": counts[index],
                    "serial": serial,
                    "nxdomain_candidates": [
                        f"absent.{origin}",
                        f"nx.{origin}",
                    ],
                }
            )
        conn.commit()

        # journal_mode=OFF means an interrupted run can leave a torn file; a
        # fixture that fails this check would make every later test lie.
        check = conn.execute("PRAGMA quick_check").fetchone()
        if not check or check[0] != "ok":
            raise RuntimeError(f"fixture failed PRAGMA quick_check: {check}")

        totals = {"zones": 0, "names": 0, "rrsets": 0, "records": 0}
        combined = hashlib.sha256()
        for entry in zone_entries:
            entry.update(zone_counts(conn, entry["id"]))
            entry["sha256"] = zone_digest(conn, entry["id"])
            combined.update(
                f"{entry['origin']}|{entry['serial']}|{entry['names']}|"
                f"{entry['rrsets']}|{entry['records']}|{entry['sha256']}\n".encode()
            )
            totals["zones"] += 1
            totals["names"] += entry["names"]
            totals["rrsets"] += entry["rrsets"]
            totals["records"] += entry["records"]

        manifest = {
            "generator": "scripts/generate_sql_zone_fixture.py",
            "schema": str(SCHEMA_PATH.relative_to(REPO_ROOT)),
            "seed": seed,
            "requested": {
                "zones": zones,
                "names": names,
                "max_zone_names": max_zone_names,
            },
            "totals": totals,
            "sha256": combined.hexdigest(),
            "zones": zone_entries,
        }
    finally:
        conn.close()

    (out_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--out",
        default="target/sql-fixture",
        help="output directory (gitignored by default: target/sql-fixture)",
    )
    parser.add_argument("--seed", type=int, default=2026, help="RNG seed")
    parser.add_argument("--zones", type=int, default=100, help="number of zones")
    parser.add_argument(
        "--names", type=int, default=1_000_000, help="approx. host names in total"
    )
    parser.add_argument(
        "--max-zone-names",
        type=int,
        default=200_000,
        help="cap on one zone's host names",
    )
    args = parser.parse_args(argv[1:])
    manifest = generate(
        args.out, args.seed, args.zones, args.names, args.max_zone_names
    )
    totals = manifest["totals"]
    print(
        f"{args.out}: {totals['zones']} zones, {totals['names']} names, "
        f"{totals['rrsets']} rrsets, {totals['records']} records, "
        f"sha256 {manifest['sha256']}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))