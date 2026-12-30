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
    def test_aggregates_each_zone_mode_block(self):
        snapshot = {
            "signals": {
                "sql[0][a., b.]": {
                    "refreshFailures": 0,
                    "sourceDown": False,
                    "zones": [
                        {"origin": "a.", "mode": "lazy",
                         "lazy": {"hits": 3, "misses": 1, "staleHits": 0,
                                  "failures": 0, "rejectedStale": 0,
                                  "rejectedInflight": 0}},
                        {"origin": "b.", "mode": "lazy",
                         "lazy": {"hits": 2, "misses": 4, "staleHits": 1,
                                  "failures": 0, "rejectedStale": 2,
                                  "rejectedInflight": 1}},
                        {"origin": "c.", "mode": "snapshot",
                         "snapshot": {"lookups": 9, "lookupFailures": 1,
                                      "builds": 2, "buildFailures": 0}},
                    ]
                },
                "nacos.example.": {"subscribedServices": 9},
                "sql.example.": 7,
                "xdp": {"attached": False},
            }
        }
        totals = load.aggregate_sql_signals(snapshot)
        self.assertEqual(totals["zones"], 3)
        self.assertEqual(totals["lazyZones"], 2)
        self.assertEqual(totals["snapshotZones"], 1)
        self.assertEqual(totals["lazyHits"], 5)
        self.assertEqual(totals["lazyMisses"], 5)
        self.assertEqual(totals["lazyStaleHits"], 1)
        self.assertEqual(totals["lazyRejectedStale"], 2)
        self.assertEqual(totals["lazyRejectedInflight"], 1)
        self.assertEqual(totals["snapshotLookups"], 9)
        self.assertEqual(totals["snapshotLookupFailures"], 1)
        self.assertEqual(totals["snapshotBuilds"], 2)
        self.assertEqual(totals["snapshotBuildFailures"], 0)

    def test_a_zone_without_a_mode_block_is_an_error(self):
        snapshot = {"signals": {"sql[0][a.]": {
            "refreshFailures": 0, "sourceDown": False,
            "zones": [{"origin": "a."}],
        }}}
        with self.assertRaises(ValueError):
            load.aggregate_sql_signals(snapshot)

    def test_a_renamed_failure_counter_is_fatal_instead_of_a_pass(self):
        snapshot = {"signals": {"sql[0][a., b.]": {
            "refreshFailures": 0, "sourceDown": False,
            "zones": [
                {"origin": "a.", "mode": "lazy",
                 "lazy": {"hits": 1, "misses": 0, "failures": 0,
                          "rejectedInflight": 0}},
                {"origin": "b.", "mode": "snapshot",
                 "snapshot": {"lookups": 1, "lookupFailures": 0,
                              "builds": 1, "buildFailure": 3}},
            ],
        }}}
        with self.assertRaises(ValueError) as caught:
            load.aggregate_sql_signals(snapshot)
        self.assertIn("buildFailures", str(caught.exception))

    def test_plugin_health_and_zone_counts_are_part_of_the_totals(self):
        snapshot = {
            "signals": {
                "sql[0][a., b.]": {
                    "configured": 3,
                    "loaded": 2,
                    "refreshFailures": 1,
                    "sourceDown": True,
                    "zones": [],
                },
                "sql[1][c.]": {
                    "configured": 1,
                    "loaded": 1,
                    "refreshFailures": 0,
                    "sourceDown": False,
                    "zones": [],
                },
            }
        }
        totals = load.aggregate_sql_signals(snapshot)
        self.assertEqual(totals["configured"], 4)
        self.assertEqual(totals["loaded"], 3)
        self.assertEqual(totals["refreshFailures"], 1)
        self.assertEqual(totals["sourceDown"], 1)

    def test_server_delta_diffs_counters_and_keeps_end_of_run_values(self):
        before = {"configured": 4, "loaded": 3, "refreshFailures": 1,
                  "sourceDown": 1, "zones": 3, "lazyZones": 2, "snapshotZones": 1,
                  "lazyHits": 1, "lazyFailures": 0, "snapshotLookups": 4,
                  "snapshotBuilds": 1}
        after = {"configured": 4, "loaded": 4, "refreshFailures": 0,
                 "sourceDown": 0, "zones": 3, "lazyZones": 2, "snapshotZones": 1,
                 "lazyHits": 11, "lazyFailures": 1, "snapshotLookups": 9,
                 "snapshotBuilds": 2}
        diffs = load.delta(before, after)
        self.assertEqual((diffs["lazyHits"], diffs["snapshotLookups"]), (10, 5))
        totals = load.server_delta(before, after)
        self.assertEqual(totals["lazyHits"], 10)
        self.assertEqual(totals["snapshotLookups"], 5)
        self.assertEqual(totals["snapshotBuilds"], 1,
                         "the mode check needs the builds to move")
        self.assertEqual(totals["loaded"], 4, "a gauge is the end value, not a delta")
        self.assertEqual(totals["refreshFailures"], 0)
        self.assertEqual(totals["sourceDown"], 0)
        self.assertEqual(totals["zones"], 3)
        self.assertEqual(totals["lazyZones"], 2)
        self.assertEqual(totals["snapshotZones"], 1)
        self.assertEqual(totals["lazyFailures"], 1,
                         "a warm-up failure must not be diffed away")


class ZoneCheckTest(unittest.TestCase):
    EXPECTED = {
        "lazy.example.": ("lazy", True, 7),
        "fast.example.": ("snapshot", False, 9),
    }

    @staticmethod
    def snapshot(zones):
        return {"signals": {"sql[0][lazy.example., fast.example.]": {"zones": zones}}}

    def _lazy(self, **overrides):
        zone = {
            "origin": "lazy.example.",
            "mode": "lazy",
            "authoritative": True,
            "serial": 7,
            "lazy": {"entries": 3},
        }
        zone.update(overrides)
        return zone

    def _snapshot(self, **overrides):
        zone = {
            "origin": "fast.example.",
            "mode": "snapshot",
            "authoritative": False,
            "serial": 9,
            "snapshot": {"records": 12, "bytes": 900},
        }
        zone.update(overrides)
        return zone

    def test_matching_zones_have_no_issues(self):
        issues = load.check_readyz_zones(
            self.snapshot([self._lazy(), self._snapshot()]), self.EXPECTED
        )
        self.assertEqual(issues, [])

    def test_missing_mode_serial_and_authoritative_are_reported(self):
        issues = load.check_readyz_zones(
            self.snapshot([
                self._lazy(mode="snapshot", serial=8, authoritative=False),
            ]),
            self.EXPECTED,
        )
        joined = "\n".join(issues)
        self.assertIn("fast.example.: not loaded", joined)
        self.assertIn("lazy.example.: mode 'snapshot' != 'lazy'", joined)
        self.assertIn("lazy.example.: authoritative False != True", joined)
        self.assertIn("lazy.example.: serial 8 != 7", joined)

    def test_a_zone_cannot_carry_both_blocks_and_a_snapshot_needs_a_footprint(self):
        both = self._lazy()
        both["snapshot"] = {"records": 1, "bytes": 1}
        empty = self._snapshot()
        empty["snapshot"] = {"records": 0, "bytes": 0}
        issues = load.check_readyz_zones(
            self.snapshot([both, empty]), self.EXPECTED
        )
        joined = "\n".join(issues)
        self.assertIn("lazy zone must carry only a lazy block", joined)
        self.assertIn("snapshot reports no footprint", joined)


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
        self.assertIn("[observability.metrics]\ninterval_secs = 5", plain)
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

    def test_render_config_paces_the_collector_without_an_endpoint(self):
        text = load.render_config(
            1, 2, Path("/tmp/z.db"), ["a."], 1, 1, 1, 1,
            observability_interval=3,
        )
        self.assertIn("[observability.metrics]\ninterval_secs = 3", text)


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

    def test_parses_the_codes_past_the_label_table(self):
        text = self.SAMPLE.replace(
            "NOERROR 80 (88.89%), NXDOMAIN 10 (11.11%)",
            "NOERROR 80 (88.89%), NXDOMAIN 9 (10.00%), rcode11 1 (1.11%)",
        )
        parsed = load.parse_dnsperf(text)
        self.assertEqual(parsed["rcodes"],
                         {"NOERROR": 80, "NXDOMAIN": 9, "rcode11": 1})

    def test_rcode_total_must_account_for_every_completed_query(self):
        parsed = load.parse_dnsperf(self.SAMPLE)
        self.assertTrue(load.rcode_totals_match(parsed["rcodes"], parsed["completed"]))
        self.assertFalse(
            load.rcode_totals_match({"NOERROR": 80}, parsed["completed"]),
            "a code dnsperf never labelled would otherwise pass unnoticed",
        )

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
    def server(lazy_failures=0, rejected=0, lookup_failures=0, build_failures=0,
               lazy_zones=1, snapshot_zones=0, lazy_hits=10, snapshot_lookups=0,
               snapshot_builds=0, refresh_failures=0, source_down=0,
               configured=1, loaded=1):
        """A `/readyz` snapshot run through the production aggregator, so a field
        renamed in the script cannot leave these verdicts green."""
        zones = [
            {
                "origin": f"lazy{index}.example.",
                "mode": "lazy",
                "lazy": {"hits": lazy_hits if index == 0 else 0, "misses": 0,
                         "failures": lazy_failures, "rejectedInflight": rejected},
            }
            for index in range(lazy_zones)
        ] + [
            {
                "origin": f"snap{index}.example.",
                "mode": "snapshot",
                "snapshot": {
                    "lookups": snapshot_lookups if index == 0 else 0,
                    "lookupFailures": lookup_failures,
                    "builds": snapshot_builds,
                    "buildFailures": build_failures,
                },
            }
            for index in range(snapshot_zones)
        ]
        return load.aggregate_sql_signals({
            "signals": {"sql[0][zones]": {
                "configured": configured,
                "loaded": loaded,
                "refreshFailures": refresh_failures,
                "sourceDown": bool(source_down),
                "zones": zones,
            }}
        })

    @staticmethod
    def snapshot_server(**overrides):
        fields = dict(lazy_zones=0, snapshot_zones=1, lazy_hits=0,
                      snapshot_lookups=10)
        fields.update(overrides)
        return VerdictTest.server(**fields)

    def test_clean_run_passes(self):
        verdict, ok = load.compute_verdict(100, {}, self.server(), 0, [], False, False)
        self.assertTrue(ok)
        self.assertEqual(verdict["unexpected_rcodes"], {})
        self.assertEqual(verdict["modes"], {
            "expected": "lazy", "lazy": 1, "snapshot": 0, "ok": True,
        })

    def test_unexpected_rcode_fails(self):
        verdict, ok = load.compute_verdict(100, {2: 3}, self.server(), 0, [], False, False)
        self.assertFalse(ok)
        self.assertEqual(verdict["unexpected_rcodes"], {"SERVFAIL": 3})
        self.assertEqual(verdict["failed_checks"], ["unexpected response codes"])

    def test_failed_checks_name_the_zone_mismatch_count(self):
        verdict, ok = load.compute_verdict(
            100, {}, self.server(), 0, [], False, False,
            zone_issues=[f"z{index}.: serial 1 != 2" for index in range(12)],
        )
        self.assertFalse(ok)
        self.assertEqual(len(verdict["zones"]["mismatches"]), 10)
        self.assertEqual(verdict["failed_checks"], ["12 zone mismatch(es)"])

    def test_xdp_requires_an_attached_program(self):
        _, ok = load.compute_verdict(100, {}, self.server(), 0, [], True, False)
        self.assertFalse(ok)
        _, ok = load.compute_verdict(100, {}, self.server(), 0, [], True, True)
        self.assertTrue(ok)

    def test_xdp_serving_accepts_zero_sql_lookups_when_modes_loaded(self):
        cached = self.snapshot_server(snapshot_lookups=0)
        _, ok = load.compute_verdict(
            100, {}, cached, 0, [], True, True, "snapshot"
        )
        self.assertTrue(ok, "XDP cache hits need not reach snapshot lookup counters")
        _, ok = load.compute_verdict(
            100, {}, cached, 0, [], False, False, "snapshot"
        )
        self.assertFalse(ok, "without XDP serving, zero snapshot lookups is a failure")
        lazy = self.server(lazy_hits=0)
        _, ok = load.compute_verdict(100, {}, lazy, 0, [], True, True, "lazy")
        self.assertTrue(ok)
        _, ok = load.compute_verdict(100, {}, lazy, 0, [], False, False, "lazy")
        self.assertFalse(ok)
        mixed = self.server(lazy_zones=1, snapshot_zones=1, lazy_hits=0,
                            snapshot_lookups=0)
        _, ok = load.compute_verdict(100, {}, mixed, 0, [], True, True, "mixed")
        self.assertTrue(ok)
        _, ok = load.compute_verdict(100, {}, mixed, 0, [], False, False, "mixed")
        self.assertFalse(ok)

    def test_xdp_serving_still_requires_a_serial_bump_rebuild(self):
        server = self.snapshot_server(snapshot_lookups=0, snapshot_builds=0)
        _, ok = load.compute_verdict(
            100, {}, server, 0, [], True, True, "snapshot", True
        )
        self.assertFalse(ok, "XDP hits must not hide a missed snapshot rebuild")
        _, ok = load.compute_verdict(
            100, {}, self.snapshot_server(snapshot_lookups=0, snapshot_builds=1),
            0, [], True, True, "snapshot", True,
        )
        self.assertTrue(ok)

    def test_client_error_fails(self):
        _, ok = load.compute_verdict(
            100, {}, self.server(), 0, ["dnsperf exited 1"], False, False
        )
        self.assertFalse(ok)

    def test_lost_query_fails(self):
        _, ok = load.compute_verdict(100, {}, self.server(), 1, [], False, False)
        self.assertFalse(ok)

    def test_snapshot_failures_fail_the_run(self):
        _, ok = load.compute_verdict(
            100, {}, self.snapshot_server(lookup_failures=3),
            0, [], False, False, "snapshot",
        )
        self.assertFalse(ok)
        _, ok = load.compute_verdict(
            100, {}, self.snapshot_server(build_failures=1),
            0, [], False, False, "snapshot",
        )
        self.assertFalse(ok)
        _, ok = load.compute_verdict(
            100, {}, self.snapshot_server(), 0, [], False, False, "snapshot",
        )
        self.assertTrue(ok)

    def test_plugin_health_failures_and_zone_mismatches_fail_the_run(self):
        _, ok = load.compute_verdict(
            100, {}, self.server(refresh_failures=1), 0, [], False, False
        )
        self.assertFalse(ok)
        _, ok = load.compute_verdict(
            100, {}, self.server(source_down=1), 0, [], False, False
        )
        self.assertFalse(ok)
        _, ok = load.compute_verdict(
            100, {}, self.server(), 0, [], False, False,
            zone_issues=["a.: serial 1 != 2"],
        )
        self.assertFalse(ok)
        _, ok = load.compute_verdict(
            100, {}, self.server(configured=2, loaded=1), 0, [], False, False
        )
        self.assertFalse(ok, "an unloaded configured zone keeps the run red")

    def test_mixed_needs_a_real_share_of_traffic_on_both_modes(self):
        skewed = self.server(snapshot_zones=1, snapshot_lookups=1000)
        verdict, ok = load.compute_verdict(
            100, {}, skewed, 0, [], False, False, "mixed"
        )
        self.assertFalse(ok, "10 lazy lookups against 1000 is not a mixed run")
        self.assertLess(verdict["modes"]["lazy_lookup_share"], 0.2)
        balanced = self.server(snapshot_zones=1, snapshot_lookups=10)
        _, ok = load.compute_verdict(
            100, {}, balanced, 0, [], False, False, "mixed"
        )
        self.assertTrue(ok)

    def test_a_serial_bump_must_rebuild_a_snapshot(self):
        server = self.snapshot_server(snapshot_builds=0)
        _, ok = load.compute_verdict(
            100, {}, server, 0, [], False, False, "snapshot", True
        )
        self.assertFalse(ok, "the bump did not reach the snapshot")
        _, ok = load.compute_verdict(
            100, {}, self.snapshot_server(snapshot_builds=1),
            0, [], False, False, "snapshot", True,
        )
        self.assertTrue(ok)

    def test_the_requested_mode_must_have_loaded_and_served(self):
        lazy = self.server()
        snapshot = self.snapshot_server()
        _, ok = load.compute_verdict(100, {}, lazy, 0, [], False, False, "snapshot")
        self.assertFalse(ok, "a snapshot run with only lazy zones is a misconfiguration")
        _, ok = load.compute_verdict(100, {}, snapshot, 0, [], False, False, "lazy")
        self.assertFalse(ok, "a lazy run with only snapshot zones is a misconfiguration")
        _, ok = load.compute_verdict(100, {}, self.server(snapshot_zones=1,
                                                          snapshot_lookups=10),
                                     0, [], False, False, "lazy")
        self.assertFalse(ok, "a lazy run must not carry snapshot zones")
        both = self.server(snapshot_zones=1, snapshot_lookups=10)
        _, ok = load.compute_verdict(100, {}, both, 0, [], False, False, "mixed")
        self.assertTrue(ok)
        _, ok = load.compute_verdict(100, {}, lazy, 0, [], False, False, "mixed")
        self.assertFalse(ok, "a mixed run needs both modes")


class FixtureModeTest(unittest.TestCase):
    def _fixture(self, directory, zones, authoritative=None):
        path = Path(directory) / "src.db"
        conn = sqlite3.connect(path)
        conn.execute(
            "CREATE TABLE zones (id INTEGER PRIMARY KEY, "
            "authoritative INTEGER NOT NULL DEFAULT 1, "
            "load_mode TEXT NOT NULL DEFAULT 'lazy')"
        )
        flags = authoritative or [1] * zones
        conn.executemany("INSERT INTO zones (id, authoritative) VALUES (?, ?)",
                         [(index + 1, flags[index]) for index in range(zones)])
        conn.commit()
        conn.close()
        return path

    @staticmethod
    def _modes(path):
        conn = sqlite3.connect(path)
        try:
            return [row[0] for row in conn.execute(
                "SELECT load_mode FROM zones ORDER BY id")]
        finally:
            conn.close()

    def test_sets_every_zone_and_leaves_the_fixture_alone(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp, 3)
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            copy = load.prepare_fixture(source, workdir, "snapshot", seed=0)
            self.assertEqual(self._modes(copy), ["snapshot"] * 3)
            self.assertEqual(self._modes(source), ["lazy"] * 3)

    def test_mixed_gives_each_authoritative_group_both_modes(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp, 4, authoritative=[1, 0, 1, 0])
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            copy = load.prepare_fixture(source, workdir, "mixed", seed=7)
            conn = sqlite3.connect(copy)
            try:
                rows = conn.execute(
                    "SELECT authoritative, load_mode FROM zones ORDER BY id"
                ).fetchall()
            finally:
                conn.close()
            for group in (0, 1):
                modes = sorted(mode for authoritative, mode in rows
                               if authoritative == group)
                self.assertEqual(modes, ["lazy", "snapshot"],
                                 "a group cannot put every zone in one mode")

    def test_mixed_uses_both_modes_within_one_group(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp, 3)
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            copy = load.prepare_fixture(source, workdir, "mixed", seed=3)
            modes = self._modes(copy)
            self.assertEqual(sorted(modes), ["lazy", "lazy", "snapshot"])
            again = load.prepare_fixture(
                source, workdir, "mixed", seed=3
            )
            self.assertEqual(self._modes(again), modes,
                             "a seed must replay the same assignment")

    def test_mixed_needs_two_zones_in_a_group(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp, 1)
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            with self.assertRaises(SystemExit):
                load.prepare_fixture(source, workdir, "mixed", seed=3)


class FixtureDbTest(unittest.TestCase):
    @staticmethod
    def _db(directory):
        path = Path(directory) / "zones.db"
        conn = sqlite3.connect(path)
        conn.execute(
            "CREATE TABLE zones (id INTEGER PRIMARY KEY, name TEXT NOT NULL, "
            "authoritative INTEGER NOT NULL DEFAULT 1, "
            "load_mode TEXT NOT NULL DEFAULT 'lazy', soa_serial INTEGER NOT NULL)"
        )
        conn.executemany(
            "INSERT INTO zones (id, name, load_mode, authoritative, soa_serial) "
            "VALUES (?, ?, ?, ?, ?)",
            [
                (1, "a.example.", "snapshot", 0, 42),
                (2, "b.example.", "lazy", 1, 4294967295),
            ],
        )
        conn.commit()
        conn.close()
        return path

    def test_reads_mode_authoritative_and_serial(self):
        with tempfile.TemporaryDirectory() as tmp:
            zones = load.fixture_zones(self._db(tmp))
            self.assertEqual(zones["a.example."], ("snapshot", False, 42))
            self.assertEqual(zones["b.example."], ("lazy", True, 4294967295))

    def test_bump_moves_forward_and_wraps_at_the_column_width(self):
        # The synthetic table carries no CHECK; the wrap is `bump_serials`'s own
        # modulo, and the real schema is what caps the stored value.
        with tempfile.TemporaryDirectory() as tmp:
            path = self._db(tmp)
            load.bump_serials(path)
            zones = load.fixture_zones(path)
            self.assertEqual(zones["a.example."], ("snapshot", False, 43))
            self.assertEqual(zones["b.example."], ("lazy", True, 0),
                             "a wrapped serial is still a forward move")


class SettledReadyZTest(unittest.TestCase):
    EXPECTED = {"a.example.": ("lazy", True, 2)}

    @staticmethod
    def _snapshot(serial):
        return {
            "signals": {
                "sql[0][a.example.]": {
                    "zones": [
                        {
                            "origin": "a.example.",
                            "mode": "lazy",
                            "authoritative": True,
                            "serial": serial,
                            "lazy": {"entries": 1},
                        }
                    ]
                }
            }
        }

    def test_waits_for_the_bumped_serial(self):
        snapshots = iter([self._snapshot(1), self._snapshot(2)])
        snapshot, issues = load.settled_readyz(
            lambda: next(snapshots), self.EXPECTED, timeout=1.0
        )
        zone = next(iter(snapshot["signals"].values()))["zones"][0]
        self.assertEqual(zone["serial"], 2)
        self.assertEqual(issues, [])

    def test_timeout_returns_the_remaining_mismatch(self):
        _, issues = load.settled_readyz(
            lambda: self._snapshot(1), self.EXPECTED, timeout=0
        )
        self.assertTrue(any("serial" in issue for issue in issues))

    def test_a_reader_error_reaches_the_caller(self):
        def reader():
            raise OSError("connection refused")

        with self.assertRaises(OSError):
            load.settled_readyz(reader, self.EXPECTED, timeout=1.0)


class VerdictHelpersTest(unittest.TestCase):
    def test_appends_the_root_dot_once(self):
        self.assertEqual(load.canonical_origin("example.com"), "example.com.")
        self.assertEqual(load.canonical_origin("example.com."), "example.com.")

    def test_expected_values_cover_every_manifest_origin(self):
        db = {
            "a.example.": ("lazy", True, 2),
            "b.example.": ("snapshot", False, 7),
        }
        self.assertEqual(
            load.expected_zone_values(["b.example.", "a.example."], db),
            {
                "b.example.": ("snapshot", False, 7),
                "a.example.": ("lazy", True, 2),
            },
        )

    def test_a_missing_row_is_fatal_instead_of_a_vacuous_check(self):
        with self.assertRaises(ValueError):
            load.expected_zone_values(["a.example."], {})

    def test_miss_rate_gate_has_a_tolerance_boundary(self):
        tolerance = load.DNS_PERF_MISS_TOLERANCE
        self.assertTrue(load.miss_rate_ok(0.0, tolerance))
        self.assertFalse(load.miss_rate_ok(0.0, tolerance + 0.001))

    def test_artifacts_survive_a_failed_run(self):
        self.assertTrue(load.keep_run_artifacts(False, False, None))
        self.assertTrue(load.keep_run_artifacts(False, False, {"ok": False}))
        self.assertFalse(load.keep_run_artifacts(False, False, {"ok": True}))
        self.assertTrue(load.keep_run_artifacts(True, False, {"ok": True}))
        self.assertTrue(load.keep_run_artifacts(False, True, {"ok": True}))

    def test_settle_timeout_grows_with_the_zone_count(self):
        self.assertEqual(load.default_settle_timeout(1), 60.0)
        self.assertEqual(load.default_settle_timeout(100), 330.0)
        self.assertGreater(load.default_settle_timeout(100),
                           load.default_settle_timeout(10))


class WeightedFixtureTest(unittest.TestCase):
    def test_record_weights_parse_and_validate(self):
        self.assertEqual(load.parse_record_weights("5, 0, 7"), (5, 0, 7))
        self.assertEqual(load.parse_record_weights("1"), (1,))
        for bad in ("", " ", "5,,7", "-1", "101", "abc", "5,"):
            with self.assertRaises(ValueError, msg=bad):
                load.parse_record_weights(bad)

    @staticmethod
    def _fixture(directory):
        path = Path(directory) / "src.db"
        conn = sqlite3.connect(path)
        conn.execute(
            "CREATE TABLE zones (id INTEGER PRIMARY KEY, "
            "authoritative INTEGER NOT NULL DEFAULT 1, "
            "load_mode TEXT NOT NULL DEFAULT 'lazy')"
        )
        conn.execute("INSERT INTO zones (id, authoritative) VALUES (1, 1)")
        conn.execute(
            "CREATE TABLE names (zone_id INTEGER NOT NULL, "
            "view TEXT NOT NULL DEFAULT 'default', name TEXT NOT NULL, "
            "is_cut INTEGER NOT NULL DEFAULT 0, "
            "weighted INTEGER NOT NULL DEFAULT 0, "
            "PRIMARY KEY (zone_id, view, name))"
        )
        conn.executemany(
            "INSERT INTO names (zone_id, view, name) VALUES (1, 'default', ?)",
            [("a.example.",), ("b.example.",),
             ("c.example.",), ("d.example.",)],
        )
        conn.execute(
            "CREATE TABLE rrsets (id INTEGER PRIMARY KEY, zone_id INTEGER, "
            "view TEXT NOT NULL DEFAULT 'default', name TEXT NOT NULL, "
            "record_type INTEGER NOT NULL, ttl INTEGER NOT NULL DEFAULT 60)"
        )
        conn.executemany(
            "INSERT INTO rrsets (id, zone_id, view, name, record_type) "
            "VALUES (?, 1, 'default', ?, ?)",
            [(1, "a.example.", 1), (2, "b.example.", 28),
             (3, "c.example.", 15)],
        )
        conn.execute(
            "CREATE TABLE records (rrset_id INTEGER NOT NULL, "
            "ordinal INTEGER NOT NULL, rdata BLOB NOT NULL, "
            "weight INTEGER NOT NULL DEFAULT 1, "
            "PRIMARY KEY (rrset_id, ordinal))"
        )
        conn.executemany(
            "INSERT INTO records (rrset_id, ordinal, rdata, weight) "
            "VALUES (?, ?, x'00000000', 1)",
            [(1, 0), (1, 1), (1, 2), (2, 0), (2, 1), (3, 0), (3, 1)],
        )
        conn.commit()
        conn.close()
        return path

    @staticmethod
    def _weights(path):
        conn = sqlite3.connect(path)
        try:
            return {
                "names": conn.execute(
                    "SELECT name, weighted FROM names ORDER BY name"
                ).fetchall(),
                "records": conn.execute(
                    "SELECT rrset_id, ordinal, weight FROM records "
                    "ORDER BY rrset_id, ordinal"
                ).fetchall(),
            }
        finally:
            conn.close()

    def test_weighted_copy_sets_names_and_address_record_weights_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp)
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            copy = load.prepare_fixture(
                source, workdir, "lazy", seed=0,
                weighted_names_percent=3, record_weights=(5, 0, 7),
            )
            original = self._weights(source)
            self.assertEqual(
                original["names"],
                [("a.example.", 0), ("b.example.", 0),
                 ("c.example.", 0), ("d.example.", 0)],
            )
            self.assertTrue(
                all(weight == 1 for _, _, weight in original["records"]),
                "the source fixture must stay untouched",
            )
            copy_state = self._weights(copy)
            self.assertEqual(
                copy_state["names"],
                [("a.example.", 1), ("b.example.", 1),
                 ("c.example.", 0), ("d.example.", 0)],
                "rowid % 100 < percent selects weighted names deterministically",
            )
            self.assertEqual(
                copy_state["records"],
                [
                    (1, 0, 5), (1, 1, 0), (1, 2, 7),
                    (2, 0, 5), (2, 1, 0),
                    (3, 0, 1), (3, 1, 1),
                ],
                "address ordinals use the weight list; other types stay untouched",
            )

    def test_zero_percent_leaves_the_fixture_weights_untouched(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp)
            conn = sqlite3.connect(source)
            conn.execute("UPDATE names SET weighted = 1")
            conn.execute("UPDATE records SET weight = 3")
            conn.commit()
            conn.close()
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            copy = load.prepare_fixture(
                source, workdir, "lazy", seed=0, weighted_names_percent=0
            )
            state = self._weights(copy)
            self.assertTrue(all(weighted == 1 for _, weighted in state["names"]))
            self.assertTrue(all(weight == 3 for _, _, weight in state["records"]))

    def test_invalid_weighted_options_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = self._fixture(tmp)
            workdir = Path(tmp) / "work"
            workdir.mkdir()
            for percent, weights in ((-1, (1,)), (101, (1,)),
                                     (50, ()), (50, (101,))):
                with self.assertRaises(ValueError):
                    load.prepare_fixture(
                        source, workdir, "lazy", seed=0,
                        weighted_names_percent=percent, record_weights=weights,
                    )

    def test_weighted_query_stats_follow_owner_switch_and_cname_chain(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "zones.db"
            conn = sqlite3.connect(fixture)
            conn.execute(
                "CREATE TABLE zones (id INTEGER PRIMARY KEY, name TEXT NOT NULL, "
                "authoritative INTEGER NOT NULL DEFAULT 1)"
            )
            conn.executemany(
                "INSERT INTO zones (id, name, authoritative) VALUES (?, ?, ?)",
                [(1, "example.com.", 1), (2, "other.test.", 1)],
            )
            conn.execute(
                "CREATE TABLE names (zone_id INTEGER, view TEXT, name TEXT, "
                "weighted INTEGER NOT NULL DEFAULT 0, "
                "is_cut INTEGER NOT NULL DEFAULT 0)"
            )
            conn.executemany(
                "INSERT INTO names VALUES (?, 'default', ?, ?, ?)",
                [
                    (1, "www.example.com.", 1, 0),
                    (1, "plain.example.com.", 0, 0),
                    (1, "alias.example.com.", 0, 0),
                    (1, "alias-plain.example.com.", 1, 0),
                    (1, "alias-cut.example.com.", 0, 0),
                    (1, "v6.example.com.", 1, 0),
                    (1, "cut.example.com.", 0, 1),
                    (1, "ns.cut.example.com.", 1, 0),
                    (2, "www.other.test.", 1, 0),
                ],
            )
            conn.execute(
                "CREATE TABLE rrsets (id INTEGER PRIMARY KEY, zone_id INTEGER, "
                "view TEXT NOT NULL DEFAULT 'default', name TEXT NOT NULL, "
                "record_type INTEGER NOT NULL)"
            )
            conn.execute(
                "CREATE TABLE records (rrset_id INTEGER, ordinal INTEGER, "
                "rdata BLOB NOT NULL)"
            )
            conn.executemany(
                "INSERT INTO rrsets (id, zone_id, view, name, record_type) "
                "VALUES (?, ?, 'default', ?, ?)",
                [
                    (1, 1, "www.example.com.", 1),
                    (2, 1, "plain.example.com.", 1),
                    (3, 1, "alias.example.com.", 5),
                    (4, 1, "alias-plain.example.com.", 5),
                    (5, 1, "v6.example.com.", 28),
                    (6, 2, "www.other.test.", 1),
                    (7, 1, "ns.cut.example.com.", 1),
                    (8, 1, "alias-cut.example.com.", 5),
                ],
            )
            cname_www = b"\x03www\x07example\x03com\x00"
            cname_plain = b"\x05plain\x07example\x03com\x00"
            cname_cut = b"\x02ns\x03cut\x07example\x03com\x00"
            conn.executemany(
                "INSERT INTO records VALUES (?, 0, ?)",
                [(1, b"\x0a\x00\x00\x01"), (2, b"\x0a\x00\x00\x02"),
                 (3, cname_www), (4, cname_plain),
                 (5, b"\x20\x01\x0d\xb8" + b"\x00" * 12),
                 (6, b"\x0a\x00\x00\x03"),
                 (7, b"\x0a\x00\x00\x04"), (8, cname_cut)],
            )
            conn.commit()
            conn.close()

            queries = [
                ("www.example.com.", 1, load.OWNER_NAME_RCODES),
                ("plain.example.com.", 1, load.OWNER_NAME_RCODES),
                ("alias.example.com.", 1, load.OWNER_NAME_RCODES),
                ("alias-plain.example.com.", 1, load.OWNER_NAME_RCODES),
                ("v6.example.com.", 28, load.OWNER_NAME_RCODES),
                ("v6.example.com.", 1, load.OWNER_NAME_RCODES),
                ("www.example.com.", 5, load.OWNER_NAME_RCODES),
                ("nx.example.com.", 1, load.OWNER_MISS_RCODES),
                ("www.other.test.", 1, load.OWNER_NAME_RCODES),
                ("ns.cut.example.com.", 1, load.OWNER_NAME_RCODES),
                ("alias-cut.example.com.", 1, load.OWNER_NAME_RCODES),
            ]
            stats = load.weighted_query_stats(fixture, queries)
            self.assertEqual(stats, {
                "sampled": 11,
                "matched": 4,
                "share": round(4 / 11, 4),
            })


if __name__ == "__main__":
    unittest.main()
