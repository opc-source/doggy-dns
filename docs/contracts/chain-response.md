# Chain and response model

- Every plugin, including a disabled one, requires a unique, case-sensitive,
  nonblank `name`. Use `kind[name]` for authority and control-plane labels.
- Plugins are evaluated in `[[plugins]]` order. Each entry is first matched
  against its `zones` set (label suffix; empty means every name for a resolver);
  a name outside it is `Skip`, never a side effect of the entry. The first
  `Break` wins, the first `Continue` is the fallback, and an all-`Skip` chain
  answers `REFUSED`. Config order is the only precedence: put a specific zone
  before a catch-all.
- `authoritative` is a plain bool defaulting to `true` on every kind. For a zone
  owner, `false` makes it an overlay; for a resolver, `false` hands
  `NXDOMAIN`/`NODATA` to the next plugin.
- A `native` entry reads the daemon host's `/etc/hosts` before its system
  resolver (`use_hosts_file = Always`); the file is read once at startup, and
  its records keep hickory's fixed TTL. A `forward` entry never reads hosts
  (`Never`).
- `AuthorityResponse` fixes AA/RA:
  - `Answer`: `AA=1`, `RA=0`; answers plus additionals.
  - `Negative`: `AA=1`, `RA=0`; a response code plus the zone SOA fixed when the
    adapter was built.
  - `ChainedNegative`: the same flags and SOA as `Negative`, with the CNAMEs
    in the answer section counted by middleware.
  - `Referral`: `AA=0`, `RA=0`; NS in the authority section and glue in the
    additional one.
  - `Overlay`: `AA=0`, `RA=1`; a non-authoritative zone owner's positive answer.
  - `Weighted`: authoritative `AA=1`, `RA=0`; a non-authoritative owner is
    converted to an overlay (`AA=0`, `RA=1`). One positive-weight record is
    selected per response before emission from the trailing A/AAAA RRset after
    `start`; weighted answers bypass the XDP cache.
  - `External`: `AA=0`, `RA=1`; a native/forward/recursive lookup in hickory's
    shape. An upstream response keeps its response code; truncation is decided
    by doggy-dns for the client.
- Failures stay on the `Err` channel, which has no class:
  `AuthorityHandler::is_authoritative_for(name)` decides AA/RA there. A response
  whose send fails is replaced by `SERVFAIL` in the failed response's class.
- Overlay: positives and referrals `Break`; `NXDOMAIN`/`NODATA`/empty `Skip`; a
  backend failure is `Continue(SERVFAIL)`. An overlay implies a resolver after
  it — with none, an unknown name ends as `REFUSED`. It never answers from a
  negative cache.
- Resolvers: native/forward/recursive negatives are final by default (`Break`,
  `AA=0`/`RA=1`). `forward` and `recursive` carry the upstream SOA clamped to
  `max_ttl`; `native` carries none. `forward` delegates CNAME handling to
  Hickory. It never probes for aliases or rebuilds missing links.
  Transport failures and upstream `SERVFAIL` yield provisional
  `Continue(SERVFAIL)`. With `authoritative = false` a negative
  `Skip`s; a non-negative upstream code (for example `REFUSED`) is still final. An
  authoritative zone owner's backend failure is a final `SERVFAIL`.
