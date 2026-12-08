# Deployment examples

Bare manifests for running the published images. There is no Helm chart and no
operator here on purpose: these are the smallest thing that works, and every
field that a real cluster would need to change is visible in the file.

Two topologies, each with its own README, prerequisites and apply order:

| Path | What it is |
|------|------------|
| `daemonset/` | Node-local proxy: one pod per node on port 53 in the node's network namespace, with an optional XDP fast path. See [its README](daemonset/README.md). |
| `authoritative/` | Centralized authoritative: a Deployment behind a LoadBalancer serving one SQL-backed zone from a shared read-only PostgreSQL database. See [its README](authoritative/README.md). |
| `container-default.toml` | The config baked into every image at `/app/config/doggy-dns.toml`; shared by both topologies. |

The image names point at `ghcr.io/opc-source/doggy-dns`; change them if you
mirror the images into your own registry. See
[`docs/deployment.md`](../../docs/deployment.md) for how the images are built
and published, and for running them outside Kubernetes.

## Which image

`:main` is the userspace resolver. It drops every capability except
`NET_BIND_SERVICE` (needed to bind port 53 as uid 65532), runs as uid 65532, and
needs nothing else from the host.

`:main-xdp` is the same binary with the `xdp` feature compiled in, running as
root with `BPF` + `PERFMON` + `NET_ADMIN` + `NET_BIND_SERVICE`, because loading a
program and setting an interface's XDP fd are privileged, and dropping all
capabilities takes away root's own right to bind port 53. The two `xdp` variants
are the only ones that read the `[xdp]` block; with `enabled = false` they
behave exactly like their userspace counterparts. The authoritative example uses
`:main`: it runs no fast path.

`:main-jemalloc` and `:main-xdp-jemalloc` are drop-in replacements for
`:main`/`:main-xdp` with jemalloc as the global allocator. The user and
capabilities are unchanged, so swapping the image tag in a pod spec is the
whole change; the local A/B is in `docs/benchmarks/allocator-ab.md`.

## Baked default config

`container-default.toml` is forward-only to `8.8.8.8` / `1.1.1.1`, with
observability off and the control plane on. It exists so a container answers DNS
with zero configuration; the repository's `config/doggy-dns.toml` is a
development sample and cannot even start there, because its OTLP block needs
`${OPENOBSERVE_PASSWORD}` to be set.

## Verifying an image before you deploy it

`scripts/image_smoke.py` runs a built image and checks that it declares the user
it is meant to run as (65532 for the userspace tags, root for the XDP tags),
starts from its baked config path (its own config is mounted over that file for
the run; the
shipped `container-default.toml` is checked by
`container_default_config_loads_with_no_environment` in `doggy-dns-basic`), serves
`/healthz` and `/readyz`, answers UDP and TCP queries,
and — with `--xdp` — that the pinned cache survives a container replacement. It
needs to run on the machine that hosts the container runtime:

```bash
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-jemalloc \
  --expect-allocator jemalloc
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-xdp --xdp
python3 scripts/image_smoke.py --image ghcr.io/<org>/doggy-dns:main-xdp-jemalloc \
  --expect-allocator jemalloc --xdp

# macOS + podman: the container shares the VM's network namespace, not your
# laptop's, so run the script inside the VM.
podman machine ssh --username root 'cat > /tmp/image_smoke.py' < scripts/image_smoke.py
podman machine ssh --username root \
  'python3 /tmp/image_smoke.py --runtime podman --image <org>/doggy-dns:main-xdp --xdp'
```

CI runs this script for every variant but never with `--xdp`: attaching a
program needs a writable bpffs and an XDP-capable NIC, and a GitHub runner that
happens to lack either would block every publish. The XDP images still get their
userspace path checked there. CI passes `--expect-xdp-compiled`, which enables
`[xdp]` while the probe stays unprivileged (`--cap-drop ALL`, no bpffs), so the
compiled-in fast path logs its fallback; a userspace binary never does. Since
that run has no `--xdp` to imply the user, CI also passes `--expect-user root`
explicitly, plus the matrix's `--expect-allocator` for every variant. The kernel
reuse behaviour is covered by the root-only `xdp_integration_test` cases.

## Registry

Images are published by `.github/workflows/image.yml` on every push to `main`, as
multi-arch (amd64 + arm64) manifest lists:

- `:main`, `:main-jemalloc`, `:main-xdp`, `:main-xdp-jemalloc` — rolling,
  overwritten by the next merge.
- `:sha-<7>`, `:sha-<7>-jemalloc`, `:sha-<7>-xdp`, `:sha-<7>-xdp-jemalloc` —
  the same images pinned to one commit.

There is deliberately no `:latest`: a node DNS resolver should say which build it
is running. `imagePullPolicy: Always` on the rolling tags is what makes that
trade-off explicit — pin a `:sha-*` tag if you would rather control the rollout.

Publishing needs no manual step: the workflow's `GITHUB_TOKEN` links the
repository to the package on the first push. What needs one is pulling — a new
package is **private**. Make it public (package page → Package settings →
Danger Zone → Change visibility) so pods pull it anonymously, or keep it
private and add an `imagePullSecret` to the DaemonSets or the authoritative
Deployment. A push only fails with `denied` when a package of that name exists
without this repository linked to it; Manage Actions access → Add repository →
Write resolves that.
