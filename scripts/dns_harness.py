#!/usr/bin/env python3
"""Shared helpers for the dnsperf and end-to-end harness scripts.

The end-to-end scripts (`sql_e2e_load.py`, `views_e2e.py`) and the report
scripts (`perf_ab.py`, `xdp_stress_report.py`, `ci_dnsperf.py`) all need the
same narrow pieces: a free loopback port, the control-plane readiness probe,
and parsing dnsperf's text summary. They live here so the behavior cannot drift
between scripts. Each caller keeps its own historical return shape and defaults
through the small wrappers below.
"""

import json
import re
import socket
import time
import urllib.request
from pathlib import Path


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


def wait_health(control_port, process, timeout=60.0):
    """Wait for `/healthz` to answer 200, failing fast if the server exits."""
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
    """Fetch and decode the control plane's `/readyz` JSON report."""
    url = f"http://127.0.0.1:{control_port}/readyz"
    with urllib.request.urlopen(url, timeout=2.0) as response:
        return json.loads(response.read().decode())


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


def _parse_dnsperf_common(text):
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
    return {
        "text": text,
        "qps": number(r"Queries per second:\s+([\d.]+)"),
        "sent": integer(r"Queries sent:\s+(\d+)"),
        "completed": integer(r"Queries completed:\s+(\d+)"),
        "lost": integer(r"Queries lost:\s+(\d+)"),
        "latency_avg": float(latency.group(1)) if latency else 0.0,
        "latency_min": float(latency.group(2)) if latency else 0.0,
        "latency_max": float(latency.group(3)) if latency else 0.0,
        "latency": latency,
    }


def parse_dnsperf(text):
    """Parse dnsperf's text summary into the detailed SQL/CI shape.

    Takes the captured stdout/stderr text (the SQL load test and CI dnsperf
    helper parse a string, not a path). Returns None when dnsperf printed no
    statistics block.
    """
    common = _parse_dnsperf_common(text)
    if common is None:
        return None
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
    latency = common["latency"]
    return {
        "version": version.group(1) if version else "",
        "qps": common["qps"],
        "sent": common["sent"],
        "completed": common["completed"],
        "lost": common["lost"],
        "run_time": _parse_run_time(text),
        "latency_ms": {
            "min": round(float(latency.group(2)) * 1000.0, 3) if latency else 0.0,
            "avg": round(float(latency.group(1)) * 1000.0, 3) if latency else 0.0,
            **percentiles,
            "max": round(float(latency.group(3)) * 1000.0, 3) if latency else 0.0,
        },
        "rcodes": rcodes,
    }


def _parse_run_time(text):
    match = re.search(r"Run time \(s\):\s+([\d.]+)", text)
    return float(match.group(1)) if match else 0.0


def parse_dnsperf_file(path):
    """Parse a dnsperf capture file into the flat report shape.

    Used by `perf_ab.py` and `xdp_stress_report.py`, whose reports read the
    original flat keys (`latency_avg`/`latency_min`/`latency_max` in seconds).
    """
    common = _parse_dnsperf_common(Path(path).read_text(errors="replace"))
    if common is None:
        return None
    return {
        "qps": common["qps"],
        "sent": common["sent"],
        "completed": common["completed"],
        "lost": common["lost"],
        "latency_avg": common["latency_avg"],
        "latency_min": common["latency_min"],
        "latency_max": common["latency_max"],
    }
