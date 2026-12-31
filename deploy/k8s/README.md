# Kubernetes / Helm

Install the chart from the repo root:

```bash
helm install obleth deploy/k8s/obleth \
  --namespace obleth \
  --create-namespace \
  -f my-values.yaml
```

`my-values.yaml` must supply required secrets (`obleth.adminToken`, datastore
passwords, dashboard credentials). Use placeholders in git; inject real values
via `--set`, a local untracked file, or a secrets manager.

Full value reference: [obleth.com — Helm Values](https://obleth.com/docs/reference/helm-values).

## Upgrading an existing release

To apply chart or values changes to a release that already exists, use `helm
upgrade --install` — **not** `helm install`. A plain `helm install` against a
live release fails with `cannot re-use a name that is still in use`.

```bash
helm upgrade --install obleth deploy/k8s/obleth \
  --namespace obleth \
  -f my-values.yaml \
  --wait
```

Point it at the **same chart source you installed from**. The command above uses
the local chart path; to track a published release instead, use the OCI chart
pinned to a version:

```bash
helm upgrade --install obleth oci://ghcr.io/thediymaker/charts/obleth \
  --version 0.5.0 \
  --namespace obleth \
  -f my-values.yaml \
  --wait
```

The two sources are not interchangeable: editing the chart's own
`deploy/k8s/obleth/values.yaml` only changes the **local** path — the OCI
artifact carries the values published with that version. Keep per-deployment
settings in your own `-f` values file so they apply regardless of source.
`--wait` blocks until the rolled resources report Ready.

> Each workload rolls only when a value it reads changes. The gateway rolls on
> any change to the chart's obleth Secret (`checksum/secret`); the bundled
> Redis and ClickHouse roll only when their own password changes
> (`checksum/password`); the dashboard and the provisioner roll when
> `adminToken` changes (`checksum/admin-token`), and the dashboard also on any
> `controlPlane` value. Postgres reads its password only when it first creates
> its data directory, so it never rolls for one. With `obleth.existingSecret`
> (or `controlPlane.existingSecret`) the chart cannot see the values, so these
> checksums follow only the Secret's name: after rotating a value in place,
> restart the deployments that read it yourself, e.g. `kubectl rollout restart
> deployment/obleth-obleth -n obleth` (the gateway is `<release>-obleth`).

### Upgrading to a release with Redis authentication

The bundled Redis now requires a password, and `redis.password` is a required
value whenever `redis.enabled=true`. Generate it once and keep it with your
other deployment secrets, then pass the same value on every upgrade:

```bash
REDIS_PASSWORD="$(openssl rand -hex 32)"   # store this; reuse it on later upgrades
helm upgrade --install obleth deploy/k8s/obleth \
  --namespace obleth \
  -f my-values.yaml \
  --set redis.password="$REDIS_PASSWORD" \
  --wait
```

The gateway now reads `OBLETH_REDIS_URL` from the obleth Secret (rendered as
`redis://:<password>@<release>-redis:6379`) instead of a plain environment
value, and the bundled datastores read their passwords from the same Secret.
With `obleth.existingSecret`, add these keys to the pre-created Secret before
upgrading:

- `OBLETH_REDIS_URL` — always; embed the password for the bundled Redis, or
  use your external Redis URL.
- `REDIS_PASSWORD` — when `redis.enabled=true`; must match the password in
  `OBLETH_REDIS_URL`.
- `POSTGRES_PASSWORD` — when `postgres.enabled=true`.
- `OBLETH_CLICKHOUSE_PASSWORD` (already required) is also read by the bundled
  ClickHouse when `clickhouse.enabled=true`.

Use URL-safe characters for the Redis password (hex from `openssl rand -hex`),
since it is embedded in the connection URL.

## Pick a storage scenario

The bundled Postgres, Redis, and ClickHouse support three storage models. Ready-
made values files live in [`obleth/examples/`](obleth/examples/).

| Scenario | When to use | Values file | Data on restart |
| --- | --- | --- | --- |
| **Persistent (PVC)** | Self-hosted single cluster, no external DBs yet | [`values-persistent.yaml`](obleth/examples/values-persistent.yaml) | **Survives** (PVCs) |
| **Ephemeral** | Throwaway demo / CI / kicking the tires | [`values-ephemeral.yaml`](obleth/examples/values-ephemeral.yaml) | **LOST** (emptyDir) |
| **External** | Self-hosted with your own managed datastores | [`values-external.yaml`](obleth/examples/values-external.yaml) | Managed by you |
| **Production** | Redundant prod: external datastores + full hardening | [`values-production.yaml`](obleth/examples/values-production.yaml) | Managed by you |

The four profiles differ along two independent axes — **datastore durability**
(where state lives) and **workload posture** (how the stateless obleth pods are
hardened and made redundant):

| Profile | Datastores | Durability / HA | obleth replicas | Secrets | Use case |
| --- | --- | --- | --- | --- | --- |
| Ephemeral | Bundled, emptyDir | None — wiped on restart | 1 | `--set` | Demos, CI |
| Persistent | Bundled, PVC | Survives restarts; **no backups/HA** | 1 | `--set` | Single-cluster self-host |
| External | Yours | Whatever you operate | 3, ceiling above pool sum | `--set` | Self-host w/ managed DBs |
| Production | Yours (operator/managed) | Backups + HA + PITR (your tooling) | 3, ceiling above pool sum + PDB + anti-affinity | **existingSecret** | Redundant production |

> **Replicas share the fairshare limits.** Fairshare runs one scheduling pool
> per model (default `obleth.defaultModelMaxInFlight` slots, or the model's own
> `max_in_flight`), and `obleth.globalMaxInFlight` is a total ceiling across
> those pools — not a fairness input. Every limit you set is cluster-wide:
> pool sizes, the global ceiling, and per-tenant and per-key max in flight.
> Weights are ratios and apply as they are.
>
> With `obleth.fairshareSharedSlots: true` (the default) and more than one
> replica live, those limits are slots in Redis that all replicas draw from.
> Each replica keeps its own fair queue and decides which waiting request goes
> next; before admitting it, it takes a slot in one Redis script call that
> checks the model's pool, the global ceiling and the tenant's and key's caps
> together, and it gives the slot back in one call when the request finishes.
> So a model with 20 slots behind 3 replicas admits 20 requests on whichever
> replica they reach — long streams and keep-alive connections piling onto one
> replica no longer leave it queueing while the others sit on idle slots — and
> never more than 20 across the fleet. The details:
>
> - With a single live replica there is no Redis call on the request path.
> - Replicas heartbeat into Redis (`obleth.fairshareReplicaHeartbeatSecs`,
>   default 5 s). A crashed replica's slots return to the others once its
>   heartbeat expires (`obleth.fairshareReplicaTtlSecs`, default 15 s); until
>   then they stay taken, so the fleet runs below the limit for up to that
>   long. A replica that shuts down cleanly gives its slots back once drained.
>   Each replica also re-asserts what it really holds every heartbeat
>   interval, which repairs the count after a lost release.
> - When a slot frees on one replica, Redis notifies the replicas waiting for
>   that model and each tries once; a short randomized retry (100–250 ms)
>   covers a lost notification. Fairness is exact within a replica. Across
>   replicas a freed slot goes to whichever replica claims it first, so a
>   tenant's weighted share holds only as far as its requests reach the
>   replicas where others compete with it.
> - `obleth.fairshareSharedOrder: true` (`OBLETH_FAIRSHARE_SHARED_ORDER`, off
>   by default) keeps one order of waiting requests for all replicas in Redis
>   instead, so a tenant's share holds over the whole fleet. It counts while
>   every live replica has it on and ranks by the same algorithm. During a
>   rollout that turns it on or off, or from v2.17.0 or earlier, all replicas
>   decide for themselves until the last pod is replaced; no request is lost.
>   It takes about three times as much of Redis' time per request. Requests
>   that run for a second or more use the slots as fully as without it (within
>   0.1 percentage points as measured with three replicas); with requests of
>   100 ms, 1 to 4 points of the slots' time are lost, and with some 350
>   requests of 40 ms a second beside 256 long ones 5 to 8, while Redis is
>   busy two thirds of the time instead of one third. When
>   requests are so short and so many that slots would stand empty while Redis
>   works (from some 1,000 requests a second on, when they run for less than a
>   tenth of a second), the model with the most of them is set aside: each
>   replica decides for itself who goes next there, as without the switch, and
>   all other models keep the one order. A model comes back when its requests
>   have halved, or to try again after a minute, then two, up to sixteen. The
>   limits hold all the while. A
>   Redis with an `allkeys-*` eviction policy may evict the order, which all
>   replicas then start again; `volatile-lru`, as deployed here, does not.
> - The Fairshare page says which order is in use, and why it is not the
>   shared one. Each replica's `/metrics` has:
>
>   | Metric | What it says |
>   |---|---|
>   | `obleth_fairshare_shared_order` | 1 on a replica that follows the shared order |
>   | `obleth_fairshare_shared_order_listening` | 1 while the replica hears of slots on offer for it; at 0 for long, with the order on, it only finds them by asking |
>   | `obleth_fairshare_shared_order_models_set_aside` | models left out of the order for now, the same on every replica; the log and `/fairshare/live` name them |
>   | `obleth_fairshare_shared_order_events_total{event}` | `set_aside`: found requests too short and too many, and set a model aside; `left`: left the order because its calls kept failing; `restarted`: reported afresh after a call whose outcome it did not know; `returned`: gave back a slot whose request had gone |
>   | `obleth_fairshare_shared_order_offers_total{event}` | slots that went to another replica than the one that freed them: `taken`, `lapsed` (not collected in time), `refunded` (the request or the replica had gone) |
>   | `obleth_fairshare_shared_order_lines_voided_total` | times a replica lost its places in the order and lined up again |
>   | `obleth_fairshare_shared_order_calls_total{call}` | calls to Redis: `turn`, `poll`, `report`, `seed`, `heartbeat` |
>   | `obleth_fairshare_shared_order_script_seconds_total{call}` | time Redis worked on them; the rate over all replicas is the part of Redis' one thread they take |
>   | `obleth_fairshare_shared_order_muted_seconds_total` | time a replica was told to wait before it lines up again |
>
>   Offers and voided lines are counted by the replica whose call finds them,
>   so add up all replicas.
> - If Redis is unreachable, or answers slower than the gateway's Redis
>   response timeout (`OBLETH_REDIS_RESPONSE_TIMEOUT_MS`, default 250 ms), a
>   replica falls back to the split below, logs once, and returns to shared
>   slots after its holdings are reconciled. It never admits without a limit.
>
> The split is what `obleth.fairshareReplicaAware: true` (the default) means:
> each replica enforces the configured value divided by the live replica
> count, rounded up and never below 1. It applies whenever shared slots are
> off or unavailable. Rounding up lets the fleet run up to one slot per
> replica over a limit, and replicas cannot lend each other idle slots, so one
> can queue while another has room. Setting both options to `false` restores
> per-replica limits, where N replicas admit N × every number.
>
> The dashboard's fairshare page shows the cluster-wide in-flight count
> against the configured capacity in shared mode, next to the answering
> replica's own, and flags fallback. Queues, tenant rows and the history chart
> (`obleth.fairshareHistorySecs`, in memory) are the answering replica's own.

> The bundled datastores are single plain Deployments with no replication or
> backups — intentionally. Making them HA is the job of purpose-built operators
> (CloudNativePG, Altinity ClickHouse, an HA Redis), so production points obleth
> at external datastores rather than reimplementing stateful HA in this chart.


```bash
helm install obleth deploy/k8s/obleth -n obleth --create-namespace \
  -f deploy/k8s/obleth/examples/values-persistent.yaml \
  --set obleth.adminToken="$(openssl rand -hex 32)" \
  --set postgres.password="$(openssl rand -hex 16)" \
  --set redis.password="$(openssl rand -hex 32)" \
  --set clickhouse.password="$(openssl rand -hex 16)" \
  --set controlPlane.dashboardPassword="$(openssl rand -hex 16)" \
  --set controlPlane.dashboardSessionSecret="$(openssl rand -hex 32)"
```

### 1. Persistent (PVC) — recommended for self-hosting

Each bundled datastore has a `persistence` block. When `enabled: true` (the
default) the chart provisions a PVC and uses the `Recreate` rollout strategy so
data survives pod restarts and reschedules. Requires a `StorageClass` (most
clusters ship a default; `kubectl get storageclass` to check).

```yaml
postgres:
  persistence:
    enabled: true
    size: 10Gi
    storageClass: ""        # "" = cluster default; set a name to pin one
    accessMode: ReadWriteOnce
redis:
  persistence: { enabled: true, size: 1Gi }
clickhouse:
  persistence: { enabled: true, size: 20Gi }
```

### 2. Ephemeral (test only) — data is lost on restart

Set `persistence.enabled: false` to use `emptyDir`. **Every datastore pod
restart wipes all tenants, keys, models, config, and usage history.** Use only
for demos/CI or clusters with no `StorageClass`.

```yaml
postgres:   { persistence: { enabled: false } }
redis:      { persistence: { enabled: false } }
clickhouse: { persistence: { enabled: false } }
```

### 3. External — managed or self-hosted datastores

Disable the bundled containers and point obleth at endpoints you operate. This is
the recommended production topology — stateful systems get real backups/HA.

```yaml
postgres:
  enabled: false
  external: { url: "postgres://obleth:pass@my-pg:5432/obleth" }
redis:
  enabled: false
  external: { url: "redis://:pass@my-redis:6379" }
clickhouse:
  enabled: false
  user: obleth
  password: "pass"          # obleth authenticates with these even when external
  db: obleth
  external: { url: "http://my-clickhouse:8123" }
benchmarkBackend:
  enabled: false
```

Need to stand the external datastores up quickly in Docker? Use
[`deploy/docker/datastores.compose.yml`](../docker/datastores.compose.yml):

```bash
cd deploy/docker
cp datastores.env.example datastores.env   # edit the passwords
docker compose --env-file datastores.env -f datastores.compose.yml up -d
```

See [obleth.com — Self-Hosting](https://obleth.com/docs/guides/self-hosting) for
the full walkthrough.

## Production hardening

These apply to every profile but are tuned for the **Production** one. All are
toggles in `values.yaml`, on by sensible defaults.

- **Restricted Pod Security Standard.** The stateless workloads (obleth,
  control-plane, benchmark-backend) run with `runAsNonRoot`, `seccompProfile:
  RuntimeDefault`, `allowPrivilegeEscalation: false`, and all capabilities
  dropped (`podSecurityContext` / `securityContext`). UID is not pinned — the
  images already ship distinct non-root users (obleth 10001, control-plane
  1000). The bundled datastores are excluded on purpose (their official images
  manage their own users).
- **Pre-created Secrets (`existingSecret`).** Point the chart at a Secret you
  created out-of-band so real credentials never enter values files or
  `--set`/CLI history. `obleth.existingSecret` must carry `OBLETH_ADMIN_TOKEN`,
  `OBLETH_DATABASE_URL`, `OBLETH_REDIS_URL`, `OBLETH_CLICKHOUSE_PASSWORD`,
  `OBLETH_ENCRYPTION_KEY`, `OBLETH_API_KEY_PEPPER`, `OBLETH_SLACK_WEBHOOK_URL`,
  (optional — only if you want the JWT bearer path) `OBLETH_JWT_ISSUERS`, and,
  for each bundled datastore you keep enabled, `POSTGRES_PASSWORD` /
  `REDIS_PASSWORD`;
  `controlPlane.existingSecret` must carry `DASHBOARD_PASSWORD`,
  `DASHBOARD_SESSION_SECRET`, `DATABASE_URL`, and (for the break-glass admin and
  SSO) `DASHBOARD_ADMIN_EMAIL`, `BETTER_AUTH_URL`, `OIDC_PROVIDERS` and,
  to skip the approval step, `OIDC_AUTO_APPROVE`. See
  [`values-production.yaml`](obleth/examples/values-production.yaml).
- **A database login of the dashboard's own.** On the bundled Postgres the
  dashboard signs in as `obleth_dashboard`, which can use the four sign-in
  tables and nothing else: not provider keys, API key hashes or settings. The
  pod's `database-login` init container creates it and is the only part of the
  dashboard that is given the gateway's login. With an external Postgres or
  `controlPlane.existingSecret`, put a user of its own in `DATABASE_URL`
  (`postgres://obleth_dashboard:...`, the same database). The init container
  creates it when the gateway's user may create roles; otherwise run
  `create role obleth_dashboard login password '...'` first. It makes the grants
  either way. While `DATABASE_URL` still names the gateway's user, the init
  container logs a warning and changes nothing.
- **Spread + disruption protection.** `affinity.antiAffinity` (`soft`/`hard`)
  spreads obleth replicas across nodes; `podDisruptionBudget` keeps a minimum
  available during drains/upgrades (rendered only when the minimum replica
  count is above 1: `hpa.minReplicas > 1` with the HPA enabled, otherwise
  `replicas > 1`; a PDB over a single pod would block node drains).
- **Private video jobs.** `obleth.videoJobScope: key` (the default) makes each
  video generation job private to the API key that created it: another key of
  the same tenant (in practice, another user) gets a 404 on its poll,
  download and delete, and `GET /v1/videos` lists only the caller's own jobs.
  Set `tenant` to share jobs across all of a tenant's keys. Another tenant's
  job is a 404 either way; an invalid value falls back to `key`.
- **NetworkPolicy (opt-in).** `networkPolicy.enabled: true` restricts bundled
  Postgres to the obleth and control-plane pods, bundled Redis and ClickHouse
  to the obleth pods, and the Management API port (9180) to the control-plane
  and provisioner. The data-plane port (8080) stays open to clients and ingress
  controllers, and the metrics port (9091) stays open so a Prometheus in
  another namespace can scrape it. Requires a CNI that enforces NetworkPolicy;
  inert otherwise. The datastore policies are a no-op for external datastores.

## Capacity discovery

A model's fairshare pool is normally sized by its `max_in_flight`. A model in
the `discovered` capacity mode instead takes its pool size from its live
backend, so the gateway's limit follows whatever scales the backend:

```text
pool size = max(1, ceil(summed concurrency of the ready serving replicas × capacity_headroom))
```

The summed concurrency is ready replicas × the per-replica concurrency, or,
for endpoints that set their own `max_in_flight`, each ready endpoint's value
added up.

Every gateway replica re-reads the backend every
`obleth.capacityDiscovery.intervalSecs` (default 15) and treats the result as
the model's configured, cluster-wide pool size, held across the gateway
replicas like any other (shared slots, or the split when those are off or
unavailable; see above). A change resizes the pool without cutting in-flight requests, and
growth admits queued requests at once. Nothing is written to the database.

On the `kubernetes` source each pass also reads what the model's servers are
running and queueing, from every ready pod's vLLM `/metrics`
(`obleth.capacityDiscovery.serverLoad`, on by default). Slots are the
gateway's count; a server can hold fewer, since long prompts fill its KV
cache first, and vLLM then queues further requests on that one server.
Background work (batches, background keys) starts only what the servers have
room for: each server's free sequences, within what its KV cache can take at
the size of the requests it is running, and none on a server that has a
queue or a full cache. The rest waits at the gateway, where it can go to
whichever server frees up, counts as waiting work for an autoscaler, and
has not started its time limit. Interactive requests are not held back.

It never holds background work back more than without it: a server whose
metrics cannot be read (no answer within 3 seconds, refused, not vLLM, or no
port to read) counts as having all its sequences free, and a model none of
whose servers answer is not limited at all. Servers that cannot be read are
reported: a warning in the gateway's log when some or all of a model's
servers stop answering (one information line for servers that are not vLLM),
the model's capacity status (**Server metrics** on
its Capacity card, `servers_read` and `servers_unread` in
`GET /api/v1/capacity/discovery`), and the
`obleth_capacity_discovery_servers{state="unread"}` gauge. The gateway reads
each pod directly, so a network policy that admits only an ingress or proxy
in front of the model pods shows them all as not read. A policy that does admit
the gateway may still refuse it for a second or two after it starts, so servers
that refuse the first reading are read again after 2 seconds, before anything
is logged.

**Where replicas are counted** (`capacity_source`, per model):

- `endpoints` (the default): the model's enabled, healthy endpoints; under
  `failover` only the endpoint in use counts, since the others are standbys. A
  model with no endpoint rows counts its `api_base` while it is healthy. Needs
  no Kubernetes access and works the same with backends anywhere.
- `kubernetes`: the ready endpoints of a Service, read from its EndpointSlices.
  The Service is `capacity_service`, or the
  `obleth.capacityDiscovery.defaultService` template filled in for the model
  (`{upstream_model}`, `{model_name}`; for example `"{upstream_model}"` when
  each Service is named after the model it serves). The namespace is
  `capacity_namespace`, or, when unset, each namespace in
  `obleth.capacityDiscovery.namespaces` in order: the first one that has the
  Service wins. An endpoint counts when it is ready, serving and not
  terminating; endpoints listed in more than one slice count once. Only
  replica counts are read: no pod, spec or environment.

Which pods a Service counts is decided by the Service's own selector. For
multi-node serving where only some pods take requests (for example a leader or
head pod in front of workers), point the model at a Service whose selector
matches just those pods.

**Per-replica concurrency** is set by the operator, since it rarely changes:
the model's `per_replica_max_in_flight` (the requests one replica serves at
once, e.g. your server's max concurrent sequences, such as vLLM
`--max-num-seqs`). It is required for the `kubernetes` source, and for
`endpoints` unless every endpoint sets its own `max_in_flight`; a model write
without it is refused with a message saying what to set. On the `endpoints`
source an endpoint's own `max_in_flight` wins for that endpoint, and the
model's value covers the rest: endpoints at 8 and 2 plus one unset with a
per-replica value of 4 make a pool of 14.

**Fallbacks:** when the source reports no serving replica or does not answer
(scale to zero, a rollout, the Service not there, the API server briefly
away), the last derived value holds, or the static `max_in_flight` (or
`obleth.defaultModelMaxInFlight`) if nothing was derived yet. A namespace that
fails to answer is not skipped in favour of a later one. A model that cannot
be discovered as configured (no Service, a namespace outside the list) uses its
static value. Each change of state is logged once.

**Autoscalers:** capping the gateway at 100% of ready capacity still lets an
autoscaler that scales on backend utilization or running requests (for example
one targeting a fraction of the server's own concurrency limit) see saturation
and add replicas; the new replicas raise the pool on the next pass. An
autoscaler that scales on queue depth only sees a queue if requests can wait at
the backend: give such models a `capacity_headroom` above 1 (1.25 admits a
quarter more than the ready capacity).

**RBAC (kubernetes source only):** with `obleth.capacityDiscovery.enabled` and
at least one namespace listed, the chart creates a ServiceAccount for the
gateway pods and, in each listed namespace, a Role granting only
`get`/`list`/`watch` on `endpointslices` in the `discovery.k8s.io` API group,
plus a RoleBinding to that account. Nothing on pods, Services or Secrets is
granted, and there is no ClusterRole: the permission reveals only Service
endpoint addresses (pod IPs and names) and readiness. The namespaces must exist
and the account running `helm` must be allowed to create Roles in them. With no
namespaces listed nothing is rendered and the gateway keeps its default
account. A Service with a selector always has at least one EndpointSlice, kept
by the EndpointSlice controller; a Service without a selector needs slices
labelled `kubernetes.io/service-name` from whatever manages its endpoints.

A kubernetes-source model with no per-replica value, whose namespace is outside
the list, or that has no Service and no default template to fall back on (or a
template that does not give a valid Service name for it), is refused when it is
saved. The dashboard's model page and `GET /api/v1/capacity/discovery` show,
per discovered model, the Service and the namespace it was found in, the ready
replicas, the per-replica value, the derived pool size, the model's
cluster-wide and this gateway's in-flight counts, the last refresh and the reason when discovery has no answer;
`obleth_capacity_discovery_models{state}` counts models by state. The model
page picks the Service from those the gateway can see:
`GET /api/v1/capacity/services` lists every Service in the allowed namespaces
with its ready endpoint count, built from the same EndpointSlice reads (no
extra permission) and cached for 15 seconds, and with `?model=` names the
Service that model would use by default and where it was found. See
[`values-capacity-discovery.yaml`](obleth/examples/values-capacity-discovery.yaml)
for settings and examples.

## Cluster inventory

The Overview can show how much of the whole cluster is working, held by
models, used by other work, or free, not only how busy the models are. Each
hardware kind (GPUs, accelerator cards, CPU cores) gets its source on the
dashboard's **Settings → Cluster inventory**:

- **Kubernetes**: the nodes that carry a resource such as `habana.ai/gaudi` or
  `nvidia.com/gpu` (optionally only those matching a label selector), and what
  the pods on them request. A cordoned or not-ready node counts as out of
  service.
- **Fixed total**: a number you type in, for clusters the gateway cannot read.
  The Overview then splits only what models hold from what they do not.
- **Off** (the default): the Overview shows only what models hold.

The Kubernetes source needs `list` on nodes and pods cluster-wide, which the
chart grants only when asked:

```yaml
obleth:
  clusterInventory:
    clusterRead: true
```

That renders a ClusterRole and a ClusterRoleBinding to the gateway's
ServiceAccount. Of what it reads the gateway keeps only each node's readiness,
cordon and allocatable resources, and each pod's node and resource requests.
The permission itself is wider: whoever holds the gateway's token can read
every pod's spec in every namespace, including environment values written into
it (not Secrets). Where that is too much, leave it off and use a fixed total.
**Test** on the settings page says whether the grant is in place and lists the
resources the nodes offer.

Two things keep the split right:

- Count the nodes your models run on. A label selector that leaves some of
  them out makes other work look smaller, because what those models hold is
  taken off what is requested on the nodes that are counted.
- Give each model its **hardware per replica**. A model without one cannot be
  told from other work, and the Overview says how many there are.

## What the chart starts

A self-contained demo install brings up:

| Workload | Purpose |
| --- | --- |
| obleth | Data plane, Management API, metrics |
| control-plane | Dashboard |
| postgres, redis, clickhouse | Bundled datastores |
| benchmark-backend | Default upstream when no models are registered |

All pods should reach `Running` before post-install configuration.

## Post-install (required)

Helm does **not** register models or create tenant API keys. A fresh install has
an empty model registry until you configure it.

### 1. Reach the Management API

```bash
kubectl port-forward -n obleth svc/obleth 9180:9180
```

Use your cluster Ingress or an internal Service URL instead if you already expose
`:9180`.

### 2. Create a tenant and mint a key

There is no shared proxy key. Each client needs a tenant-scoped secret, `sk_...`
unless Settings › Keys chose another prefix (keys already made keep working
whatever their prefix):

```bash
TOKEN=<your-OBLETH_ADMIN_TOKEN>

TID=$(curl -s -X POST http://localhost:9180/api/v1/tenants \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"my-team","weight":200,"tokens_per_minute":500000}' \
  | jq -r .id)

SECRET=$(curl -s -X POST "http://localhost:9180/api/v1/tenants/$TID/keys" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name":"prod"}' \
  | jq -r .secret)
```

Store `SECRET` immediately — it is shown once.

### 3. Register models

```bash
curl -s -X POST http://localhost:9180/api/v1/models \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "model_name": "my-model",
    "upstream_model": "meta-llama/Llama-3-8b-instruct",
    "api_base": "http://my-inference-gateway.inference.svc.cluster.local:8080/v1",
    "enabled": true
  }'
```

| Field | Rule |
| --- | --- |
| `api_base` | Provider **base** URL ending in `/v1`, not a full endpoint path |
| `upstream_model` | Bare model id sent to the upstream (as the inference server expects it) |
| `model_name` | Client-facing alias; what callers pass as `"model"` |

You can also import models from the control-plane dashboard (Models → Import).

### 4. Call the data plane

```bash
curl -s http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer $SECRET" \
  -H "Content-Type: application/json" \
  -d '{"model":"my-model","messages":[{"role":"user","content":"hi"}],"max_tokens":32}'
```

Port-forward `svc/obleth` on `:8080`, or use your Ingress on `ingress.servicePort`.

## Dashboard login & SSO

The dashboard signs in with an **email address and password**. A local
"break-glass" admin is seeded on first boot and always works, even when an
identity provider is unreachable. OIDC single sign-on is optional and layered on
top.

### Break-glass admin (required)

| Value | Maps to | Notes |
| --- | --- | --- |
| `controlPlane.dashboardAdminEmail` | `DASHBOARD_ADMIN_EMAIL` | Must be a real email address — a bare username is rejected. Defaults to `admin@example.com`. |
| `controlPlane.dashboardPassword` | `DASHBOARD_PASSWORD` | At least 8 characters, or the admin is not seeded. |

The account is created only on first boot when no admin exists yet. If you set an
invalid email or a too-short password, **no admin is created and you cannot log
in** — fix the values and reinstall/restart.

### OIDC single sign-on (optional)

```yaml
controlPlane:
  # External, browser-facing dashboard URL — used to build OIDC redirect URIs.
  betterAuthUrl: "https://dashboard.example.com"
  oidcProviders: |
    [{"providerId":"globus","displayName":"Globus","discoveryUrl":"https://auth.globus.org/.well-known/openid-configuration","clientId":"ID","clientSecret":"SECRET","scopes":["openid","email","profile"]}]
```

### Mapping user fields from non-standard claims

An optional `claims` object chooses which OIDC claim each user field is read
from, overriding the standard claim of the same name:

```yaml
controlPlane:
  oidcProviders: |
    [{"providerId":"globus","displayName":"Globus",
      "discoveryUrl":"https://auth.globus.org/.well-known/openid-configuration",
      "clientId":"ID","clientSecret":"SECRET",
      "scopes":["openid","email","profile"],
      "claims":{"email":"preferred_username"}}]
```

Mappable fields are `email`, `name` and `image` — the only profile fields
better-auth writes onto a user.

**Why you will probably want this.** Institutional IdPs routinely release an
`email` that is not the identifier the institution keys accounts on. Globus is
a clear case: for an Example University identity it sends

```
email               Jane.Doe@university.example   <- a display alias
preferred_username  user@university.example       <- the canonical institutional id
```

Without a mapping, obleth keys the account on the alias, so the same human
signs in and arrives as a second, unrecognised user — and if a local admin
already exists under the canonical address, the two never connect.

To see what your IdP actually sends, decode the stored ID token rather than
guessing:

```bash
psql "$DATABASE_URL" -At -c \
  "select \"idToken\" from account where \"providerId\"='globus' limit 1" \
  | cut -d. -f2 | base64 -d 2>/dev/null | python3 -m json.tool
```

A missing, empty, or non-string mapped claim falls back to the standard claim,
so a mapping can never blank out a field the IdP did supply. An unknown field
name is rejected with an explicit error rather than accepted and ignored.

`overrideUserInfo: true` re-applies the profile (and therefore the mapping) to
an **existing** user on every sign-in, instead of only at sign-up. Set it when
correcting a mapping after users already exist — otherwise the fix only applies
to accounts created from then on, and anyone who already signed in keeps the
wrong address.

> Changing `claims.email` changes the identity users are keyed on. Existing
> accounts are **not** merged: obleth finds a returning user by the provider's
> `sub`, so they keep their original row and (unless `overrideUserInfo` is set)
> their original email. Linking an SSO login to a pre-existing local account
> with the same address is a separate feature — better-auth's
> `account.accountLinking`, which obleth does not enable, and which deserves
> care because auto-linking on an unverified email is an account-takeover
> vector.

An optional `authentication` field selects how the client authenticates to the
IdP's **token** endpoint: omit it for the default, which sends
`client_id`/`client_secret` in the request body (`client_secret_post`), or set
`"basic"` for an IdP that only accepts HTTP Basic (`client_secret_basic`).

Most providers accept both regardless of what their discovery document
advertises — Globus, for one, advertises only `client_secret_basic` but
authenticates body credentials fine, so the example above needs no override.
Reach for this only when a provider genuinely refuses.

The symptom that points here is distinctive: the IdP login succeeds, the
browser comes back to the dashboard, and *then* the callback errors — because
the failure is in the server-to-server code exchange, not in anything visible
in the browser flow. If you see that, check the provider's
`token_endpoint_auth_methods_supported` and set `authentication` to match. Only
`"basic"` and `"post"` are accepted; the discovery-document spellings
(`client_secret_basic` / `client_secret_post`) are rejected with an explicit
error rather than silently falling back to the body.

An optional `pkce: true` sends a PKCE code challenge with the authorization
request and the matching verifier at the token exchange (RFC 7636), so an
intercepted authorization code cannot be redeemed on its own. It is off by
default, matching better-auth; turn it on for any provider that supports it
(Dex, Keycloak, Globus, Entra ID, and Okta all do).

Register this redirect URI with your identity provider (one per `providerId`):

```
https://<betterAuthUrl host>/api/auth/oauth2/callback/<providerId>
```

### New users start pending

When someone signs in via SSO for the first time, their account is created with
**no access**. An admin grants access on the dashboard's **Users** screen by
assigning a role (`admin` or `user`) and a tenant. Users with the `user` role
get a self-service portal (model list, their own API keys and usage); admins get
the full dashboard.

### Production (`existingSecret`)

With `controlPlane.existingSecret` set, the chart renders **no** control-plane
Secret, so the pre-created Secret must carry every key: `DASHBOARD_PASSWORD`,
`DASHBOARD_SESSION_SECRET`, `DATABASE_URL`, `DASHBOARD_ADMIN_EMAIL`,
`BETTER_AUTH_URL`, and `OIDC_PROVIDERS` (plus `OIDC_AUTO_APPROVE: "true"` if
first sign-ins should not wait for approval). `DASHBOARD_SESSION_SECRET` is reused as
`BETTER_AUTH_SECRET` when the latter is absent. See
[`values-production.yaml`](obleth/examples/values-production.yaml).

Full configuration reference and screenshots: the
[Dashboard SSO guide](https://obleth.com/docs/guides/dashboard-sso).

## Common gotchas

### Datastore pods stuck `Pending` (PVC never binds)

A bundled datastore pod that stays `Pending` after install almost always means
its PVC did not bind. Check:

```bash
kubectl get pvc -n obleth
kubectl describe pvc <release>-postgres -n obleth
```

If the PVC shows `no persistent volumes available for this claim and no storage
class is set`, the cluster has **no default StorageClass** and you left
`persistence.storageClass` empty (the chart then omits `storageClassName`, so
the claim matches nothing). The persistent scenario assumes either a default
StorageClass or an explicit class. Fix with one of:

```bash
# Pin a class per datastore (find names with: kubectl get storageclass)
--set postgres.persistence.storageClass=local-path \
--set redis.persistence.storageClass=local-path \
--set clickhouse.persistence.storageClass=local-path

# ...or mark one StorageClass the cluster default (one-time, cluster-wide)
kubectl patch storageclass <name> \
  -p '{"metadata":{"annotations":{"storageclass.kubernetes.io/is-default-class":"true"}}}'
```

If the PVC is `Bound` but the datastore pod sits in `ContainerCreating` with
`AttachVolume.Attach failed ... does not contain driver`, the storage driver is
not installed on the node the pod landed on (common when a CSI driver runs on
a subset of nodes). Keep the datastores on nodes that have it:

```bash
--set 'datastores.nodeSelector.longhorn\.io/disk-ready=true'
# or in values: datastores: { nodeSelector: { ...label of nodes with the driver... } }
```

`datastores.tolerations` is there too, for storage nodes that carry a taint.

`local-path` (k3s/k0s) and similar node-local provisioners use
`volumeBindingMode: WaitForFirstConsumer` — the PVC binds only once a consuming
pod is scheduled, and the volume is then pinned to that node. That is fine for a
single-cluster self-host, but the data does **not** move if the node is lost;
use the External scenario for true HA.

### SSRF and in-cluster `api_base`

By default, obleth allows private/LAN upstream addresses when registering models.
Cluster DNS names such as `*.svc.cluster.local` typically resolve to RFC1918
addresses and work without `obleth.allowedPrivateCidrs`.

If you enable **strict SSRF** (`OBLETH_BLOCK_PRIVATE_NETWORKS=1`), private
targets are rejected unless listed:

```yaml
obleth:
  allowedPrivateCidrs: "10.0.0.0/8"
```

Model registration failures from the SSRF guard return `400` from the Management
API with a blocked-host message.

### Secrets in values files

Do not commit production tokens or passwords. Prefer:

```bash
helm install obleth deploy/k8s/obleth \
  --set obleth.adminToken="$(openssl rand -hex 32)" \
  --set postgres.password="$(openssl rand -hex 16)" \
  --set redis.password="$(openssl rand -hex 32)" \
  ...
```

Or maintain a local `values-prod.yaml` that stays out of git.

## Production topology

For production, use the **External** storage scenario above: disable the bundled
datastores and point obleth at managed/operator endpoints (CloudNativePG for
Postgres, an operator/managed ClickHouse, and HA Redis). Keep
`benchmarkBackend.enabled: false` and set a real `obleth.upstreamBaseUrl`.

See [Modular deploy](https://obleth.com/docs/guides/modular-deploy) and
[Self-Hosting](https://obleth.com/docs/guides/self-hosting) on obleth.com.
