# Changelog

All notable changes are recorded here. Versions follow release tags (`vX.Y.Z`).

## Unreleased

### Fixed

- XDP cache writes never overwrite a live map value in place (`BPF_NOEXIST`
  with retirement retry), including `refresh_mode = "off"`.
- Replies larger than 512 bytes or truncated are never cached; a cached EDNS
  entry always ends with the clean OPT the kernel patches.
- Signed TSIG queries are refused before middleware instead of being answered
  without a TSIG record.
- Under a Nacos configuration source, SIGHUP re-reads the remote document
  instead of failing on the local bootstrap.
- Reload phases, MCP reload waits and kernel policy writes are time-bounded;
  `expected_generation` is rechecked before publication and a changed
  generation reports `superseded`.
- Configuration gauges read live state, `lkg.age` starts from the persisted
  LKG `applied_at`, and dry-run outcomes are counted in `dns.config.reload`.

### Changed

- Snapshot SQL RRsets are shared as `Arc<[Record]>` and negative SOAs are
  precomputed per zone.
- Lazy cache per-epoch statistics are maintained incrementally instead of
  scanning the LRU under its lock; the SQL reload barrier covers metadata
  rounds only.
- The kernel RRL bucket capacity follows `ceil(rrl.max_table_size / CPUs)`.
- XDP admission parsing is shared from `doggy-dns-xdp-abi` in userspace.
- User-facing reload, observability and XDP docs match the behaviour above.
