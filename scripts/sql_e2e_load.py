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

Overlay zones are not sampled: dnsperf reports aggregate RCODE counts, so a
`REFUSED` cannot be attributed to the name that produced it. The overlay
semantics are covered by the crate tests instead.

Exit status: 0 when dnsperf completed queries, every response code is
NOERROR/NXDOMAIN with the expected NXDOMAIN share, no queries were lost, and
the server reported no source failures or in-flight rejections; 2 otherwise;
1 on setup errors.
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
    rcodes = {
        name: int(count)
        for name, count in re.findall(r"([A-Z]+) (\d+) \(\d+\.\d+%\)", text)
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


def compute_verdict(answered, unexpected, server, lost, client_errors,
                    xdp_requested, xdp_attached):
    """The run's pass/fail report, separated from `main` so it is unit-tested."""
    verdict = {
        "unexpected_rcodes": {
            RCODE_NAMES.get(code, str(code)): count
            for code, count in sorted(unexpected.items())
        },
        "server_failures": server.get("failures", 0),
        "rejected_inflight": server.get("rejectedInflight", 0),
        "lost": lost,
        "client_errors": list(client_errors),
    }
    ok = (
        answered > 0
        and not unexpected
        and verdict["server_failures"] == 0
        and verdict["rejected_inflight"] == 0
        and verdict["lost"] == 0
        and not verdict["client_errors"]
        and (not xdp_requested or xdp_attached)
    )
    return verdict, ok


def aggregate_sql_signals(snapshot):
    """Sum every `sql[...]` zone's counters from a `/readyz` snapshot."""
    totals = {"zones": 0, "hits": 0, "misses": 0, "staleHits": 0, "failures": 0,
              "rejectedStale": 0, "rejectedInflight": 0}
    for name, signal in snapshot.get("signals", {}).items():
        if not name.startswith("sql[") or not isinstance(signal, dict):
            continue
        for zone in signal.get("zones", []):
            totals["zones"] += 1
            for field in ("hits", "misses", "staleHits", "failures",
                          "rejectedStale", "rejectedInflight"):
                totals[field] += int(zone.get(field, 0))
    return totals


def delta(before, after):
    return {key: after.get(key, 0) - before.get(key, 0) for key in after}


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
negative_ttl = 30
"""
    if observability_endpoint is None:
        observability_section = "[observability]\nenabled = false\n"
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


def wait_health(control_port, process, timeout=15.0):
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
    parser.add_argument("--report", default="target/sql-e2e-report.json")
    parser.add_argument("--keep-running", action="store_true", help="do not stop the server")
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
    if shutil.which(args.dnsperf) is None:
        raise SystemExit(f"{args.dnsperf} is not on PATH")

    manifest = json.loads(manifest_path.read_text())
    zones = [zone["origin"] for zone in manifest["zones"]]
    if not zones:
        raise SystemExit("the manifest lists no zones")

    dns_port = free_port()
    control_port = free_port({dns_port})
    xdp_pin = None
    if args.xdp:
        if not hasattr(os, "geteuid") or os.geteuid() != 0:
            raise SystemExit("--xdp attaches the fast path to an interface and needs root")
        xdp_pin = Path(f"/sys/fs/bpf/doggy-sql-e2e-{os.getpid()}/dns_cache")
        shutil.rmtree(xdp_pin.parent, ignore_errors=True)
    config_text = render_config(
        dns_port, control_port, fixture, zones, args.server_threads,
        args.cache_size, args.max_inflight, args.max_cache_bytes, xdp_pin,
        args.observability_endpoint, args.observability_interval,
    )

    workdir = Path(tempfile.mkdtemp(prefix="doggy-sql-e2e-"))
    config_path = workdir / "config.toml"
    config_path.write_text(config_text)
    log_path = workdir / "server.log"

    queries = sample_queries(fixture, manifest, args.limit, args.seed)
    queries_path = workdir / "queries.txt"
    queries_path.write_text("\n".join(dnsperf_query_lines(queries)) + "\n")
    print(f"fixture: {fixture} ({manifest.get('totals', {})})")
    print(f"queries: {len(queries)} sampled; {len(zones)} zones; dnsperf "
          f"-c {args.workers} -T {args.workers} -q {args.window}, {args.duration}s")

    env = dict(os.environ)
    env.setdefault("RUST_LOG", "warn")
    with log_path.open("w") as log:
        process = subprocess.Popen(
            [str(binary), str(config_path)],
            stdout=log, stderr=subprocess.STDOUT, env=env,
        )
        try:
            wait_health(control_port, process)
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
            before = aggregate_sql_signals(before_snapshot)
            xdp_attached = bool(
                before_snapshot.get("signals", {}).get("xdp", {}).get("attached")
            )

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
                after = aggregate_sql_signals(read_readyz(control_port))
            except OSError as error:
                print(f"the server stopped answering /readyz: {error}", file=sys.stderr)
                return 2
            server = delta(before, after)
            server["zones"] = after.get("zones", 0)
            summary["server"] = server
            summary["xdp_attached"] = xdp_attached
            summary["dnsperf_version"] = parsed["version"]
            summary["fixture"] = manifest.get("totals", {})
            summary["config"] = {
                "workers": args.workers,
                "window": args.window,
                "server_threads": args.server_threads,
                "zones": len(zones),
                "xdp": xdp_pin is not None,
                "cache_size": args.cache_size,
                "max_inflight": args.max_inflight,
            }

            verdict, ok = compute_verdict(
                summary["answered"],
                unexpected,
                server,
                summary["lost"],
                client_errors,
                args.xdp,
                xdp_attached,
            )
            expected, observed = miss_rate(queries, parsed["rcodes"], parsed["completed"])
            verdict["miss_rate"] = {
                "expected": round(expected, 4),
                "observed": round(observed, 4),
                "tolerance": DNS_PERF_MISS_TOLERANCE,
            }
            if abs(expected - observed) > DNS_PERF_MISS_TOLERANCE:
                ok = False
            summary["verdict"] = verdict
            summary["ok"] = ok

            report = Path(args.report).resolve()
            report.parent.mkdir(parents=True, exist_ok=True)
            report.write_text(json.dumps(summary, indent=2) + "\n")
            print(json.dumps(summary, indent=2))
            print(f"report: {report}")
            return 0 if ok else 2
        finally:
            if not args.keep_running:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            if xdp_pin is not None:
                shutil.rmtree(xdp_pin.parent, ignore_errors=True)
            print(f"server log: {log_path}")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))