# PYN Helm chart

Runs the PYN server and web app. PostgreSQL and the S3-compatible bucket are external and only referenced; every secret
is read from an existing Secret by name and key, and no secret value is rendered into a manifest.

The guide, with the install steps, scale-out, ingress and the blue/green swap, is
[docs/deployment/kubernetes.md](https://docs.pynlab.cloud/server/latest/deployment/kubernetes).

```bash
helm install pyn deploy/helm/pyn --namespace pyn -f values.yaml
```

With `ingress.enabled`, `config.trustedProxyAddresses` must be set ([client addresses](https://docs.pynlab.cloud/server/latest/deployment/kubernetes#ingress-and-client-addresses)).

## Layout

| Path | Holds |
| --- | --- |
| `Chart.yaml` | `version` and `appVersion`, both following the release version (`scripts/check-helm-versions.sh`); `appVersion` is the server image tag |
| `values.yaml` | Every value, commented. `values.schema.json` validates it |
| `templates/` | Server and web `Deployment`, `Service`, `PodDisruptionBudget` and autoscaler; the `Ingress`; `NOTES.txt` |
| `ci/` | Values files the checks render: defaults, external state, both slots, the router, the autoscaler, a claim, a canary. `ci/kind/` holds the cluster test's own values and its throwaway PostgreSQL and RustFS |

## Modes

| `mode` | Renders |
| --- | --- |
| `standalone` (default) | Everything in one release |
| `slot` with `slot: blue` or `green` | Workloads and their own Services, no Ingress; two slot releases run side by side on one database and bucket |
| `router` with `activeSlot` | The stable Services, selecting the active slot's pods, and the Ingress; the swap changes `activeSlot` and nothing else |

## Canary

`server.canary.enabled` (standalone only, no chart Ingress) renders the server as an Argo Rollouts `Rollout` with `<release>-server-stable` and `-canary` Services and the Traefik `TraefikService` `<release>-server-weighted` that your own `IngressRoute` references. See [canary releases](https://docs.pynlab.cloud/server/main/deployment/kubernetes#canary-releases).

## Metrics

Off by default. `server.metrics.enabled` adds the port, the scrape annotations and a NetworkPolicy
(`server.metrics.scraper`) to the server pods: see `docs/deployment/kubernetes.md`.

## Secrets

| Value | Default Secret and key | Setting |
| --- | --- | --- |
| `database.url` | `pyn-database`, `url` | `PYN_DATABASE_URL` |
| `secretKey` | `pyn-secret-key`, `secret-key` | `PYN_SECRET_KEY` |
| `objectStore.s3.accessKeyId`, `secretAccessKey` | `pyn-s3`, `access-key-id`, `secret-access-key` | `PYN_S3_ACCESS_KEY_ID`, `PYN_S3_SECRET_ACCESS_KEY` |
| `setupToken` | none | `PYN_SETUP_TOKEN` when `existingSecret` is set |
| `smtp.user`, `smtp.password` | none | `PYN_SMTP_USER`, `PYN_SMTP_PASSWORD` when `user.existingSecret` is set |

## Checks

```bash
make helm-check   # helm lint, helm template over ci/*.yaml, canary-off goldens (scripts/helm-golden), kubeconform, version consistency
```

`scripts/test-helm-kind.sh` is the install, swap and upgrade test CI runs against a kind cluster; do not point it at a
cluster you keep.
