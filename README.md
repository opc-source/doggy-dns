# Doggy-DNS

狗狗 DNS，可以 DaemonSet 或中心化权威部署，作为本地代理也完全冇问题。试试 AI Coding 有多强，一天做了在以前应该需要一两个月的事，作者水平不够而它拔高了所有技术能力。几乎所有代码由 AI 生成，只小改了些字符！！！

A Rust-based service discovery DNS server built on [hickory-dns](https://github.com/hickory-dns/hickory-dns), inspired by CoreDNS's plugin architecture. Resolves service names from registries like Nacos to IP addresses via standard DNS queries.

> **能力范围**：DaemonSet、中心化、节点本地部署都成立。作为权威服务器，本域应答
> 语义正确（答案与负应答 `AA=1` 带 zone SOA、委派带 glue、域外 `REFUSED`，
> UDP/TCP/DoT/DoH）。但它不是公网 primary：`AXFR`/`IXFR` 拒绝，`NOTIFY`/`UPDATE` 回
> `NOTIMP`，含 DNSSEC RRset 的 zone 拒答（不签名），无 TSIG。
> 开 XDP 后 zone 变更要等一个内核缓存条目生命周期才可见。

## Architecture

```
                          DNS Query (UDP/TCP/TLS/HTTPS)
                                      |
                                      v
                           +--------------------+
                           |  DoggyDnsHandler   |
                           +--------------------+
                                      |
                    +-----------------+-----------------+
                    |                                   |
                    v                                   v
             Middleware Chain                     Authority Chain
             (before / after)                   (sequential lookup)
                    |                                   |
          +---------+---------+           +-------------+-------------+
          |                   |           |             |             |
          v                   v           v             v             v
      Logging            Metrics        Nacos         Native       Forward        SQL
    Middleware          Middleware    Authority     Authority      Authority     Authority
```

Queries pass the middleware chain, then the authority chain (the first `Break`
wins; a `Continue` is kept only as a fallback, and an all-`Skip` chain answers
`REFUSED`), then the middleware chain again on the way out. Details — dependency
graph, plugin axes, Nacos integration, protocol ports, log events — in
[docs/architecture.md](docs/architecture.md).

```
doggy-dns/                    # Binary entrypoint
  crates/
    doggy-dns-basic/          # Config types, loading & validation (serde/toml/anyhow only)
    doggy-dns-plugin/         # Plugin traits, authority chain, built-in authorities
    doggy-dns-core/           # Server runtime, handler, middleware (config re-exported from basic)
    doggy-dns-nacos/          # Nacos service discovery backend
    doggy-dns-sql/            # Read-only SQL zones: SQLite, PostgreSQL, MySQL; lazy or snapshot
    doggy-dns-observability/  # OTLP logs/metrics/traces/profiles export
    doggy-dns-control/            # Node-side service control plane (MCP tools + health probes)
    doggy-dns-testutil/       # Dev-only wire builder, capturing handler and zone mocks
    doggy-dns-xdp/            # Optional XDP kernel fast path (feature = "xdp", Linux only)
  xdp/                        # eBPF program (separate workspace, target bpfel-unknown-none)
```

## Features

- **Service discovery**: Nacos (`<service>.<zone>.`; group/namespace are client
  config), OS system resolver (hosts file first), and explicit upstream
  forwarding, each optionally scoped to a `zones` list and chained by config
  order.
- **Authoritative SQL zones**: `kind = "sql"` serves zones from a read-only
  SQL database (SQLite, PostgreSQL 15+, MySQL 8.4, picked by `database_url`;
  wildcards, CNAME chasing, delegations with glue, negative TTLs),
  with a bounded per-zone cache, singleflight, serve-stale, and serial-driven
  invalidation, or with `zones.load_mode = 'snapshot'` as a whole zone loaded
  into memory and refreshed when its serial moves, when an unloaded zone is
  installed, or on a backoff retry. A zone can be an
  **overlay** (`zones.authoritative = 0`) that hijacks the names it knows and
  leaves the rest to later plugins.
  → [docs/sql-zones.md](docs/sql-zones.md)
- **Views**: BIND-style client-region views let one SQL zone answer different
  records per source address, over a `default` baseline, with per-view caching
  in userspace and in the XDP fast path.
  → [docs/views.md](docs/views.md)
- **Protocols**: UDP/TCP on the configured port; DoT (853) and DoH (443,
  `/dns-query`) when `[server.tls]` / `[server.https]` are enabled.
- **OTLP observability**: logs/metrics/traces on by default, CPU profiles opt-in;
  presets for OpenObserve, OTel Collector, Vector. → [docs/observability.md](docs/observability.md)
- **Runtime ACL**: `[acl]` allow/deny/default policy for all DNS protocols,
  replaceable at runtime through the MCP `set_acl` tool (process state, not
  persisted). With `[xdp]` on, UDP IPv4/IPv6 is filtered in the kernel before
  the cache: `drop` becomes `XDP_DROP` and a plain query is answered `REFUSED`
  in the kernel; EDNS/TSIG and malformed UDP still reach userspace.
  → [docs/configuration.md](docs/configuration.md#acl)
- **Response Rate Limiting**: opt-in `[rrl]` token buckets keyed by masked
  client prefix and response category (positive/NODATA/NXDOMAIN/referral) for
  authoritative UDP answers, with `slip` truncation and a `log_only` tuning
  mode, replaceable at runtime through `set_rrl`. With `[xdp]` on, cache hits
  are charged by the kernel from the same policy (per-CPU approximation); the
  kernel and userspace tables keep separate budgets.
  → [docs/configuration.md](docs/configuration.md#response-rate-limiting-rrl)
- **Service control plane**: one HTTP listener with selectable endpoints —
  MCP tools at `/mcp` (`get_status`, `list_plugins`, `get_config`,
  `get_runtime_status`, plus the `set_log_level`, `flush_cache`, `set_acl` and
  `set_rrl` runtime controls), and unauthenticated `/healthz` and `/readyz`
  probes.
  → [crates/doggy-dns-control/README.md](crates/doggy-dns-control/README.md)
- **XDP fast path** (optional, Linux): answers cached DNS queries in the kernel
  via an aya eBPF program; an expired entry keeps serving while one query per
  `refresh_lease_secs` lease refreshes it (`refresh_mode = "stale"`).
  → [docs/xdp.md](docs/xdp.md)
- **Optional jemalloc allocator** (Linux/glibc and macOS, feature `jemalloc`,
  off by default): on the forward path with a warm resolver cache it measured
  +13% QPS and −15% CPU per query on Linux aarch64, and ≈ parity (~+1%, within
  the run-to-run spread) on macOS aarch64.
  → [docs/benchmarks/allocator-ab.md](docs/benchmarks/allocator-ab.md)

## Configuration

TOML-based; default path `config/doggy-dns.toml` (or pass as CLI arg). Minimal
working config:

```toml
[server]
listen_addr = "0.0.0.0"
port = 15353
worker_threads = 1

[middleware]
logging = true

# Plugins are evaluated in order; first Break wins, Continue is a fallback.
# At least one plugin must be enabled, or the server refuses to start.
# native answers upstream NXDOMAIN/NODATA by default; set authoritative = false
# to hand them to a later plugin (with none, unknown names answer REFUSED).
[[plugins]]
kind = "native"
enabled = true
```

Full reference (TLS/HTTPS, observability, Nacos, remote config, MCP):
[docs/configuration.md](docs/configuration.md).

## Quick Start

```bash
cargo build --release
./target/release/doggy-dns config/doggy-dns.toml

# Debug logging
RUST_LOG=doggy_dns=debug ./target/release/doggy-dns config/doggy-dns.toml

# Query it
dig @127.0.0.1 -p 15353 www.google.com A
dig @127.0.0.1 -p 15353 user-service.nacos.local A

# Tests / benchmarks / coverage
cargo test --workspace
cargo bench --workspace
cargo tarpaulin --config tarpaulin.toml
```

## Documentation

| Doc | Contents |
|-----|----------|
| [docs/architecture.md](docs/architecture.md) | Dependency graph, request flow, plugins, Nacos, protocols, log events |
| [docs/configuration.md](docs/configuration.md) | Full TOML reference, validation rules, MCP |
| [docs/sql-zones.md](docs/sql-zones.md) | SQL zones: schemas, read-only access, writer contract, availability |
| [docs/views.md](docs/views.md) | Client-region views: config, selection, merged reads, writer contract, XDP cache, control plane |
| [docs/resolvers.md](docs/resolvers.md) | Resolver kinds (`native`/`forward`/`recursive`): choosing one, shared semantics, topologies |
| [docs/observability.md](docs/observability.md) | OTLP signals, backend presets, metrics/traces/profiles, troubleshooting |
| [docs/xdp.md](docs/xdp.md) | XDP kernel fast path: build, enable, how it works, limits |
| [docs/benchmarks/allocator-ab.md](docs/benchmarks/allocator-ab.md) | Local system-vs-jemalloc A/B: method, numbers, caveats |
| [docs/deployment.md](docs/deployment.md) | Container images, ghcr publishing, image smoke test, Docker/podman & Kubernetes deployment |
| [examples/deploy/README.md](examples/deploy/README.md) | Ready-to-edit manifests for two topologies: `daemonset/` (node-local proxy, userspace + XDP) and `authoritative/` (centralized deployment over a shared SQL database) |
| [docs/development.md](docs/development.md) | Build/test/bench commands, coding rules, CI, test & benchmark structure, dependencies |
| [AGENTS.md](AGENTS.md) | Behavior contract and guidance for AI coding agents |

## Roadmap

- [ ] Kubernetes service discovery (`kube-rs` / `k8s-openapi`)
- [ ] etcd backend (`etcd-rs`)
- [ ] Redis backend (`redis-rs`)
- [x] SQL zone sources via SQLite, PostgreSQL and MySQL (`sqlx`; `kind = "sql"`, read-only)
- [ ] Config hot-reload via Nacos config service (watcher implemented, wiring pending)
- [x] OTLP/gRPC export (HTTP/protobuf is supported today)
- [x] Multi-target OTLP fan-out (use a Collector/Vector today)

## License

[Apache License Version 2.0](LICENSE)

## Acknowledgement

- Inspired by DNS-F from Alibaba and [CoreDNS](https://coredns.io)
- Built on [hickory-dns](https://github.com/hickory-dns/hickory-dns)
