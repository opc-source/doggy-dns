"""Run a CI dnsperf arm against the repository's fixed loopback upstream."""

import argparse
import os
import re
import socket
import subprocess
import tempfile
import time
from pathlib import Path

from perf_ab import (
    BenchError, check_xdp_hits, dns_probe, dump_upstream_count, require, run_dnsperf, start_process, stop_process,
    tail, wait_ready, xdp_attachment, xdp_stats_snapshot,
)
from sql_e2e_load import parse_dnsperf

UPSTREAM_PORT = 15354


def validate(result, path, *, questions=None, duration=None):
    text = path.read_text()
    stats = parse_dnsperf(text)
    require(result.returncode == 0 and stats and stats["qps"] > 0,
            f"{path}: dnsperf failed or produced no throughput\n{tail(path)}")
    completed = stats["completed"]
    require(completed > 0 and stats["sent"] == completed and stats["lost"] == 0
            and re.search(r"Queries lost:\s+0\b", text)
            and stats["rcodes"] == {"NOERROR": completed},
            f"{path}: incomplete or unexpected responses\n{tail(path)}")
    if questions is not None:
        require(completed == questions, f"warmup covered {completed}/{questions} queries")
    if duration is not None:
        require(stats["run_time"] >= duration * 0.99, f"{path}: measurement ended early")

    return completed


def wait_server(port, xdp, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                if (not xdp or xdp_attachment("lo")[0]) and dns_probe(port, "ci-ready.test"):
                    return
        except OSError:
            pass
        time.sleep(0.2)
    raise BenchError(f"DNS listener on {port} did not become ready (XDP required: {xdp})")


def snapshot(tmp, phase):
    stats = xdp_stats_snapshot(tmp / f"{phase}.json", sudo=os.geteuid() != 0)
    require(stats is not None, f"cannot read XDP_STATS {phase} measurement")
    return stats


def run(args, tmp):
    queries = args.queries
    questions = len(queries.read_text().splitlines())
    binary = tmp / "perf-upstream"
    subprocess.run(["cc", "-O2", "-o", binary, "scripts/perf_upstream.c"], check=True)
    log, counter = tmp / "upstream.log", tmp / "count"
    proc, fd = start_process(
        [str(binary), "--port", str(UPSTREAM_PORT), "--count-file", str(counter)], log
    )
    try:
        wait_ready(proc, UPSTREAM_PORT, log)
        wait_server(args.port, args.xdp)
        start = dump_upstream_count(proc, counter)
        warm = tmp / "warm.txt"
        validate(run_dnsperf("dnsperf", args.port, queries, 1, 1, 10, warm),
                 warm, questions=questions)
        before = dump_upstream_count(proc, counter)
        require(before - start >= questions, "warmup did not reach the local upstream")
        if args.xdp:
            counters = snapshot(tmp, "before")
        result = run_dnsperf("dnsperf", args.port, queries, args.threads,
                             args.count, args.duration, args.output)
        completed = validate(result, args.output, duration=args.duration)
        if args.xdp:
            hits, misses = check_xdp_hits(counters, snapshot(tmp, "after"), completed)
            print(f"XDP hits {hits}/{completed}, misses {misses}")
        after = dump_upstream_count(proc, counter)
        require(after == before, f"upstream received {after - before} queries during measurement")
        print(f"Warmup covered {questions} queries. No upstream traffic during measurement.")
    finally:
        stop_process(proc, fd, "CI upstream")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--queries", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--port", type=int, default=5353)
    parser.add_argument("--threads", type=int, default=4)
    parser.add_argument("--count", type=int, default=100000)
    parser.add_argument("--duration", type=int, default=30)
    parser.add_argument("--xdp", action="store_true")
    try:
        with tempfile.TemporaryDirectory() as directory:
            run(parser.parse_args(), Path(directory))
    except BenchError as error:
        raise SystemExit(str(error)) from error
