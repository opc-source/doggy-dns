# XDP Kernel Fast Path

Doggy-DNS can answer repeated DNS queries **without leaving kernel space**:
an eBPF XDP program attached to a network interface serves cached replies
directly, and only cache misses fall through to the userspace server. Built
with [aya](https://github.com/aya-rs/aya).

Part of [README](../README.md); see also
[configuration.md](configuration.md) and
[architecture.md](architecture.md).

## Requirements

- Linux (the fast path is a no-op stub on other platforms).
- `bpf-linker` on `PATH` plus the nightly toolchain pinned by
  `xdp/rust-toolchain.toml`. `crates/doggy-dns-xdp/build.rs` compiles the eBPF
  program when the binary is built with `--features xdp`; if the build
  environment cannot compile it, a zero-byte placeholder is embedded and loading
  fails at startup with a warning.
- Root (or `CAP_BPF` + `CAP_NET_ADMIN`) to load and attach the program, and a
  bpffs mounted (usually `/sys/fs/bpf`) for the pinned cache map.

## Build & run

```bash
# 1. Build the binary with the fast path (the eBPF program is compiled by build.rs)
cargo build --release --features xdp

# 2. Enable it in the config (see the [xdp] block in docs/configuration.md)
#    [xdp]
#    enabled = true

# 3. Run as root; the interface comes from config / XDP_INTERFACE / auto-detect
sudo RUST_LOG=info ./target/release/doggy-dns config/doggy-dns.toml

# Verify attachment
ip -d link show <iface>        # xdp program appears under "prog"
```

The first query for a name goes through the normal middleware → authority
pipeline and is written into the BPF map on the way out; identical queries within
the TTL are answered by the kernel. The sequence diagram below shows both paths.

## `[xdp]` configuration

| Key | Default | Meaning |
|-----|---------|---------|
| `enabled` | `false` | Master switch; a failed init degrades to running without the fast path. |
| `interface` | `""` | Resolve order: config value → `XDP_INTERFACE` env → default route parsed from `/proc/net/route`. |
| `cache_size` | `65536` | Maximum entries in the kernel cache. Applied when the map is created at load time (`EbpfLoader::map_max_entries`); the eBPF program only declares the default size. A restart reuses the pinned map, so it keeps the capacity it was created with — startup logs a `warn` naming both numbers when they differ. |
| `positive_ttl` | `30` | Upper bound on a positive answer's entry lifetime (answer or referral). A positive reply with no TTL falls back to `negative_ttl`. The replayed record TTLs are not rewritten. |
| `negative_ttl` | `30` | Seconds a cached negative answer (NXDOMAIN or NODATA) is served. Also the fallback TTL when a positive answer exposes none. |
| `refresh_mode` | `"stale"` | `stale`: an expired entry keeps answering while one query per lease is passed to userspace to refresh it. `off`: every expired query is passed, restoring the pre-refresh behaviour. |
| `refresh_lease_secs` | `2` | How long one refresh leader owns an entry, in seconds (`1..=3600`, stale mode only). The lease is written when a leader is elected (at or after expiry) and stored in whole seconds, so it bounds retries — one leader per lease, not one per query. 2 s means a stale Nacos entry (6 s TTL) attempts a refresh every 2 s. |
| `attach_mode` | `"auto"` | `auto`: attach to the interface at startup. `manual`: load only, leaving attachment to an external tool. |
| `hook_mode` | `"auto"` | Which XDP hook the loader requests when it attaches itself. `auto`: let the kernel choose (generic when the driver has no native hook, matching the historical default). `native`: require driver XDP; an interface or kernel without it fails the attach with a startup warning naming the mode and leaves the fast path off (userspace serves). Rejected with `attach_mode = "manual"`, where the loader never attaches. |
| `pin_path` | `/sys/fs/bpf/doggy-dns/dns_cache` | Base path under `/sys/fs/bpf/` without dots. The loader pins the map at `<pin_path>_vN`, where `N` is the build's [`CACHE_FORMAT_VERSION`](../xdp/doggy-dns-xdp-abi/src/lib.rs). Restarts reuse the map when the format matches. An incompatible format starts with an empty map at a new path. |

## How it works

### Runtime architecture

```
        +======================================================================+
        | INGRESS on <iface>   (hook per hook_mode; UDP traffic only)          |
        |                                                                      |
        | ACL PROGRAM `dns_xdp_acl` (attached)                                 |
        |  0  ACL enabled? 0 + bypass_cache -> XDP_PASS (userspace decides)    |
        |                  0 + no bypass    -> tail call by EtherType only     |
        |  1  (enabled) eth / IPv4 or IPv6 / UDP, no fragment? no -> XDP_PASS  |
        |     dport == XDP_CONFIG.dns_port?            no -> XDP_PASS          |
        |     deny trie hit? -> action; else allow trie; else default          |
        |     drop   -> XDP_DROP + acl_dropped                                 |
        |     refuse -> plain query: kernel REFUSED + acl_refused              |
        |     allow  -> IPv4: bpf_tail_call(PROGS, 0);                         |
        |               IPv6: bpf_tail_call(PROGS, 1)                          |
        +----------------------------------------------------------------------+
        | CACHE PROGRAMS `dns_xdp` (IPv4) / `dns_xdp_v6` (IPv6)                |
        |  2  QR=0, QDCOUNT=1, ANCOUNT=NSCOUNT=0?      no -> XDP_PASS          |
        |     opcode QUERY / valid labels / no         no -> XDP_PASS          |
        |     additionals, or one clean OPT (v0, no                            |
        |     options, DO=0)?                                                  |
        |  3  hash the QNAME (word-wise FNV-1a), pack qtype|qclass             |
        |  3b view id = VIEW_V4/VIEW_V6 LPM lookup(source); 0 = default        |
        |  4  DNS_CACHE.get(key)      miss -> XDP_PASS (counted)               |
        |     expired, stale mode: one leader per lease PASSes to userspace,   |
        |                           the rest replay the entry                  |
        |     expired, off mode:   XDP_PASS (counted)                          |
        |  4b kernel RRL charge by masked source and response shape:          |
        |       pass -> replay; log_only verdict -> replay (counted);          |
        |       drop -> XDP_DROP; slip N -> empty TC=1 reply, keeping a clean  |
        |       OPT for an EDNS entry (then step 5)                            |
        |  5  bpf_xdp_adjust_tail, then:                                       |
        |       hit : cached header words + tail after the live question       |
        |             (<= 512 B; a negative tail carries the SOA); TXID,       |
        |             QNAME, RD and CD kept from the query; any chunk          |
        |             padding added by the copy is trimmed; inbound stays      |
        |       pre-resize failure  -> XDP_PASS                                |
        |       post-resize failure -> XDP_DROP (query already rewritten)      |
        |  6  swap MAC/IP/ports, fix lengths; IPv4 rewrites its header         |
        |     checksum incrementally (RFC 1624, zero written as 0xFFFF) and    |
        |     zeroes the UDP checksum (optional for IPv4), then returns XDP_TX |
        |  7  IPv6: bpf_tail_call(PROGS, 2); a failed call drops the frame     |
        +----------------------------------------------------------------------+
        | CHECKSUM PROGRAM `dns_xdp_v6_finish` (IPv6 tail-call target)         |
        |  8  UDP checksum over pseudo-header + header + payload, then XDP_TX  |
        +======================================================================+
             BPF maps     DNS_CACHE  LruHashMap, 65536 entries (both families)
                         XDP_CONFIG Array[1] {dns_port, refresh_mode,
                                              views_enabled, refresh_lease_secs}
                         ACL_CONFIG Array[1] {enabled, default_deny,
                                              deny_action, bypass_cache}
                         ACL_ALLOW_V4 / ACL_DENY_V4  LpmTrie<[u8; 4], u32>
                         ACL_ALLOW_V6 / ACL_DENY_V6  LpmTrie<[u8; 16], u32>
                         VIEW_V4 / VIEW_V6  LpmTrie<[u8; 4|16], u32>
                                            by source; 0 = default view
                         VIEW_KEY_SCRATCH   PerCpuArray[1], LPM key off-stack
                         RRL_CONFIG Array[1] {per-CPU milli-rates, window,
                                              slip, flags, prefix lengths}
                         RRL_BUCKETS PerCpuHashMap<RrlKey, Prefix>
                         RRL_KEY_SCRATCH / RRL_BUCKET_SCRATCH
                                    PerCpuArray[1], build key/value off-stack
                         RRL_EXEMPT_V4 / RRL_EXEMPT_V6  LpmTrie<[u8; 4|16], u8>
                         PROGS      ProgramArray[3] -> dns_xdp, dns_xdp_v6,
                                                      dns_xdp_v6_finish
                         XDP_STATS  PerCpuArray {hit, negative_hit, stale_hit,
                                                  miss, expired, drop,
                                                  acl_refused, acl_dropped,
                                                  rrl_dropped, rrl_truncated,
                                                  rrl_logged}
                         XDP_PENDING PerCpuArray<u32>, the outcome class the IPv6
                                     cache and ACL stages hand to the checksum stage
               kernel reads ^   userspace writes (cache pinned at <pin_path>_vN)
                             |
      miss -> stack -> socket|       ^ hit -> XDP_TX straight to the client
                             v       |
    +======================================================================+
    | USERSPACE doggy-dns (cargo feature "xdp")                            |
    |                                                                      |
    |   UDP :port -> middleware chain -> AuthorityChain                    |
    |                                   (nacos / native / forward / sql)   |
    |   XdpCacheMiddleware.after_request -> DNS_CACHE.insert               |
    |      NoError entry : min(min answer TTL, positive_ttl)               |
    |      NXDomain/NODATA entry: negative_ttl                             |
    |   observability: XDP_STATS poller -> OTLP dns.xdp.queries{result=..} |
    +======================================================================+
```

### First query vs cached query

```mermaid
sequenceDiagram
    participant C as Client
    participant K as dns_xdp (kernel)
    participant U as doggy-dns (userspace)
    participant A as Authority chain
    C->>K: query (miss)
    K->>U: XDP_PASS
    U->>A: middleware -> authority chain
    A-->>U: response + min answer TTL
    U-->>C: reply
    U->>K: insert CacheKey/CacheValue into DNS_CACHE
    C->>K: identical query within TTL
    K-->>C: XDP_TX cached reply (userspace never sees it)
```

### Views

The kernel selects the view itself, from the same catalog userspace compiled
(`VIEW_V4`/`VIEW_V6` LPM tries; a missing key is `default`), and folds the id
into `CacheKey.view_id`, so a hit never crosses views. Seeding, per-view refresh
leaders, the pinned-map layout and purge semantics:
[views.md](views.md#xdp-fast-path).

### Kernel side (`xdp/doggy-dns-xdp-ebpf`)

The numbered path in the runtime diagram above is the whole pipeline: anything
it does not recognise is `XDP_PASS`ed to the network stack untouched. The
programs are separate verifier units (a tail call resets the 1,000,000-instruction
processed budget). The IPv6 checksum is its own tail-call program because a
replay loop and a checksum loop in one program exceed that budget. Details the
diagram leaves out:

- **ACL maps.** `ACL_CONFIG` {enabled, default_deny, deny_action, bypass_cache}
  plus four LPM
  tries (allow/deny × IPv4/IPv6). The bypass switch guarantees userspace
  handling only for packets that begin after it is written; a packet already
  past that read can still observe a table while it is being rebuilt. Deny is
  looked up before allow, matching the
  userspace `deny` → `allow` → `default` order; `::ffff:a.b.c.d` sources use the
  IPv4 tries. A restart reseeds the unpinned maps from `[acl]`.
  Under the ACL writer lock, `set_acl`, reset and a reload baseline update
  disable the filter with `bypass_cache`, rebuild the tries, then enable the
  effective policy. A failed initial write preserves the previous header. A
  later failure keeps both families in userspace and retries the latest policy
  in the background. Reload coordinates ACL, RRL and view maps behind that
  same bypass: an initial bypass failure rejects the candidate before userspace
  publication, and a post-publication rebuild failure keeps the bypass active
  while retrying the latest version in the background. Runtime ACL/RRL
  overrides follow the same keep-bypass-and-retry path.
- **View maps.** `VIEW_V4`/`VIEW_V6` are LPM tries keyed by the parsed source
  address and valued by the view id, seeded from `[[views]]` before attach.
  Selection and normalization: [views.md](views.md#xdp-fast-path). These maps
  are not pinned either: a restart reseeds them. A reload replaces them behind
  the ACL bypass when `[[views]]` changes. The replacement inserts or updates
  every new rule before deleting stale keys: a client keeps matching an old or
  new rule instead of a momentarily missing key that would select `default`,
  while stale more-specific old rules can shadow a new rule until old keys are
  deleted.
- **Kernel refusal.** A query with `QR=0`, `QDCOUNT=1`, `ANCOUNT=NSCOUNT=0`,
  `ARCOUNT=0`, a structurally valid question (valid label lengths and a root
  terminator) and a claimed length of `17`–`271` bytes (a plain query's maximum)
  that fits in the frame is rewritten into `REFUSED` (`QDCOUNT` and the
  question kept, `AN/NS/AR=0`, `AA=RA=0`, opcode/RD/CD preserved). A longer
  claim, EDNS, TSIG, non-zero answer/authority counts, or a malformed header
  or question goes to userspace, which refuses or `FORMERR`s it under the same
  policy. Non-`QUERY` opcodes with that shape are refused too, matching the
  userspace order (its ACL runs before the opcode check). The IPv6 refusal is
  tail-called into the same finish stage that checksums a replayed cache reply,
  so its UDP checksum is recomputed from scratch rather than patched from the
  query's — a query that arrived with a wrong checksum still gets a valid
  reply.
- **Tail calls.** Allowed traffic is tail-called into the cache program for its
  family; a failed tail call returns `XDP_PASS`, so userspace still answers. The
  IPv6 cache program then tail-calls `dns_xdp_v6_finish`: a successful call
  never returns, and a failed one drops the already-rewritten frame rather than
  passing a reply without its checksum.
- **IPv6 replay.** Both families use the same `DNS_CACHE` entries: a cached
  reply is DNS bytes, so an entry written on an IPv4 miss serves an IPv6 query
  and vice versa. The IPv6 cache program applies the same gates and replays the
  same bytes, then swaps the MAC and the two 16-byte addresses, writes the
  IPv6 payload and UDP lengths, and tail-calls the finish program. The UDP
  checksum is mandatory there and covers the pseudo-header, the UDP header and
  the final payload bytes — including the live question's case, not the cached
  question. IPv6 packets whose `next_header` is not UDP (extension headers,
  fragments) go to userspace.

- The cache key is FNV-1a over the QNAME's raw wire bytes (length prefixes
  included, lowercased) plus `qtype`/`qclass`, the question's wire length and a
  shape bit (`0` plain, `EDNS` for one clean OPT); the userspace key builder
  produces the identical hash and length. The shape keeps a plain reply, which
  carries no OPT, out of an EDNS client's replay and vice versa. The key carries
  no address family, so both families share every entry. It also carries the
  selected view id (`0` = `default`), so two views never share an entry; the
  layout and the pinned-map guarantee are in
  [views.md](views.md#xdp-fast-path). The hash runs one
  **little-endian word per eight bytes** — `hash = (hash ^ word) * prime` —
  with the final partial word zero-padded, so the program multiplies once per
  block instead of once per byte. The QNAME is scanned in the same 8-byte
  blocks: a word with no zero byte is lowercased with SWAR shifts and hashed
  whole, and the word that contains the root label's terminator is masked down
  to the bytes before it.
  Frames with fewer than eight bytes left fall back to a byte-at-a-time path
  that assembles the same word.
- A fragmented IPv4 datagram is passed untouched: non-first fragments carry no
  UDP header, and answering a first fragment would reply with the MF/offset
  bits still set.
- Freshness uses `expires_at` against `bpf_ktime_get_ns`, the same monotonic
  clock userspace timestamps with.
- **Stale refresh** (`refresh_mode = "stale"`): an expired entry keeps being
  replayed. The first expired query inside each `refresh_lease_secs` lease
  writes `now + lease` into the entry's `refresh_until_secs` and passes to
  userspace to refresh; every other query in that lease replays the entry and
  counts as a normal `hit` / `negative_hit`. A successful refresh rewrites the
  entry with a zero lease; a failed one leaves the entry alone, so the next
  lease elects another leader. The lease write is deliberately not atomic:
  concurrent CPUs can each elect one leader, which bounds the burst at the CPU
  count rather than the query rate. `refresh_mode = "off"` passes every expired
  query, as before.
- For visibility after SQL commits, see [SQL zones](sql-zones.md#xdp-and-sql-zones).
- A plain query (ARCOUNT=0) or one clean OPT (version 0, no options, DO=0) is
  cacheable. The reply stores the echoed 11-byte OPT and its `FLAG_HAS_OPT`;
  a hit patches the OPT's CLASS to the live client's payload. TSIG, extra
  additionals, EDNS options (ECS, COOKIE, PADDING, ...), DO=1 and version above
  0 are passed to userspace, because their replies are client- or
  version-specific; userspace refuses to store them for the same reason.
- Queries whose class is not `IN` are also passed to userspace, which answers
  `REFUSED`. This keeps a non-IN entry out of the replay path.
- The QNAME is validated label by label per RFC 1035: compression pointers,
  reserved label types, labels past the 255-byte wire bound and labels holding
  an embedded zero byte are passed to userspace. A QUERY with ANCOUNT or
  NSCOUNT non-zero is also passed, and userspace's `xdp_cache_admission` applies
  the same raw QNAME and clean-OPT check to its own cache admission (hickory
  silently accepts some malformed EDNS option bytes).
- Only the standard `QUERY` opcode is replayed. `NOTIFY`, `UPDATE`, `STATUS`
  and reserved opcodes are passed to userspace, which answers `NOTIMP`; a hit
  must not bypass that verdict.
- A hit replays the stored reply. The incoming query's transaction ID and
  question (case included) are untouched, the cached header words at offsets
  2..12 are copied, and the tail is copied from the cached reply at
  `12 + question_len` through `resp_len` in 16-byte chunks (two `u64` moves)
  with a length and bounds check per chunk, capped at 512 bytes; the frame is
  then trimmed by the copy-chunk padding it added, while pre-existing inbound
  link-layer padding is not removed. RD and CD
  always come from the live query: neither is part of the cache key, so the
  cached reply's bits may belong to a different client. For an EDNS entry the
  trailing
  OPT's CLASS is rewritten from the live query before the checksum stage; the
  cache write admitted the entry only when the stored OPT is clean (version 0,
  extended RCODE and flags zero, no options), so every other OPT byte already
  matches. A client whose advertised payload cannot hold the reply is passed to
  userspace instead: the kernel gate compares the live client's raw advertised
  size against the stored reply, while reply sizing and RRL byte accounting
  treat an advertised UDP size below 512 as 512 (RFC 6891), matching the echoed
  response OPT hickory encodes. A NoError negative without an SOA (native's
  `NameExists`) ends exactly at the question, so it has no tail;
  a NODATA or an NXDOMAIN that carries the zone SOA is stored and replayed with
  it, so the cached AA/RA survive as well. A cached reply shorter than the live
  question can only be another name's entry under a hash collision — copying it
  would leave `QDCOUNT=1` above a truncated question — so it is rejected with a
  warning and the query is passed, as is any length outside [17, 512].
- Header rewrite swaps the MAC, IP addresses and ports with `u32`/`u16` moves
  (the 6-byte MAC takes one `u32` and one `u16`), fixes IP total length and UDP
  length, and updates the IPv4 header checksum incrementally (RFC 1624; a
  computed zero is written as `0xFFFF`). The IPv4 UDP checksum is zeroed
  (optional per RFC 768); IPv6 computes a full UDP checksum in its finish tail
  call.
- After `bpf_xdp_adjust_tail` the original query no longer exists, so any later
  failure drops the packet rather than passing a truncated frame upward.
- Failure paths log through `aya-log-ebpf` into the `AYA_LOGS` ring buffer.
  One call site survives: a `warn` for a poisoned cached response length, which
  carries the length and the QNAME hash. Everything else that used to log — the
  ACL stage's missing-config and missing-header branches — was unreachable or
  already handled by `XDP_PASS`, and was removed; aya-log encodes each argument
  as a bounds-checked byte run worth roughly 140 instructions, so a log site
  costs far more than the branch it guards. Post-resize failures drop the packet
  and are counted in `drop` rather than logged, which is why `AYA_LOG_LEVEL=error`
  currently has no call sites. The hot path — hits, misses, TTL expiry and
  non-DNS traffic — stays log-free; per-packet outcomes are counters, not logs.

### Userspace side (`crates/doggy-dns-xdp` + `crates/doggy-dns-runtime/src/xdp/`)

- **`XdpManager`** loads the embedded ELF, hands `DNS_CACHE` and its versioned
  pin path to the loader (`EbpfLoader::map_pin_path`), wraps `XDP_STATS`, writes
  `XDP_CONFIG { dns_port, refresh_mode, views_enabled, refresh_lease_secs }`,
  then loads the program and (in `auto` mode)
  attaches it to the interface using `hook_mode` (`default` for `auto`, driver
  mode for `native`). The loader opens the pin path before creating
  anything: an existing map there is reused — that is how the cache survives a
  restart — and only a missing path is created and pinned. Startup logs which of
  the two happened, and a `warn` if the reused map's type, key size, value size
  or capacity is not what this build asks for; it never refuses to start over a
  mismatch, because the pinned map is working state a restarted node has to come
  up on. The manager must stay alive for the server lifetime — dropping it
  detaches the program, but leaves the pinned map and its entries in bpffs.
- **`XdpViews`** seeds `VIEW_V4`/`VIEW_V6` from the same catalog the handler
  selects with, before the program is attached, so the kernel id and the
  userspace verdict for one client cannot disagree. A failed write aborts
  initialization, which — like any other init failure — logs and leaves the fast
  path off. The view handle stays owned by the manager; a reload rebuilds both
  tries insert-before-delete while the ACL bypass routes new packets to
  userspace: a client keeps matching an old or new rule instead of an early
  missing key, while stale more-specific old rules can shadow a new rule until
  old keys are deleted. A failed
  rebuild keeps the bypass active and is retried like the ACL and RRL tables.
  See [views.md](views.md#xdp-fast-path).
- **`XdpCacheMiddleware`** is appended to the middleware chain on success. In
  `after_request` it caches only `NoError` and `NXDomain` responses that carry
  the serialized reply: a positive entry expires at the smaller of the minimum
  TTL across the answer, authority and additional sections and `positive_ttl`
  (this applies to every positive entry, authoritative or resolver; a positive
  reply that exposes no TTL falls back to `negative_ttl`); a negative entry
  expires at `negative_ttl`. Every written entry starts with
  `refresh_until_secs = 0`; in stale mode the kernel raises that lease when it
  elects a refresh leader, and a successful refresh writes a fresh entry with
  the lease back at zero. (A NODATA is cached as a negative entry: the
  entry is built with `FLAG_NEGATIVE`, so its kernel hit counts as
  `negative_hit`, not `hit`.) The stored reply is replayed as recorded: only
  the entry's deadline
  is capped, so a hit answers with the same RR TTLs as the response that filled
  the entry. A downstream cache can therefore hold a record longer than
  `positive_ttl`, and a hit near the deadline re-advertises the full recorded
  TTL; `positive_ttl` bounds only this cache's own entry lifetime. Expiry uses
  `CLOCK_MONOTONIC` so userspace timestamps share the kernel's `bpf_ktime_get_ns`
  clock. A write that stays contested after bounded retries keeps the existing
  value; other cache write failures are logged and the request still succeeds.
- **Stats**: the program counts `hit` / `negative_hit` / `stale_hit` / `miss` /
  `expired` / `drop` / `acl_refused` / `acl_dropped` / `rrl_dropped` /
  `rrl_truncated` / `rrl_logged` in a per-CPU array. In stale mode a replay of an expired
  entry increments `hit` / `negative_hit` **and** `stale_hit`, so `stale_hit` is
  a subset of the hits; `expired` counts only the refresh leader, so it measures
  elected refreshes rather than stale traffic. A poller snapshots the map every
  `observability.metrics.interval_secs`, converts snapshots to deltas
  (reload-safe: counters that went backwards are treated as a fresh map), and
  exports them as the OTLP metric `dns.xdp.queries`, labelled by result. If
  OTLP metrics are disabled the program still updates the kernel counters but
  userspace does not read or export them (a warning says so at startup).
- **Kernel logs**: `XdpManager` bakes `AYA_LOG_LEVEL` into the program before
  loading and takes the `AYA_LOGS` ring buffer into an `EbpfLogger`. The logger
  must outlive `program.load()` — dropping it closes the map FD and the load
  fails. `kernel_log::spawn_log_flush` then drains the ring buffer into
  `tracing` under the `doggy_dns_xdp::kernel` target. The level defaults to `warn`; `off` and
  `error` are also accepted, and anything else (`info`, `debug`, typos) is
  clamped to `warn` with a startup warning — a match failure must not silently
  raise verbosity.

## Limitations & notes

- **UDP only** — XDP sees inbound UDP queries; TCP/DoT/DoH always go through
  userspace.
- **IPv6 needs a bare UDP next header** — extension headers and fragments go
  to userspace. Cache replay covers both families; the key carries no address
  family, so one entry serves both.
- **Weighted answers bypass the kernel cache** — SQL and Nacos weighted A/AAAA
  answers are never written to or served from XDP, so a hit cannot freeze one
  selected record.
- **A cached reply must fit the frame's tailroom** — `bpf_xdp_adjust_tail`
  cannot grow a packet beyond what the device/mode allows. When a cached reply
  does not fit, the query is passed to userspace and the entry is kept. On
  generic XDP over `lo` this capped DNS payloads at about 320 bytes; native
  XDP on a real NIC has more tailroom. This bounds replay, not what is cached.
- **IPv6 program loading is best-effort** — if the kernel or verifier rejects
  `dns_xdp_v6` or `dns_xdp_v6_finish`, both `PROGS` v6 slots stay empty, the
  IPv4 cache keeps working, and IPv6 is answered by userspace. A startup `warn`
  is the only signal; no counter is exported for this state.
- **Kernel ACL counters are metrics, not MCP state** — `get_runtime_status`
  still reports the userspace `denied`/`dropped` counters only; a denial
  answered in userspace (over-long claim, EDNS, TSIG) counts there, not in
  `acl_refused`.
- **One XDP program per interface** in default mode — a second attach fails
  with `EBUSY`.
- **Only a clean OPT is cacheable** — a plain query or one clean OPT shares the
  cache; anything else is passed to userspace before the lookup. The exact wire
  checks and key shape are in [How it works](#how-it-works) and the
  [XDP cache contract](contracts/xdp-cache.md#xdp-cache).
- **Stale mode can serve past `expires_at` indefinitely** — with
  `refresh_mode = "stale"` the entry keeps answering until a refresh succeeds.
  If userspace is down or the upstream keeps failing, that can last far beyond
  the original TTL, and there is no max-stale bound. The replayed RR TTLs are
  not rewritten, so a stale answer advertises its original full TTL and a
  downstream resolver can re-cache it for that long; negative answers are
  replayed the same way. XDP hits obey the ACL: the ACL stage refuses or drops them before the cache.
- **Cache admission is limited to 512-byte replies** — a response is cached only
  if its actual wire length is ≤512 bytes, including an EDNS reply's 11-byte
  OPT, and the reply is not truncated; larger or truncated answers are served
  from userspace and never cached. In stale mode an uncacheable successful
  refresh retires an expired entry of the same view and question shape.
- **RRL charges cache hits and plain ACL refusals in the kernel** — the entry carries the category
  stamped at write time. One per-CPU row per masked prefix holds five category
  buckets and the next available transmission times for the aggregate response
  and payload limits. Each row costs 184 bytes. The map is created with
  `min(ceil(rrl.max_table_size / CPUs), 16,384, floor(262,144 / CPUs))` rows
  per CPU (at least 1), so it tracks the configured table while capping the
  total across CPUs at 262,144 rows (about 48 MB); a machine with more than
  262,144 CPUs still gets one row per CPU.
  `exempt_clients` is matched against the client's
  own address before the prefix mask, like the userspace `cidr.contains`, so an
  exemption narrower than the prefix length still applies. Over the limit it is
  dropped or rewritten to an empty `TC=1` reply; `log_only` only counts. Kernel
  and userspace tables are separate (their budgets add), the kernel rate is a
  per-CPU approximation, and the bucket map has a fixed non-evicting cap; a new
  prefix that cannot allocate a row falls back to userspace instead of evicting
  an over-limit bucket. A filled table keeps new prefixes on the userspace path
  until rows are dropped: a policy re-enable or `window_secs` change clears the
  table (other policy changes keep rows), as does a restart. The
  category is frozen until the entry expires or `flush_cache` clears it. Policy
  rules: [configuration.md](configuration.md#response-rate-limiting-rrl) and the
  [RRL contract](contracts/admission.md#response-rate-limiting).
- **Keyed by 64-bit FNV-1a hash, not the name itself** — a collision would
  serve another name's answer. The key also carries the question's wire length,
  so a collision additionally needs two names of the same encoded length; that
  narrows the target but does not close it. Acceptable for a private resolver
  cache, worth knowing before exposing it publicly.
- **[Cache purge](../crates/doggy-dns-control/README.md#flush_cache).**
  Per-name deletion matches the FNV64 hash, so a collision can evict another
  name. A full purge snapshots keys and tolerates concurrent evictions
  (`NotFound`). New keys can survive the sweep. Refresh sends no OPT and
  leaves the old entry in place if the new reply exceeds 512 bytes.
- **Query diagnosis does not inspect the kernel map** — [`explain_query`](../crates/doggy-dns-control/README.md#explain_query)
  reports only whether XDP is enabled (`xdp.enabled`), never the kernel cache
  contents or hit/miss state.
- **`cache_size` is fixed when the map is created** — it is applied at load
  time, not resized in place, and a restart reuses the pinned map instead of
  creating a new one. Editing `cache_size` therefore changes nothing until the
  matching pin file is removed. To resize, stop the server, identify the
  exact versioned path for the deployed build, remove only that pin and
  restart. Startup warns if the configured and pinned capacities differ.
- **Answer rotation is frozen by a cache hit** — with `rotate_answers = true`
  (the default), the order that happens to be captured when an entry is written
  is what every hit replays until the entry expires, because the kernel answers
  without consulting userspace. Multi-instance services therefore spread only
  across misses, not across hits. Startup logs one `warn` for this combination.
- Kernel logs are deliberately sparse (`warn`/`error` only, no per-packet
  logging). The missing-config and ACL branches pass silently; the only
  remaining kernel `warn` is for a poisoned cached reply, and full records are
  dropped, never blocking the fast path.

## Development

See [build and test commands](development.md#build-test-bench-coverage).
The standalone eBPF build is for inspection. The binary embeds the ELF
built by `crates/doggy-dns-xdp/build.rs` under `$OUT_DIR/ebpf`.

The BPF map layout (`CacheKey`, `CacheValue`, `XdpStats`, `XdpRuntimeConfig`)
lives in `xdp/doggy-dns-xdp-abi`, which both the eBPF program and
`crates/doggy-dns-xdp` depend on, so the two sides cannot drift apart; the
compile-time size assertions live there too. Bump `CACHE_FORMAT_VERSION` and
update the `PINNED_SEMANTICS` literal when the pinned cache layout or the
meaning of a key or flag changes. The QNAME hash constants and word helpers
(`FNV_OFFSET_BASIS`, `fnv1a_word`, `lower_word`, the SWAR masks) live there as
well. The parse loops stay separate — the userspace key builder assembles the
wire name from a `Name`, the kernel parser hashes packet words in place — but
both fold the same stream with the same code.

[benchmarks/xdp-kernel-hot-path.md](benchmarks/xdp-kernel-hot-path.md) records
the kernel-side measurements: static instruction counts for the whole program
and for the QNAME, copy and header-rewrite loops, the component benchmarks, and
why there is no per-packet runtime number for the XDP program itself.
