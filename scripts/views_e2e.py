#!/usr/bin/env python3
"""End-to-end test for BIND-style views on a `kind = "sql"` zone.

Starts the real binary on a temporary SQLite zone whose rows carry a `view`
column, declares three views plus `default` in the config, and sends the same
questions from different loopback source addresses. Each source must get its
own view's answer, and the merge rules must hold: a name only one view holds is
NXDOMAIN for every other view, a `default` name answers everywhere, and a view
CNAME is followed inside that view.

    cargo build --release
    python3 scripts/views_e2e.py                 # lazy + snapshot rounds
    python3 scripts/views_e2e.py --load-mode snapshot --report target/views-e2e.json
    sudo python3 scripts/views_e2e.py --xdp      # Linux, --features xdp

Every case is sent twice. `--xdp` adds two checks: `/readyz` must report the
program attached, and the second pass must leave the SQL plugin's counters
untouched — a kernel-served hit never reaches userspace, so a counter that
moved means the fast path did not answer the query. A name the cache cannot
hold is queried afterwards; its counter must move, so a frozen `/readyz`
snapshot cannot fake the comparison.
"""

import argparse
import json
import os
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

TYPE_A = 1
TYPE_CNAME = 5
TYPE_AAAA = 28
TYPE_NAMES = {TYPE_A: "A", TYPE_AAAA: "AAAA", TYPE_CNAME: "CNAME"}

RCODE_NAMES = {
    0: "NOERROR",
    1: "FORMERR",
    2: "SERVFAIL",
    3: "NXDOMAIN",
    4: "NOTIMP",
    5: "REFUSED",
}

ZONE = "example.com."
SERIAL = 7

# name -> match_clients. The owner of each source address selects the view;
# the SQL rows below use these exact names.
VIEWS = {
    "metro": ["127.0.1.0/24"],
    "city": ["127.0.1.2/32"],
    "loop": ["::1/128"],
}

SCHEMA_PATH = (
    Path(__file__).resolve().parent.parent
    / "crates"
    / "doggy-dns-sql"
    / "schema.sql"
)


def wire_name(name):
    """An uncompressed wire-format name; `example.com` and `example.com.` agree."""
    labels = name.rstrip(".").split(".")
    out = b""
    for label in labels:
        data = label.encode("ascii")
        out += bytes([len(data)]) + data
    return out + b"\x00"


def rdata_a(address):
    return socket.inet_pton(socket.AF_INET, address)


def rdata_aaaa(address):
    return socket.inet_pton(socket.AF_INET6, address)


def zone_rows():
    """`(view, owner, [(record_type, ttl, rdata)])` for the one test zone.

    `www` differs in every view so a cross-view hit is observable; `metro-only`
    exists in one view only to pin the union rule; `only-default` has no view
    row to pin the fallback; `alias` is a CNAME only the city view holds.
    """
    return [
        ("default", "www.example.com.", [
            (TYPE_A, 300, rdata_a("192.0.2.1")),
            (TYPE_AAAA, 300, rdata_aaaa("2001:db8::1")),
        ]),
        ("default", "only-default.example.com.", [
            (TYPE_A, 300, rdata_a("192.0.2.4")),
        ]),
        ("city", "www.example.com.", [
            (TYPE_A, 300, rdata_a("192.0.2.2")),
        ]),
        ("city", "alias.example.com.", [
            (TYPE_CNAME, 300, wire_name("www.example.com")),
        ]),
        ("metro", "www.example.com.", [
            (TYPE_A, 300, rdata_a("192.0.2.5")),
        ]),
        ("metro", "metro-only.example.com.", [
            (TYPE_A, 300, rdata_a("192.0.2.3")),
        ]),
        ("loop", "www.example.com.", [
            (TYPE_AAAA, 300, rdata_aaaa("2001:db8::2")),
        ]),
    ]


def create_fixture(path, load_mode="lazy"):
    conn = sqlite3.connect(path)
    try:
        conn.executescript(SCHEMA_PATH.read_text())
        conn.execute(
            "INSERT INTO zones (id, name, authoritative, load_mode, soa_mname, "
            "soa_rname, soa_serial, soa_refresh, soa_retry, soa_expire, "
            "soa_minimum, soa_ttl) VALUES (1, ?, 1, ?, ?, ?, ?, 3600, 600, "
            "86400, 300, 300)",
            (ZONE, load_mode, "ns1." + ZONE, "hostmaster." + ZONE, SERIAL),
        )
        rrset_id = 0
        for view, owner, rrsets in zone_rows():
            conn.execute(
                "INSERT INTO names (zone_id, view, name, is_cut) VALUES (1, ?, ?, 0)",
                (view, owner),
            )
            for record_type, ttl, rdata in rrsets:
                rrset_id += 1
                conn.execute(
                    "INSERT INTO rrsets (id, zone_id, view, name, record_type, ttl) "
                    "VALUES (?, 1, ?, ?, ?, ?)",
                    (rrset_id, view, owner, record_type, ttl),
                )
                conn.execute(
                    "INSERT INTO records (rrset_id, ordinal, rdata) VALUES (?, 0, ?)",
                    (rrset_id, sqlite3.Binary(rdata)),
                )
        conn.commit()
    finally:
        conn.close()


def set_load_mode(path, load_mode):
    conn = sqlite3.connect(path)
    try:
        conn.execute("UPDATE zones SET load_mode = ?", (load_mode,))
        conn.commit()
    finally:
        conn.close()


def build_query(dns_id, name, qtype):
    header = struct.pack("!HHHHHH", dns_id, 0x0100, 1, 0, 0, 0)
    return header + wire_name(name) + struct.pack("!HH", qtype, 1)


def read_name(message, offset):
    """Decode a possibly compressed name; return `(text, next_offset)`."""
    labels = []
    end = None
    hops = 0
    while True:
        if offset >= len(message):
            raise ValueError("truncated name")
        length = message[offset]
        if length & 0xC0 == 0xC0:
            if offset + 1 >= len(message):
                raise ValueError("truncated name pointer")
            if end is None:
                end = offset + 2
            hops += 1
            if hops > 64:
                raise ValueError("name compression loop")
            offset = ((length & 0x3F) << 8) | message[offset + 1]
            continue
        if length == 0:
            offset += 1
            break
        stop = offset + 1 + length
        if stop > len(message):
            raise ValueError("truncated name label")
        labels.append(message[offset + 1:stop].decode("ascii", "replace"))
        offset = stop
    text = ".".join(labels) + "." if labels else "."
    return text, (end if end is not None else offset)


def parse_response(message):
    if len(message) < 12:
        raise ValueError("short DNS response")
    dns_id, flags, qdcount, ancount, _, _ = struct.unpack("!HHHHHH", message[:12])
    offset = 12
    questions = []
    for _ in range(qdcount):
        name, offset = read_name(message, offset)
        if offset + 4 > len(message):
            raise ValueError("truncated question")
        qtype, qclass = struct.unpack("!HH", message[offset:offset + 4])
        offset += 4
        questions.append({"name": name, "type": qtype, "class": qclass})
    answers = []
    for _ in range(ancount):
        name, offset = read_name(message, offset)
        if offset + 10 > len(message):
            raise ValueError("truncated answer header")
        rtype, _, _, rdlen = struct.unpack("!HHIH", message[offset:offset + 10])
        offset += 10
        rdata_offset = offset
        offset += rdlen
        if offset > len(message):
            raise ValueError("truncated rdata")
        value = None
        if rtype == TYPE_A and rdlen == 4:
            value = socket.inet_ntop(socket.AF_INET, message[rdata_offset:offset])
        elif rtype == TYPE_AAAA and rdlen == 16:
            value = socket.inet_ntop(socket.AF_INET6, message[rdata_offset:offset])
        elif rtype == TYPE_CNAME:
            value, _ = read_name(message, rdata_offset)
        answers.append({"name": name, "type": rtype, "value": value})
    return {
        "id": dns_id,
        "rcode": RCODE_NAMES.get(flags & 0x000F, str(flags & 0x000F)),
        "aa": bool(flags & 0x0400),
        "ra": bool(flags & 0x0080),
        "questions": questions,
        "answers": answers,
    }


def ask(source, destination, port, name, qtype, timeout=2.0, attempts=3):
    """Send one query bound to `source` and return the parsed reply."""
    family = socket.AF_INET6 if ":" in source else socket.AF_INET
    payload = build_query(0x5A5A, name, qtype)
    last = None
    for _ in range(attempts):
        with socket.socket(family, socket.SOCK_DGRAM) as sock:
            sock.settimeout(timeout)
            sock.bind((source, 0, 0, 0) if family == socket.AF_INET6 else (source, 0))
            target = (destination, port, 0, 0) if family == socket.AF_INET6 else (destination, port)
            sock.sendto(payload, target)
            try:
                data, peer = sock.recvfrom(4096)
            except socket.timeout as error:
                last = error
                continue
        if peer[0] != destination:
            last = ValueError(f"reply from unexpected address {peer[0]}")
            continue
        response = parse_response(data)
        if response["id"] != 0x5A5A:
            last = ValueError(f"unexpected DNS id {response['id']:#06x}")
            continue
        return response
    raise RuntimeError(f"{name}/{TYPE_NAMES.get(qtype, qtype)} from {source}: {last}")


def case(name, qtype, source, destination, rcode, values, cname=None):
    return {
        "name": name,
        "qtype": qtype,
        "source": source,
        "destination": destination,
        "rcode": rcode,
        "values": values,
        "cname": cname,
        "label": f"{name} {TYPE_NAMES.get(qtype, qtype)} from {source}",
    }


def cases():
    """One row per observable view rule, with the source that selects it."""
    v4 = "127.0.0.1"
    city = "127.0.1.2"
    metro = "127.0.1.3"
    v6 = "::1"
    return [
        case("www.example.com.", TYPE_A, v4, v4, "NOERROR", ["192.0.2.1"]),
        case("www.example.com.", TYPE_A, city, v4, "NOERROR", ["192.0.2.2"]),
        case("www.example.com.", TYPE_A, metro, v4, "NOERROR", ["192.0.2.5"]),
        case("www.example.com.", TYPE_A, v6, v6, "NOERROR", ["192.0.2.1"]),
        case("www.example.com.", TYPE_AAAA, v6, v6, "NOERROR", ["2001:db8::2"]),
        case("www.example.com.", TYPE_AAAA, v4, v4, "NOERROR", ["2001:db8::1"]),
        case("metro-only.example.com.", TYPE_A, metro, v4, "NOERROR", ["192.0.2.3"]),
        case("metro-only.example.com.", TYPE_A, v4, v4, "NXDOMAIN", []),
        case("metro-only.example.com.", TYPE_A, city, v4, "NXDOMAIN", []),
        case("only-default.example.com.", TYPE_A, city, v4, "NOERROR", ["192.0.2.4"]),
        case("alias.example.com.", TYPE_A, city, v4, "NOERROR", ["192.0.2.2"],
             cname="www.example.com."),
        case("alias.example.com.", TYPE_A, v4, v4, "NXDOMAIN", []),
    ]


def check_response(expected, response):
    """Every way a reply can betray the wrong view or a broken pipeline."""
    problems = []
    if response["rcode"] != expected["rcode"]:
        problems.append(f"rcode {response['rcode']} != {expected['rcode']}")
    if not response["aa"]:
        problems.append("AA is not set")
    if response["ra"]:
        problems.append("RA is set on an authoritative answer")
    want_question = [(expected["name"].lower(), expected["qtype"])]
    got_question = [(q["name"].lower(), q["type"]) for q in response["questions"]]
    if got_question != want_question:
        problems.append(f"question {got_question} != {want_question}")
    values = sorted(
        answer["value"]
        for answer in response["answers"]
        if answer["type"] == expected["qtype"] and answer["value"] is not None
    )
    if values != sorted(expected["values"]):
        problems.append(f"{TYPE_NAMES.get(expected['qtype'], expected['qtype'])} {values} "
                        f"!= {sorted(expected['values'])}")
    if expected["cname"] is not None:
        targets = [
            answer["value"]
            for answer in response["answers"]
            if answer["type"] == TYPE_CNAME
        ]
        if expected["cname"] not in targets:
            problems.append(f"CNAME {targets} does not include {expected['cname']}")
    return problems


def answer_signature(response):
    """TTL-free identity of a reply, for the cached second pass."""
    return (
        response["rcode"],
        tuple(sorted(
            (answer["name"], answer["type"], answer["value"])
            for answer in response["answers"]
        )),
    )


def render_config(dns_port, control_port, fixture, pin_path):
    xdp_section = ""
    if pin_path is not None:
        xdp_section = f"""
[xdp]
enabled = true
interface = "lo"
pin_path = {json.dumps(str(pin_path))}
cache_size = 1024
positive_ttl = 300
negative_ttl = 30
"""
    views_section = "".join(
        f"\n[[views]]\nname = {json.dumps(name)}\n"
        f"match_clients = {json.dumps(clients)}\n"
        for name, clients in VIEWS.items()
    )
    # `interval_secs` also paces the `/readyz` collector the binary starts
    # whether or not observability is on: at the default 15 s a short run reads
    # a stale snapshot.
    # The wildcard binds both families on Linux (a v4 client appears as its
    # v4-mapped source, which the view catalog normalizes back), so one server
    # answers the v4 views and the `::1` view.
    return f"""[server]
listen_addr = "::"
port = {dns_port}
worker_threads = 2

[response]
rotate_answers = false

[middleware]
logging = false

[observability]
enabled = false

[observability.metrics]
interval_secs = 1
{xdp_section}
[control]
enabled = true
listen_addr = "127.0.0.1"
port = {control_port}
endpoints = ["readyz", "healthz"]
{views_section}
[[plugins]]
name = "catalog"
kind = "sql"
enabled = true
database_url = {json.dumps("sqlite://" + str(fixture))}
zones = [{json.dumps(ZONE)}]
cache_size = 1024
max_inflight_lookups = 64
max_cache_bytes = {16 * 1024 * 1024}
"""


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


def wait_health(control_port, process, timeout):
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


def sql_signals(snapshot):
    for name, signal in snapshot.get("signals", {}).items():
        if name.startswith("sql[") and isinstance(signal, dict):
            yield signal


def sql_counters(snapshot):
    """Cumulative userspace lookups per mode, plus zones keyed by origin."""
    totals = {"lazyHits": 0, "lazyMisses": 0, "snapshotLookups": 0}
    zones = {}
    for signal in sql_signals(snapshot):
        for zone in signal.get("zones", []):
            zones[zone.get("origin")] = zone
            if isinstance(zone.get("lazy"), dict):
                totals["lazyHits"] += int(zone["lazy"].get("hits", 0))
                totals["lazyMisses"] += int(zone["lazy"].get("misses", 0))
            if isinstance(zone.get("snapshot"), dict):
                totals["snapshotLookups"] += int(zone["snapshot"].get("lookups", 0))
    return totals, zones


def userspace_lookups(counters):
    return counters["lazyHits"] + counters["lazyMisses"] + counters["snapshotLookups"]


def settled_counters(control_port, require_move=False, timeout=6.0):
    """The counters after two equal `/readyz` reads one interval apart.

    `/readyz` reports the last collected tick, so a read right after a pass can
    miss it. Reads more than one interval apart with equal values mean every
    tick in between was collected; `require_move` keeps the first pass from
    settling at the zeros it started with.
    """
    deadline = time.monotonic() + timeout
    previous = None
    while time.monotonic() < deadline:
        current, _ = sql_counters(read_readyz(control_port))
        if previous == current and (not require_move or userspace_lookups(current) > 0):
            return current
        previous = current
        time.sleep(1.1)
    raise SystemExit(f"/readyz counters did not settle within {timeout}s")


def wait_zone_loaded(control_port, process, load_mode, timeout):
    """The first `/readyz` reporting the zone loaded in the expected mode."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise SystemExit(f"server exited during startup with {process.returncode}")
        try:
            snapshot = read_readyz(control_port)
        except OSError:
            time.sleep(0.1)
            continue
        _, zones = sql_counters(snapshot)
        zone = zones.get(ZONE)
        if zone is not None and zone.get("mode") == load_mode \
                and zone.get("serial") == SERIAL:
            return snapshot
        time.sleep(0.1)
    raise SystemExit(f"zone {ZONE} did not load in {load_mode} mode in {timeout}s")


def run_pass(cases_to_run, dns_port):
    """Send every case once; return per-case replies and failure lines."""
    replies = {}
    failures = []
    for expected in cases_to_run:
        try:
            reply = ask(
                expected["source"], expected["destination"], dns_port,
                expected["name"], expected["qtype"],
            )
        except (OSError, RuntimeError, ValueError) as error:
            failures.append(f"{expected['label']}: {error}")
            continue
        replies[expected["label"]] = reply
        for problem in check_response(expected, reply):
            failures.append(f"{expected['label']}: {problem}")
    return replies, failures


def run_round(args, load_mode, fixture, workdir):
    dns_port = free_port()
    control_port = free_port({dns_port})
    pin = None
    if args.xdp:
        pin = Path(f"/sys/fs/bpf/doggy-views-e2e-{os.getpid()}-{load_mode}/dns_cache")
        shutil.rmtree(pin.parent, ignore_errors=True)
    set_load_mode(fixture, load_mode)
    config_path = workdir / f"config-{load_mode}.toml"
    config_path.write_text(render_config(dns_port, control_port, fixture, pin))
    log_path = workdir / f"server-{load_mode}.log"
    round_cases = cases()
    failures = []
    result = {
        "mode": load_mode,
        "xdp_attached": False,
        "kernel_only_second_pass": None,
        "liveness_probe": None,
        "cases": len(round_cases),
        "config": str(config_path),
        "log": str(log_path),
    }
    env = dict(os.environ)
    env.setdefault("RUST_LOG", "warn")
    with log_path.open("w") as log:
        process = subprocess.Popen(
            [str(args.binary), str(config_path)],
            stdout=log, stderr=subprocess.STDOUT, env=env,
        )
        try:
            wait_health(control_port, process, args.startup_timeout)
            snapshot = wait_zone_loaded(
                control_port, process, load_mode, args.startup_timeout,
            )
            result["xdp_attached"] = bool(
                snapshot.get("signals", {}).get("xdp", {}).get("attached")
            )
            if args.xdp and not result["xdp_attached"]:
                failures.append("xdp requested but /readyz reports it detached")

            first, first_failures = run_pass(round_cases, dns_port)
            failures.extend(first_failures)

            if args.xdp:
                # Every first-pass key is cold, so at least one userspace
                # lookup must have been reported before the baseline is taken.
                before = settled_counters(control_port, require_move=True)

            second, second_failures = run_pass(round_cases, dns_port)
            failures.extend(second_failures)
            for label, reply in second.items():
                if label not in first:
                    continue
                if answer_signature(reply) != answer_signature(first[label]):
                    failures.append(f"{label}: the cached reply differs from the first")

            if args.xdp:
                after = settled_counters(control_port)
                result["counters"] = {"before": before, "after": after}
                moved = userspace_lookups(after) - userspace_lookups(before)
                result["kernel_only_second_pass"] = moved == 0
                if moved != 0:
                    failures.append(
                        f"the second pass reached userspace {moved} times; "
                        "the kernel cache did not answer it"
                    )
                # A stalled `/readyz` collector would make `after == before`
                # trivially. A name no entry covers must miss the cache and
                # reach userspace, so a counter that does not advance here
                # leaves the proof above inconclusive.
                probe = f"liveness-probe.{ZONE}"
                try:
                    ask("127.0.0.1", "127.0.0.1", dns_port, probe, TYPE_A)
                except (OSError, RuntimeError, ValueError) as error:
                    failures.append(f"liveness probe: {error}")
                else:
                    probed = settled_counters(control_port)
                    result["liveness_probe"] = (
                        userspace_lookups(probed) - userspace_lookups(after)
                    )
                    if result["liveness_probe"] <= 0:
                        failures.append(
                            "the /readyz counters did not advance for a name the "
                            "kernel cache cannot hold; the proof is inconclusive"
                        )
        finally:
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            if pin is not None:
                shutil.rmtree(pin.parent, ignore_errors=True)
    result["failures"] = failures
    result["ok"] = not failures
    return result
def preflight_sources(round_cases):
    """Fail early when a view's source address cannot be bound.

    Linux routes all of 127.0.0.0/8 to `lo`, but other systems carry only
    127.0.0.1 until an alias is added; a bind error here would otherwise show
    up as a per-case timeout.
    """
    for source in sorted({item["source"] for item in round_cases}):
        family = socket.AF_INET6 if ":" in source else socket.AF_INET
        try:
            with socket.socket(family, socket.SOCK_DGRAM) as sock:
                sock.bind((source, 0, 0, 0) if family == socket.AF_INET6 else (source, 0))
        except OSError as error:
            raise SystemExit(
                f"cannot bind source {source}: {error}\n"
                "the views test needs the view's source address to be local; "
                "on Linux 127.0.0.0/8 is, elsewhere add loopback aliases "
                "(macOS: sudo ifconfig lo0 alias 127.0.1.2 up, 127.0.1.3, "
                "and 127.0.1.0/24 for the prefix view)"
            )


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", default="target/release/doggy-dns")
    parser.add_argument("--load-mode", choices=("lazy", "snapshot", "both"),
                        default="both", help="rounds to run (default: both)")
    parser.add_argument("--report", default="target/views-e2e-report.json")
    parser.add_argument("--startup-timeout", type=float, default=60.0)
    parser.add_argument("--xdp", action="store_true",
                        help="enable the XDP fast path on lo (root, --features xdp)")
    parser.add_argument("--keep-workdir", action="store_true",
                        help="keep the fixture, configs and server logs")
    return parser.parse_args(argv)


def overall_ok(rounds, expected_rounds, aborted):
    """A run passes only when every planned round ran and passed on its own.

    An aborted round never appends its result, so `all([])` would otherwise
    report an empty or partial run as a success.
    """
    return (
        not aborted
        and len(rounds) == expected_rounds
        and all(round_["ok"] for round_ in rounds)
    )


def main(argv=None):
    args = parse_args(argv)
    args.binary = Path(args.binary).resolve()
    if not args.binary.is_file():
        raise SystemExit(f"binary not found: {args.binary} (cargo build first)")
    if args.xdp and (not hasattr(os, "geteuid") or os.geteuid() != 0):
        raise SystemExit("--xdp attaches the fast path to an interface and needs root")

    round_cases = cases()
    preflight_sources(round_cases)
    modes = ("lazy", "snapshot") if args.load_mode == "both" else (args.load_mode,)

    workdir = Path(tempfile.mkdtemp(prefix="doggy-views-e2e-"))
    fixture = workdir / "zones.db"
    create_fixture(fixture, modes[0])
    print(f"fixture: {fixture} (zone {ZONE}, serial {SERIAL}); "
          f"views {', '.join(VIEWS)}; {len(round_cases)} cases per pass")

    def raise_on_signal(signum, _frame):
        # Raise instead of dying: the default SIGTERM action skips the server
        # cleanup, which would leave it holding both ports.
        raise SystemExit(128 + signum)

    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, raise_on_signal)

    summary = {"binary": str(args.binary), "xdp_requested": args.xdp,
               "views": VIEWS, "rounds": [], "ok": False}
    aborted = False
    try:
        for load_mode in modes:
            result = run_round(args, load_mode, fixture, workdir)
            summary["rounds"].append(result)
            print(f"{load_mode}: {'ok' if result['ok'] else 'FAILED'} "
                  f"({result['cases']} cases"
                  + (", kernel-only second pass" if result["kernel_only_second_pass"]
                     else "") + ")")
    except BaseException:
        aborted = True
        raise
    finally:
        summary["ok"] = overall_ok(summary["rounds"], len(modes), aborted)
        report = Path(args.report).resolve()
        report.parent.mkdir(parents=True, exist_ok=True)
        report.write_text(json.dumps(summary, indent=2) + "\n")
        keep = args.keep_workdir or not summary["ok"]
        if keep:
            print(f"workdir: {workdir}")
        else:
            shutil.rmtree(workdir, ignore_errors=True)

    print(json.dumps(summary, indent=2))
    print(f"report: {report}")
    for round_ in summary["rounds"]:
        for failure in round_["failures"]:
            print(f"FAILED [{round_['mode']}]: {failure}", file=sys.stderr)
    return 0 if summary["ok"] else 2


if __name__ == "__main__":
    sys.exit(main())
