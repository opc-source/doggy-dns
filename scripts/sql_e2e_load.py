#!/usr/bin/env python3
"""End-to-end load test for a `kind = "sql"` plugin against a large fixture.

Starts the real binary on a temporary config, drives it with dnsperf for a fixed
duration, and reports dnsperf's throughput/latency/RCODE counts plus the
server's own per-zone counters read from `/readyz`.

The fixture is the generated one (`scripts/generate_sql_zone_fixture.py`,
default 100 zones / 1M names). Names are sampled from the authoritative zones'
`names` table, with a share of the manifest's NXDOMAIN candidates, so both
positive and negative paths are exercised:

    cargo build --release
    python3 scripts/generate_sql_zone_fixture.py
    python3 scripts/sql_e2e_load.py --duration 12 --workers 4
    python3 scripts/sql_e2e_load.py --duration 12 --workers 4 --load-mode snapshot \\
        --report target/sql-e2e-snapshot.json
    python3 scripts/sql_e2e_load.py --duration 30 --workers 4 \\
        --weighted-names-percent 50 --record-weights 5,0,7 \\
        --report target/sql-e2e-weighted.json

`--load-mode` rewrites `zones.load_mode` in a copy of the fixture, so the lazy
and snapshot rounds read the same rows; `mixed` alternates within each
authoritative/overlay group. `--bump-serial` moves every serial after the
warm-up, so the measured pass also exercises the poll, lazy epoch retirement and
snapshot rebuilds. `--weighted-names-percent` enables `names.weighted` on a
deterministic subset of the fixture copy (`rowid mod 100 < N`) and assigns
`--record-weights` by ordinal to its A/AAAA records (the last value repeats,
other types stay untouched); the source fixture is never modified. The verdict
fails if the zones did not load in the requested mode, the matching counters
did not move, `/readyz` disagrees with the database, or the source reported a
failed round.

Overlay zones are not sampled: dnsperf reports aggregate RCODE counts, so a
`REFUSED` cannot be attributed to the name that produced it. The overlay
semantics are covered by the crate tests instead.

Exit status: 0 when dnsperf completed queries, every response code is
NOERROR/NXDOMAIN with the expected NXDOMAIN share and accounts for every
completed query, no queries were lost, and the server reported no source
failures or in-flight rejections; 2 otherwise, with one `FAILED: <check>` line
per red check; 1 on setup errors.
"""

import argparse
import json
import os
import random
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

QTYPES = [(1, 60), (28, 20), (5, 5), (15, 5), (16, 5), (2, 5)]
QTYPE_NAMES = {1: "A", 28: "AAAA", 5: "CNAME", 15: "MX", 16: "TXT", 2: "NS"}
RCODE_NAMES = {
    0: "NOERROR",
    1: "FORMERR",
    2: "SERVFAIL",
    3: "NXDOMAIN",
    4: "NOTIMP",
    5: "REFUSED",
}
RCODE_BY_NAME = {name: code for code, name in RCODE_NAMES.items()}
DNS_PERF_ALLOWED = {"NOERROR", "NXDOMAIN"}
DNS_PERF_MISS_TOLERANCE = 0.02
# An existing name in an authoritative zone answers NOERROR (possibly NODATA);
# a manifest candidate is absent, so it answers NXDOMAIN.
OWNER_NAME_RCODES = frozenset({0})
OWNER_MISS_RCODES = frozenset({3})


# --- pure helpers (unit-tested) ---------------------------------------------


def histogram_percentiles(buckets):
    """Nearest-rank percentiles from `(upper_bound_seconds, count)` buckets."""
    total = sum(count for _, count in buckets)
    if total <= 0:
        return {}
    out = {}
    for label, fraction in (("p50", 0.50), ("p95", 0.95), ("p99", 0.99), ("p999", 0.999)):
        target = fraction * total
        seen = 0
        out[label] = 0.0
        for upper, count in buckets:
            seen += count
            if seen >= target:
                out[label] = round(upper * 1000.0, 3)
                break
    return out


def parse_dnsperf(text):
    """The fields the load test needs from one dnsperf stdout/stderr capture."""
    if "Queries per second:" not in text:
        return None

    def number(pattern):
        match = re.search(pattern, text)
        return float(match.group(1)) if match else 0.0

    def integer(pattern):
        match = re.search(pattern, text)
        return int(match.group(1)) if match else 0

    latency = re.search(
        r"Average Latency \(s\):\s+([\d.]+)\s+\(min ([\d.]+), max ([\d.]+)\)",
        text,
    )
    # dnsperf labels the codes past its table `rcode11`..`rcode15`, lowercase,
    # so an `[A-Z]+` label would drop them from the verdict entirely.
    rcodes = {
        name: int(count)
        for name, count in re.findall(r"([A-Za-z0-9]+) (\d+) \(\d+\.\d+%\)", text)
    }
    buckets = [
        (float(upper), int(count))
        for upper, count in re.findall(
            r"^\s*[\d.]+ - ([\d.]+):\s+(\d+)$", text, re.MULTILINE
        )
    ]
    percentiles = histogram_percentiles(buckets)
    version = re.search(r"Version ([\d.]+)", text)
    return {
        "version": version.group(1) if version else "",
        "qps": number(r"Queries per second:\s+([\d.]+)"),
        "sent": integer(r"Queries sent:\s+(\d+)"),
        "completed": integer(r"Queries completed:\s+(\d+)"),
        "lost": integer(r"Queries lost:\s+(\d+)"),
        "run_time": number(r"Run time \(s\):\s+([\d.]+)"),
        "latency_ms": {
            "min": round(float(latency.group(2)) * 1000.0, 3) if latency else 0.0,
            "avg": round(float(latency.group(1)) * 1000.0, 3) if latency else 0.0,
            **percentiles,
            "max": round(float(latency.group(3)) * 1000.0, 3) if latency else 0.0,
        },
        "rcodes": rcodes,
    }


def dnsperf_query_lines(queries):
    """`name TYPE` lines for dnsperf, one per sampled query."""
    return [f"{name} {QTYPE_NAMES[qtype]}" for name, qtype, _ in queries]


def miss_rate(queries, rcodes, completed):
    """The NXDOMAIN share the data file should produce, and what it produced."""
    expected = sum(1 for _, _, allowed in queries if 3 in allowed) / len(queries)
    observed = rcodes.get("NXDOMAIN", 0) / completed if completed else 0.0
    return expected, observed


def miss_rate_ok(expected, observed):
    """Whether the observed NXDOMAIN share matches the sampled candidates."""
    return abs(expected - observed) <= DNS_PERF_MISS_TOLERANCE


def rcode_totals_match(rcodes, completed):
    """Whether dnsperf's response-code table accounts for every completed query.

    dnsperf counts one response code per completed query, so a smaller sum means
    a code its label table dropped and the verdict never got to see.
    """
    return sum(rcodes.values()) == completed


def mode_verdict(load_mode, server, bump_serial=False, xdp_serving=False):
    """Whether the zones loaded in the mode the run asked for, and served from
    it: a lazy run must have lazy counters, a snapshot run snapshot lookups.

    With XDP serving, warm-up populates the kernel cache and measured traffic
    can be answered there without reaching SQL, so the userspace lookup
    counters may legitimately stay put; loaded-mode counts, serial rebuilds and
    failure counters still decide the verdict.
    """
    zones = {
        "lazy": server.get("lazyZones", 0),
        "snapshot": server.get("snapshotZones", 0),
    }
    ok = True
    if load_mode in ("lazy", "mixed"):
        ok = ok and zones["lazy"] > 0
        if not xdp_serving:
            ok = ok and server.get("lazyHits", 0) + server.get("lazyMisses", 0) > 0
    if load_mode in ("snapshot", "mixed"):
        ok = ok and zones["snapshot"] > 0
        if not xdp_serving:
            ok = ok and server.get("snapshotLookups", 0) > 0
    if bump_serial and load_mode in ("snapshot", "mixed"):
        ok = ok and server.get("snapshotBuilds", 0) > 0
    if load_mode == "lazy":
        ok = ok and zones["snapshot"] == 0
    if load_mode == "snapshot":
        ok = ok and zones["lazy"] == 0
    result = {"expected": load_mode, **zones}
    if load_mode == "mixed":
        lazy_lookups = server.get("lazyHits", 0) + server.get("lazyMisses", 0)
        snapshot_lookups = server.get("snapshotLookups", 0)
        total = lazy_lookups + snapshot_lookups
        if total or not xdp_serving:
            share = lazy_lookups / total if total else 0.0
            # A token amount of traffic on one mode would let a size-skewed
            # fixture pass the "both modes" claim without really comparing them.
            ok = ok and 0.2 <= share <= 0.8
            result["lazy_lookup_share"] = round(share, 3)
    if xdp_serving:
        result["served_by_xdp"] = True
    result["ok"] = ok
    return result


def compute_verdict(answered, unexpected, server, lost, client_errors,
                    xdp_requested, xdp_attached, load_mode="lazy",
                    bump_serial=False, zone_issues=()):
    """The run's pass/fail report, separated from `main` so it is unit-tested."""
    modes = mode_verdict(load_mode, server, bump_serial,
                         xdp_requested and xdp_attached)
    verdict = {
        "unexpected_rcodes": {
            RCODE_NAMES.get(code, str(code)): count
            for code, count in sorted(unexpected.items())
        },
        "lazy_failures": server.get("lazyFailures", 0),
        "rejected_inflight": server.get("lazyRejectedInflight", 0),
        "snapshot_lookup_failures": server.get("snapshotLookupFailures", 0),
        "snapshot_build_failures": server.get("snapshotBuildFailures", 0),
        "refresh_failures": server.get("refreshFailures", 0),
        "source_down": bool(server.get("sourceDown", 0)),
        "zones": {
            "configured": server.get("configured", 0),
            "loaded": server.get("loaded", 0),
            "all_loaded": server.get("configured", 0) == server.get("loaded", 0),
            "mismatch_count": len(zone_issues),
            "mismatches": list(zone_issues)[:10],
        },
        "modes": modes,
        "lost": lost,
        "client_errors": list(client_errors),
    }
    # One name per red check, so a failed run can say what failed instead of
    # only printing the report; the zone count is not capped the way the list is.
    failed = []
    if answered <= 0:
        failed.append("no query completed")
    if unexpected:
        failed.append("unexpected response codes")
    for label, key in (
        ("lazy lookup failures", "lazy_failures"),
        ("in-flight rejections", "rejected_inflight"),
        ("snapshot lookup failures", "snapshot_lookup_failures"),
        ("snapshot build failures", "snapshot_build_failures"),
        ("refresh failures", "refresh_failures"),
    ):
        if verdict[key]:
            failed.append(label)
    if verdict["source_down"]:
        failed.append("source down")
    if not verdict["zones"]["all_loaded"]:
        failed.append("a configured zone did not load")
    if zone_issues:
        failed.append(f"{len(zone_issues)} zone mismatch(es)")
    if verdict["lost"]:
        failed.append(f"{lost} lost queries")
    if verdict["client_errors"]:
        failed.append("dnsperf failed")
    if xdp_requested and not xdp_attached:
        failed.append("xdp not attached")
    if not modes["ok"]:
        failed.append("load mode")
    verdict["failed_checks"] = failed
    return verdict, not failed


def aggregate_sql_signals(snapshot):
    """Sum every `sql[...]` zone's counters from a `/readyz` snapshot.

    Each zone carries exactly one nested `lazy` or `snapshot` block, so the
    totals are flattened with a mode prefix and the zone counts per mode tell
    the verdict whether the database really selected the expected one.
    """
    totals = {
        "configured": 0, "loaded": 0, "refreshFailures": 0, "sourceDown": 0,
        "zones": 0, "lazyZones": 0, "snapshotZones": 0,
        # staleHits/rejectedStale are diagnostic only: serving stale data is a
        # legitimate outage answer, so they never take part in the verdict.
        "lazyHits": 0, "lazyMisses": 0, "lazyStaleHits": 0,
        "lazyFailures": 0, "lazyRejectedStale": 0, "lazyRejectedInflight": 0,
        "snapshotLookups": 0, "snapshotLookupFailures": 0,
        "snapshotBuilds": 0, "snapshotBuildFailures": 0,
    }
    lazy_fields = {
        "hits": "lazyHits", "misses": "lazyMisses", "staleHits": "lazyStaleHits",
        "failures": "lazyFailures", "rejectedStale": "lazyRejectedStale",
        "rejectedInflight": "lazyRejectedInflight",
    }
    snapshot_fields = {
        "lookups": "snapshotLookups",
        "lookupFailures": "snapshotLookupFailures",
        "builds": "snapshotBuilds",
        "buildFailures": "snapshotBuildFailures",
    }
    # A renamed failure counter must break the run rather than read as 0 and
    # turn a broken server into a passing one.
    required = {
        "lazy": ("failures", "rejectedInflight"),
        "snapshot": ("lookupFailures", "buildFailures"),
    }
    for signal in sql_signals(snapshot):
        for field in ("refreshFailures", "sourceDown"):
            if field not in signal:
                raise ValueError(f"a sql signal reports no {field!r}")
        totals["configured"] += int(signal.get("configured", 0))
        totals["loaded"] += int(signal.get("loaded", 0))
        totals["refreshFailures"] += int(signal.get("refreshFailures", 0))
        totals["sourceDown"] = max(totals["sourceDown"], int(bool(signal.get("sourceDown"))))
        for zone in signal.get("zones", []):
            totals["zones"] += 1
            if "lazy" in zone:
                totals["lazyZones"] += 1
                mode, block, fields = "lazy", zone["lazy"], lazy_fields
            elif "snapshot" in zone:
                totals["snapshotZones"] += 1
                mode, block, fields = "snapshot", zone["snapshot"], snapshot_fields
            else:
                raise ValueError(f"zone {zone.get('origin')!r} has no mode block")
            for field in required[mode]:
                if field not in block:
                    raise ValueError(
                        f"zone {zone.get('origin')!r} reports no {field!r} counter"
                    )
            for field, total in fields.items():
                totals[total] += int(block.get(field, 0))
    return totals


def delta(before, after):
    return {key: after.get(key, 0) - before.get(key, 0) for key in after}


def server_delta(before, after):
    """Counter deltas for the measured pass, with the end-of-run values kept.

    Every failure counter is cumulative for the process, so a delta taken after
    the warm-up would hide what failed during it; they are read as end-of-run
    absolutes and must be zero. The zone counts are gauges, and `snapshotBuilds`
    stays a delta because the mode check needs it to move.
    """
    totals = delta(before, after)
    for absolute in ("configured", "loaded", "refreshFailures", "sourceDown",
                     "zones", "lazyZones", "snapshotZones",
                     "lazyFailures", "lazyRejectedInflight",
                     "snapshotLookupFailures", "snapshotBuildFailures"):
        totals[absolute] = after.get(absolute, 0)
    return totals


def fixture_zones(fixture):
    """`origin -> (load_mode, authoritative, serial)` as stored in the DB."""
    uri = f"file:{fixture}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        return {
            origin: (mode, bool(authoritative), serial)
            for origin, mode, authoritative, serial in conn.execute(
                "SELECT name, load_mode, authoritative, soa_serial FROM zones"
            )
        }
    finally:
        conn.close()


def canonical_origin(origin):
    """The plugin appends the root dot; normalize a manifest's spelling."""
    return origin if origin.endswith(".") else origin + "."


def expected_zone_values(zones, db_zones):
    """The database's values for every configured origin.

    A missing row is fatal instead of a silently smaller expectation: an empty
    map would make the serial wait and the per-zone checks vacuous.
    """
    missing = [origin for origin in zones if origin not in db_zones]
    if missing:
        raise ValueError(
            "manifest zones missing from the database: " + ", ".join(missing)
        )
    return {origin: db_zones[origin] for origin in zones}


def bump_serials(fixture):
    """Move every zone's serial forward, so the next poll rebuilds them."""
    conn = sqlite3.connect(fixture)
    try:
        conn.execute("PRAGMA busy_timeout = 5000")
        # RFC 1982 wraps legally; the schema CHECK caps the stored value at 2^32-1.
        conn.execute("UPDATE zones SET soa_serial = (soa_serial + 1) % 4294967296")
        conn.commit()
    finally:
        conn.close()


def sql_signals(snapshot):
    """The `sql[...]` plugin signals in one `/readyz` snapshot."""
    for name, signal in snapshot.get("signals", {}).items():
        if name.startswith("sql[") and isinstance(signal, dict):
            yield signal


def zones_by_origin(snapshot):
    """Every loaded SQL zone in a `/readyz` snapshot, keyed by origin."""
    seen = {}
    for signal in sql_signals(snapshot):
        for zone in signal.get("zones", []):
            seen[zone.get("origin")] = zone
    return seen


def serials_match(snapshot, expected):
    """Whether every expected zone reports the database's current serial."""
    seen = zones_by_origin(snapshot)
    return all(
        (zone := seen.get(origin)) is not None and zone.get("serial") == serial
        for origin, (_, _, serial) in expected.items()
    )


def settled_readyz(reader, expected, timeout):
    """The first `/readyz` whose zone serials match the database.

    A serial bump rebuilds snapshot zones sequentially on the refresh task, so
    the end of the measured pass can precede the end of that round. Waiting for
    the serials both avoids a false failure and proves the round completed.
    """
    deadline = time.monotonic() + timeout
    while True:
        snapshot = reader()
        if serials_match(snapshot, expected) or time.monotonic() >= deadline:
            return snapshot, check_readyz_zones(snapshot, expected)
        time.sleep(0.5)


def check_readyz_zones(snapshot, expected):
    """Compare each loaded zone's `/readyz` values with the database."""
    seen = zones_by_origin(snapshot)
    issues = []
    for origin, (mode, authoritative, serial) in expected.items():
        zone = seen.get(origin)
        if zone is None:
            issues.append(f"{origin}: not loaded")
            continue
        if zone.get("mode") != mode:
            issues.append(f"{origin}: mode {zone.get('mode')!r} != {mode!r}")
        if bool(zone.get("authoritative")) != authoritative:
            issues.append(
                f"{origin}: authoritative {zone.get('authoritative')} != {authoritative}"
            )
        if zone.get("serial") != serial:
            issues.append(f"{origin}: serial {zone.get('serial')} != {serial}")
        if mode == "lazy":
            if "lazy" not in zone or "snapshot" in zone:
                issues.append(f"{origin}: lazy zone must carry only a lazy block")
        elif "snapshot" not in zone or "lazy" in zone:
            issues.append(f"{origin}: snapshot zone must carry only a snapshot block")
        else:
            block = zone["snapshot"]
            if int(block.get("records", 0)) <= 0 or int(block.get("bytes", 0)) <= 0:
                issues.append(f"{origin}: snapshot reports no footprint")
    return issues


def render_config(dns_port, control_port, fixture, zones, server_threads,
                  cache_size, max_inflight, max_cache_bytes, xdp_pin=None,
                  observability_endpoint=None, observability_interval=5):
    zone_list = ", ".join(json.dumps(zone) for zone in zones)
    url = "sqlite://" + str(fixture)
    xdp_section = ""
    if xdp_pin is not None:
        xdp_section = f"""
[xdp]
enabled = true
interface = "lo"
pin_path = {json.dumps(str(xdp_pin))}
cache_size = 65536
positive_ttl = 300
negative_ttl = 30
"""
    if observability_endpoint is None:
        # `metrics.interval_secs` also paces the `/readyz` collector, which the
        # binary starts from it whether or not observability is on; without this
        # block the default 15 s can leave a short run with no tick at all.
        observability_section = (
            "[observability]\nenabled = false\n\n"
            "[observability.metrics]\n"
            f"interval_secs = {observability_interval}\n"
        )
    else:
        # Credentials stay in the environment: the binary expands ${OO_USER}
        # and ${OO_PASS} before parsing, so no secret reaches this file.
        observability_section = f"""[observability]
enabled = true
backend = "openobserve"
endpoint = {json.dumps(observability_endpoint)}
service_name = "doggy-sql-e2e"
timeout_secs = 10
basic_auth = {{ username = "${{OO_USER}}", password = "${{OO_PASS}}" }}

[observability.logs]
enabled = false

[observability.metrics]
enabled = true
interval_secs = {observability_interval}
per_zone_sql = true

[observability.traces]
enabled = false

[observability.profiles]
enabled = false
"""
    return f"""[server]
listen_addr = "127.0.0.1"
port = {dns_port}
worker_threads = {server_threads}

[response]
rotate_answers = false

[middleware]
logging = false

{observability_section}{xdp_section}
[control]
enabled = true
listen_addr = "127.0.0.1"
port = {control_port}
endpoints = ["readyz", "healthz"]

[[plugins]]
name = "catalog"
kind = "sql"
enabled = true
database_url = {json.dumps(url)}
zones = [{zone_list}]
cache_size = {cache_size}
max_inflight_lookups = {max_inflight}
max_cache_bytes = {max_cache_bytes}
"""


def sample_queries(fixture, manifest, limit, seed):
    """`(name, qtype, allowed_rcodes)` triples: existing names plus the
    manifest's NXDOMAIN candidates, authoritative zones only."""
    rng = random.Random(seed)
    uri = f"file:{fixture}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        # A seeded permutation of `rowid` rather than ORDER BY RANDOM(): the
        # same --seed must sample the same names, or a red run cannot be replayed.
        order_seed = rng.randrange(1, 2**31)
        rows = conn.execute(
            "SELECT n.name FROM names n JOIN zones z ON n.zone_id = z.id "
            "WHERE n.name NOT LIKE '*.%' AND z.authoritative = 1 "
            "ORDER BY (n.rowid * 1103515245 + ?1) & 2147483647 LIMIT ?2",
            (order_seed, limit),
        ).fetchall()
    finally:
        conn.close()
    names = [row[0] for row in rows]
    if not names:
        raise SystemExit("the fixture has no names")

    candidates = [
        candidate
        for zone in manifest.get("zones", [])
        if zone.get("authoritative", True)
        for candidate in zone.get("nxdomain_candidates", [])
    ]

    queries = []
    total_weight = sum(weight for _, weight in QTYPES)
    for _ in range(limit):
        if candidates and rng.randrange(10) == 0:
            queries.append((rng.choice(candidates), 1, OWNER_MISS_RCODES))
            continue
        roll = rng.randrange(total_weight)
        for qtype, weight in QTYPES:
            roll -= weight
            if roll < 0:
                break
        queries.append((rng.choice(names), qtype, OWNER_NAME_RCODES))
    return queries


def free_port(used=()):
    """A port free for TCP and UDP: DNS binds both, and it must be unused."""
    while True:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp:
            tcp.bind(("127.0.0.1", 0))
            port = tcp.getsockname()[1]
        if port in used:
            continue
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.bind(("127.0.0.1", port))
        return port


def parse_record_weights(raw):
    """Parse a comma-separated ordinal weight list (each in 0..=100)."""
    parts = [part.strip() for part in raw.split(",")]
    if not parts or any(part == "" for part in parts):
        raise ValueError(
            "record weights must be a comma-separated list of 0..=100 integers"
        )
    try:
        weights = tuple(int(part) for part in parts)
    except ValueError:
        raise ValueError(
            "record weights must be a comma-separated list of 0..=100 integers"
        ) from None
    if any(weight < 0 or weight > 100 for weight in weights):
        raise ValueError("record weights must be between 0 and 100")
    return weights


def decode_wire_name(blob):
    """Decode an uncompressed wire-format DNS name, or None if malformed."""
    labels = []
    index = 0
    while index < len(blob):
        length = blob[index]
        index += 1
        if length == 0:
            return ".".join(labels) + "." if labels else "."
        if length & 0xC0 or index + length > len(blob):
            return None
        try:
            labels.append(blob[index:index + length].decode("ascii"))
        except UnicodeDecodeError:
            return None
        index += length
    return None


def weighted_query_stats(fixture, queries):
    """Share of sampled queries whose A/AAAA answer is owned by a weighted name.

    Follows an in-zone CNAME chain to the endpoint RRset, matching the server's
    weighted-owner rule at the stored RRset owner. Wildcard synthesis is not
    counted; the fixture's sampled names are existing owners.
    """
    total = len(queries)
    if total == 0:
        return {"sampled": 0, "matched": 0, "share": 0.0}
    conn = sqlite3.connect(f"file:{fixture}?mode=ro", uri=True)
    try:
        zones = sorted(
            conn.execute(
                "SELECT id, name FROM zones WHERE authoritative = 1"
            ).fetchall(),
            key=lambda zone: -len(zone[1]),
        )

        def zone_for(name):
            for zone_id, origin in zones:
                if name.endswith(origin):
                    return zone_id, origin
            return None

        cut_cache = {}

        def under_cut(zone_id, origin, name):
            key = (zone_id, name)
            if key not in cut_cache:
                result = False
                if name == origin or name.endswith("." + origin):
                    labels = name[:-1].split(".")
                    origin_labels = origin[:-1].split(".")
                    # The apex is never a delegation cut of itself.
                    for index in range(len(labels) - len(origin_labels)):
                        ancestor = ".".join(labels[index:]) + "."
                        row = conn.execute(
                            "SELECT is_cut FROM names "
                            "WHERE zone_id = ? AND view = 'default' AND name = ?",
                            (zone_id, ancestor),
                        ).fetchone()
                        if row and row[0]:
                            result = True
                            break
                cut_cache[key] = result
            return cut_cache[key]

        name_cache = {}

        def weighted(zone_id, name):
            key = (zone_id, name)
            if key not in name_cache:
                row = conn.execute(
                    "SELECT weighted FROM names "
                    "WHERE zone_id = ? AND view = 'default' AND name = ?",
                    (zone_id, name),
                ).fetchone()
                name_cache[key] = bool(row and row[0])
            return name_cache[key]

        rrset_cache = {}

        def rrset_present(zone_id, name, record_type):
            key = (zone_id, name, record_type)
            if key not in rrset_cache:
                row = conn.execute(
                    "SELECT 1 FROM rrsets r WHERE r.zone_id = ? "
                    "AND r.view = 'default' AND r.name = ? "
                    "AND r.record_type = ? AND EXISTS ("
                    "SELECT 1 FROM records c WHERE c.rrset_id = r.id) LIMIT 1",
                    (zone_id, name, record_type),
                ).fetchone()
                rrset_cache[key] = row is not None
            return rrset_cache[key]

        cname_cache = {}

        def cname_target(zone_id, name):
            key = (zone_id, name)
            if key not in cname_cache:
                row = conn.execute(
                    "SELECT c.rdata FROM rrsets r "
                    "JOIN records c ON c.rrset_id = r.id "
                    "WHERE r.zone_id = ? AND r.view = 'default' "
                    "AND r.name = ? AND r.record_type = 5 "
                    "ORDER BY c.ordinal LIMIT 1",
                    (zone_id, name),
                ).fetchone()
                cname_cache[key] = (
                    decode_wire_name(bytes(row[0])) if row else None
                )
            return cname_cache[key]

        match_cache = {}

        def matches(name, qtype, allowed_rcodes):
            if qtype not in (1, 28) or 3 in allowed_rcodes:
                return False
            key = (name, qtype)
            if key in match_cache:
                return match_cache[key]
            zone_id = zone_for(name)
            result = False
            if zone_id is not None:
                zone_id, origin = zone_id
                current = name
                seen = set()
                for _ in range(9):
                    if current in seen:
                        break
                    seen.add(current)
                    if under_cut(zone_id, origin, current):
                        break
                    if rrset_present(zone_id, current, qtype):
                        result = weighted(zone_id, current)
                        break
                    if not rrset_present(zone_id, current, 5):
                        break
                    target = cname_target(zone_id, current)
                    if target is None:
                        break
                    current = target
            match_cache[key] = result
            return result

        matched = sum(
            1 for name, qtype, allowed in queries
            if matches(name, qtype, allowed)
        )
        return {
            "sampled": total,
            "matched": matched,
            "share": round(matched / total, 4),
        }
    finally:
        conn.close()


def prepare_fixture(fixture, workdir, load_mode, seed,
                    weighted_names_percent=0, record_weights=(5, 0, 7)):
    """Copy the fixture and set every zone's `load_mode` for this run.

    The copy keeps the generated fixture reusable: a lazy and a snapshot round
    read the same rows and differ only in the `zones.load_mode` column. `mixed`
    shuffles each authoritative/overlay group with the run's seed and then
    alternates, so both modes get a representative mix of zone sizes rather
    than one class each. A positive `weighted_names_percent` also selects
    names deterministically (`rowid mod 100 < percent`) and assigns
    `record_weights` by ordinal to A/AAAA records, repeating the last entry for
    higher ordinals; other record types keep their stored weight.
    """
    if not 0 <= weighted_names_percent <= 100:
        raise ValueError("weighted_names_percent must be between 0 and 100")
    if weighted_names_percent > 0:
        if not record_weights or any(
            weight < 0 or weight > 100 for weight in record_weights
        ):
            raise ValueError("record_weights must be a non-empty list in 0..=100")
    target = workdir / "zones.db"
    try:
        shutil.copyfile(fixture, target)
    except OSError as error:
        raise SystemExit(f"cannot copy {fixture} into {workdir}: {error}")
    conn = sqlite3.connect(target)
    try:
        if load_mode == "mixed":
            rng = random.Random(seed)
            updates = []
            groups = conn.execute(
                "SELECT DISTINCT authoritative FROM zones ORDER BY authoritative"
            ).fetchall()
            for (authoritative,) in groups:
                ids = [row[0] for row in conn.execute(
                    "SELECT id FROM zones WHERE authoritative = ? ORDER BY id",
                    (authoritative,),
                )]
                if len(ids) < 2:
                    raise SystemExit(
                        "mixed mode needs at least two zones in the "
                        f"authoritative={authoritative} group"
                    )
                rng.shuffle(ids)
                updates.extend(
                    ("lazy" if index % 2 == 0 else "snapshot", zone_id)
                    for index, zone_id in enumerate(ids)
                )
            conn.executemany("UPDATE zones SET load_mode = ? WHERE id = ?", updates)
        else:
            conn.execute("UPDATE zones SET load_mode = ?", (load_mode,))
        if weighted_names_percent > 0:
            try:
                conn.execute(
                    "UPDATE names SET weighted = CASE WHEN (rowid % 100) < ? "
                    "THEN 1 ELSE 0 END",
                    (weighted_names_percent,),
                )
                cases = " ".join(
                    f"WHEN {ordinal} THEN {weight}"
                    for ordinal, weight in enumerate(record_weights)
                )
                conn.execute(
                    "UPDATE records SET weight = CASE ordinal "
                    f"{cases} ELSE {record_weights[-1]} END "
                    "WHERE rrset_id IN (SELECT id FROM rrsets "
                    "WHERE record_type IN (1, 28))"
                )
            except sqlite3.OperationalError as error:
                raise SystemExit(
                    "weighted runs need names.weighted and records.weight "
                    f"columns; regenerate the fixture ({error})"
                )
        conn.commit()
    finally:
        conn.close()
    return target


def wait_health(control_port, process, timeout=60.0):
    deadline = time.monotonic() + timeout
    url = f"http://127.0.0.1:{control_port}/healthz"
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise SystemExit(f"server exited during startup with {process.returncode}")
        try:
            with urllib.request.urlopen(url, timeout=0.5) as response:
                if response.status == 200:
                    return
        except OSError:
            time.sleep(0.05)
    raise SystemExit("server did not become healthy in time")


def read_readyz(control_port):
    url = f"http://127.0.0.1:{control_port}/readyz"
    with urllib.request.urlopen(url, timeout=2.0) as response:
        return json.loads(response.read().decode())


def run_dnsperf(binary, port, queries_path, duration, workers, window, output_path):
    command = [
        binary,
        "-s", "127.0.0.1",
        "-p", str(port),
        "-d", str(queries_path),
        "-n", "1000000",
        "-l", str(duration),
        "-c", str(workers),
        "-T", str(workers),
        "-q", str(window),
        "-O", "latency-histogram",
    ]
    result = subprocess.run(
        command,
        capture_output=True,
        text=True,
        timeout=duration + 30,
        check=False,
    )
    output_path.write_text(result.stdout + result.stderr)
    return result


def default_settle_timeout(zone_count):
    """Seconds to wait for a bumped serial round to reach `/readyz`.

    The round rebuilds snapshot zones one after another, so the wait scales with
    the zone count: 30 s for the metadata read plus 3 s per zone, never below the
    60 s a small fixture needs. A build's own 300 s budget and its 30 s → 300 s
    backoff can still outlast it, which is what `--settle-timeout` is for.
    """
    return max(60.0, 30.0 + 3.0 * zone_count)


def keep_run_artifacts(keep_workdir, keep_running, summary):
    """Whether the workdir (log and fixture copy) must survive the run."""
    return (
        keep_workdir
        or keep_running
        or summary is None
        or not summary.get("ok", False)
    )


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", default="target/release/doggy-dns")
    parser.add_argument("--fixture", default="target/sql-fixture/zones.db")
    parser.add_argument("--manifest", default=None, help="defaults to manifest.json beside the fixture")
    parser.add_argument("--duration", type=float, default=30.0)
    parser.add_argument("--workers", type=int, default=4,
                        help="dnsperf clients and client threads")
    parser.add_argument("--window", type=int, default=32,
                        help="value for dnsperf -q (maximum outstanding requests)")
    parser.add_argument("--dnsperf", default="dnsperf", help="dnsperf binary")
    parser.add_argument("--warmup", type=float, default=2.0,
                        help="warm-up seconds before the measured pass")
    parser.add_argument("--limit", type=int, default=20000, help="sampled query names")
    parser.add_argument("--seed", type=int, default=7)
    parser.add_argument("--server-threads", type=int, default=4)
    parser.add_argument("--cache-size", type=int, default=100000)
    parser.add_argument("--max-inflight", type=int, default=3200)
    parser.add_argument("--max-cache-bytes", type=int, default=512 * 1024 * 1024)
    parser.add_argument("--load-mode", choices=("lazy", "snapshot", "mixed"),
                        default="lazy",
                        help="load_mode to write into the fixture copy: lazy, snapshot, "
                             "or mixed (alternating zones); snapshot loads every zone "
                             "into memory at startup")
    parser.add_argument("--weighted-names-percent", type=int, default=0,
                        help="deterministically set names.weighted=1 on the fixture copy "
                             "for rowid mod 100 below N (0..100); the source fixture is "
                             "untouched")
    parser.add_argument("--record-weights", default="5,0,7",
                        help="comma-separated weights (0..100) assigned to A/AAAA record "
                             "ordinals when weighted names are enabled; the last value "
                             "repeats")
    parser.add_argument("--settle-timeout", type=float, default=None,
                        help="seconds to wait for a bumped serial to reach /readyz "
                             "(default: 30 s + 3 s per zone, at least 60 s)")
    parser.add_argument("--startup-timeout", type=float, default=300.0,
                        help="seconds to wait for /healthz; snapshot start-up "
                             "builds every zone before the server answers")
    parser.add_argument("--bump-serial", action="store_true",
                        help="bump every zone's serial after the warm-up so the "
                             "poll rebuilds lazy epochs / snapshots during the "
                             "measured pass")
    parser.add_argument("--report", default="target/sql-e2e-report.json")
    parser.add_argument("--keep-running", action="store_true",
                        help="do not stop the server; keeps the fixture copy too")
    parser.add_argument("--keep-workdir", action="store_true",
                        help="keep the temp config, query file and server log")
    parser.add_argument("--xdp", action="store_true",
                        help="enable the XDP fast path on lo (needs root and a --features xdp "
                             "build; measurement only, SQL commits do not invalidate it)")
    parser.add_argument("--observability-endpoint", default=None,
                        help="OTLP/HTTP base endpoint for metrics (e.g. "
                             "http://127.0.0.1:5080/api/default); credentials come from the "
                             "OO_USER and OO_PASS environment variables")
    parser.add_argument("--observability-interval", type=int, default=5,
                        help="metrics export interval in seconds")
    args = parser.parse_args(argv)

    binary = Path(args.binary).resolve()
    fixture = Path(args.fixture).resolve()
    manifest_path = Path(args.manifest).resolve() if args.manifest else fixture.with_name("manifest.json")
    if not binary.is_file():
        raise SystemExit(f"{binary} does not exist; run `cargo build --release` first")
    if not fixture.is_file():
        raise SystemExit(f"{fixture} does not exist; run `python3 scripts/generate_sql_zone_fixture.py`")
    if not manifest_path.is_file():
        raise SystemExit(f"{manifest_path} does not exist; regenerate the fixture")
    if args.workers < 1 or args.window < 1 or args.duration <= 0:
        raise SystemExit("workers, window and duration must be positive")
    if args.observability_interval < 1:
        raise SystemExit("--observability-interval must be positive")
    if args.startup_timeout <= 0:
        raise SystemExit("--startup-timeout must be positive")
    if not 0 <= args.weighted_names_percent <= 100:
        raise SystemExit("--weighted-names-percent must be between 0 and 100")
    try:
        record_weights = parse_record_weights(args.record_weights)
    except ValueError as error:
        raise SystemExit(f"--record-weights: {error}")
    if shutil.which(args.dnsperf) is None:
        raise SystemExit(f"{args.dnsperf} is not on PATH")

    manifest = json.loads(manifest_path.read_text())
    zones = [canonical_origin(zone["origin"]) for zone in manifest["zones"]]
    if not zones:
        raise SystemExit("the manifest lists no zones")
    settle_timeout = (
        default_settle_timeout(len(zones))
        if args.settle_timeout is None else args.settle_timeout
    )

    dns_port = free_port()
    control_port = free_port({dns_port})
    xdp_pin = None
    if args.xdp:
        if not hasattr(os, "geteuid") or os.geteuid() != 0:
            raise SystemExit("--xdp attaches the fast path to an interface and needs root")
        xdp_pin = Path(f"/sys/fs/bpf/doggy-sql-e2e-{os.getpid()}/dns_cache")
        shutil.rmtree(xdp_pin.parent, ignore_errors=True)

    workdir = Path(tempfile.mkdtemp(prefix="doggy-sql-e2e-"))
    run_fixture = prepare_fixture(
        fixture, workdir, args.load_mode, args.seed,
        weighted_names_percent=args.weighted_names_percent,
        record_weights=record_weights,
    )
    config_text = render_config(
        dns_port, control_port, run_fixture, zones, args.server_threads,
        args.cache_size, args.max_inflight, args.max_cache_bytes, xdp_pin,
        args.observability_endpoint, args.observability_interval,
    )
    config_path = workdir / "config.toml"
    config_path.write_text(config_text)
    log_path = workdir / "server.log"

    queries = sample_queries(run_fixture, manifest, args.limit, args.seed)
    weighted_stats = (
        weighted_query_stats(run_fixture, queries)
        if args.weighted_names_percent > 0
        else {"sampled": len(queries), "matched": 0, "share": 0.0}
    )
    queries_path = workdir / "queries.txt"
    queries_path.write_text("\n".join(dnsperf_query_lines(queries)) + "\n")
    print(f"fixture: {fixture} -> {run_fixture} ({manifest.get('totals', {})}), "
          f"load_mode {args.load_mode}")
    print(f"queries: {len(queries)} sampled; {len(zones)} zones; dnsperf "
          f"-c {args.workers} -T {args.workers} -q {args.window}, {args.duration}s")
    print(
        f"weighted: names {args.weighted_names_percent}%, record weights "
        f"{list(record_weights) if args.weighted_names_percent > 0 else 'untouched'}; "
        f"sampled queries entering weighted A/AAAA: {weighted_stats['matched']}/"
        f"{weighted_stats['sampled']} ({weighted_stats['share'] * 100:.1f}%)"
    )

    env = dict(os.environ)
    env.setdefault("RUST_LOG", "warn")
    summary = None

    def raise_on_signal(signum, _frame):
        # Raise instead of dying: the default SIGTERM action skips the `finally`
        # below, which would leave the server holding both ports and the workdir.
        raise SystemExit(128 + signum)

    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, raise_on_signal)

    with log_path.open("w") as log:
        process = subprocess.Popen(
            [str(binary), str(config_path)],
            stdout=log, stderr=subprocess.STDOUT, env=env,
        )
        try:
            wait_health(control_port, process, args.startup_timeout)
            if args.warmup > 0:
                warm = run_dnsperf(
                    args.dnsperf, dns_port, queries_path,
                    max(1, int(round(args.warmup))),
                    args.workers, args.window,
                    workdir / "dnsperf-warmup.txt",
                )
                if warm.returncode != 0:
                    print("dnsperf warm-up failed", file=sys.stderr)
                    print((workdir / "dnsperf-warmup.txt").read_text()[-2000:],
                          file=sys.stderr)
                    return 2

            try:
                before_snapshot = read_readyz(control_port)
            except OSError as error:
                print(f"the server stopped answering /readyz: {error}", file=sys.stderr)
                return 2
            try:
                before = aggregate_sql_signals(before_snapshot)
            except ValueError as error:
                print(f"unusable /readyz signal: {error}", file=sys.stderr)
                return 2
            xdp_attached = bool(
                before_snapshot.get("signals", {}).get("xdp", {}).get("attached")
            )
            if args.bump_serial:
                bump_serials(run_fixture)
            db_zones = fixture_zones(run_fixture)
            try:
                expected_zones = expected_zone_values(zones, db_zones)
            except ValueError as error:
                print(error, file=sys.stderr)
                return 2

            measured_path = workdir / "dnsperf.txt"
            measured = run_dnsperf(
                args.dnsperf, dns_port, queries_path,
                max(1, int(round(args.duration))),
                args.workers, args.window,
                measured_path,
            )
            parsed = parse_dnsperf(measured_path.read_text())
            if parsed is None:
                print("dnsperf produced no parseable output", file=sys.stderr)
                print(measured_path.read_text()[-2000:], file=sys.stderr)
                return 2
            unexpected = {
                RCODE_BY_NAME.get(name, name): count
                for name, count in parsed["rcodes"].items()
                if name not in DNS_PERF_ALLOWED
            }
            client_errors = (
                [] if measured.returncode == 0
                else [f"dnsperf exited {measured.returncode}"]
            )
            summary = {
                "answered": parsed["completed"],
                "lost": parsed["lost"],
                "sent": parsed["sent"],
                "elapsed_secs": parsed["run_time"],
                "qps": parsed["qps"],
                "latency_ms": parsed["latency_ms"],
                "rcodes": parsed["rcodes"],
            }

            try:
                after_snapshot, zone_issues = settled_readyz(
                    lambda: read_readyz(control_port),
                    expected_zones,
                    settle_timeout,
                )
            except OSError as error:
                print(f"the server stopped answering /readyz: {error}", file=sys.stderr)
                return 2
            try:
                after = aggregate_sql_signals(after_snapshot)
            except ValueError as error:
                print(f"unusable /readyz signal: {error}", file=sys.stderr)
                return 2
            server = server_delta(before, after)
            summary["server"] = server
            summary["xdp_attached"] = xdp_attached
            summary["dnsperf_version"] = parsed["version"]
            summary["fixture"] = manifest.get("totals", {})
            summary["weighted_queries"] = weighted_stats
            summary["pid"] = process.pid
            summary["config"] = {
                "workers": args.workers,
                "window": args.window,
                "server_threads": args.server_threads,
                "zones": len(zones),
                "load_mode": args.load_mode,
                "bump_serial": args.bump_serial,
                "xdp": xdp_pin is not None,
                "cache_size": args.cache_size,
                "max_inflight": args.max_inflight,
                "weighted_names_percent": args.weighted_names_percent,
                "record_weights": (
                    list(record_weights)
                    if args.weighted_names_percent > 0 else []
                ),
            }

            verdict, ok = compute_verdict(
                summary["answered"],
                unexpected,
                server,
                summary["lost"],
                client_errors,
                args.xdp,
                xdp_attached,
                args.load_mode,
                args.bump_serial,
                zone_issues,
            )
            expected, observed = miss_rate(queries, parsed["rcodes"], parsed["completed"])
            verdict["miss_rate"] = {
                "expected": round(expected, 4),
                "observed": round(observed, 4),
                "tolerance": DNS_PERF_MISS_TOLERANCE,
            }
            verdict["rcode_total"] = {
                "parsed": sum(parsed["rcodes"].values()),
                "completed": parsed["completed"],
            }
            if not miss_rate_ok(expected, observed):
                verdict["failed_checks"].append("nxdomain share")
            if not rcode_totals_match(parsed["rcodes"], parsed["completed"]):
                verdict["failed_checks"].append("rcode total")
            ok = not verdict["failed_checks"]
            summary["verdict"] = verdict
            summary["ok"] = ok

            report = Path(args.report).resolve()
            report.parent.mkdir(parents=True, exist_ok=True)
            report.write_text(json.dumps(summary, indent=2) + "\n")
            print(json.dumps(summary, indent=2))
            print(f"report: {report}")
            for check in verdict["failed_checks"]:
                print(f"FAILED: {check}", file=sys.stderr)
            return 0 if ok else 2
        finally:
            if not args.keep_running:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            # A kept server still reads its pinned map, so leave the pin with it.
            if xdp_pin is not None and not args.keep_running:
                shutil.rmtree(xdp_pin.parent, ignore_errors=True)
            keep = keep_run_artifacts(args.keep_workdir, args.keep_running, summary)
            if keep:
                print(f"server log: {log_path}")
            else:
                shutil.rmtree(workdir, ignore_errors=True)
                print("workdir removed; rerun with --keep-workdir to keep the log")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
