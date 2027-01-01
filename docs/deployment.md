# Deployment

How to build, publish and run doggy-dns as a service: container images, the
Kubernetes manifests in `examples/deploy/`, and what the four image variants
actually differ in.

Configuration keys are documented in
[`configuration.md`](configuration.md); the XDP fast path itself, including how
it is compiled into the binary, is in [`xdp.md`](xdp.md).

## The four images

All four are the same Rust binary on the same Debian 12 slim root filesystem.
They differ in the cargo features and the user:

| tag | target | features | runs as | host access needed |
|---|---|---|---|---|
| `:main` | `runtime` | `recursor,profiles` | uid 65532 | bind port 53 (`NET_BIND_SERVICE`) |
| `:main-jemalloc` | `runtime` | `jemalloc,recursor,profiles` | uid 65532 | bind port 53 (`NET_BIND_SERVICE`) |
| `:main-xdp` | `runtime-xdp` | `xdp,recursor,profiles` | root | `BPF` + `PERFMON` + `NET_ADMIN` + `NET_BIND_SERVICE`, and the host's bpffs |
| `:main-xdp-jemalloc` | `runtime-xdp` | `xdp,jemalloc,recursor,profiles` | root | same as `:main-xdp` |

Every variant also compiles `recursor,profiles`: the built-in recursive resolver
and the CPU profile exporter (the `profiles` cargo feature) are compiled into
all published images. Profiles stay disabled in configuration until
`observability.profiles.enabled = true`.

The `xdp` tags embed the eBPF program and are the only ones that enable the
fast path; the others still validate `[xdp]` fields but never enable it, and log
a startup warning naming the missing feature or platform when
`xdp.enabled = true`. The `-jemalloc` tags use jemalloc as the global allocator. The
recorded allocator A/B measurements are aarch64 (Linux and macOS); there is no
recorded x86_64 A/B. The amd64 jemalloc images are built and smoked, and the
Perf E2E job runs both allocator arms on its amd64 runner (informational).

The runtime image uses Debian with glibc. DoT and DoH share the rustls
AWS-LC provider. The build stage needs CMake and a C toolchain for `aws-lc-sys`.

```
        :main (userspace)                    :main-xdp (fast path)

 client ──UDP/TCP :53──▶ doggy-dns           NIC ──▶ XDP program (kernel)
                          │                                │  hit: replay reply,
                          ▼                                │  redirect, no copy
                    authority chain                        ▼
                    (nacos/native/forward/recursive/sql)      miss: map → :53 socket
                          ▼                                      │
                      response                                   ▼
                                                          doggy-dns (root)
```

With the fast path on, the answer a client gets on a hit was produced by an
earlier request: the kernel replays the payload pinned in the `DNS_CACHE` map. A
cold name goes up to userspace, is resolved by the authority chain, and its
answer is written back into that map. The `-jemalloc` tags are the same two
topologies with jemalloc as the global allocator; expect a few MiB more peak
RSS at the measured 2-worker setting, and more arenas/threads can widen that.

## Building an image

`Dockerfile` takes all four variants out of one file:

```bash
# userspace only. `--target` is required: without it the build stops at the
# last stage, which is the root XDP image.
docker build --target runtime -t doggy-dns:local .

# userspace + jemalloc
docker build --build-arg FEATURES=jemalloc,recursor,profiles --target runtime \
  -t doggy-dns:local-jemalloc .

# with the XDP fast path
docker build --build-arg FEATURES=xdp,recursor,profiles --target runtime-xdp \
  -t doggy-dns:local-xdp .

# XDP + jemalloc
docker build --build-arg FEATURES=xdp,jemalloc,recursor,profiles --target runtime-xdp \
  -t doggy-dns:local-xdp-jemalloc .
```

`FEATURES` composes, and CI builds and publishes both allocator variants on
amd64 and arm64; each smoke asserts the startup log reports the allocator the
matrix built (`system` or `jemalloc`), so a silent no-op fails. Every published
variant, including a bare `--target runtime` build, defaults to
`FEATURES=recursor,profiles`; `--build-arg FEATURES=...` replaces that wholesale,
so keep `recursor` and `profiles` in the list unless they should be compiled out
(a plain `cargo build` still excludes both, and the default `otlp` feature does
not link `pprof`). The opt-in jemalloc allocator is available on
non-musl, non-MSVC targets (Linux/glibc and macOS are the supported builds); add
`jemalloc` to the list (`FEATURES=jemalloc,recursor,profiles`, or
`FEATURES=xdp,jemalloc,recursor,profiles`). The default
`:main`/`:main-xdp` images keep the system allocator; `:main-jemalloc` and
`:main-xdp-jemalloc` enable it. arm64 builds export
`JEMALLOC_SYS_WITH_LG_PAGE=16`, so the same image runs on 4, 16 and 64 KiB-page
hosts; a non-image arm64 build needs the same variable when the build host's
page size is smaller than the runtime host's. Runtime tuning uses jemalloc's
prefixed `_RJEM_MALLOC_CONF` (plain `MALLOC_CONF` is silently ignored), and the
startup event reports `allocator=system|jemalloc` at info level. macOS support
is locally verified, not built in CI (the CI image matrix is Linux and the
`macos-latest` job runs without the `jemalloc` feature); its local A/B is in
[docs/benchmarks/allocator-ab.md](benchmarks/allocator-ab.md).

The XDP stage installs a pinned `bpf-linker` and the nightly toolchain inside the
build, so the eBPF object is compiled by the image build itself — nothing has to
be built on the host first.

The registry paths are ARGs so a build from a network where the defaults are slow
or unreachable can be redirected without editing the file:

| ARG | Default | Example for a mirrored build |
|-----|---------|------------------------------|
| `BUILDER_IMAGE` | `docker.io/library/rust:1-slim-bookworm@sha256:caa025454039d15b7ee1b7b546feda744fd691614fb9a9299c92b33459e0d7de` | `docker.m.daocloud.io/library/rust:1-slim-bookworm` |
| `RUNTIME_IMAGE` | `docker.io/library/debian:12-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c` | `docker.m.daocloud.io/library/debian:12-slim` |
| `APT_MIRROR` | empty (the base image's own mirror) | `mirrors.ustc.edu.cn` |
| `CARGO_MIRROR_INDEX` | empty (crates.io) | `sparse+https://rsproxy.cn/index/` |
| `GHPROXY` | empty | `https://gh-proxy.com/` |
| `RUSTUP_MIRROR` | empty (`static.rust-lang.org`) | `https://rsproxy.cn` |
| `CARGO_EXTRA_ARGS` | empty | see below |

One ARG is not about mirrors: `SOURCE_URL` (default
`https://github.com/opc-source/doggy-dns`) becomes the image's
`org.opencontainers.image.source` annotation — what links a ghcr package to a
repository when an image is pushed by hand. Workflow pushes are linked
automatically, so a fork publishing under its own name should override it.

`RUSTUP_MIRROR` matters more than it looks: both workspaces pin a toolchain in
`rust-toolchain.toml` (`stable` for the binary, `nightly` + `rust-src` for the
eBPF program), so rustup downloads one before compiling anything. In a local
podman build that download alone measured 24 minutes before the first `rustc`
appeared. Pointed at a mirror it takes seconds. CI leaves it empty and fetches
from the default host.

`CARGO_EXTRA_ARGS` exists because the workspace's `profile.release` uses fat LTO
and a single codegen unit. That is what makes the binary fast, and what makes it
need more memory than a 2 GiB VM has:

```bash
--build-arg CARGO_EXTRA_ARGS='--config profile.release.lto=false -j 1'
```

The image then contains the same code linked less aggressively. CI leaves
`CARGO_EXTRA_ARGS` empty and builds on native runners, where the real profile
fits.

## Publishing

`.github/workflows/image.yml` publishes automatically on every push to `main` and
every `v*` tag. Only a run on `refs/heads/main` or a `v*` tag publishes: a
manual `workflow_dispatch` from another ref builds and smokes only. A dispatch
publishes when `dry_run` is false; it defaults to true, which skips the registry
login, the per-arch pushes and the publish job. A tag must match the workspace
`version` in `Cargo.toml` and also creates a GitHub Release.

For each push it builds eight images — four variants, each on amd64 and on
arm64 — smoke-tests each one, pushes them under a temporary
`tmp-<sha>-<variant>-<arch>` tag, and then joins each pair into a multi-arch
manifest list:

```
ghcr.io/<org>/doggy-dns:main                  ← amd64 + arm64, userspace
ghcr.io/<org>/doggy-dns:main-jemalloc         ← userspace + jemalloc
ghcr.io/<org>/doggy-dns:main-xdp              ← XDP
ghcr.io/<org>/doggy-dns:main-xdp-jemalloc     ← XDP + jemalloc
ghcr.io/<org>/doggy-dns:sha-<7>               ← :main, pinned to one commit
ghcr.io/<org>/doggy-dns:sha-<7>-jemalloc
ghcr.io/<org>/doggy-dns:sha-<7>-xdp
ghcr.io/<org>/doggy-dns:sha-<7>-xdp-jemalloc
```

A `v*` tag publishes the immutable release set instead of `:main`:

```
ghcr.io/<org>/doggy-dns:v<version>                 ← userspace
ghcr.io/<org>/doggy-dns:v<version>-jemalloc
ghcr.io/<org>/doggy-dns:v<version>-xdp
ghcr.io/<org>/doggy-dns:v<version>-xdp-jemalloc
```

The same tag run also refreshes `:sha-<7>` and its three suffixes for that commit.

The `tmp-*` tags are not cleaned up afterwards — removing a tag needs the
registry's package API, and the manifest list addresses the images by digest, so
they cost nothing but a line in the package's tag list. Each push adds eight.

Three deliberate properties:

- **No `:latest`.** A node's resolver should report which build it is running, and
  a rolling tag already says that.
- **Smoke before push.** An image that fails the smoke test never reaches a
  rolling tag, so a bad merge cannot silently spread to every node on its next
  pull. The matrix passes the expected user and allocator, so a silent allocator
  no-op fails too. CI runs the smoke without `--xdp`: attaching a program needs
  a writable bpffs and an XDP-capable NIC, and a runner that happens to lack
  either would block every publish. The `xdp` variants still get their userspace
  path checked there, and the kernel behaviour is covered by the root-only
  integration tests.
- **The rolling tag is a moving target**, which is why `imagePullPolicy: Always`
  appears in the sample manifests and why `:sha-*` exists. Pin a `:sha-*` tag if
  you would rather choose the moment a node updates.

Pushing needs no manual setup: an image published by the workflow's
`GITHUB_TOKEN` links the repository to the package automatically, and the
publishing repository gets admin on it. What does need a decision is who may
**pull**: a new package is private. Either make it public (package page →
Package settings → Danger Zone → Change visibility; organization owners and
package admins can do this), so nodes pull anonymously, or keep it private
and give the nodes a pull secret as described in Troubleshooting. A push is
reported as `denied` only when a package with that name already exists
without this repository linked to it — for example after an earlier
command-line push. Package settings → Manage Actions access → Add repository
→ Write fixes that, or delete the stale package and let the workflow
recreate it.

## Verifying an image

`scripts/image_smoke.py` starts an image and checks the things a manifest cannot
express: that the image declares the user it is meant to run as (`65532:65532`
userspace, root with XDP), that — with `--expect-allocator` — the startup event
names the allocator the image was built with, and that the binary with no
arguments looks for `/app/config/doggy-dns.toml` — the path the image bakes its
default at — that the control plane answers, that a raw UDP **and** TCP query is
answered, and — with `--xdp` — that the pinned `DNS_CACHE` map survives the
container being replaced.

The smoke mounts **its own** config over that path, so the baked default's
*contents* are not what answers there; that file is covered instead by
`container_default_config_loads_with_no_environment` in `doggy-dns-basic`'s
`config_test`, which loads and validates it exactly as shipped — no environment
variables, no volumes.

```bash
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-jemalloc \
  --expect-allocator jemalloc
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-xdp --xdp
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-xdp-jemalloc \
  --expect-allocator jemalloc --xdp
# CI's case: the XDP images, checked through their userspace path only
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-xdp \
  --expect-user root --expect-allocator system --expect-xdp-compiled
```

The expected user defaults to `65532:65532`, or to root when `--xdp` is given.
Pass `--expect-user` for an XDP image smoked without `--xdp`; CI passes the
matrix's root. CI passes `--expect-allocator` from the matrix for every variant,
including the system images. It also passes `--expect-xdp-compiled` for the XDP
variants: that enables `[xdp]` while keeping the probe unprivileged (`--cap-drop
ALL`, no bpffs), so the compiled-in fast path fails to attach and logs its
fallback line, which a userspace image never logs. It proves the code is
compiled in, not that a working fast path loads; the full `--xdp` test proves
the latter.

The script serves its own one-record forward upstream on loopback, so a run needs
no outbound internet, and the expected answer is a fixed TEST-NET address. It also
means the container has to be able to reach the script's port, so it always runs
with `--network host`. On macOS with podman, that is the VM's loopback rather than
your laptop's, so run the script inside the machine:

```bash
podman machine ssh 'cat > /tmp/image_smoke.py' < scripts/image_smoke.py
podman machine ssh 'python3 /tmp/image_smoke.py --runtime podman --image <image>'
```

`--xdp` additionally requires bpffs mounted on the runtime host and an interface
that accepts an XDP program. The script attaches to `lo` unless `--interface`
names another device, because a real NIC may be unable to take an XDP program
(the podman VM's virtio device is one that cannot) while loopback takes one
wherever the fast path runs at all — and the queries the smoke sends go over
loopback. The reuse step proves the map, not the process, is what answered: the
script closes its upstream, restarts the container pointed at a dead port, and
expects the cached name to still be answered.

## Running it outside Kubernetes

The image needs one file and, for port 53, one capability:

```bash
docker run -d --name doggy-dns \
  -p 127.0.0.1:5353:5353/udp -p 127.0.0.1:5353:5353/tcp \
  -v "$PWD/my-config.toml:/app/config/doggy-dns.toml:ro" \
  ghcr.io/<org>/doggy-dns:main
```

Pass a path as the first argument to read a config from anywhere else
(`docker run <image> /elsewhere.toml`). Any `${ENV_VAR}` in the config is expanded
by the server at startup and a missing variable is fatal, so pass the values with
`-e`.

To bind port 53 as the image's unprivileged user, add the capability instead of
running as root:

```bash
docker run -d --cap-drop ALL --cap-add NET_BIND_SERVICE -p 53:53/udp -p 53:53/tcp ...
```

The XDP variant needs `--privileged`-adjacent access that is easier to express as
the capabilities in `examples/deploy/daemonset/daemonset-xdp.yaml`, the host's bpffs
mounted in, and the host's network namespace. It runs as root, but still passes
`NET_BIND_SERVICE`: `--cap-drop ALL` strips root's implicit right to bind a
privileged port, so port 53 needs that capability back.

```bash
docker run -d --network host --user 0:0 \
  --cap-drop ALL \
  --cap-add BPF --cap-add PERFMON --cap-add NET_ADMIN --cap-add NET_BIND_SERVICE \
  -v /sys/fs/bpf:/sys/fs/bpf \
  -v "$PWD/xdp-config.toml:/app/config/doggy-dns.toml:ro" \
  ghcr.io/<org>/doggy-dns:main-xdp
```

## Kubernetes

`examples/deploy/` holds two topologies, each in its own directory with the
apply order, the prerequisites and the caveats that shape needs. The node-local
set in `examples/deploy/daemonset/` is three ConfigMaps (the userspace config,
the XDP config, and the shared env vars) and one DaemonSet per variant; its
README covers the apply order, the bpffs prerequisite and the config-refresh
caveat. The centralized authoritative set is `examples/deploy/authoritative/`,
described below. The image and registry notes in
[`examples/deploy/README.md`](../examples/deploy/README.md) apply to both.

The DaemonSet manifests are node-local because doggy-dns answers in the
**node's** network namespace
(`hostNetwork: true`): a per-cluster service ClusterIP would put a resolver in
front of the kubelet's own DNS, and a node that cannot resolve anything cannot
pull the image that fixes it. `priorityClassName: system-cluster-critical` plus
`tolerations: [operator: Exists]` keep it schedulable on control-plane and
tainted nodes.

Nothing here wires the cluster to use it. Point kubelet, node-local DNS or
CoreDNS's upstream at the DaemonSet's address as your cluster's DNS setup
requires; the manifests only run the server.

### Centralized authoritative deployment

The DaemonSet above is the node-local proxy shape. For a zone you serve to the
outside world, [`examples/deploy/authoritative/`](../examples/deploy/authoritative/README.md)
holds the other topology: a fixed-size `Deployment` (3 replicas) behind one
`LoadBalancer` Service on UDP + TCP 53, serving a single SQL-backed zone read
from a shared PostgreSQL database. There is no `hostNetwork` and no XDP: every
replica is an ordinary pod, and the database is the sync plane — a change is
visible once the zone's serial moves forward and each replica's metadata poll
picks it up. `externalTrafficPolicy: Local` keeps the client source address for
`[acl]`.

Its `README.md` carries the apply order (Secret, read-only role, ConfigMaps,
init Job, Deployment), verification queries, and the public-exposure checklist:
no `native`/`forward`/`recursive`, unsigned zones only, no DNS cookies, opt-in
RRL (with `log_only` while tuning), edge rate limiting, control plane not
published, a `SELECT`-only database role with TLS or a private network for the
database connection, and a serial bump on every write. The shipped
`demo-zone.sql` makes the example answer `www.example.com` end to end.

## Upgrading and rolling back

Because `:main` is overwritten by the next merge, the upgrade is a rollout:

```bash
kubectl -n doggy-dns rollout restart daemonset/doggy-dns       # picks up current :main
kubectl -n doggy-dns rollout undo daemonset/doggy-dns          # back to the previous pod spec

# The centralized authoritative shape is a Deployment:
kubectl -n doggy-dns rollout restart deployment/doggy-dns-authoritative
kubectl -n doggy-dns rollout undo deployment/doggy-dns-authoritative
```

`rollout undo` returns to the previous *spec*, and with a rolling tag the previous
spec still names the same moving tag — so if you want a rollback that actually
pulls an older image, deploy `:sha-<7>` explicitly. That is the reason the
per-commit tags are published alongside the rolling ones.

For the XDP variant one more thing survives a rollout: the pinned cache map. A new
pod finds the map its predecessor pinned and keeps serving from it, which is what
you want for the answers already cached, and what you do *not* want if the new
release changed the cached entry layout. That case is handled by the version
suffix in the pin path (see [`xdp.md`](xdp.md)); a layout change makes the next
start a cold start on a fresh path rather than mixing formats.

## Troubleshooting

- **`ImagePullBackOff` with `denied`** — the package is private and the
  node has no pull secret. Make it public (Package settings → Danger Zone →
  Change visibility), or keep it private and create a pull secret with a
  classic token that has `read:packages`:
  `kubectl -n doggy-dns create secret docker-registry ghcr --docker-server=ghcr.io
  --docker-username=<github-user> --docker-password=<token>`, then add
  `imagePullSecrets: [{name: ghcr}]` to the DaemonSets (and to the centralized
  authoritative Deployment's pod spec).
- **Pod starts and answers, but the `[xdp]` block did nothing** — the fast path is
  compiled out (`:main` instead of `:main-xdp`), or the container is not root, or
  bpffs is not mounted at the pin path. The server logs a warning at startup and
  keeps serving from userspace; look for the XDP lines in `kubectl logs`.
- **Config edits not taking effect** — a `subPath` mount is bound at mount time.
  `kubectl rollout restart` after editing a ConfigMap.
- **`bpffs` and pin errors mentioning `Operation not permitted`** — bpffs refuses
  object names containing a `.`; `validate_config` rejects a dotted `pin_path`
  at startup, and a changed `cache_size` likewise has no effect until the pin
  file is removed. See [xdp.md#limitations--notes](xdp.md#limitations--notes).
- **DoT/DoH not reachable** — the manifests publish 53 and the control plane only.
  `[server.tls]` binds 853 and `[server.https]` binds 443; add those container
  ports and host ports yourself if you turn them on.
