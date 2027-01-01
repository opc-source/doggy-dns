# Centralized authoritative deployment

One fixed-size set of replicas behind a `LoadBalancer`, serving DNS from a
read-only SQL zone database. Every replica reads the same PostgreSQL database;
the database is the sync plane, so there is no zone transfer, `NOTIFY` or
dynamic update between them.

```text
client ──UDP/TCP :53──▶ Service (LoadBalancer) ──▶ doggy-dns replica ──▶ PostgreSQL
                                                     replicas ×3          (read-only role)
```

| File | What it is |
|------|------------|
| `config.toml` | Server config: one `sql` plugin, no `native`/`forward`/`recursive`, `rotate_answers = false`, ACL `default = "allow"`, control plane on `healthz`/`readyz` only. |
| `demo-zone.sql` | A demo `example.com.` zone (SOA row, apex `NS`, `ns1` glue, `www` A) proving the service answers. Replace it with your own data. |
| `deployment.yaml` | The Deployment (3 replicas, `readOnlyRootFilesystem`, uid 65532), the `LoadBalancer` Service (UDP + TCP 53, `externalTrafficPolicy: Local`) and a `PodDisruptionBudget`. |
| `db-init.yaml` | A one-shot Job that applies the schema when missing and loads `demo-zone.sql`. |

The schema itself lives in `crates/doggy-dns-sql/schema.postgres.sql` and is not
copied here.

## Prerequisites

- Kubernetes with a LoadBalancer controller (cloud provider, MetalLB, or k3s
  servicelb). Without one, change the Service to `NodePort` and expose port 53
  yourself.
- A PostgreSQL 15+ database reachable from the pods, and **two DSNs that name an
  existing login role and database**: an admin one for the init Job and a
  **SELECT-only** one for the server. The example uses role and database
  `doggy`; on a fresh server create them first as a superuser (`CREATE ROLE
  doggy LOGIN CREATEROLE PASSWORD '…'; CREATE DATABASE doggy OWNER doggy;` —
  `CREATEROLE` is what lets step 2 below create `doggy_ro`), or start the stack
  from `scripts/sql-backends-compose.yml`, which does.
- The image must be pullable: make the `ghcr` package public, or add an
  `imagePullSecrets` entry to the Deployment's pod spec (see
  [Registry](../README.md#registry)).
- Network policy that keeps the database port private. SQL DSNs can enable TLS
  (`sslmode=require`/`verify-full` with a CA); this example's in-cluster DSN
  does not request it, so keep the database private.

## Apply order

```bash
kubectl create namespace doggy-dns

# 1. Admin DSN for the init Job, read-only DSN for the server.
kubectl -n doggy-dns create secret generic doggy-dns-db \
  --from-literal=admin-url='postgres://doggy:CHANGE-ME@postgres.doggy-dns:5432/doggy' \
  --from-literal=ro-url='postgres://doggy_ro:CHANGE-ME@postgres.doggy-dns:5432/doggy'

# 2. Create the read-only login (as a role that may create roles, or as a
#    superuser). Grants come after the schema exists (step 5).
kubectl -n doggy-dns run --rm -it psql-ro --image=postgres:15 --restart=Never -- \
  psql 'postgres://doggy:CHANGE-ME@postgres.doggy-dns:5432/doggy' \
  -c "CREATE ROLE doggy_ro LOGIN PASSWORD 'CHANGE-ME'"

# 3. ConfigMaps from files, so the schema keeps one source of truth.
kubectl -n doggy-dns create configmap doggy-dns-authoritative-config \
  --from-file=doggy-dns.toml=examples/deploy/authoritative/config.toml
kubectl -n doggy-dns create configmap doggy-dns-schema \
  --from-file=schema.postgres.sql=crates/doggy-dns-sql/schema.postgres.sql
kubectl -n doggy-dns create configmap doggy-dns-demo-zone \
  --from-file=demo-zone.sql=examples/deploy/authoritative/demo-zone.sql

# 4. Initialise the database. Apply db-init.yaml on its own, not the directory:
#    the Deployment must not start before the Job completes.
kubectl -n doggy-dns apply -f examples/deploy/authoritative/db-init.yaml
kubectl -n doggy-dns wait --for=condition=complete job/doggy-dns-db-init --timeout=180s

# 5. Now that the tables exist, grant SELECT. Run this as the role that owns
#    them (the admin DSN) or a superuser; `FOR ROLE doggy` covers tables created
#    later by that role.
kubectl -n doggy-dns run --rm -it psql-grant --image=postgres:15 --restart=Never -- \
  psql 'postgres://doggy:CHANGE-ME@postgres.doggy-dns:5432/doggy' \
  -c "GRANT USAGE ON SCHEMA public TO doggy_ro" \
  -c "GRANT SELECT ON ALL TABLES IN SCHEMA public TO doggy_ro" \
  -c "ALTER DEFAULT PRIVILEGES FOR ROLE doggy IN SCHEMA public GRANT SELECT ON TABLES TO doggy_ro"

# Prove the read-only DSN can read before starting the replicas.
kubectl -n doggy-dns run --rm -it psql-check --image=postgres:15 --restart=Never -- \
  psql 'postgres://doggy_ro:CHANGE-ME@postgres.doggy-dns:5432/doggy' \
  -c 'SELECT name, soa_serial FROM zones'

# 6. Start the replicas.
kubectl -n doggy-dns apply -f examples/deploy/authoritative/deployment.yaml
kubectl -n doggy-dns get svc doggy-dns-authoritative   # wait for EXTERNAL-IP
```

These commands carry the passwords on their command line, so they also land in
shell history and in any `kubectl get pod -o yaml` of a still-running helper.
For real credentials, use a local `psql` client or read the value back from the
Secret, and change both `CHANGE-ME` occurrences together.

## Verify

```bash
# Some LoadBalancers report a hostname instead of an IP.
LB=$(kubectl -n doggy-dns get svc doggy-dns-authoritative -o jsonpath=\
'{.status.loadBalancer.ingress[0].ip}{.status.loadBalancer.ingress[0].hostname}')

dig @"$LB" www.example.com A +short            # 192.0.2.1
dig @"$LB" example.com NS +short               # ns1.example.com.
dig @"$LB" missing.example.com A +noall +comments   # status: NXDOMAIN, aa flag set
dig @"$LB" www.google.com A                     # status: REFUSED (out of zone)
```

## Editing the demo data

**To add rows**, the inserts are insert-only and the init Job is a one-shot, so
a ConfigMap is updated with `apply` rather than `create`, and the Job has to be
re-created:

```bash
kubectl -n doggy-dns delete job doggy-dns-db-init --ignore-not-found
kubectl -n doggy-dns create configmap doggy-dns-demo-zone \
  --from-file=demo-zone.sql=examples/deploy/authoritative/demo-zone.sql \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n doggy-dns apply -f examples/deploy/authoritative/db-init.yaml
```

**To change a row that already exists**, re-running the seed changes nothing:
`UPDATE` it and **bump `zones.soa_serial` forward** in the same transaction; an
insert that leaves the serial unchanged is never observed by a replica.

If the init Job ends `Failed` (for example the database was cold when it ran),
delete it and apply again. The schema step is one transaction, so a dropped
connection leaves nothing half-created.

## Editing the config

The Deployment mounts `config.toml` through `subPath`, so a ConfigMap update does
not reach a running pod. Apply the ConfigMap, then restart the replicas:

```bash
kubectl -n doggy-dns create configmap doggy-dns-authoritative-config \
  --from-file=doggy-dns.toml=examples/deploy/authoritative/config.toml \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n doggy-dns rollout restart deployment/doggy-dns-authoritative
```

## Public-exposure checklist

- **Serving only SQL zones.** `config.toml` lists a single `sql` plugin. Never
  add `native`/`forward`/`recursive` to a publicly reachable listener — that
  turns it into an open resolver.
- **No DNSSEC, no zone transfer.** Signed zones are refused at load, so keep the
  zone unsigned. `AXFR`/`IXFR` are refused and `NOTIFY`/`UPDATE` answer
  `NOTIMP`; replicas converge through the database, not DNS.
- **Rate limiting is the edge's job.** There is no RRL and no DNS Cookies.
  `ANY` is minimal by default, so it is not an amplifier; `"full"` would be.
  Put a rate limiter / DDoS protection in front of the LoadBalancer.
- **Publish UDP and TCP.** Keep both Service ports; a truncated UDP answer is
  retried over TCP.
- **The control plane is unpublished, not private.** No Service selects port
  19090, but it binds `0.0.0.0` on the pod IP (the kubelet probes it there) and
  is reachable from any pod in the cluster. Add a `NetworkPolicy` if that
  matters. To use MCP, publish it on an internal Service, set
  `[control].token`, and add the Host you will use to `allowed_hosts` (the
  default only accepts loopback names).
- **The example DSN does not enable TLS.** SQL keeps the connection private on
  the example's network; add `sslmode` and CA parameters to the DSN when
  crossing an untrusted network, and give the server a `SELECT`-only role.
- **Bump the serial on every change.** PostgreSQL detects changes only through
  `zones.soa_serial`; a data write that leaves the serial unchanged is never
  observed. Each replica converges after its own metadata poll
  (`metadata_refresh_interval_secs`, default 5 s).
- **Readiness is not a data verdict.** `/readyz` always answers 200, so a
  replica whose source is down stays Ready and answers `SERVFAIL`. Alarm on
  query results or the `sql.*` signals, not on pod readiness.
- **Keep the XDP fast path off here.** It needs root and bpffs, and a zone change
  would additionally wait for the kernel cache entry's own deadline.
- **Size the replicas for the zone.** `load_mode = 'lazy'` (the default) keeps
  memory bounded per lookup; `snapshot` loads the whole zone per replica and
  rebuilds it only on a serial bump. The example caps the lazy cache at 64 MiB,
  well under the container's 256 MiB limit.
- **The PDB assumes replicas land on at least two nodes.** With all three on one
  node a drain blocks; scale down or delete the PDB first.
- **The demo is not a delegated zone.** `ns1`/`www` use TEST-NET addresses. A
  real public zone needs the registrar delegation and an `NS` whose address is
  the LoadBalancer's.
