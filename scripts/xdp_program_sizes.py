#!/usr/bin/env python3
"""Guard the static size of each eBPF entry program.

The verifier's processed-instruction budget is the real limit, but a sudden
jump in a program's static instruction count is the earliest sign that inlined
logic is eating it. Limits leave headroom over the recorded hot-path counts.
"""

import argparse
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
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
