#!/usr/bin/env python3
"""Unit tests for the XDP program size gate."""

import struct
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import xdp_program_sizes as gate  # noqa: E402


def symbol(name: str, size: int) -> str:
    return f"    42: 0000000000000000  {size} FUNC    GLOBAL DEFAULT    6 {name}"


class SymbolTests(unittest.TestCase):
    def test_parses_only_the_entry_symbols(self):
        text = "\n".join(
            [
                symbol("dns_xdp", 40_304),
                symbol("dns_xdp_acl", 21_392),
                symbol("other_symbol", 999_999),
            ]
        )
        sizes = gate.parse_symbols(text)
        self.assertEqual(sizes["dns_xdp"], 5_038)
        self.assertEqual(sizes["dns_xdp_acl"], 2_674)
        self.assertNotIn("other_symbol", sizes)

    def test_duplicate_symbols_keep_the_largest(self):
        text = symbol("dns_xdp", 8_000) + "\n" + symbol("dns_xdp", 16_000)
        self.assertEqual(gate.parse_symbols(text)["dns_xdp"], 2_000)

    def test_check_reports_missing_and_oversized_programs(self):
        sizes = {name: 1_000 for name in gate.LIMITS}
        self.assertEqual(gate.check(sizes), [])
        sizes["dns_xdp"] = 7_000
        del sizes["dns_xdp_acl"]
        problems = gate.check(sizes)
        self.assertEqual(len(problems), 2)
        self.assertTrue(any("exceeds limit" in p for p in problems))
        self.assertTrue(any("missing" in p for p in problems))


class StackTests(unittest.TestCase):
    def instruction(self, opcode: int, dst: int, src: int, off: int) -> bytes:
        return struct.pack("<BBhi", opcode, (src << 4) | dst, off, 0)

    def test_measures_negative_offsets_conservatively(self):
        code = b"".join(
            [
                self.instruction(0x7B, 10, 1, -8),  # STX stack store
                self.instruction(0x79, 1, 10, -24),  # LDX stack load
                self.instruction(0x07, 1, 0, -400),  # ALU, not memory
                self.instruction(0x7B, 1, 1, -40),  # STX through a copied frame
            ]
        )
        self.assertEqual(gate.stack_depth_from_code(code), 40)

    def test_accepts_limit_and_rejects_over_limit(self):
        okay = self.instruction(0x79, 1, 10, -gate.STACK_LIMIT)
        over = self.instruction(0x79, 1, 10, -(gate.STACK_LIMIT + 8))
        self.assertEqual(gate.stack_depth_from_code(okay), gate.STACK_LIMIT)
        self.assertEqual(
            gate.stack_depth_from_code(over), gate.STACK_LIMIT + 8
        )


if __name__ == "__main__":
    unittest.main()
