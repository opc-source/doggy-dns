# Node-local DaemonSet

The node-local proxy shape: one pod per node answering port 53 in that node's
own network namespace (`hostNetwork: true`), so the kubelet's own DNS keeps
working even when nothing else in the cluster does. Two variants: userspace, and
the kernel fast path.

| File | What it is |
|------|------------|
| `configmap.yaml` | Three ConfigMaps: the userspace config, the XDP config, and the env vars. |
| `daemonset.yaml` | The userspace resolver. |
| `daemonset-xdp.yaml` | The same with the XDP fast path, plus the capabilities and bpffs mount it needs. |

Image tags, the jemalloc variants, image smoke tests and registry publishing are
shared with the centralized authoritative shape and documented in
[the parent README](../README.md).

## Apply order

```bash
kubectl create namespace doggy-dns
kubectl apply -f examples/deploy/daemonset/configmap.yaml
kubectl apply -f examples/deploy/daemonset/daemonset.yaml        # userspace
# or, on nodes that have bpffs mounted (see the header of daemonset-xdp.yaml):
kubectl apply -f examples/deploy/daemonset/daemonset-xdp.yaml
```

Both DaemonSets can run at once only if they use different ports; a node has one
port 53. Pick one variant per cluster.

Nothing here wires the cluster to use it. Point kubelet, node-local DNS or
CoreDNS's upstream at the DaemonSet's address as your cluster's DNS setup
requires; the manifests only run the server. Why this shape uses `hostNetwork`
and `system-cluster-critical` is in
[`docs/deployment.md`](../../../docs/deployment.md#kubernetes).

## Config

The DaemonSets mount a ConfigMap over the image's baked default
(`container-default.toml`), so the config in the cluster is the one in
`configmap.yaml`. Two consequences worth knowing:

- Any `${ENV_VAR}` in the config is expanded by the server at startup, and a
  missing variable is fatal. `configmap.yaml` keeps the expansion in one place:
  the `doggy-dns-env` ConfigMap is loaded with `envFrom`, so `DOGGY_NACOS_ADDR`
  and `DOGGY_UPSTREAM` are defined for both DaemonSets.
- A `subPath` mount is a bind of the ConfigMap's content at mount time, so
  editing the ConfigMap does **not** reach a running pod. Refresh with:

  ```bash
  kubectl -n doggy-dns rollout restart daemonset/doggy-dns
  ```

## XDP notes

`daemonset-xdp.yaml` mounts the node's `/sys/fs/bpf` and does not create it;
mounting a filesystem needs `CAP_SYS_ADMIN` in the host's mount namespace, which
this pod deliberately does not have. The systemd unit in the file's header is the
prerequisite. Without bpffs the server still starts — the fast path logs a warning
and the pod serves from userspace.

The cache map is pinned at `<pin_path>_v3`, and a restart reuses that map instead
of creating an empty one, so answers already in the cache survive the pod being
replaced. Three rules follow from that:

- `pin_path` must not contain a `.`: bpffs refuses to pin an object whose name
  has a dot, and the server rejects such a config at startup rather than failing
  when it attaches.
- `cache_size` is fixed when the map is first created. Changing it later changes
  nothing until the pin file is removed; the server warns at startup when the
  pinned map and the config disagree, and keeps running on the pinned map.
- The version suffix is the cache layout version. Bumping it is how a release
  forces a cold start after an incompatible change to the cached entry format.
