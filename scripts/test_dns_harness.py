#!/usr/bin/env python3
"""Unit tests for the shared helpers in `scripts/dns_harness.py`."""

import json
import socket
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dns_harness  # noqa: E402

SAMPLE = """
DNS Performance Testing Tool
Version 2.16.0

Queries sent:         100
Queries completed:    90 (90.00%)
Queries lost:         10 (10.00%)

Response codes:       NOERROR 80 (88.89%), NXDOMAIN 10 (11.11%)
Run time (s):         2.500000
Queries per second:   36.000000
Average Latency (s):  0.002000 (min 0.000100, max 0.010000)
Latency bucket (s):   answer count
0.001000 - 0.001000:  45
0.002000 - 0.002000:  45
"""


class Response:
    def __init__(self, payload=b"", status=200):
        self._payload = payload
        self.status = status

    def read(self):
        return self._payload

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False


class ParseDnsperfTests(unittest.TestCase):
    def test_detail_shape_for_sql_and_ci(self):
        parsed = dns_harness.parse_dnsperf(SAMPLE)
        self.assertEqual(parsed["version"], "2.16.0")
        self.assertEqual(parsed["completed"], 90)
        self.assertEqual(parsed["rcodes"], {"NOERROR": 80, "NXDOMAIN": 10})
        self.assertEqual(parsed["latency_ms"]["avg"], 2.0)
        self.assertEqual(parsed["latency_ms"]["p50"], 1.0)

    def test_file_shape_for_reports_accepts_path_or_string(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "dnsperf.txt"
            path.write_text(SAMPLE)
            for target in (path, str(path)):
                parsed = dns_harness.parse_dnsperf_file(target)
                self.assertEqual(parsed["qps"], 36.0)
                self.assertEqual(parsed["sent"], 100)
                self.assertAlmostEqual(parsed["latency_max"], 0.01)

    def test_missing_statistics_return_none(self):
        self.assertIsNone(dns_harness.parse_dnsperf("dnsperf: bad option"))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "empty.txt"
            path.write_text("dnsperf: bad option")
            self.assertIsNone(dns_harness.parse_dnsperf_file(path))


class ControlPlaneHelperTests(unittest.TestCase):
    def test_free_port_is_bindable_for_tcp_and_udp(self):
        port = dns_harness.free_port()
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp:
            tcp.bind(("127.0.0.1", port))
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.bind(("127.0.0.1", port))

    def test_wait_health_returns_on_200(self):
        process = MagicMock()
        process.poll.return_value = None
        with patch.object(dns_harness.urllib.request, "urlopen", return_value=Response(status=200)) as open_:
            dns_harness.wait_health(1234, process, timeout=1.0)
        self.assertEqual(open_.call_args.args[0], "http://127.0.0.1:1234/healthz")

    def test_wait_health_fails_when_process_exits_or_times_out(self):
        process = MagicMock()
        process.poll.return_value = 7
        process.returncode = 7
        with self.assertRaisesRegex(SystemExit, "exited during startup with 7"):
            dns_harness.wait_health(1234, process, timeout=1.0)
        process.poll.return_value = None
        with self.assertRaisesRegex(SystemExit, "did not become healthy"):
            dns_harness.wait_health(1234, process, timeout=0)

    def test_read_readyz_decodes_json(self):
        payload = json.dumps({"signals": {"xdp": {"attached": True}}}).encode()
        with patch.object(dns_harness.urllib.request, "urlopen", return_value=Response(payload)):
            snapshot = dns_harness.read_readyz(1234)
        self.assertTrue(snapshot["signals"]["xdp"]["attached"])


if __name__ == "__main__":
    unittest.main()
