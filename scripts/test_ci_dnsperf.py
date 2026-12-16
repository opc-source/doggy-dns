"""Regression tests for CI measurement validity and kernel attribution."""

from argparse import Namespace
import sys
import tempfile
import unittest
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

import ci_dnsperf as ci  # noqa: E402

REPORT = """Queries sent: 1000
Queries completed: 1000 (100.00%)
Queries lost: 0 (0.00%)
Response codes: NOERROR 1000 (100.00%)
Run time (s): 30.00
Queries per second: 33.33
"""


class MeasurementTests(unittest.TestCase):
    def validate(self, report=REPORT, status=0, **kwargs):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "result.txt"
            path.write_text(report)
            return ci.validate(CompletedProcess([], status), path, **kwargs)

    def test_one_client_per_thread(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(ci.subprocess, "run") as run:
            run.return_value = CompletedProcess([], 0, "", "")
            ci.run_dnsperf("dnsperf", 5353, Path("queries"), 4, 100000, 30, Path(directory) / "out")
            command = run.call_args.args[0]
            for flag in ("-c", "-T"):
                self.assertEqual(command[command.index(flag) + 1], "4")

    def test_valid(self):
        self.assertEqual(self.validate(questions=1000, duration=30), 1000)

    def test_invalid_results(self):
        for old, new in [
            ("sent: 1000", "sent: 1001"),
            ("lost: 0", "lost: 1"),
            ("lost: 0", "lost: unknown"),
            ("Queries lost:", "Missing:"),
            ("NOERROR", "SERVFAIL"),
            ("NOERROR 1000", "NOERROR 999"),
            ("second: 33.33", "second: 0"),
            ("30.00", "29.69"),
        ]:
            with self.subTest(old=old), self.assertRaises(ci.BenchError):
                self.validate(REPORT.replace(old, new), duration=30)

    def test_failed_process_and_partial_warmup(self):
        with self.assertRaises(ci.BenchError):
            self.validate(status=1)
        with self.assertRaises(ci.BenchError):
            self.validate(questions=1001)

    def test_xdp_requires_live_hits(self):
        before = dict(hit=5000, negative_hit=100, miss=10)
        for delta in (0, 49):
            with self.assertRaises(ci.BenchError):
                ci.check_xdp_hits(before, dict(before, hit=5000 + delta), 100)
        after = dict(hit=5030, negative_hit=120, miss=60)
        self.assertEqual(ci.check_xdp_hits(before, after, 100), (50, 50))

    def test_measurement_rejects_misses_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            args = Namespace(queries=tmp / "queries", output=tmp / "output",
                             threads=4, count=100000, duration=30, port=5353, xdp=True)
            args.queries.write_text("example.test A\n" * 1000)
            stats = dict(hit=1000, negative_hit=0, miss=0)
            for hits, upstream, reason in [(0, 0, "kernel fast path"), (1000, 1, "upstream received")]:
                with (
                    self.subTest(hits=hits),
                    patch.object(ci.subprocess, "run"),
                    patch.object(ci, "start_process", return_value=(None, None)),
                    patch.object(ci, "wait_ready"),
                    patch.object(ci, "wait_server"),
                    patch.object(ci, "dump_upstream_count", side_effect=[0, 1000, 1000 + upstream]),
                    patch.object(ci, "snapshot", side_effect=[stats, dict(stats, hit=1000 + hits)]),
                    patch.object(ci, "run_dnsperf"),
                    patch("builtins.print"),
                    patch.object(ci, "validate", return_value=1000),
                    patch.object(ci, "stop_process") as stop,
                ):
                    with self.assertRaisesRegex(ci.BenchError, reason):
                        ci.run(args, tmp)
                    stop.assert_called_once()

    def test_missing_stats(self):
        with patch.object(ci, "xdp_stats_snapshot", return_value=None), self.assertRaises(ci.BenchError):
            ci.snapshot(Path("."), "before")

    def test_waits_for_tcp_attachment_and_udp(self):
        with (
            patch.object(ci.socket, "create_connection") as connect,
            patch.object(ci, "xdp_attachment", side_effect=[(False,), (True,), (True,)]),
            patch.object(ci, "dns_probe", side_effect=[False, True]) as probe,
            patch.object(ci.time, "sleep"),
        ):
            ci.wait_server(5353, True)
            self.assertEqual(connect.call_count, 3)
            self.assertEqual(probe.call_count, 2)
        with self.assertRaises(ci.BenchError):
            ci.wait_server(5353, True, timeout=0)


if __name__ == "__main__":
    unittest.main()
