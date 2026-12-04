#!/usr/bin/env python3
"""Unit tests for `scripts/sql_e2e_load.py` (no server, no fixture needed).

Covers the pure pieces the load test's verdict depends on: dnsperf output
parsing, the `/readyz` aggregation, config rendering, and name sampling from a
synthetic database.
"""

import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sql_e2e_load as load  # noqa: E402


class ReadyZTest(unittest.TestCase):
    def test_aggregates_sql_zones_only(self):
        snapshot = {
            "signals": {
                "sql[0][a., b.]": {
                    "zones": [
                        {"hits": 3, "misses": 1, "staleHits": 0, "failures": 0,
                         "rejectedStale": 0, "rejectedInflight": 0},
                        {"hits": 2, "misses": 4, "staleHits": 1, "failures": 0,
                         "rejectedStale": 2, "rejectedInflight": 1},
                    ]
                },
                "nacos.example.": {"subscribedServices": 9},
                "sql.example.": 7,
                "xdp": {"attached": False},
            }
        }
        totals = load.aggregate_sql_signals(snapshot)
        self.assertEqual(totals["zones"], 2)
        self.assertEqual(totals["hits"], 5)
        self.assertEqual(totals["misses"], 5)
        self.assertEqual(totals["staleHits"], 1)
        self.assertEqual(totals["rejectedStale"], 2)
        self.assertEqual(totals["rejectedInflight"], 1)

    def test_delta(self):
        before = {"zones": 2, "hits": 1, "failures": 0}
        after = {"zones": 2, "hits": 11, "failures": 1}
        self.assertEqual(load.delta(before, after), {"zones": 0, "hits": 10, "failures": 1})


class ConfigTest(unittest.TestCase):
    def test_render_config(self):
        text = load.render_config(
            15353, 19090, Path("/tmp/zones.db"), ["example.com.", "corp.internal."],
            4, 1000, 3200, 1024,
        )
        self.assertIn('database_url = "sqlite:///tmp/zones.db"', text)
        self.assertIn('zones = ["example.com.", "corp.internal."]', text)
        self.assertIn("logging = false", text)
        self.assertIn("enabled = false", text)
        self.assertIn("port = 15353", text)
        self.assertIn("port = 19090", text)
        self.assertIn('endpoints = ["readyz", "healthz"]', text)
        self.assertIn("max_inflight_lookups = 3200", text)

    def test_render_config_xdp_section(self):
        plain = load.render_config(1, 2, Path("/tmp/z.db"), ["a."], 1, 1, 1, 1)
        self.assertNotIn("[xdp]", plain)
        with_xdp = load.render_config(
            1, 2, Path("/tmp/z.db"), ["a."], 1, 1, 1, 1,
            xdp_pin=Path("/sys/fs/bpf/doggy-sql-e2e-1/dns_cache"),
        )
        self.assertIn("[xdp]", with_xdp)
        self.assertIn("enabled = true", with_xdp)
        self.assertIn('interface = "lo"', with_xdp)
        self.assertIn(
            'pin_path = "/sys/fs/bpf/doggy-sql-e2e-1/dns_cache"', with_xdp
        )

    def test_render_config_observability_section(self):
        plain = load.render_config(1, 2, Path("/tmp/z.db"), ["a."], 1, 1, 1, 1)
        self.assertIn("[observability]\nenabled = false", plain)
        text = load.render_config(
            1, 2, Path("/tmp/z.db"), ["a."], 1, 1, 1, 1,
            observability_endpoint="http://127.0.0.1:5080/api/default",
            observability_interval=7,
        )
        self.assertIn('backend = "openobserve"', text)
        self.assertIn('endpoint = "http://127.0.0.1:5080/api/default"', text)
        self.assertIn("interval_secs = 7", text)
        self.assertIn("per_zone_sql = true", text)
        self.assertIn('username = "${OO_USER}"', text)
        self.assertIn('password = "${OO_PASS}"', text)


class SamplingTest(unittest.TestCase):
    def test_samples_existing_names_and_nxdomain_candidates(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "zones.db"
            conn = sqlite3.connect(fixture)
            conn.execute(
                "CREATE TABLE zones (id INTEGER PRIMARY KEY, authoritative INTEGER NOT NULL DEFAULT 1)"
            )
            conn.executemany("INSERT INTO zones VALUES (?, ?)", [(1, 1), (2, 0)])
            conn.execute("CREATE TABLE names (zone_id INTEGER, name TEXT, is_cut INTEGER)")
            conn.executemany(
                "INSERT INTO names VALUES (?, ?, 0)",
                [
                    (1, "a.example.com."),
                    (1, "b.example.com."),
                    (1, "*.example.com."),
                    (2, "overlay.example.com."),
                ],
            )
            conn.commit()
            conn.close()

            manifest = {
                "zones": [
                    {
                        "origin": "example.com.",
                        "authoritative": True,
                        "nxdomain_candidates": ["nx.example.com."],
                    },
                    {
                        "origin": "overlay.example.com.",
                        "authoritative": False,
                        "nxdomain_candidates": ["nx.overlay.example.com."],
                    },
                ]
            }
            queries = load.sample_queries(fixture, manifest, 400, seed=3)
            names = {name for name, _, _ in queries}
            self.assertIn("a.example.com.", names)
            self.assertIn("b.example.com.", names)
            self.assertIn("nx.example.com.", names)
            self.assertNotIn("*.example.com.", names, "wildcard owners are not queried")
            self.assertNotIn("overlay.example.com.", names, "overlay zones are not sampled")
            self.assertNotIn("nx.overlay.example.com.", names)
            self.assertTrue(all(qtype in {1, 28, 5, 15, 16, 2} for _, qtype, _ in queries))
            allowed_by_name = {name: allowed for name, _, allowed in queries}
            self.assertEqual(allowed_by_name["a.example.com."], load.OWNER_NAME_RCODES)
            self.assertEqual(allowed_by_name["nx.example.com."], load.OWNER_MISS_RCODES)

    def test_free_port_is_bindable(self):
        import socket

        port = load.free_port()
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.bind(("127.0.0.1", port))

    def test_same_seed_samples_the_same_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "zones.db"
            conn = sqlite3.connect(fixture)
            conn.execute(
                "CREATE TABLE zones (id INTEGER PRIMARY KEY, authoritative INTEGER NOT NULL DEFAULT 1)"
            )
            conn.execute("INSERT INTO zones VALUES (1, 1)")
            conn.execute("CREATE TABLE names (zone_id INTEGER, name TEXT, is_cut INTEGER)")
            conn.executemany(
                "INSERT INTO names VALUES (?, ?, 0)",
                [(1, f"n{index}.example.com.") for index in range(20)],
            )
            conn.commit()
            conn.close()

            manifest = {
                "zones": [
                    {
                        "origin": "example.com.",
                        "authoritative": True,
                        "nxdomain_candidates": [],
                    }
                ]
            }
            first = [
                name
                for name, _, _ in load.sample_queries(fixture, manifest, 5, seed=11)
            ]
            second = [
                name
                for name, _, _ in load.sample_queries(fixture, manifest, 5, seed=11)
            ]
            self.assertEqual(first, second, "a seed must replay the same sample")
            self.assertEqual(len(first), 5)


class DnsperfTest(unittest.TestCase):
    SAMPLE = """
DNS Performance Testing Tool
Version 2.16.0

Statistics:

  Queries sent:         100
  Queries completed:    90 (90.00%)
  Queries lost:         10 (10.00%)

  Response codes:       NOERROR 80 (88.89%), NXDOMAIN 10 (11.11%)
  Average packet size:  request 38, response 97
  Run time (s):         2.500000
  Queries per second:   36.000000

  Average Latency (s):  0.002000 (min 0.000100, max 0.010000)
  Latency bucket (s):   answer count
  0.001000 - 0.001000:  45
  0.002000 - 0.002000:  45
"""

    def test_parses_counts_codes_and_latency(self):
        parsed = load.parse_dnsperf(self.SAMPLE)
        self.assertIsNotNone(parsed)
        self.assertEqual(parsed["version"], "2.16.0")
        self.assertEqual(parsed["sent"], 100)
        self.assertEqual(parsed["completed"], 90)
        self.assertEqual(parsed["lost"], 10)
        self.assertEqual(parsed["qps"], 36.0)
        self.assertEqual(parsed["rcodes"], {"NOERROR": 80, "NXDOMAIN": 10})
        self.assertEqual(parsed["latency_ms"]["min"], 0.1)
        self.assertEqual(parsed["latency_ms"]["avg"], 2.0)
        self.assertEqual(parsed["latency_ms"]["p50"], 1.0)
        self.assertEqual(parsed["latency_ms"]["p95"], 2.0)
        self.assertEqual(parsed["latency_ms"]["max"], 10.0)

    def test_rejects_output_without_statistics(self):
        self.assertIsNone(load.parse_dnsperf("dnsperf: bad option"))

    def test_query_lines_carry_the_type_name(self):
        lines = load.dnsperf_query_lines(
            [("www.example.", 1, load.OWNER_NAME_RCODES), ("www.example.", 28, load.OWNER_NAME_RCODES)]
        )
        self.assertEqual(lines, ["www.example. A", "www.example. AAAA"])

    def test_miss_rate_compares_the_file_share_with_the_observed_share(self):
        queries = [
            ("a.example.", 1, load.OWNER_NAME_RCODES),
            ("nx.example.", 1, load.OWNER_MISS_RCODES),
        ]
        expected, observed = load.miss_rate(queries, {"NXDOMAIN": 10}, 90)
        self.assertEqual(expected, 0.5)
        self.assertAlmostEqual(observed, 10 / 90)
        self.assertAlmostEqual(load.miss_rate(queries, {}, 0)[1], 0.0)


class VerdictTest(unittest.TestCase):
    @staticmethod
    def server(failures=0, rejected=0):
        return {"failures": failures, "rejectedInflight": rejected}

    def test_clean_run_passes(self):
        verdict, ok = load.compute_verdict(100, {}, self.server(), 0, [], False, False)
        self.assertTrue(ok)
        self.assertEqual(verdict["unexpected_rcodes"], {})

    def test_unexpected_rcode_fails(self):
        verdict, ok = load.compute_verdict(100, {2: 3}, self.server(), 0, [], False, False)
        self.assertFalse(ok)
        self.assertEqual(verdict["unexpected_rcodes"], {"SERVFAIL": 3})

    def test_xdp_requires_an_attached_program(self):
        _, ok = load.compute_verdict(100, {}, self.server(), 0, [], True, False)
        self.assertFalse(ok)
        _, ok = load.compute_verdict(100, {}, self.server(), 0, [], True, True)
        self.assertTrue(ok)

    def test_client_error_fails(self):
        _, ok = load.compute_verdict(
            100, {}, self.server(), 0, ["dnsperf exited 1"], False, False
        )
        self.assertFalse(ok)

    def test_lost_query_fails(self):
        _, ok = load.compute_verdict(100, {}, self.server(), 1, [], False, False)
        self.assertFalse(ok)


if __name__ == "__main__":
    unittest.main()