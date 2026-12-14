# Resolvers

`native`, `forward` and `recursive` are the three resolver kinds. They are not
zone owners: they sit at the end of the authority chain and serve names no
earlier plugin claims. A zone owner (`nacos`, `sql`) answers first; an overlay
needs a resolver behind it, because it hands every negative to the next plugin
([configuration.md](configuration.md#non-authoritative-overlay-zones)).

Every resolver is `ZoneType::External`: positives and negatives are `AA=0`,
`RA=1`, and the chain advertises `RA=1` on early errors only when at least one
resolver is present.

```mermaid
flowchart LR
    Q[query] --> V[view selected from source] --> A{ACL} --> C{authority chain}
    C -->|zone owner hit| Z[authoritative answer]
    C -->|overlay negative / name outside every zone| R{resolver}
    R -->|native| OS[/etc/resolv.conf]
    R -->|forward| UP[upstream recursive resolver]
    R -->|recursive| ROOT[root servers, iterative]
    C -->|no plugin answers| REF[REFUSED]
```

## Choosing a resolver

| | `native` | `forward` | `recursive` |
|---|---|---|---|
| Upstream | The host's resolver configuration | Explicit servers, listed in config | Root servers, iterative |
| Extra infrastructure | Whatever `/etc/resolv.conf` already points at | One or more recursive resolvers | A root hints file and egress to the roots on 53 |
| Config keys | `cache_size`, `min_ttl`, `max_ttl`, `authoritative` | Adds `upstream` | Adds `roots`, `case_randomization`, `worker_threads`, `max_inflight_lookups` |
| Status | Available | Available | Available behind the `recursor` cargo feature |

- `native` is the zero-config option. It is right when the host already has a
  trustworthy recursor (a local Unbound or `systemd-resolved`, a cloud image's
  management resolver) and you want doggy-dns to inherit it.
- `forward` is the usual production choice when a curated resolver exists: a
  corporate/AD DNS forwarder, a cloud-provided resolver, or a dedicated
  Unbound/Knot Resolver/BIND pair you operate separately.
- `recursive` is for deployments with no trustworthy upstream at all:
  air-gapped networks, or setups where the only DNS process should be
  doggy-dns. It resolves iteratively from the roots itself.

## Shared semantics

All three are backed by Hickory's resolver stack and inherit the same chain
contract:

- **Negatives.** `authoritative = true` (the default) answers an upstream
  `NXDOMAIN`/`NODATA` as the final external answer. `authoritative = false`
  hands the negative to the next plugin instead, so the name is looked up by
  both. A non-negative upstream code such as `REFUSED` is still final either
  way. `forward` and `recursive` carry the upstream SOA, clamped to `max_ttl`
  (both the record TTL and the RDATA MINIMUM); `native` carries none.
- **Failures.** `SERVFAIL` and transport failures stay provisional
  (`Continue(SERVFAIL)`), so a later plugin may still answer; if none does, the
  client gets `SERVFAIL`. They are never negative-cached.
- **Cache.** Each resolver keeps a Hickory response cache bounded by
  `cache_size` entries. `min_ttl`/`max_ttl` clamp positive entries and the
  negative entry (`max_ttl` is also the negative ceiling). The control plane's
  `flush_cache` reaches the `native`/`forward` caches: `clear` drops entries,
  `refresh` re-resolves them in process and bypasses the ACL. The synthetic
  refresh query has no OPT, so an EDNS-shaped XDP entry lives out its own
  deadline. A `recursive` cache is purged only by `flush_cache` `all = true`
  (see [recursive](#recursive)).
- **XDP.** With `[xdp]` on, a resolver's `NoError`/`NXDomain` reply is written
  to the kernel cache like any other cacheable answer, subject to the shape
  rules (plain query or one clean OPT) and the 512-byte cap. A positive entry
  lives `min(smallest answer TTL, xdp.positive_ttl)`; a negative one lives
  `xdp.negative_ttl`. Kernel hits on recursive answers are not RRL-charged.
  See [xdp.md](xdp.md).
- **RRL.** Recursive answers are never RRL-charged, in userspace or in the
  kernel; RRL covers the authoritative UDP surface only.
- **Views.** `native`, `forward` and `recursive` ignore the selected view;
  views apply to `sql` zones ([views.md](views.md)).
- **DNSSEC.** DO is not forwarded in this phase: the chain hands every
  authority `LookupOptions::default()`, so neither resolver requests DNSSEC
  records. A client sending DO=1 gets its OPT echoed back, but the answer
  carries no RRSIG and no AD bit — even if the upstream validated. A
  validating client needs a resolver that terminates DNSSEC itself.

## native

Reads the operating system's resolver configuration at startup
(`Resolver::builder_tokio`), so a change to `/etc/resolv.conf` needs a
restart.

```toml
[[plugins]]
kind = "native"
enabled = true
cache_size = 4096         # entries, default 65536
min_ttl = 10              # seconds, default 10
max_ttl = 300             # seconds, default 300; also caps the negative entry
authoritative = false     # a later resolver owns NXDOMAIN/NODATA
```

- Use it to inherit a host-local recursor without naming servers in config.
- In a container, mount a resolver config or point the host at a recursor;
  an unconfigured `/etc/resolv.conf` is the deployment's failure mode, not
  doggy-dns's.
- Negatives carry no SOA (Hickory's `NameExists` shape). `forward` is the
  better fit when you want the upstream SOA on negative answers.

## forward

Sends queries to the configured servers over UDP and TCP. Each upstream entry
is an `IP` or `IP:port`; the port defaults to 53 and both transports use the
same port. Hickory's name-server pool fails over across the list.

```toml
[[plugins]]
kind = "forward"
enabled = true
upstream = ["10.0.0.53:53", "10.0.0.54:53"]   # at least one; prefer two
cache_size = 8192                            # entries, default 65536
min_ttl = 30
max_ttl = 600                                # also caps the negative entry and SOA TTL
#authoritative = true                        # default; false hands negatives on
```

- **Point it at a recursive resolver.** Forwarding to an authoritative-only
  BIND (or to anything that does not allow recursion from doggy-dns's address)
  answers `REFUSED`, and a non-SERVFAIL code is final — there is no fallback.
- Prefer at least two upstreams; one wedged resolver turns every external name
  into `SERVFAIL`.
- The in-process cache is a second layer in front of the upstream's own. A
  `flush_cache` only clears the doggy-dns side; upstream changes converge on
  the upstream's TTL.
- With multiple upstreams, check the upstream's ACL: it must allow queries from
  every doggy-dns instance.

## recursive

Iterative resolution from the root servers, built on Hickory's `Recursor`. The
plugin kind is `recursive`; the cargo feature that compiles it is `recursor`
(mirroring `hickory-server/recursor`). The feature is off in a plain
`cargo build`, so a config with this kind refuses to start on a binary built
without it (the error names `recursor`). The published container images are
built with it, so the kind is available there once a root hints file is
mounted. Fields and defaults:
[configuration.md](configuration.md#resolvers-native--forward--recursive).

### Requirements

- **A root hints file.** The IANA `named.root` zone fragment: the 13 root
  servers' NS records and their A/AAAA glue. Only the addresses are used; they
  bootstrap the first query, after which the recursor learns current addresses
  from the roots themselves. Follow the distribution's `dns-root-data` package
  rather than maintaining a copy by hand, or mount the file into the container
  and point `roots` at it. A missing, unreadable or address-free file aborts
  startup instead of reaching Hickory's panic on an empty root list.
- **Egress to the roots on UDP and TCP 53.** Networks that only allow egress
  to a designated resolver cannot use this kind; use `forward` there.
- **Memory sized for the cache.** A response cache entry is a full message,
  so 100k+ entries is tens to low hundreds of MiB depending on response sizes.
  Size `cache_size` together with the container limit; the cache is LRU and
  degrades gracefully.

### Concurrency and execution

- **`max_inflight_lookups` (default 1024)** bounds concurrent recursions per
  plugin. The permit is taken with `try_acquire`, never queued: a query over
  the cap is answered `SERVFAIL` immediately (`Continue`, so a later plugin
  could still answer; at the end of the chain the client sees `SERVFAIL`).
  Load is shed instead of waiting, so a recursion storm cannot grow memory or
  latency for callers that are already served.
- **A 20-second deadline covers one lookup.** The deadline, not the
  fixed upstream bounds
  ([configuration.md](configuration.md#recursive-resolver-bounds)), caps how
  long one permit can be held; a timeout is a provisional `SERVFAIL` and
  releases the permit.
- **`worker_threads` picks the execution mode.** Unset (the default) runs
  recursion on the DNS worker runtime next to the authoritative path: no extra
  threads, but a recursion storm competes with SQL/Nacos/zone answers. Set to
  N, it builds a dedicated N-thread pool named `doggy-dns-recursive` for this
  plugin, so recursion cannot starve authoritative serving (at the cost of N
  threads, parked when idle). One thread already provides that isolation;
  more add headroom only when recursion is CPU-bound, such as against fast
  local or anycast upstreams — a lookup waiting on a remote server holds no
  worker, so under an upstream-RTT-bound load leaving it unset is usually
  cheapest. `cpu_affinity` does not apply to that pool. Multiple recursive
  plugins each get their own pool and all report under the one
  `recursive` runtime-metrics label.
- **No cross-runtime reuse.** A recursor instance is driven only on the handle
  it was built for, including the probe and every `clear all` rebuild's probe.
  The recursion itself never runs on the management runtime: `flush_cache`
  `strategy = "refresh"` does await `resolve_in_process` on the management
  runtime, so a refresh waits for its lookup (under the same 20 s deadline)
  while `/healthz`, `/readyz`, XDP polling and shutdown stay responsive.

### Security notes

- **`case_randomization` defaults to true** (Hickory's own default is false).
  It randomizes the case of the QNAME on the wire (DNS 0x20 encoding) and
  requires the reply to echo that exact case, adding name-derived entropy to
  the transaction ID and source port against off-path spoofing. A server that
  lowercases the question fails the check with a hard error — set the field to
  `false` if a zone's authoritative servers are not 0x20-compliant.
- **Recursion entry is gated by `[acl]`** like every other query. Restrict it
  to internal clients; an open recursor is an amplifier. The ACL runs before
  the chain, so `drop`/`refuse` decisions happen before any root traffic.
- **DNSSEC validation is out of scope.** The recursor is built
  security-unaware, matching the chain's current DO handling. A validating
  recursor is a separate contract.
- **Query filters are pinned.** The recursor keeps Hickory's recommended
  `deny_server` set (loopback, RFC 1918, CGNAT, link-local, multicast, ...),
  so resolution never queries a private or special-use address; QNAME
  minimization stays `Strict`, EDNS payload is 1232, and opportunistic
  encryption is off. These are constants, not config. The compatibility
  consequence: a public zone whose authoritative servers live in private
  address space cannot be resolved recursively — serve such a partition from a
  zone plugin (`sql`/`nacos`) or through `forward` instead.

### Operational notes

- **The probe is a readiness signal, not a warm-up.** After the DNS port is
  bound, each recursive plugin resolves `. NS` once and retries with backoff
  (1 s doubling to a 60 s cap) until it succeeds. It does not shorten the first
  client lookup: `ns_pool_for_name` starts at the TLD, so the root answer is
  not reused. The state is reported as `/readyz`'s `recursive[<i>]` block
  (`pool`, `workerThreads`, `primed`, `lastError`, `lastSuccessAgeSecs`), and
  `/readyz` reports rather than judges. A probe counts against
  `max_inflight_lookups`; a full cap delays the probe instead of failing it.
- **`flush_cache` coverage.** Hickory's `Recursor` exposes no cache purge, so
  the plugin keeps the instance behind an `ArcSwap` and rebuilds it on
  `clear all`; the new instance resets the probe and re-probes. A name-scoped
  `clear` or `refresh` deliberately leaves this cache alone: entries live out
  their TTL, and a refresh re-resolves through the existing cache. The layer
  is therefore not listed in `resolvers_flushed` for a name-scoped call, but
  it is for `all`. If a name must be re-resolved immediately, use `clear all`
  (which drops the whole recursive cache).
- **No view dimension.** Like `native`/`forward`, the selected view is ignored.
- **XDP.** Cached recursive answers are replayable from the kernel like any
  other entry, but XDP never performs recursion; a miss always reaches
  userspace.

## Topologies

**Existing corporate/cloud resolver** — the cheapest forward: no extra process.

```mermaid
flowchart LR
    C[clients] --> D[doggy-dns<br/>authoritative zones + forward]
    D --> R[corporate / cloud recursive resolver]
```

**Dedicated recursor** — run Unbound or Knot Resolver (two instances) and
forward to it. Better isolation and battle-tested validation; the recursor
should have no knowledge of the internal zones.

```mermaid
flowchart LR
    C[clients] --> D[doggy-dns<br/>authoritative zones + forward]
    D --> R1[recursor A]
    D --> R2[recursor B]
```

**Built-in recursion** — one process, no upstream trust.

```mermaid
flowchart LR
    C[clients] --> D[doggy-dns<br/>authoritative zones + recursive]
    D --> ROOTS[root servers, iterative]
```

Anti-patterns:

- Forwarding to an authoritative-only server: external names answer `REFUSED`.
- A single upstream, or an upstream ACL that does not admit the doggy-dns
  instances.
- Enabling `recursive` without an internal-only `[acl]`, or on a network with
  no egress to the roots.
- Expecting DNSSEC validation from any resolver kind; that is not implemented
  end to end.

## Observability and control

- `forward` and `recursive` emit a span per lookup (`dns.forward` /
  `dns.recursive`); `native` relies on the query log. Attributes, the
  `recursive[<i>]` `/readyz` signal and a dedicated pool's
  `tokio.runtime.name = "recursive"` series are in
  [observability.md](observability.md#traces) and
  [observability.md](observability.md#metrics).
- Upstream negatives log at `debug`; failures at `warn` with the response code.
- `flush_cache` applies to the resolver caches (a `recursive` cache only to
  `clear all`); `set_acl`/`set_rrl`/`reset` apply chain-wide (RRL still never
  charges recursive answers). See
  [configuration.md](configuration.md#control-plane).
