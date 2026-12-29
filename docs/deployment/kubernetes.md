---
title: "Kubernetes with Helm"
description: "Install PYN on Kubernetes with the Helm chart: external PostgreSQL and bucket, secrets by reference, scale-out, ingress, blue/green slots and canary releases."
audience: operator
---

# Kubernetes with Helm

Part of [Deployment](../deployment.md). The chart in [`deploy/helm/pyn`](https://github.com/avalon-initiative/pyn/tree/main/deploy/helm/pyn) runs the server and the web app on Kubernetes. Provisional: the chart is new, and the static checks and the kind-cluster test in CI are its only test so far; it is installed from a checkout of the release tag, not from a chart repository.

State stays outside the chart: PostgreSQL and the S3-compatible bucket are yours, and the chart only references them. Everything secret is read from an existing Secret by name and key; no secret value is ever written into a manifest or a values file.

## What the chart deploys

| Object | Notes |
| --- | --- |
| Server `Deployment` (a `Rollout` with [canary releases](#canary-releases)) and `Service` (port 7878) | Probes on `/healthz` (startup and liveness) and `/readyz` (readiness), a stop grace period above the drain delay plus the shutdown grace, a rolling update that never removes a ready copy first, anti-affinity and topology spread, a `PodDisruptionBudget`, an optional autoscaler. Runs as the image's user `pyn` (uid 10001) with a read-only root filesystem and no capabilities |
| Web `Deployment` and `Service` (port 8080) | The [web image](https://github.com/avalon-initiative/pyn-web/blob/main/docs/image.md) proxies `/v1`, `/openapi.json`, `/healthz` and `/readyz` to the server `Service` by its full name (`<service>.<namespace>.svc.<clusterDomain>`, because nginx does not use the pod's DNS search domains; set `clusterDomain` if the cluster's is not `cluster.local`), which spreads them over the server copies. Runs as uid 101 |
| `Ingress` | Optional. `ingressClassName`, annotations and TLS secrets are values; nothing is specific to a cloud provider |
| `ServiceAccount` | Without a token mounted |
| Hook `Job`, `ServiceAccount`, `Role` and `RoleBinding` | Make the [internal TLS certificate](#internal-traffic) before install and upgrade, unless an existing `Secret` or cert-manager supplies it |

The server image is `ghcr.io/avalon-initiative/pyn-core:<appVersion>` and the web image `ghcr.io/avalon-initiative/pyn-web:<web.image.tag>`. They are released apart, so the chart pins the server by its `appVersion` and the web app by its own value, and neither needs to match the other.

## Install

1. Create the Secrets in the namespace. The names and keys below are the defaults; any other names go in the values.

   ```bash
   kubectl create namespace pyn
   kubectl -n pyn create secret generic pyn-database --from-literal=url='postgres://pyn:<password>@db.example.com:5432/pyn?sslmode=verify-full'
   kubectl -n pyn create secret generic pyn-secret-key --from-literal=secret-key="$(openssl rand -hex 32)"
   kubectl -n pyn create secret generic pyn-s3 --from-literal=access-key-id='<key id>' --from-literal=secret-access-key='<secret>'
   ```

   `PYN_SECRET_KEY` must be the same in every copy and every slot, and kept: a lost key is a [recovery](recovery.md#lost-secret-key). Prefer a secret manager that writes the Secret for you over typing values into a shell history. A Kubernetes Secret is only as private as the cluster's encryption at rest and RBAC.

2. Write a values file with the settings that are yours (everything else keeps its default):

   ```yaml
   config:
     publicUrl: https://pyn.example.com
     # Required with the ingress: your pod network and any proxy in front of the cluster.
     trustedProxyAddresses: [10.42.0.0/16]
   objectStore:
     s3:
       endpoint: https://nyc3.digitaloceanspaces.com
       region: nyc3
       bucket: my-pyn-space
   ingress:
     enabled: true
     className: traefik
     host: pyn.example.com
     tls:
       - secretName: pyn-tls
         hosts: [pyn.example.com]
   ```

   Set TLS 1.3 as the minimum in the ingress controller, since the `pyn` command accepts nothing older. The chart cannot
   set it for you. With Traefik, define a `TLSOption` with `minVersion: VersionTLS13` and name it in the annotation
   `traefik.ingress.kubernetes.io/router.tls.options: <namespace>-<name>@kubernetescrd`. With ingress-nginx, set
   `ssl-protocols: TLSv1.3` in the controller's ConfigMap.

3. Install and check:

   ```bash
   helm install pyn deploy/helm/pyn --namespace pyn -f values.yaml
   kubectl -n pyn rollout status deploy/pyn-server
   kubectl -n pyn port-forward svc/pyn-server 7878:7878 &
   curl -fsS http://127.0.0.1:7878/readyz
   ```

4. Finish first-run setup through the public address. The chart runs two server copies by default and each would generate its own token, so before installing create a Secret that all of them read and name it in the values (or [bootstrap from a Secret](#bootstrap-from-a-secret)):

   ```bash
   kubectl -n pyn create secret generic pyn-setup --from-literal=setup-token="$(openssl rand -hex 16)"
   kubectl -n pyn get secret pyn-setup -o jsonpath='{.data.setup-token}' | base64 -d   # the token to enter at setup
   ```

   ```yaml
   setupToken:
     existingSecret: pyn-setup
   ```

   With one copy no Secret is needed: the token is in its log.

`sslmode=verify-full` in the URL above checks the database's certificate and name; a certificate from a private authority also needs that authority's root, as [below](#external-postgresql-and-the-bucket) describes. The server refuses a database on another machine whose certificate would not be verified, unless `server.env.PYN_DATABASE_ALLOW_UNVERIFIED: "true"` accepts it on a network you control.

A server that cannot reach PostgreSQL or the bucket when it starts exits with the reason in `kubectl logs`, and Kubernetes starts it again until it can; the bucket is checked with a marker object ([several copies on a bucket](several-copies.md#several-copies-on-a-bucket)). The start-up probe limits how long a start, migrations included, may take before `/healthz` answers: five minutes by default (`server.probes.startup`). A server that loses PostgreSQL or the bucket after it has started stays up and is not ready until both answer again.

## External PostgreSQL and the bucket

| Setting | Value |
| --- | --- |
| `database.url` | Secret name and key holding the connection URL, read as `PYN_DATABASE_URL`. The database must exist, or add `server.env.PYN_CREATE_DATABASE: "true"`. A database outside the pod needs TLS 1.3 ([database connection](../configuration.md#database-connection)); for one without TLS add `server.env.PYN_DATABASE_ALLOW_PLAINTEXT: "true"`. The certificate must be verified: put `sslmode=verify-full` in the URL, and give a private authority's certificate with `--set-file server.env.PGSSLROOTCERT=ca.crt`; or accept an unverified one on a network you control with `server.env.PYN_DATABASE_ALLOW_UNVERIFIED: "true"` |
| `objectStore.s3.endpoint`, `region`, `bucket`, `pathStyle`, `prefix` | Plain values for `PYN_S3_*`; `pathStyle: true` for RustFS, MinIO and servers that cannot resolve `<bucket>.<host>`. The defaults are placeholders: set the endpoint and the bucket. The endpoint must be `https://`; for one without TLS add `server.env.PYN_S3_ALLOW_PLAINTEXT: "true"`. For a private authority's certificate, mount it with `server.extraVolumes` and `server.extraVolumeMounts` and set `server.env.SSL_CERT_FILE` ([object store](../configuration.md#s3-compatible-object-store)) |
| `objectStore.s3.accessKeyId`, `secretAccessKey` | Secret names and keys of the credentials |
| `objectStore.type: filesystem` | Mounts `objectStore.filesystem.existingClaim` at `/data` instead of a bucket. One copy, or a `ReadWriteMany` claim; two slots need a bucket or such a claim |

Size PostgreSQL's connection limit for every copy of every slot together, and add the lifecycle rule that aborts incomplete multipart uploads ([several copies on a bucket](several-copies.md#several-copies-on-a-bucket)).

The image sets `PYN_DATA_DIR=/data`, which the server refuses together with a bucket (an empty value counts as unset). The chart therefore starts the server through `env -u PYN_DATA_DIR pyn-server` when it uses a bucket; `server.unsetDataDir: false` drops that.

Other settings go in `server.env` as plain values (any `PYN_*` from [configuration](../configuration.md)) or `server.extraEnv` for entries that read a Secret. Email is `smtp.*` with the user and password by Secret reference ([email](compose.md#email)).

## Bootstrap from a Secret

A server that reads a [bootstrap file](../configuration.md#bootstrap-file) at start comes up already set up: the first administrator and the setup choices come from the file, no setup token is printed, and there is no setup page to find. With `bootstrap.enabled` the chart mounts a Secret read-only (mode 0400, readable by the pod's group) and sets `PYN_BOOTSTRAP_FILE`. The whole Secret is mounted, so the file's relative `*_file` entries (the administrator's password, a credential's secret) read other keys of the same Secret:

```bash
kubectl -n pyn create secret generic pyn-bootstrap \
  --from-file=bootstrap.toml=./bootstrap.toml \
  --from-file=admin-password=./admin-password
```

```toml
[server]
public_url = "https://pyn.example.com"
registration = "invite"

[administrator]
username = "admin"
email = "admin@example.com"
password_file = "admin-password"
```

```yaml
bootstrap:
  enabled: true
  existingSecret: pyn-bootstrap
```

Every copy applies the file at start and the first one wins, so several replicas and both slots can mount the same Secret. Once the server is set up the administrator and `[server]` entries are ignored, so the `admin-password` key can be removed from the Secret (and its `password_file` line from the file); a service credential is never revoked by removing it from the file, see [rotation](../configuration.md#bootstrap-file). `pyn-server --check-config` validates the file before a rollout.

## Several copies

`server.replicas` sets the copies. Above one the chart sets `PYN_INSTANCES` for you: the replicas, the autoscaler's `maxReplicas` when it is on, or `instances` when you set it. What is and is not safe with several copies is in [scale-out](../concepts/scale-out.md); the balancer settings are in [load balancing](../load-balancing.md), which the chart follows:

- Probes: `/healthz` for start-up and liveness, `/readyz` for readiness. A copy that loses the database or bucket leaves the `Service` without being restarted.
- Stopping: `server.shutdown.drainDelaySecs` (20) and `graceSecs` (30) become `PYN_SHUTDOWN_DRAIN_DELAY_SECS` and `PYN_SHUTDOWN_GRACE_SECS`, and `terminationGracePeriodSeconds` is their sum plus 15 seconds. An explicit `server.terminationGracePeriodSeconds` at or below the sum fails the render. Keep the delay above the ingress controller's detection time.
- Spreading: soft pod anti-affinity by node (`podAntiAffinity: hard` requires it) and a topology spread by zone. Each of `server.pdb` and `web.pdb` keeps at least one copy up during node drains and upgrades (`minAvailable: 1`, which wins over `maxUnavailable`), on top of two replicas by default.
- `server.autoscaling.enabled` adds a `HorizontalPodAutoscaler` on CPU (and memory when set) and stops the chart from pinning `replicas`. Requests and limits are `server.resources`; the limits cap one process, and caps such as the concurrent uploads are per process ([load balancing](../load-balancing.md#sizing-and-what-scales)).
- `server.tmpSizeLimit` sizes `/tmp`, where the bucket upload spool lives: it must hold the largest object being uploaded.

## Ingress and client addresses

The ingress sends everything to the web app, which proxies the API, so browsers and the `pyn` command meet one origin. Without the web app (`web.enabled: false`) it sends everything to the server.

- `ingress.api.paths` (for example `[/v1]`) and `ingress.api.host` route the API straight to the server, skipping the web hop. A separate API host is another origin: list the web app's origin in `config.allowedOrigins`.
- The server believes `X-Forwarded-For` only from `config.trustedProxyAddresses` (`PYN_TRUSTED_PROXY_ADDRESSES`). **With `ingress.enabled` it is required** and the chart does not render without it, in every mode; there is no default. List the web pods, the ingress controller's pods and any proxy in front of the cluster, such as a load balancer or a tunnel connector, for example the pod network (`10.42.0.0/16` on k3s) and those addresses. `[]` is accepted and believes no header, so everyone behind the ingress shares one address. Every listed address is taken for a proxy, so list nothing that clients connect from.
- Without `ingress.enabled`, unset means no proxy is trusted. That is right when clients reach the server directly. It is **not** enough when the chart's web app is on and you route to it yourself (your own Ingress, IngressRoute or Gateway, or a `LoadBalancer` Service), or route to the server through your own proxy: set the list to the web pods and every proxy in front, or all callers look like the web pod or your proxy. They then share rate limits, and a [service credential](../concepts/access/tokens.md#hardening-a-service-credential) whose allowed sources cover that proxy's address accepts callers from anywhere. A `kubectl port-forward` needs nothing.
- The web container gets `PYN_BEHIND_PROXY=true`. Read [client addresses](../load-balancing.md#client-addresses).
- Upgrading from a chart with `config.trustForwardedFor` and `config.trustedProxies`: both are removed, and the chart refuses to render while either is set. Delete them, set `config.trustedProxyAddresses`, and upgrade the server image with the chart, since an older server does not read the new setting.
  - If you had `config.trustForwardedFor: false`, set `config.trustedProxyAddresses: []`.
  - Do not upgrade with `--reuse-values`: it keeps the old chart's values, including the removed keys. Use `-f` with your values file, or `--reset-then-reuse-values` (Helm 3.14 or newer) when what you had set holds none of the removed keys, adding `--set 'config.trustedProxyAddresses={10.42.0.0/16}'` with your own addresses.
- Idle timeouts of the controller must stay above 30 seconds, and 300 seconds for pushes ([timeouts](../load-balancing.md#timeouts)). They are annotations of your controller, so they are `ingress.annotations`.
- Traefik takes its timeouts from its static configuration instead. Its `readTimeout` (60 seconds by default) covers the whole upload, not the idle time, so size it by the largest upload over the slowest link and set it on both entry points ([whole-request timeouts](../load-balancing.md#whole-request-timeouts)).
- `config.publicUrl` is the address people use. Empty, it is `https://` (with `ingress.tls`) or `http://` plus `ingress.host`.

## The web app's server connection

By default the web pods reach the server `Service` over TLS 1.3 with the chart's own certificate ([internal traffic](#internal-traffic)); the next paragraph is for an `https://` `web.apiUrl` of your own. With an `https://` `web.apiUrl`, web app releases from v0.4.3 check the server's certificate and require TLS 1.3; v0.4.2 and earlier do not check it. For a private authority, mount its certificate and name the file:

```yaml
web:
  apiUrl: https://pyn.internal.example
  env:
    PYN_API_CA_FILE: /etc/pyn/ca/ca.crt
  extraVolumes:
    - name: api-ca
      configMap:
        name: pyn-api-ca   # kubectl create configmap pyn-api-ca --from-file=ca.crt
  extraVolumeMounts:
    - name: api-ca
      mountPath: /etc/pyn/ca
      readOnly: true
```

`PYN_API_ALLOW_TLS12` and `PYN_API_ALLOW_UNVERIFIED` go in `web.env` too ([what they do](compose.md#web-app-only-and-the-server-connection)). The file is read when a web pod starts, so restart the pods after replacing it.

## Internal traffic

The server also serves the API over TLS 1.3 on port 7879 (`PYN_TLS_ADDR`), beside the plain 7878 that probes and existing
clients keep using, and the web pods call `https://<service>.<namespace>.svc.<clusterDomain>:7879` and check the
certificate (`PYN_API_CA_FILE`). It is on by default and needs a web release that reads `PYN_API_CA_FILE`. The
certificate comes from one of three places:

| Source | How |
| --- | --- |
| Generated (default) | A Helm hook `Job` (`<release>-tls-init`, with its own `ServiceAccount` and a `Role` limited to creating and updating that one `Secret`) runs before install and upgrade. It writes the `Secret` `<release>-internal-tls` (`ca.crt`, `ca.key`, `tls.crt`, `tls.key`, `tls.ca`) once, and keeps it while the certificate has more than `internalTls.generate.renewDays` (30) days left and the names are unchanged; otherwise it signs a new certificate with the kept authority. The certificate lasts 10 years and the authority 100. The `Job` image (`kubectl` and `openssl`) is `internalTls.generate.image`, pinned by digest. The `Secret` is not part of the release: `helm uninstall` leaves it, and `kubectl delete secret` removes it |
| An existing `Secret` | `internalTls.existingSecret: name` with `ca.crt`, `tls.crt` and `tls.key`. No `Job` runs. The certificate must name the server `Service` (and the web `Service` with `webListener`) at every depth, as the generated one does, and your own names go in `internalTls.extraNames` for the generated one |
| cert-manager | `internalTls.certManager.enabled: true` and `internalTls.certManager.issuerRef` (an `Issuer` or `ClusterIssuer` that signs with a CA, so the `Secret` carries `ca.crt`). A `Certificate` is rendered instead of the `Job` |

The pods mount only `ca.crt`, `tls.crt` and `tls.key`, never the authority's key. The certificate names `localhost`, both
`Service`s (`name`, `name.namespace`, `.svc` and `.svc.<clusterDomain>`) and `internalTls.extraNames`.

- Slot releases each make their own `Secret`, and the router release has none: the web pod of a slot talks to its own server. The stable `Service` the router owns lists port 7879 too; add its name to `internalTls.extraNames` before calling it over TLS.
- The web pods serving TLS themselves (`internalTls.webListener: true`) is for web releases that serve a mounted certificate and key (`PYN_TLS_CERT_FILE`, `PYN_TLS_KEY_FILE`: TLS 1.3 on 8443, plain 8080 kept for the probes, certificate read at start so a renewal needs a pod restart). The chart then mounts the same `Secret`, exposes 8443 on the web `Service`, routes the ingress there and sets `ingress.controller` (`nginx` or `traefik`) so the controller reaches the web pods over TLS and verifies them. In router mode `existingSecret` is required, one `Secret` shared by both slots. The direct API routes (`ingress.api`) cannot be combined with it, and another controller needs its own annotations.
- Canary releases route over port 7878, so that hop is not covered ([between the parts](../security.md#between-the-parts-of-an-install)).
- To opt out, set `internalTls.enabled: false`: no `Job`, no port 7879, and the web pods call the plain port again.

## Metrics

`server.metrics.enabled` serves [`/metrics`](../configuration.md#metrics) on `server.metrics.port` (9090) of each server
pod, with `prometheus.io/*` annotations for discovery. No Service or Ingress points at it. With
`server.metrics.networkPolicy` (the default) a NetworkPolicy admits only the pods of `server.metrics.scraper` (by
default `vmagent` in the `monitoring` namespace) to that port and leaves the API ports open to all. Policies only add
up, so if your own policies restrict who reaches the API, turn it off and add the rule for the metrics port to them.
It needs a network plugin that enforces NetworkPolicy; without one any pod in the cluster can read the metrics.

## Upgrading

Without slots, an upgrade is a rolling update:

```bash
helm upgrade pyn deploy/helm/pyn --namespace pyn -f values.yaml
```

Migrations run at server start under a database lock, so the new copy migrates while the old ones still serve. That is only safe when each migration leaves the schema usable by the previous release: [migrations are staggered](#migrations-and-rollback). Back up first ([backups](backups.md#backups)). The web app is upgraded on its own by changing `web.image.tag`.

## Blue/green slots

Two slots run two releases of the server side by side against the same database and bucket, and the swap is one `helm upgrade` that changes one value. Provisional: the server does not report its slot yet, so `PYN_DEPLOY_SLOT` is passed but logged as an unknown setting until it does.

Three releases make an installation, so no object has two owners:

| Release | `mode` | Renders |
| --- | --- | --- |
| `pyn-blue` | `slot`, `slot: blue` | The server and web workloads, their PodDisruptionBudgets, autoscalers and own Services (`pyn-blue-server`, `pyn-blue-web`). No Ingress |
| `pyn-green` | `slot`, `slot: green` | The same, named for green |
| `pyn` | `router` | The stable Services `pyn-server` and `pyn-web`, which select pods by `pyn.io/slot` equal to `activeSlot`, and the Ingress, pointing at `pyn-web` |

A slot labels its pods `pyn.io/slot` and sets `PYN_DEPLOY_SLOT`, and its web pods proxy to its own server `Service`, so a slot can be tested through `pyn-<slot>-server` or `pyn-<slot>-web` before it serves anyone. Both slots must be given the same `PYN_SECRET_KEY`, database, bucket and `config`, which a shared values file does. A slot declares at least two copies in `PYN_INSTANCES`, because two releases share one database. `scripts/check-helm.sh` fails CI when two of the three releases render the same object.

### First install

```bash
helm install pyn-blue  deploy/helm/pyn -n pyn -f values.yaml --set mode=slot --set slot=blue
helm install pyn       deploy/helm/pyn -n pyn -f values.yaml --set mode=router --set activeSlot=blue
```

### Releasing a new version

1. Take the idle slot (green here) to the new version: set `server.image.tag` and, if it changed, `web.image.tag`.

   ```bash
   helm upgrade --install pyn-green deploy/helm/pyn -n pyn -f values.yaml --set mode=slot --set slot=green --set server.image.tag=v<X.Y.Z>
   kubectl -n pyn rollout status deploy/pyn-green-server
   ```

   Its migrations run now, while blue still serves.
2. Check it: `kubectl -n pyn port-forward svc/pyn-green-web 8081:8080`, then `/readyz` and a login through it.
3. Swap by changing `activeSlot` of the router release only:

   ```bash
   helm upgrade pyn deploy/helm/pyn -n pyn -f values.yaml --set mode=router --set activeSlot=green
   ```

   The stable `Service`s select green's ready pods at once; blue's pods stay up and finish their requests. Lock streams are held open and are cut at the swap; `pyn locks --watch` reconnects.
4. Watch the new slot. To roll back, swap the other way (`--set activeSlot=blue`): a swap changes no state in the database.
5. When the old slot is no longer needed, leave it as the idle slot for the next release, or remove it with `helm uninstall pyn-blue -n pyn`. The next release goes into whichever slot is idle.

### Migrations and rollback

Two slots share one database, so a migration runs while the other release is still serving. Every migration must leave the schema usable by the previous release's server (decision #1821): changes are staggered over two releases, **expand** in release N (add only: new columns nullable or with a default, new tables and indexes) and **contract** in N+1 or later (drop or rename what N stopped using). A rollback to the previous release is safe only until its contract step has shipped; the release notes say when that point passes. Never swap back to a slot whose release predates a contract migration that already ran. Restoring a backup is the only way back past it ([backups](backups.md#restore)). v0.4.8 is the one exception to the stagger: it cannot be rolled back to v0.4.7 or run beside it ([upgrading to v0.4.8](operations.md#upgrading-to-v048)).

The same holds for values in existing columns: a release never writes a value that the previous release cannot read. A value in the table below needs one release: the release that adds it may write it at once, as long as the previous release is one that reads unknown values as described here (every release after v0.4.8). Any other new setting value, state or kind takes two releases: N reads it, N+1 is the first to write it. Until then N neither offers it nor accepts it in a request.

A server copes with these unknown values, which only ever give less access than the newer release meant. It logs a warning for each, does not fail a list over one, and also lists and verifies an audit action it does not know exactly as it is stored.

| Stored value it does not know | What the server does |
| --- | --- |
| `registration` | registration is closed |
| `access_mode` | the server is private |
| a scope of a service credential | the credential works without that scope |
| a resource or level of a token grant | the token works without that grant |
| a token's repository access or agent access | the token is listed but refused |
| a permission of a role | the role works without that permission; only an organization owner, a server administrator or, for their own repository, the owning account may give that role, or change or remove it for someone else |
| a role in a repository, team, organization or invitation | it gives nothing, and is left out of member and invitation lists; a role in a repository may be replaced or removed only by those above |
| a repository's visibility | the repository is private |
| a repository's restriction | the repository is disabled |
| a watch level | the person is treated as not watching |
| a member creation setting | only rules allow creating repositories |
| the scope or effect of a repository creation rule | an allow is ignored; anything else denies |
| the subject kind of a repository creation rule that denies | only owners create repositories |

The stored value stays as it is until someone sets that record to a value the server knows or removes it: editing a role's permissions or an organization's other settings keeps what it does not know. An organization invitation can still be cancelled by naming the person. An invitation to a repository or to the server with an unknown role, and a repository creation rule with an unknown subject kind or effect, can only be changed by the newer release.

A change that needs a new column value to be allowed by the database still ships that migration as an expand step. Two changes are not covered and take two releases: a new permission that takes something away, and a new role meant to restrict. An unknown role in a repository is ignored, so the person's team or base role still applies, which may give more.

Elsewhere a request that reads an unknown value fails. v0.4.8 and earlier fail on most of the values above, and v0.4.6 and earlier on all of them, the audit log and the start included: do not roll back to one after a newer value has been written.

One setting limits a rollback without any contract step: a release from before repositories could [choose their default branch](../concepts/branches.md#changing-the-default-branch) reads policy from `main`. Do not roll back to one, or swap to a slot running one, while any repository has another default branch.

A server starts on a database that a newer release has migrated: it logs a warning naming the migrations it does not have, leaves them in place, and still refuses to start when a migration it does have differs from the one applied. Only releases after v0.3.3 do this. v0.3.3 and earlier stop at start with `migration <n> was previously applied but is missing in the resolved migrations`, so once a newer release has added a migration they cannot be restarted, rescheduled or rolled back to: running copies keep serving, and the way back to them is a backup. Rollback therefore works only to a release after v0.3.3, within the expand and contract limit above.

## Canary releases

With `server.canary.enabled`, [Argo Rollouts](https://argo-rollouts.readthedocs.io/) releases a new server version step by step: a weighted [Traefik](https://doc.traefik.io/traefik/) service moves a share of the requests to it, and an abort moves them back. Off by default. Provisional: written against Argo Rollouts 1.10.2 and Traefik 3; CI checks the controller's behaviour in kind, but no Traefik routes traffic there.

You need the Argo Rollouts controller and Traefik's `traefik.io` custom resources in the cluster; the chart installs neither.

**Set Traefik's `providers.kubernetesCRD.allowEmptyServices` to `true`.** Without it Traefik 3 drops a whole `TraefikService`, and the routes to it, when either `Service` has no ready pod, even one at weight 0, so canary pods that stop being ready during a release would take every route with them. On k3s, set it in a `HelmChartConfig` for the bundled Traefik:

```yaml
apiVersion: helm.cattle.io/v1
kind: HelmChartConfig
metadata:
  name: traefik
  namespace: kube-system
spec:
  valuesContent: |-
    providers:
      kubernetesCRD:
        allowEmptyServices: true
```

It works with `mode: standalone` and without `ingress.enabled`. The render fails with:

- `mode: slot` or `router`: [blue/green slots](#bluegreen-slots) are the other way to release. Use one of the two.
- `ingress.enabled`: a Kubernetes `Ingress` cannot reach a `TraefikService`, so the canary would get no traffic. Route with your own `IngressRoute`.
- `steps` that begin with `smokeCheck`: no canary pod exists yet.

### What the chart creates

For a release named `pyn` (any other release name takes the same suffixes after its full name):

| Object | API | Role |
| --- | --- | --- |
| `Rollout` `pyn-server` | `argoproj.io/v1alpha1` | Replaces the server `Deployment` |
| `Service` `pyn-server-stable` | `v1` | The version in service; the controller narrows its selector |
| `Service` `pyn-server-canary` | `v1` | The version being released; the same |
| `TraefikService` `pyn-server-weighted` | `traefik.io/v1alpha1` | Splits requests between the two; the controller writes the weights |
| `AnalysisTemplate` `pyn-server-smoke` | `argoproj.io/v1alpha1` | Only with a `smokeCheck` step |
| `Service` `pyn-server` | `v1` | Unchanged: every server pod of both versions |

The autoscaler, when on, targets the `Rollout`.

### Routing

Point the routes that serve the API at the `TraefikService`, by name and kind and without a port:

```yaml
apiVersion: traefik.io/v1alpha1
kind: IngressRoute
metadata:
  name: pyn-api
  namespace: pyn
spec:
  entryPoints: [websecure]
  routes:
    - kind: Rule
      match: Host(`pyn.example.com`) && (PathPrefix(`/v1`) || Path(`/healthz`) || Path(`/readyz`) || Path(`/openapi.json`))
      services:
        - name: pyn-server-weighted
          kind: TraefikService
  tls:
    secretName: pyn-tls
```

An `IngressRoute` in the same namespace needs nothing else; from another namespace Traefik must allow cross-namespace references. Routes left on `Service` `pyn-server` ignore the weights.

In-cluster callers choose by `Service` name. `pyn-server` reaches both versions in proportion to their pods, not to the weight; `pyn-server-stable` reaches only the version in service. The chart's web app proxies to `pyn-server` unless `web.apiUrl` says otherwise.

### Steps

```yaml
server:
  canary:
    enabled: true
    steps:
      - setWeight: 10
      - smokeCheck: true
      - pause: {}              # waits for a person
      - setWeight: 50
      - pause: {duration: 10m}
```

`pause: {}` holds until someone promotes or aborts. `smokeCheck` runs a Job that requests `server.canary.smokeCheck.paths` from the canary `Service` and aborts the release when one fails. The default paths, `/readyz` and `/v1/setup`, answer on any server; until first-run setup nearly every other path returns `503`. It shows that the new version starts and answers, not that it behaves. With monitoring, an `analysis` step can name your own `AnalysisTemplate`. After the last step the new version is promoted. The first install runs no steps.

```bash
kubectl argo rollouts -n pyn get rollout pyn-server --watch
kubectl argo rollouts -n pyn promote pyn-server
kubectl argo rollouts -n pyn abort pyn-server
```

An abort sends all weighted traffic to the old version and leaves the `Rollout` `Degraded` until the values describe the old version again (or you `retry rollout` it). Every change to the pod template, a setting as much as an image, goes through the steps. Do not upgrade with `--wait` or `--atomic`: a manual pause outlasts the timeout.

### Two versions at once

- Migrations run when the first canary pod starts, while the old version serves all or most requests. An abort does not undo them. They must follow [expand, then contract](#migrations-and-rollback).
- A change in what the server enforces (a new check on locks, access or limits) is not applied by the old copies. Until promotion a request can reach either version, and the next request of the same client the other one.
- The weight governs only requests through the `TraefikService`. Canary pods run background work (webhook delivery, sweeps) like any copy, even at weight 0.
- The old pods stay at full size, and the canary adds pods in proportion to the weight, up to as many again. Size PostgreSQL connections and node room for that; `podAntiAffinity: hard` can leave canary pods unschedulable. `PYN_INSTANCES` is at least 2.
- The `PodDisruptionBudget` counts both versions together.
- A filesystem object store needs a `ReadWriteMany` claim.
- Pods that are scaled down drain as in [several copies](#several-copies). `scaleDownDelaySeconds` keeps the old pods after a promotion. After an abort the controller points the canary `Service` back at the old version and removes the canary pods after `abortScaleDownDelaySeconds`.

### Upgrading the chart with a canary

The controller writes the selectors of the stable and canary `Service`s and the weights. Helm 3 leaves them alone. Helm 4 applies server-side by default and reports a conflict: pass `--server-side=false` on install and upgrade. Do not use `--force-conflicts`, which overwrites what the controller set.

With Argo CD, keep its syncs off the weights, or a sync during a release can reset them:

```yaml
spec:
  ignoreDifferences:
    - group: traefik.io
      kind: TraefikService
      jqPathExpressions: [".spec.weighted.services[].weight"]
  syncPolicy:
    syncOptions: [RespectIgnoreDifferences=true]
```

### Turning it on and off

Switching replaces one workload kind with the other. Left alone, the old one is deleted as the new one is created and the server is down until the new pods are ready, so keep the old one until then.

To turn it on:

1. Keep the `Deployment`: `kubectl -n pyn annotate deploy pyn-server helm.sh/resource-policy=keep`. With Argo CD, which renders the chart without Helm releases, use `argocd.argoproj.io/sync-options=Prune=false`.
2. Upgrade with `server.canary.enabled: true`, leaving the version as it is.
3. Wait until `kubectl argo rollouts -n pyn status pyn-server` reports it healthy, then `kubectl -n pyn delete deploy pyn-server`.
4. Move your routes to `pyn-server-weighted`.

To turn it off, with no release in progress:

1. Move your routes back to `Service` `pyn-server`. The upgrade removes the `TraefikService`.
2. Keep the `Rollout`: the same annotation on `rollout pyn-server`.
3. Upgrade with `server.canary.enabled: false`, wait for `kubectl -n pyn rollout status deploy/pyn-server`, then `kubectl -n pyn delete rollout pyn-server`.

## Uninstall

```bash
helm uninstall pyn -n pyn          # in slots: the router, then pyn-blue and pyn-green
kubectl delete namespace pyn       # the Secrets, if they are not used elsewhere
```

Deleting the namespace deletes `pyn-secret-key` with it. If you keep the database or a backup of it, save the key first: without it the stored webhook secrets and two-factor seeds cannot be read ([lost secret key](recovery.md#lost-secret-key)).

Nothing the chart does touches PostgreSQL or the bucket: dropping the database and emptying the bucket are yours to do, and are the end of the data.

## Values

The full list, with a comment on each, is [`values.yaml`](https://github.com/avalon-initiative/pyn/blob/main/deploy/helm/pyn/values.yaml); `helm show values deploy/helm/pyn` prints it, and `values.schema.json` rejects a wrong type or a value out of range at `helm install`. The main groups:

| Group | Covers |
| --- | --- |
| `mode`, `slot`, `activeSlot`, `instances` | Standalone, slot or router, and the copies declared |
| `config` | Public address, allowed origins, trusted proxy addresses, log format |
| `database`, `secretKey`, `setupToken`, `smtp` | Secrets by reference |
| `objectStore` | The bucket, or a claim |
| `server`, `web` | Image, replicas, probes, shutdown, resources, security context, disruption budget, autoscaling, extra settings |
| `server.canary` | [Canary releases](#canary-releases): steps, scale-down delays, smoke check |
| `internalTls` | Encryption between the parts: generated, existing or cert-manager certificate, extra names, the web listener |
| `ingress` | Class, host, annotations, controller, TLS secrets, direct API routes |
| `podAntiAffinity`, `topologySpread`, `nodeSelector`, `tolerations`, `affinity` | Placement |

## Checks

`make helm-check` (CI runs it) lints the chart, renders it with each file in `deploy/helm/pyn/ci/` (defaults, an external-state example, both slots and the router, the autoscaler, a claim, a canary, an existing certificate Secret, cert-manager, the web listener and the opt-out), checks that the canary option changes nothing while off and rejects invalid combinations, checks the path each server probe asks, validates the manifests with `kubeconform`, and checks that the chart `version` and `appVersion` follow the release version. A kind-cluster workflow installs the chart against a throwaway PostgreSQL and RustFS, waits for `/readyz`, runs both slots, swaps and swaps back, and upgrades from the chart of the previous release once one carries a chart. It also checks the generated certificate (TLS 1.3 on 7879, TLS 1.2 refused, kept across an upgrade), an existing Secret and the opt-out. It then turns the canary on with Argo Rollouts, promotes one release, aborts another and turns it off.
