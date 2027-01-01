# Doggy-DNS

狗狗 DNS，可以 DaemonSet 或中心化权威部署，作为本地代理也完全冇问题。试试 AI Coding 有多强，一天做了在以前应该需要一两个月的事，作者水平不够而它拔高了所有技术能力。几乎所有代码由 AI 生成，只小改了些字符！！！

A Rust-based service discovery DNS server built on [hickory-dns](https://github.com/hickory-dns/hickory-dns), inspired by CoreDNS's plugin architecture. Resolves service names from registries like Nacos to IP addresses via standard DNS queries, and can also serve authoritative SQL zones.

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
             (before / after)              (Nacos, Native, Forward, SQL, Recursive)
                    |
          +---------+---------+
          |                   |
          v                   v
      Logging             Metrics
     Middleware          Middleware
```

Queries pass the middleware chain, then the authority chain (the first `Break`
wins; a `Continue` is kept only as a fallback, and an all-`Skip` chain answers
`REFUSED`), then the middleware chain again on the way out. Details — dependency
graph, plugin axes, Nacos integration, protocol ports, log events — in
[docs/architecture.md](docs/architecture.md).

```
doggy-dns/                    # Binary entrypoint
  crates/
    doggy-dns-basic/          # Config types, loading, validation and dependency-free compiled policy matchers
    doggy-dns-plugin/         # Plugin traits, authority chain, built-in authorities
    doggy-dns-core/           # Server runtime, handler, middleware (config re-exported from basic)
    doggy-dns-runtime/        # Management loop, reload coordination and control adapters
    doggy-dns-nacos/          # Nacos service discovery backend
    doggy-dns-sql/            # Read-only SQL zones: SQLite, PostgreSQL, MySQL; lazy or snapshot
    doggy-dns-observability/  # OTLP logs/metrics/traces/profiles export
    doggy-dns-control/            # Node-side service control plane (MCP tools + health probes)
    doggy-dns-testutil/       # Dev-only wire builder, capturing handler and zone mocks
    doggy-dns-xdp/            # Optional XDP kernel fast path (feature = "xdp", Linux only)
  xdp/                        # eBPF program (separate workspace, target bpfel-unknown-none)
```

## Features

### DNS and service discovery

- **Protocols** include UDP and TCP on the configured port, DNS over TLS
  (853) and DNS over HTTPS (443, `/dns-query`).
- **Nacos service discovery** resolves `<service>.<zone>.` to instance
  addresses. Every Nacos plugin requires explicit `server_addr`, `namespace`
  and `group` settings; the service name is every label above the matched
  zone.
- **[Authoritative SQL zones](docs/sql-zones.md)** serve SQLite, PostgreSQL 15+
  and MySQL 8.4 data through a bounded lazy cache or in-memory snapshots.
  Zones support wildcards, CNAME chains, delegations with glue and negative
  caching. Overlay zones pass unknown names to the next plugin.
- **[Client views](docs/views.md)** override selected SQL records by source
  address. Userspace and XDP keep cached answers separate for each view.
- **[Resolvers](docs/resolvers.md)** can consult `/etc/hosts` and the system
  resolver, forward to configured upstreams or recurse from root hints with
  the `recursor` feature. Plugins run in configuration order and can be scoped
  to specific zones.

### Access control and performance

- **[Access control](docs/configuration.md#acl)** applies allow and deny rules
  across all DNS protocols. Denied requests can be dropped or answered with
  `REFUSED`. XDP checks UDP clients before cache lookup.
- **[Response rate limiting](docs/configuration.md#response-rate-limiting-rrl)**
  limits UDP replies by client prefix and response category, with optional
  total response and byte budgets. Use `log_only` to tune limits and `slip`
  to signal TCP retries for eligible replies.
- **[XDP fast path](docs/xdp.md)** serves cache hits and simple ACL refusals
  in the Linux kernel. When RRL is enabled, the kernel charges both against
  its own per-CPU budgets. Optional stale serving keeps expired answers
  available while userspace refreshes them.
- **[jemalloc](docs/benchmarks/allocator-ab.md)** is an optional allocator
  for Linux with glibc and macOS. In warm forwarding tests it raised QPS by
  13% and reduced CPU per query by 15% on Linux aarch64. The difference on
  macOS aarch64 was within run-to-run variation.

### Operations

- **[Service control plane](crates/doggy-dns-control/README.md)** exposes
  health and readiness probes at `/healthz` and `/readyz`. MCP tools at
  `/mcp` inspect status and configuration, flush caches, and change logging,
  ACL and RRL policies at runtime. Runtime overrides survive reload; `reset`
  restores the latest configured baseline and a restart clears overrides.
- **[OTLP observability](docs/observability.md)** exports logs, metrics and
  traces when enabled (opt-in), with presets for OpenObserve, OpenTelemetry
  Collector and Vector. CPU profiles require a binary built with
  `--features profiles`; the default `otlp` feature does not link `pprof`.

## Configuration

TOML-based; default path `config/doggy-dns.toml` (or pass as CLI arg). Minimal
working config:

```toml
[server]
listen_addr = "127.0.0.1"
port = 15353
worker_threads = 1

[middleware]
logging = true

# Plugins are evaluated in order; first Break wins, Continue is a fallback.
# At least one plugin must be enabled, or the server refuses to start.
# native answers upstream NXDOMAIN/NODATA by default; set authoritative = false
# to hand them to a later plugin (with none, unknown names answer REFUSED).
[[plugins]]
name = "system"
kind = "native"
enabled = true
```

Full reference (TLS/HTTPS, observability, Nacos, remote config, MCP):
[docs/configuration.md](docs/configuration.md).

Cargo features: `nacos` and `otlp` are enabled by default; disable them with
`--no-default-features` (plus any opt-ins you need) to build without the Nacos
SDK or OTLP dependencies. `otlp` excludes `pprof`; CPU profiles stay out of the
default build and need `--features profiles` (published container images already
enable it). `recursor`, `xdp`, `jemalloc` and `profiles` remain opt-in.
`sql-postgres` and `sql-mysql` are default features; drop either to build a
SQLite-only or single-remote-backend binary (SQLite is always compiled).

Every plugin now requires a unique `name`, including disabled entries. To
apply supported changes without rebinding DNS sockets, see
[local reload](docs/configuration.md#local-reload) and
[Nacos runtime configuration](docs/configuration.md#nacos-runtime-configuration).

## Quick Start

```bash
cargo build --release
export OPENOBSERVE_PASSWORD=local-placeholder  # referenced by config/doggy-dns.toml
./target/release/doggy-dns config/doggy-dns.toml

# Debug logging
RUST_LOG=doggy_dns=debug ./target/release/doggy-dns config/doggy-dns.toml

# Query it
dig @127.0.0.1 -p 15353 www.google.com A
dig @127.0.0.1 -p 15353 user-service.nacos.local A

# Tests, benchmarks and coverage: see docs/development.md#build-test-bench-coverage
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
| [docs/benchmarks/README.md](docs/benchmarks/README.md) | Index of dated benchmark reports (historical snapshots) |
| [docs/benchmarks/allocator-ab.md](docs/benchmarks/allocator-ab.md) | Local system-vs-jemalloc A/B: method, numbers, caveats |
| [docs/deployment.md](docs/deployment.md) | Container images, ghcr publishing, image smoke test, Docker/podman & Kubernetes deployment |
| [examples/deploy/README.md](examples/deploy/README.md) | Ready-to-edit manifests for two topologies: `daemonset/` (node-local proxy, userspace + XDP) and `authoritative/` (centralized deployment over a shared SQL database) |
| [docs/development.md](docs/development.md) | Build/test/bench commands, coding rules, CI, test & benchmark structure, dependencies |
| [AGENTS.md](AGENTS.md) | Behavior contract index and guidance for AI coding agents |
| [docs/contracts/](docs/contracts/) | Per-subsystem behavior contracts |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Change workflow, gates and repository conventions |

## Roadmap

- [ ] Kubernetes service discovery (`kube-rs` / `k8s-openapi`)
- [ ] etcd backend (`etcd-rs`)
- [ ] Redis backend (`redis-rs`)
- [x] SQL zone sources via SQLite, PostgreSQL and MySQL (`sqlx`; `kind = "sql"`, read-only)
- [x] Nacos Config hot reload and same-source offline recovery
- [x] OTLP HTTP export (`http/protobuf`; OTLP/gRPC is pending); multi-target OTLP fan-out via Collector/Vector

## License

[Apache License Version 2.0](LICENSE)

## Acknowledgement

- Inspired by DNS-F from Alibaba and [CoreDNS](https://coredns.io)
- Built on [hickory-dns](https://github.com/hickory-dns/hickory-dns)
