#!/usr/bin/env python3
"""Guard the static size of each eBPF entry program.

The verifier's processed-instruction budget is the real limit, but a sudden
jump in a program's static instruction count is the earliest sign that inlined
logic is eating it. Limits leave headroom over the recorded hot-path counts.
"""

import argparse
import struct
import subprocess
import sys
from pathlib import Path

# Static instructions (symbol size in bytes / 8) allowed per XDP entry point.
LIMITS = {
    "dns_xdp_acl": 3_500,
    "dns_xdp": 6_500,
    "dns_xdp_v6": 7_000,
    "dns_xdp_v6_finish": 4_500,
}


STACK_LIMIT = 512


def elf_sections(data):
    """Return (name, flags, offset, size) for every section of a little-endian ELF64 file."""
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
        return None
    shoff = struct.unpack_from("<Q", data, 0x28)[0]
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", data, 0x3A)
    if shentsize < 64 or shnum == 0 or shstrndx >= shnum:
        return None
    headers = []
    for index in range(shnum):
        base = shoff + index * shentsize
        if base + 64 > len(data):
            return None
        name, _typ, flags, _addr, offset, size = struct.unpack_from("<IIQQQQ", data, base)
        headers.append((name, flags, offset, size))
    _str_name, _flags, str_offset, str_size = headers[shstrndx]
    if str_offset + str_size > len(data):
        return None
    strings = data[str_offset : str_offset + str_size]
    sections = []
    for name_offset, flags, offset, size in headers:
        end = strings.find(b"\0", name_offset)
        if end == -1 or offset + size > len(data):
            return None
        name = strings[name_offset:end].decode("ascii", "replace")
        sections.append((name, flags, offset, size))
    return sections


def elf_exec_sections(data):
    """Borrowed executable sections of a BPF ELF object (`.text` and per-program sections)."""
    sections = elf_sections(data)
    if sections is None:
        return None
    executable = [
        (name, data[offset : offset + size])
        for name, flags, offset, size in sections
        if flags & 0x4
    ]
    return executable or None


def stack_depth_from_code(code: bytes) -> int:
    """Largest negative memory offset in eBPF machine code.

    BPF stack frames are addressed with negative offsets. Treating any
    negative-offset load/store as stack use, regardless of base register, is
    conservative and also catches a frame pointer copied out of r10.
    """
    depth = 0
    for offset in range(0, len(code) - 7, 8):
        opcode, _regs, off = struct.unpack_from("<BBh", code, offset)
        if opcode & 0x07 in (0x01, 0x02, 0x03) and off < 0:
            depth = max(depth, -off)
    return depth


def parse_symbols(text: str) -> dict[str, int]:
    sizes = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) < 8:
            continue
        name = parts[7]
        if name not in LIMITS:
            continue
        try:
            size = int(parts[2])
        except ValueError:
            continue
        sizes[name] = max(sizes.get(name, 0), size // 8)
    return sizes


def check(sizes: dict[str, int], limits: dict[str, int] = LIMITS) -> list[str]:
    problems = []
    for name, limit in limits.items():
        count = sizes.get(name)
        if count is None:
            problems.append(f"missing eBPF entry symbol {name}")
        elif count > limit:
            problems.append(f"{name}: {count} instructions exceeds limit {limit}")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("elf", type=Path, help="compiled doggy-dns-xdp-ebpf binary")
    args = parser.parse_args()
    result = subprocess.run(
        ["readelf", "-sW", str(args.elf)],
        check=True,
        capture_output=True,
        text=True,
    )
    sizes = parse_symbols(result.stdout)
    for name in LIMITS:
        print(f"{name}: {sizes.get(name, 'missing')} instructions")
    problems = check(sizes)
    elf = args.elf.read_bytes()
    sections = elf_exec_sections(elf)
    if sections is None:
        problems.append("missing executable section for the stack depth check")
    else:
        depth = max(stack_depth_from_code(code) for _name, code in sections)
        print(f"stack depth: {depth} bytes")
        if depth > STACK_LIMIT:
            problems.append(f"stack depth {depth} exceeds limit {STACK_LIMIT}")
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
