#!/usr/bin/env python3
"""Unit tests for `scripts/views_e2e.py` (no server, no network needed).

Covers the pure pieces the e2e verdict depends on: wire encoding/decoding
(including name compression), the fixture writer, config rendering, and the
per-case reply checks.
"""

import json
import socket
import sqlite3
import struct
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import views_e2e as e2e  # noqa: E402


def response_for(question_name, qtype, answers=(), rcode=0, aa=True, ra=False,
                 question_pointer=False, ttl=300):
    """Build a server reply; answer names may reuse a pointer to the question."""
    flags = 0x8000 | (rcode & 0x000F)
    flags |= 0x0400 if aa else 0
    flags |= 0x0080 if ra else 0
    header = struct.pack("!HHHHHH", 0x5A5A, flags, 1, len(answers), 0, 0)
    question = e2e.wire_name(question_name) + struct.pack("!HH", qtype, 1)
    body = b""
    for rtype, value in answers:
        if question_pointer:
            name = b"\xc0\x0c"
        else:
            name = e2e.wire_name(question_name)
        if rtype == e2e.TYPE_A:
            rdata = socket.inet_pton(socket.AF_INET, value)
        elif rtype == e2e.TYPE_AAAA:
            rdata = socket.inet_pton(socket.AF_INET6, value)
        elif rtype == e2e.TYPE_CNAME:
            rdata = e2e.wire_name(value)
        else:
            raise ValueError(rtype)
        body += name + struct.pack("!HHIH", rtype, 1, ttl, len(rdata)) + rdata
    return header + question + body


class WireTest(unittest.TestCase):
    def test_wire_name_round_trips_with_and_without_the_root_dot(self):
        for spelling in ("www.example.com.", "www.example.com"):
            message = e2e.wire_name(spelling)
            self.assertEqual(message, b"\x03www\x07example\x03com\x00")
            self.assertEqual(e2e.read_name(message, 0), ("www.example.com.", len(message)))

    def test_root_name_is_a_single_dot(self):
        self.assertEqual(e2e.read_name(b"\x00", 0), (".", 1))

    def test_build_query_carries_rd_and_one_question(self):
        message = e2e.build_query(0x1234, "www.example.com.", e2e.TYPE_AAAA)
        dns_id, flags, qd, an, ns, ar = struct.unpack("!HHHHHH", message[:12])
        self.assertEqual((dns_id, flags, qd, an, ns, ar), (0x1234, 0x0100, 1, 0, 0, 0))
        parsed = e2e.parse_response(response_for("www.example.com.", e2e.TYPE_AAAA,
                                                 [(e2e.TYPE_AAAA, "2001:db8::1")]))
        self.assertEqual(parsed["questions"],
                         [{"name": "www.example.com.", "type": e2e.TYPE_AAAA, "class": 1}])

    def test_parse_response_reads_an_compressed_answer_name(self):
        parsed = e2e.parse_response(response_for(
            "www.example.com.", e2e.TYPE_A, [(e2e.TYPE_A, "192.0.2.1")],
            question_pointer=True,
        ))
        self.assertEqual(parsed["rcode"], "NOERROR")
        self.assertTrue(parsed["aa"])
        self.assertFalse(parsed["ra"])
        self.assertEqual(parsed["answers"],
                         [{"name": "www.example.com.", "type": e2e.TYPE_A,
                           "value": "192.0.2.1"}])

    def test_parse_response_handles_cname_rdata_and_aaaa(self):
        parsed = e2e.parse_response(response_for(
            "alias.example.com.", e2e.TYPE_AAAA,
            [(e2e.TYPE_CNAME, "www.example.com."),
             (e2e.TYPE_AAAA, "2001:db8::2")],
        ))
        values = [(answer["type"], answer["value"]) for answer in parsed["answers"]]
        self.assertEqual(values, [(e2e.TYPE_CNAME, "www.example.com."),
                                  (e2e.TYPE_AAAA, "2001:db8::2")])

    def test_parse_response_rejects_a_truncated_message(self):
        with self.assertRaises(ValueError):
            e2e.parse_response(b"\x00" * 8)
        with self.assertRaises(ValueError):
            e2e.parse_response(b"\x5a\x5a\x81\x80\x00\x01\x00\x00\x00\x00\x00\x00\x03ww")

    def test_parse_response_rejects_a_truncated_answer_header(self):
        message = response_for("www.example.com.", e2e.TYPE_A,
                               [(e2e.TYPE_A, "192.0.2.1")])
        with self.assertRaises(ValueError):
            e2e.parse_response(message[:-8])


class CheckResponseTest(unittest.TestCase):
    def positive(self, values=("192.0.2.2",), **kwargs):
        expected = e2e.case("www.example.com.", e2e.TYPE_A, "127.0.1.2",
                            "127.0.0.1", "NOERROR", list(values))
        reply = e2e.parse_response(response_for(
            "www.example.com.", e2e.TYPE_A,
            [(e2e.TYPE_A, value) for value in values], **kwargs,
        ))
        return expected, reply

    def test_a_matching_reply_has_no_problems(self):
        expected, reply = self.positive()
        self.assertEqual(e2e.check_response(expected, reply), [])

    def test_a_cross_view_answer_is_reported(self):
        expected = e2e.case("www.example.com.", e2e.TYPE_A, "127.0.1.2",
                            "127.0.0.1", "NOERROR", ["192.0.2.2"])
        reply = e2e.parse_response(response_for(
            "www.example.com.", e2e.TYPE_A, [(e2e.TYPE_A, "192.0.2.1")],
        ))
        problems = e2e.check_response(expected, reply)
        self.assertTrue(any("192.0.2.1" in problem for problem in problems), problems)

    def test_rcode_aa_and_ra_are_each_checked(self):
        expected, reply = self.positive()
        reply["rcode"] = "NXDOMAIN"
        reply["aa"] = False
        reply["ra"] = True
        problems = e2e.check_response(expected, reply)
        self.assertTrue(any("rcode" in problem for problem in problems), problems)
        self.assertTrue(any("AA" in problem for problem in problems), problems)
        self.assertTrue(any("RA" in problem for problem in problems), problems)

    def test_a_missing_cname_is_reported(self):
        expected = e2e.case("alias.example.com.", e2e.TYPE_A, "127.0.1.2",
                            "127.0.0.1", "NOERROR", ["192.0.2.2"],
                            cname="www.example.com.")
        reply = e2e.parse_response(response_for(
            "alias.example.com.", e2e.TYPE_A, [(e2e.TYPE_A, "192.0.2.2")],
        ))
        problems = e2e.check_response(expected, reply)
        self.assertTrue(any("CNAME" in problem for problem in problems), problems)

    def test_the_question_must_echo_the_query(self):
        expected, reply = self.positive()
        reply["questions"][0]["name"] = "other.example.com."
        problems = e2e.check_response(expected, reply)
        self.assertTrue(any("question" in problem for problem in problems), problems)

    def test_signature_ignores_ttl_but_not_values(self):
        expected, reply = self.positive()
        same = self.positive(ttl=30)[1]
        self.assertEqual(e2e.answer_signature(reply), e2e.answer_signature(same))
        other = self.positive(values=("192.0.2.9",))[1]
        self.assertNotEqual(e2e.answer_signature(reply), e2e.answer_signature(other))
        self.assertEqual(e2e.check_response(expected, reply), [])


class VerdictTest(unittest.TestCase):
    @staticmethod
    def round_(ok):
        return {"mode": "lazy", "ok": ok}

    def test_every_round_must_pass(self):
        self.assertTrue(e2e.overall_ok([self.round_(True), self.round_(True)], 2, False))
        self.assertFalse(
            e2e.overall_ok([self.round_(True), self.round_(False)], 2, False))

    def test_a_missing_round_is_a_failure(self):
        self.assertFalse(e2e.overall_ok([self.round_(True)], 2, False))
        self.assertFalse(e2e.overall_ok([], 2, False))

    def test_an_aborted_run_is_a_failure(self):
        self.assertFalse(e2e.overall_ok([self.round_(True)], 1, True))


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.tempdir = tempfile.TemporaryDirectory()
        self.path = Path(self.tempdir.name) / "zones.db"
        e2e.create_fixture(self.path, "lazy")

    def tearDown(self):
        self.tempdir.cleanup()

    def test_every_view_row_is_loaded(self):
        conn = sqlite3.connect(self.path)
        try:
            zone = conn.execute(
                "SELECT name, load_mode, soa_serial FROM zones"
            ).fetchone()
            rows = conn.execute(
                "SELECT view, name, record_type, rdata FROM rrsets "
                "JOIN records ON records.rrset_id = rrsets.id ORDER BY rrsets.id"
            ).fetchall()
        finally:
            conn.close()
        self.assertEqual(zone, (e2e.ZONE, "lazy", e2e.SERIAL))
        self.assertEqual(
            {(view, name) for view, name, _, _ in rows},
            {(view, name) for view, name, _ in e2e.zone_rows()},
        )
        self.assertEqual(
            rows[0],
            ("default", "www.example.com.", e2e.TYPE_A, e2e.rdata_a("192.0.2.1")),
        )

    def test_the_load_mode_can_move_without_touching_rows(self):
        e2e.set_load_mode(self.path, "snapshot")
        conn = sqlite3.connect(self.path)
        try:
            mode = conn.execute("SELECT load_mode FROM zones").fetchone()[0]
            names = conn.execute("SELECT COUNT(*) FROM names").fetchone()[0]
        finally:
            conn.close()
        self.assertEqual(mode, "snapshot")
        self.assertEqual(names, len({(view, name) for view, name, _ in e2e.zone_rows()}))

    def test_every_view_is_declared_in_the_config(self):
        config = e2e.render_config(5353, 5354, self.path, None)
        for name, clients in e2e.VIEWS.items():
            self.assertIn(f'name = "{name}"', config)
            self.assertIn(json.dumps(clients), config)
        self.assertIn('database_url = "sqlite://', config)
        self.assertNotIn("[xdp]", config)
        self.assertNotIn("[[views]]\nname = \"default\"", config)

    def test_the_xdp_section_is_opt_in_with_its_pin_path(self):
        config = e2e.render_config(5353, 5354, self.path, Path("/sys/fs/bpf/x/dns_cache"))
        self.assertIn("[xdp]\nenabled = true", config)
        self.assertIn('pin_path = "/sys/fs/bpf/x/dns_cache"', config)
        self.assertIn("positive_ttl = 300", config)

    def test_the_configured_cases_name_rows_that_exist(self):
        owners = {name for _, name, _ in e2e.zone_rows()}
        for expected in e2e.cases():
            self.assertIn(expected["name"], owners)


if __name__ == "__main__":
    unittest.main()