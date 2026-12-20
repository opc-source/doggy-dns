#!/usr/bin/env python3
"""Unit tests for the pure helpers in perf_ab.py."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import perf_ab  # noqa: E402


class ParseDnsperfTests(unittest.TestCase):
    def write(self, text: str) -> Path:
        handle = tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False)
        self.addCleanup(lambda: Path(handle.name).unlink(missing_ok=True))
        with handle:
            handle.write(text)
        return Path(handle.name)

    def test_parses_the_summary_lines(self):
        path = self.write(
            "Queries sent:           1000\n"
            "Queries completed:      990\n"
            "Queries lost:           10\n"
            "Queries per second:     1234.5\n"
            "Average Latency (s):    0.001234 (min 0.0001, max 0.0500)\n"
        )
        parsed = perf_ab.parse_dnsperf(path)
        self.assertEqual(parsed["qps"], 1234.5)
        self.assertEqual(parsed["sent"], 1000)
        self.assertEqual(parsed["completed"], 990)
        self.assertEqual(parsed["lost"], 10)
        self.assertAlmostEqual(parsed["latency_avg"], 0.001234)
        self.assertAlmostEqual(parsed["latency_min"], 0.0001)
        self.assertAlmostEqual(parsed["latency_max"], 0.05)

    def test_missing_summary_returns_none(self):
        self.assertIsNone(perf_ab.parse_dnsperf(self.write("no summary here\n")))

    def test_missing_optional_lines_default_to_zero(self):
        parsed = perf_ab.parse_dnsperf(self.write("Queries per second: 42\n"))
        self.assertEqual(parsed["qps"], 42.0)
        self.assertEqual(parsed["sent"], 0)
        self.assertEqual(parsed["latency_avg"], 0.0)


class MedianTests(unittest.TestCase):
    def test_medians_skip_failed_rows_and_missing_keys(self):
        rows = [
            {"ok": True, "qps": 10.0},
            {"ok": False, "qps": 999.0},
            {"ok": True, "qps": 30.0},
            {"ok": True, "qps": 20.0},
            {"ok": True, "qps": None},
        ]
        self.assertEqual(perf_ab.median_of(rows, "qps"), 20.0)
        self.assertIsNone(perf_ab.median_of(rows, "absent"))
        self.assertIsNone(perf_ab.median_of([], "qps"))


class FormatTests(unittest.TestCase):
    def test_fmt_formats_values_and_marks_missing(self):
        self.assertEqual(perf_ab.fmt(None), "N/A")
        self.assertEqual(perf_ab.fmt(1234.567, 2, " ms"), "1,234.57 ms")
        self.assertEqual(perf_ab.fmt(0), "0")


if __name__ == "__main__":
    unittest.main()
