# XDP cache

- Apply the [same wire checks](../xdp.md#how-it-works) in both paths.
  Require QR=0, QDCOUNT=1, IN QUERY, ANCOUNT=NSCOUNT=0, no transfers, and either
  ARCOUNT=0 or one clean OPT (v0, DO=0, no options). Check raw QNAME and OPT.
  Bypass TSIG, extra additionals, compression pointers, reserved labels,
  embedded zeroes and malformed trailers. Cache a reply only when it is
  complete (not truncated) and at most 512 bytes.
  IPv6 needs bare UDP. A failed cache tail call passes the packet. Failure
  after resizing or rewriting for IPv6 checksum completion or trimming the
  replayed frame drops the frame.
- Preserve cached AA/RA, SOA, record TTLs and order. Replay the live ID,
  question, RD, CD and advertised OPT size. A replayed frame is trimmed back
  to the stored reply length after removing the copy chunk padding it added;
  pre-existing inbound link-layer padding is not removed. A trim failure after
  resizing drops the frame. A computed-zero IPv4 header checksum is
  written as `0xFFFF`. Isolate hits and refresh leases by
  [view](../views.md#xdp-fast-path).
- Weighted A/AAAA answers (the SQL name weight switch or Nacos `dns.weighted`
  instance metadata) are never written to the XDP cache and always go through
  userspace selection, so a cache hit cannot freeze one selected record.
- Cap positives and referrals at `positive_ttl` when a TTL is available.
  Otherwise use `negative_ttl`, also used for NXDOMAIN and NODATA. Both
  negative cases count as `negative_hit` on replay.
- A cache write never overwrites a live entry in place: concurrent writers
  retire and retry a bounded number of times, and a key that stays contested
  keeps the existing complete value. Cache writes never fail a DNS response.
  A poisoned per-key cache-writer lock is recovered, so cache writes and stale
  retirements keep working instead of panicking.
- `off` passes every expired query. In `stale` mode one leader per
  `refresh_lease_secs` lease refreshes in userspace (racing leaders bounded
  by CPU count). Only leaders count as `expired`. Other replays count as
  `hit` or `negative_hit` plus `stale_hit`. Repeated failures can keep
  stale data in service indefinitely.
