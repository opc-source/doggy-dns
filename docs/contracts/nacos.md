# Nacos zone owner

- Every Nacos plugin, including a disabled entry, requires explicit nonblank
  `server_addr`, `namespace` and `group`. The client and MCP use the configured values.
  Optional `username`/`password` enable SDK HTTP login auth; they are accepted
  only as a non-blank pair, are resolved through environment expansion, and a
  change requires a restart. The config pair is required to activate the SDK
  auth plugin; setting only `NACOS_CLIENT_USERNAME`/`NACOS_CLIENT_PASSWORD`
  does not enable auth.
- Constructing the Nacos SDK client (ConfigService or NamingService) is
  bounded to 10 s; a timeout fails the client build instead of holding it
  indefinitely.
- Match the longest zone suffix. Everything above it is the service name.
  Group and namespace are client settings. Use the SDK naming cache as the
  source of truth; a derived parsed-instance memo is allowed only while bound
  to the exact SDK snapshot and the subscription ledger, and must be dropped
  with an unsubscribed or failed attempt. Serve A/AAAA, with apex SOA/NS from
  config. Prefer healthy enabled instances; when none is healthy and enabled,
  fall back to every parseable instance in the snapshot.
- Unknown service or confirmed empty instance list gives `NXDOMAIN`. A known
  service lacking the type or family gives `NODATA`. Overlay negatives `Skip`.
  A cache miss alone proves neither. Failed or timed-out lookups give `SERVFAIL`.
- Weighted A/AAAA answers are opt-in per service through instance metadata: when
  any usable instance has `dns.weighted = "true"`, return every candidate of the
  queried family with its Nacos instance weight. Convert weights to fixed 0.001
  units (positive values round to at least 1; invalid or non-positive values are
  0). Weight 0 never wins; an all-zero family answers `NODATA`. Evaluate the
  flag only on the usable set (healthy enabled instances, or the parseable
  fallback). Non-address queries stay `NODATA`. Weighted answers follow the
  authoritative/overlay class rules, keep `max_ttl`, and bypass the XDP cache.
- Subscribe in the background once a name is first answered or a cache probe
  reserves its ledger slot; never block the query path on subscription.
  Deduplicate pending and subscribed names. Record success only after
  registration succeeds.
- Cap the subscription ledger at `max_subscriptions` (default 65536) names.
  A name whose SDK unsubscribe is still in flight keeps its slot until that
  call finishes. Cache probes may trigger an SDK subscription only after
  reserving a ledger slot; once full, skip cache reads and subscriptions for
  new names and confirm them with the server per query. A probe stays
  unconfirmed until a cache hit or server answer backs it; only confirmed names
  use the client-cache path.
- Sweep the ledger every 60 s and unsubscribe names idle for 15 min (no query
  touches them; touch timestamps update at most once per sweep interval and
  that interval is added as grace), retiring each name while unsubscribe is in
  flight, at most 64 names per sweep so a large idle ledger does not hold every
  slot retiring at once; a later query confirms and subscribes it again. Skip
  the sweep until the ledger holds more than a quarter of `max_subscriptions`,
  and while Nacos is failing (the failure streak is at or past the backoff
  threshold, until a success resets it).
- During startup outages use the disk-loaded cache. During backoff, only a name
  whose subscription is already active may read the client cache; any other name
  fails fast with `SERVFAIL` without arming a subscription or asking the
  registry. Allow 3 s per instance lookup and 50 ms per cache-only read. Three
  consecutive failures trigger 30 s of backoff. See
  [lookup paths](../architecture.md#nacos-integration)
  and [subscription rules](../configuration.md#nacos-subscription).
- `explain` is read-only: it reports the matched zone and the decision
  derivable from local cached evidence (plain/weighted positive, NODATA,
  NXDOMAIN, overlay-skipped negative or failure) with cache hit/miss state
  where available. It never touches ledger timestamps, arms subscriptions or
  contacts Nacos; without local evidence it reports `cache_miss` instead of a
  verdict.
