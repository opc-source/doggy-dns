# Recursive resolver

- `kind = "recursive"` exists only in a binary built with the `recursor` cargo
  feature (published images include it); a plain build fails at startup with an
  error naming the feature. It needs `roots`, an IANA root hints file; a
  missing, unreadable or address-free file aborts startup.
- One lookup has a fixed 20 s deadline: the in-flight recursion is aborted and
  the query answers provisional `SERVFAIL` without waiting for cleanup.
  The child keeps the permit until it exits. `max_inflight_lookups` (default
  1024) is a non-queuing cap — a lookup over it answers `SERVFAIL` immediately.
  An empty upstream answer is NODATA (`NameExists`), never a cached positive.
- A failed delegation (`ForwardNS`) is provisional like `SERVFAIL`. DO is not
  forwarded and nothing is validated locally, so an answer carries no RRSIG or
  AD. XDP may replay a cached recursive answer but never recurses, so a miss
  reaches userspace.
- The `. NS` probe starts after the DNS port is bound and retries with backoff.
  It is a readiness signal only, never a warm-up or a gate on serving. Fields:
  [configuration.md](../configuration.md#resolvers-native--forward--recursive);
  behavior: [resolvers.md](../resolvers.md#recursive).
