# Historical benchmark reports

These reports are dated snapshots recorded on the machine named in each file.
They are kept for methodology and before/after evidence, not as current
performance claims: features added after the report date (views, recursive
resolver, hot reload, tighter XDP admission and RRL rules) are not covered.

| Report | Date | Scope |
|--------|------|-------|
| `userspace-baseline.md` | 2026-10 | Userspace handler baseline |
| `xdp-kernel-hot-path.md` | 2026-12 | XDP admission, ACL/RRL and program sizes |
| `xdp-local-test-report.md` | 2026-11 | XDP local kernel verification |
| `xdp-multithread-report-2026-11-02.md` | 2026-11-02 | XDP multi-thread write path |
| `cpu-affinity-report-2026-11-02.md` | 2026-11-02 | CPU affinity placement |
| `reuseport-perf-report-2026-11-02.md` | 2026-11-02 | SO_REUSEPORT sockets |
| `allocator-ab.md` | 2026-11 | system vs jemalloc A/B |
| `sql-load-report-2026-12-04.md` | 2026-12-04 | SQL lazy/snapshot load |
| `macos-local-test-report.md` | 2026-11 | macOS local test session |
| `sql-weighted-e2e-load-2026-12-30.md` | 2026-12-30 | SQL weighted A/AAAA e2e load across modes |
