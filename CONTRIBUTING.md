# Contributing

Read [AGENTS.md](AGENTS.md) first: it indexes the Behavior Contract in
[docs/contracts](docs/contracts), the source of truth for request handling,
response flags, caching, rate limiting and control-plane semantics.
[docs/development.md](docs/development.md) is the authority for commands, CI and
test layout.

## Changing behavior

1. Update the contract bullet in the owning `docs/contracts/*.md` file (and
   `AGENTS.md` for a cross-cutting rule) plus the linked `docs/*.md` when a
   guarantee changes.
2. Add or update a pinning test for the same guarantee in the owning crate.
3. Run the gate from `docs/development.md`:
   `cargo fmt --all -- --check`,
   `cargo clippy --all-features --all-targets -- -D warnings`,
   `cargo test --workspace`, and `cargo bench --no-run --workspace`.
4. Linux-only XDP changes also need the kernel suites described under
   [XDP kernel tests from macOS](docs/development.md#xdp-kernel-tests-from-macos)
   or the XDP CI workflow.

## Scope and style

- Keep one change set to one concern (correctness, performance, simplification
  or docs); do not mix unrelated refactors.
- Prefer deleting dead code and single-implementation abstractions. Share
  semantics only when at least two call sites duplicate them.
- Hot-path code avoids per-request allocations, clones and repeated parsing;
  justify performance changes with a mechanism or a same-runner benchmark.
- Comments explain why, not what, and do not reference PR or issue numbers.

## History

Historical design specs and implementation plans live under
[docs/superpowers](docs/superpowers); keep new ADR-style decisions in the PR
description or a dated spec there.
