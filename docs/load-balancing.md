---
title: "Putting a load balancer in front"
description: "Run several server copies behind a load balancer: layouts, health checks, draining, timeouts and TLS."
audience: operator
---

# Putting a load balancer in front

How to run several copies of the bundled stack behind any load balancer: the layouts, what the copies must share, health checks, draining, timeouts, client addresses and TLS, with a worked example on DigitalOcean. What is and is not safe with several copies is in [scale-out](concepts/scale-out.md); the single-node setup, HTTPS and stopping are in [deployment](deployment.md). Provider-specific names and defaults below are marked "check the provider's documentation" where they are not something this repository can verify.

## Layouts

The reference layout puts the balancer in front of the web containers, which proxy the API:

```
browsers, the pyn command
        |  https
   load balancer  (terminates TLS)
        |  http
   N web containers  (port 8080)
        |  http
   N servers  (port 7878)
        |
   one PostgreSQL     one S3-compatible bucket
```

- Each web container serves the app and proxies `/v1`, `/openapi.json`, `/healthz` and `/readyz` to the one server in `PYN_API_URL`, a single address with no path ([the image](https://github.com/avalon-initiative/pyn-web/blob/main/docs/image.md)). One web container pairs with one server, each pointing at its own; spreading load across servers is the balancer's job, because the web container does not balance or health-check upstreams.
- The web container listens for plain HTTP on 8080, so the balancer holds the certificate ([TLS](#tls)).
- All servers share one PostgreSQL database and one bucket, and the [settings below](#what-must-be-identical-across-copies).

The simpler layout leaves out the web containers, for a web app served from somewhere else (a static host, a CDN, another stack):

```
the pyn command, a web app on another origin
        |  https
   load balancer
        |  http
   N servers (port 7878)
```

The web app's origin is then listed in every server's `PYN_ALLOWED_ORIGINS` ([deployment](deployment/compose.md#the-web-app)). The server listens on `PYN_ADDR` (the image sets `0.0.0.0:7878`); the bundled Compose files publish it on loopback only, so a balancer on another host needs the port reachable on a private network and never on the internet. Both layouts need the server's port reachable by the balancer only.

## No sticky sessions

Any copy can answer any request, so the balancer needs no session affinity and may use round robin or least connections. Everything a request depends on is in the database:

- Web sessions and their CSRF tokens are rows in `sessions`; a token made on one copy is accepted by another.
- Locks and leases are one atomic upsert in `locks`, and a lock held through one copy is refused on another.
- Lock changes are read from the database, so a lock stream held open on one copy wakes for a lock taken on another (polled twice a second).
- OpenID Connect sign-in flows are single-use rows, so the callback may land on any copy.
- Resumable uploads continue on any copy; content is in the shared bucket.

`crates/pyn-server/tests/two_copies.rs` and `crates/pyn-cli/tests/two_copies.rs` check each of these from outside with two real servers on one database and one bucket ([the list](concepts/scale-out.md#proven-by-a-test-with-two-copies)). Affinity does no harm, but it is not needed.

## What must be identical across copies

| Setting | Why |
| --- | --- |
| `PYN_SECRET_KEY` | Encrypts webhook signing secrets and two-factor seeds at rest. A copy with another key cannot read what the others wrote, so sign-ins with two-factor and webhook deliveries fail on that copy only |
| `PYN_SETUP_TOKEN` | Until first-run setup is done. An unset token is generated per process, so each copy would print a different one. Ignored once set up |
| `PYN_INSTANCES` | The number of copies, above 1. The server then refuses to start without `PYN_DATABASE_URL` and shared content storage |
| `PYN_DATABASE_URL` | The same PostgreSQL database |
| `PYN_S3_BUCKET` and its endpoint, region and keys (or one shared `PYN_DATA_DIR`) | The same content storage ([several copies on a bucket](deployment/several-copies.md#several-copies-on-a-bucket)) |
| `PYN_PUBLIC_URL` | The balancer's https address, for the `Secure` cookie flag, links and sign-in origin checks |
| `PYN_TRUSTED_PROXY_ADDRESSES` | The same value everywhere ([client addresses](#client-addresses)) |

Keep clocks in sync (NTP). `PYN_WEBHOOK_WORKER=false` keeps a copy out of webhook delivery, but at least one copy must deliver.

## Health checks

The server has two checks. Neither needs credentials, and both answer before setup.

| Path | Question | Use it for |
| --- | --- | --- |
| `GET /healthz` | Is the process up? Never looks at the database or the bucket | Container health, a restart-on-failure supervisor, a Kubernetes `livenessProbe` and `startupProbe` |
| `GET /readyz` | Should this copy get traffic? | The balancer's health check, a Kubernetes `readinessProbe` |

`/readyz` returns `200` with `status: "ok"` when the metadata store answered a cheap query (a 2 second limit, the answer reused for 3 seconds) and the object store has not failed its probe (about every 30 seconds for a bucket). It returns `503` with `status: "unavailable"` and the failing check named in `checks` (`metadata_store` or `object_store`) when either fails, and `503` with `status: "draining"` once the copy got a stop signal. Source: `crates/pyn-server/src/ready.rs`. A bucket outage therefore marks the copy unready within about 30 seconds, and a database outage within a few seconds. When the database or bucket is down for every copy, every copy is unready at once: that is correct, so set the balancer to show its own error page or to keep serving when none is healthy, as the provider allows.

The web container proxies `/readyz` like `/healthz`. Through it the answer is its server's own, including a `503`; when that server is down the web container answers a gateway error, which a balancer also counts as a failure. A balancer that checks each server individually should check the server's own `/readyz` on its port, from the balancer's private address (many balancers can check a port other than the traffic port; check the provider's documentation); where one cannot, `/readyz` on the web container's port 8080 is a usable check. Web images older than the one that added this proxy answer `/readyz` with the app's page, which always passes.

Settings to start from, then tune:

| Setting | Value |
| --- | --- |
| Path | `/readyz`, expecting `200` (the body is JSON; do not match on it) |
| Interval | 5 to 10 seconds |
| Timeout | 3 seconds, above the 2 second metadata limit |
| Unhealthy threshold | 2 to 3 consecutive failures |
| Healthy threshold | 2 consecutive successes |

A copy that is draining answers `503 draining` to every probe for as long as `PYN_SHUTDOWN_DRAIN_DELAY_SECS` lasts, then closes its listener, so a new probe gets a refused connection. Both count as failures. With the default delay of 0 the listener closes at once, see [draining](#draining-and-the-stop-grace-period).

## Draining and the stop grace period

On `SIGTERM` or `SIGINT` the server marks itself draining (`/readyz` answers `503 draining`), keeps accepting connections for `PYN_SHUTDOWN_DRAIN_DELAY_SECS` (default 0, whole seconds, at most 3600), then stops accepting and lets running requests finish for `PYN_SHUTDOWN_GRACE_SECS` (default 30, whole seconds). The grace counts from the moment the listener closes, so a stop takes at most delay plus grace. Lock streams end at once, at the start of the delay, with the page they have (`pyn locks --watch` reconnects from its cursor), and the process exits `0`, or `1` if requests were cut off. A second signal during the delay skips the rest of it. During the delay every request other than the readiness probe is served in full and counts as in flight. The sequence is in [stopping and restarting](deployment/operations.md#stopping-and-restarting).

With the default delay of 0 the listener closes at once, so a request the balancer sends before it notices fails with a refused connection. Set the delay instead of sleeping in the runtime:

1. Set `PYN_SHUTDOWN_DRAIN_DELAY_SECS` a little above the balancer's health check detection time: interval times unhealthy threshold (5 seconds times 3 failures is 15, so 20). The copy fails its checks while it still answers, the balancer takes it out, and no request meets a closed listener.
2. Set `PYN_SHUTDOWN_GRACE_SECS` to at least the longest push or upload that should be allowed to finish.
3. Give the runtime a stop timeout longer than delay plus grace: Compose `stop_grace_period` (the server-only deploy file sets `45s`, which covers the default 30 second grace and no delay, so raise it when you set a delay), Kubernetes `terminationGracePeriodSeconds` (default 30), or systemd `TimeoutStopSec` (90 by default).

What remains true: the delay does not remove the need for the balancer to act on failed checks (a balancer that ignores readiness keeps sending until the listener closes), and a balancer's own deregistration delay (connection draining) still decides how long it keeps sending requests it already routed. If the balancer or an orchestrator takes the copy out of rotation before sending the signal (a Kubernetes Service removing the pod's endpoint, or deregistering the copy yourself), a delay is still harmless. Kubernetes removes the pod from a Service's endpoints and sends `SIGTERM` at about the same time, so the delay replaces the `preStop` sleep:

```yaml
terminationGracePeriodSeconds: 60
containers:
  - name: pyn-server
    env:
      - name: PYN_SHUTDOWN_DRAIN_DELAY_SECS
        value: "20"
      - name: PYN_SHUTDOWN_GRACE_SECS
        value: "30"
```

Restart copies one at a time so the others keep serving. A cut-off upload is retried by the client, and no partial state is committed.

## Timeouts

| Balancer setting | Recommendation | Reason |
| --- | --- | --- |
| Idle or read timeout, at least | 30 seconds | A lock stream request (`GET /v1/repos/{owner}/{name}/locks/events?after=...&wait=...`) is held open with no bytes sent for at most 25 seconds: `MAX_WAIT_SECS` in `crates/pyn-server/src/lock_stream_api.rs` caps `wait` at 25, and the server checks the database every `POLL_EVERY` (500 ms), so the answer comes within about 25.5 seconds. The `pyn` command asks for the 25 second maximum (`HOLD_SECS`, `crates/pyn-cli/src/lock_watch.rs`) |
| Idle or read timeout, in practice | 120 seconds or more | The server's own limit for a read route is `PYN_REQUEST_TIMEOUT_SECS`, default 60 (`DEFAULT_REQUEST_TIMEOUT`, `crates/pyn-server/src/request_limits.rs`), and it answers `503 request_timeout` itself. A balancer timeout below 60 turns that into the balancer's own gateway error. The lock stream is one of these routes, so the setting must also stay above 25 |
| Idle read timeout for pushes and uploads | 300 seconds | The web container waits up to 300 seconds on the server for reads and writes (`proxy_read_timeout` and `proxy_send_timeout`, `docker/nginx/default.conf.template` in `pyn-web`). Assembling a large object or finishing a push can send nothing back for a while after the body is in |
| Whole-request timeout, when the balancer has one | The largest request over the slowest link | It counts the time to receive the body, however steadily the client sends ([whole-request timeouts](#whole-request-timeouts)) |
| Request body size | No limit | Pushes and uploads send large bodies, and the web container sets no limit either. A body limit (some providers and CDNs have one, for example Cloudflare's 100 MB on the lower plans) cuts them off |
| Request buffering | Off | The web container does not buffer requests (`proxy_request_buffering off`) and streams responses (`proxy_buffering off`); a balancer that buffers a whole body before forwarding it adds delay and needs disk or memory for it |
| Upload body idle time | At or above 30 seconds | The server fails an upload body that sends nothing for `PYN_BODY_IDLE_TIMEOUT_SECS` (default 30), so slow clients are cut by the server first |
| Protocol to the backend | HTTP/1.1 with keep-alive | Nothing needs HTTP/2 to the backend |
| Stop timeout of the runtime | Above `PYN_SHUTDOWN_DRAIN_DELAY_SECS` plus `PYN_SHUTDOWN_GRACE_SECS` | The runtime kills the process when it ends, cutting off whatever still runs ([draining](#draining-and-the-stop-grace-period)) |
| Deregistration delay, when the balancer has one | Above the longest request it already routed | It is separate from the server's delay; the server's delay covers the time the balancer needs to notice failed health checks |

### Whole-request timeouts

An idle timeout restarts whenever bytes arrive, so a slow but steady upload passes it. A whole-request timeout does not: it limits the time to receive the entire request, body included, and cuts a larger upload at the limit even while it is still sending. Check which kind each proxy in front of the server has.

Traefik's `respondingTimeouts.readTimeout` is a whole-request timeout and defaults to 60 seconds ([entry points](https://doc.traefik.io/traefik/reference/install-configuration/entrypoints/)). On a default install, a body that takes 90 seconds to send is closed at 60.

Size it as the largest single request divided by the slowest upload speed you expect, then add a margin:

| Client | Largest single request |
| --- | --- |
| The `pyn` command | 32 MiB by default: a packed push and Git LFS objects sent over tus are split by `upload_part_size`, and large files go up in chunks of at most 4 MiB ([request body limits](deployment/operations.md#request-body-limits)) |
| Stock git-lfs, and `pyn` over the `basic` LFS transfer | The whole of the largest LFS object |

For example, a 2 GiB LFS object sent whole at 10 Mbit/s takes about 29 minutes, so allow `3600s`. A 32 MiB request at 1 Mbit/s takes about 4.5 minutes.

The timeout is part of Traefik's static configuration, set per entry point; ingress annotations, routers and middlewares cannot change it. Set it on every entry point that receives uploads, usually both `web` and `websecure`. Use your own entry point names and addresses:

```yaml
entryPoints:
  web:
    address: ":80"
    transport:
      respondingTimeouts:
        readTimeout: 3600s
  websecure:
    address: ":443"
    transport:
      respondingTimeouts:
        readTimeout: 3600s
```

The same as command-line arguments:

```
--entryPoints.web.transport.respondingTimeouts.readTimeout=3600s
--entryPoints.websecure.transport.respondingTimeouts.readTimeout=3600s
```

With the Traefik Helm chart, which k3s bundles, the values are below. On k3s put them in the `valuesContent` of the `HelmChartConfig` named `traefik` in `kube-system`, next to any values already there.

```yaml
ports:
  web:
    transport:
      respondingTimeouts:
        readTimeout: 3600s
  websecure:
    transport:
      respondingTimeouts:
        readTimeout: 3600s
```

A value of `0` removes the limit, which also lets a client hold a connection open indefinitely by sending slowly, so prefer a sized value. Restart Traefik after changing its static configuration.

The API uses plain request and response HTTP. There is no WebSocket or server-sent events endpoint: the lock stream is a long poll, so a balancer needs no upgrade handling. If `PYN_REQUEST_TIMEOUT_SECS` is set below about 26, the server itself cuts lock streams short with `503 request_timeout`, so leave it at 60 or more.

## Client addresses

The server uses the client address for per-client rate limits, signed-out directory limits and the source ranges of service credentials. It reads `X-Forwarded-For` only from a connection whose address is in `PYN_TRUSTED_PROXY_ADDRESSES` (addresses and CIDR blocks), and then walks the entries from the right past every listed proxy to the first other one (`address` in `crates/pyn-server/src/client.rs`). From any other peer the connection's address is the client. `X-Forwarded-Host` and `X-Forwarded-Proto` are believed for LFS URLs under the same condition.

**Reference layout.** The web container appends the address of whoever connected to it (`proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for` in `docker/nginx/default.conf.template` in `pyn-web`), so with a balancer in front the server sees the header `client, balancer` on a connection from the web container. List both: the web container's address and the balancer's. A balancer that does not put the client in `X-Forwarded-For` leaves every client looking like the balancer.

**Servers straight behind the balancer.** List the balancer's addresses. It must append the connecting address to `X-Forwarded-For`, not pass a client-supplied value through unchanged. With a CDN in front, list the CDN's published ranges too, and only accept connections from the CDN at the balancer. [Layouts](deployment/https.md#public-address-and-client-addresses-per-layout).

## TLS

Whichever terminates TLS must offer TLS 1.3, which the `pyn` command requires; set it as the minimum version
([TLS 1.3 at the front](deployment/https.md#tls-13-at-the-front)).

Three choices:

1. **Terminate at the balancer** (the common case). The web containers speak plain HTTP on 8080 to the balancer, on a private network; the servers' `PYN_PUBLIC_URL` is the balancer's `https://` address, so cookies are `Secure` and sign-in origin checks match. Clients reach one https address.
2. **A managed certificate at the balancer.** The provider issues and renews it for a name in a zone it can validate. No certificate files, no volume, no renewal to watch. Check the provider's documentation for the validation it needs.
3. **The Caddy option** is for one host in front of one stack ([HTTPS](deployment/https.md#https)); it does not spread load, and each copy would hold its own certificate and need ports 80 and 443 reachable from the internet, so with several copies terminate at the balancer.

The redirect from http to https is the balancer's to do; the web container does not redirect. Passkeys need a host name over https ([why](deployment/https.md#why-passkeys-need-a-host-name)): the balancer's name is the one to choose before people register.

## Sizing and what scales

- Servers scale out: add copies, bump `PYN_INSTANCES` on all of them, and they share state through the database. The web containers hold no state and scale the same way.
- PostgreSQL and the bucket are the shared limits. Every copy opens its own connections to the database, so the sum across copies must stay below its connection limit; a managed service's limits are in the provider's documentation. A bucket's request rates are the provider's; the server retries throttling and `5xx` with backoff, which shows up as slower pushes ([several copies on a bucket](deployment/several-copies.md#several-copies-on-a-bucket)).
- Some limits are per process on purpose, because they bound one process's memory or CPU, so N copies allow about N times the value: the concurrent upload caps `PYN_MAX_UPLOADS_PER_USER` and `PYN_MAX_UPLOADS` ([limits](concepts/limits.md#concurrent-uploads)), the cap on expensive requests `PYN_MAX_CONCURRENT_EXPENSIVE`, and the merge cap `PYN_MAX_CONCURRENT_MERGES`. Size these per copy, not per cluster. The sign-in, registration and service credential rate limits are in the database already and are shared.
- Webhook delivery concurrency (`PYN_WEBHOOKS_CONCURRENCY`) is per delivering copy.

## Example: DigitalOcean

A load balancer with a managed certificate in front of two droplets (or a Kubernetes cluster), a managed PostgreSQL cluster and a Spaces bucket, in the reference layout. These are the settings, not a walk through the control panel; names of options, defaults and limits change, so check the provider's documentation for each.

1. **Network.** Put the droplets, the database and the load balancer in one VPC. Only the balancer is reachable from the internet. Allow the balancer to reach the droplets on 8080 (web) and 7878 (server health check); allow the droplets to reach the database.
2. **PostgreSQL.** Create a managed cluster and a database for pyn; restrict its trusted sources to the droplets. Use its connection string as `PYN_DATABASE_URL` with `sslmode=verify-full`, and the provider's CA certificate as `sslrootcert=` (check its documentation for the parameters it requires, and see [database connection](configuration.md#database-connection)). Size the cluster's connection limit for all copies together.
3. **Spaces.** Create a private Space and an access key for it, and set the `PYN_S3_*` variables as in [several copies on a bucket](deployment/several-copies.md#several-copies-on-a-bucket). Add the lifecycle rule that aborts incomplete multipart uploads.
4. **Each droplet** runs a server and a web container. The server: the image `ghcr.io/avalon-initiative/pyn-core:<tag>` with `PYN_ADDR=0.0.0.0:7878` on the private address only, `PYN_INSTANCES=2`, the same `PYN_SECRET_KEY` and `PYN_SETUP_TOKEN` on both, the database and Space settings, `PYN_PUBLIC_URL=https://pyn.example.com`, `PYN_TRUSTED_PROXY_ADDRESSES` listing the web container's address and the balancer's, `stop_grace_period: 45s`. The web container: `ghcr.io/avalon-initiative/pyn-web:<tag>` with `PYN_API_URL=http://<this droplet's server>:7878`. The `deploy/` files cover the pieces: `docker-compose.server.yml` (with `PYN_SERVER_PUBLISH` set to the private address and port, and the [settings for a bucket and the override for an external database](deployment/several-copies.md#several-copies-on-a-bucket)) and `docker-compose.web.yml` with `PYN_WEB_PUBLISH` set to the private address and port.
5. **Load balancer.**
   - Forwarding rule: HTTPS on 443 to HTTP on the droplets' 8080, TLS 1.3 offered (and the minimum where the provider lets you set it), with a certificate the provider manages for the name (a domain in DigitalOcean DNS is the usual way to let it validate; check the documentation). Redirect HTTP on 80 to HTTPS if the option exists.
   - Health check: HTTP, path `/readyz`, on the server's port 7878 if the balancer can check a different port than it forwards to (check the documentation), with the interval, timeout and thresholds in [health checks](#health-checks). If it cannot, use `/readyz` on 8080 through the web container.
   - Sticky sessions: off. Algorithm: round robin or least connections.
   - Timeouts: set the idle or HTTP keepalive timeout as in [timeouts](#timeouts). Check the documentation for what it can be set to; if its maximum is below 30 seconds, lock streams will be cut and `pyn locks --watch` will reconnect repeatedly.
   - Forwarded headers: confirm the balancer sends the client in `X-Forwarded-For`, and read in its documentation what it does to a value the client sent (the web container appends the balancer after it, so the balancer's address belongs in `PYN_TRUSTED_PROXY_ADDRESSES`).
6. **DNS.** Point the name at the balancer. Then first-run setup through the balancer's address with the shared `PYN_SETUP_TOKEN`.
7. **Deploys.** For each droplet in turn: remove it from the balancer (or disable its health check path), wait for in-flight requests, stop and update the containers with `docker compose up -d`, wait for `/readyz` to answer `200`, add it back.

On Kubernetes the [Helm chart](deployment/kubernetes.md) sets all of this. By hand the same settings apply: a Deployment for the servers with `/healthz` as the `livenessProbe` and `startupProbe` and `/readyz` as the `readinessProbe`, the termination settings in [draining](#draining-and-the-stop-grace-period), a Service for the web containers, and a Service of type LoadBalancer or an Ingress whose annotations set the certificate, health check and timeouts (the annotation names are the provider's; check its documentation).

A Compose file for two servers and one web container is not given here: the web container proxies to one address, so it would fan in to a single server. Balancing servers is the balancer's job.

## Troubleshooting

| Symptom | Cause | Fix |
| --- | --- | --- |
| Sign-in works on some requests and fails on others, or two-factor and webhook secrets fail on one copy | The copies have different `PYN_SECRET_KEY` values | Set the same key everywhere and restart; secrets written under another key stay unreadable until re-entered |
| Everyone shares one client address; a handful of users hit rate limits together | The server takes a proxy as the client: one hop is missing from `PYN_TRUSTED_PROXY_ADDRESSES`, or a proxy does not append to `X-Forwarded-For` | Add the address of every proxy to the setting; `PYN_ACCESS_LOG_CLIENT=true` shows which address the server settles on ([client addresses](#client-addresses)) |
| Uploads or pushes fail after a fixed number of seconds | The balancer's idle, read or request-duration timeout, or a body size limit | Raise idle timeouts to 300 seconds, size any [whole-request timeout](#whole-request-timeouts) by the largest upload, remove the body limit, turn off request buffering ([timeouts](#timeouts)) |
| `pyn locks --watch` reconnects every few seconds | The balancer's idle timeout is below the 25 second lock stream wait | Raise it above 30 seconds, preferably 120 |
| Copies flap between ready and unready | The metadata store is slow or down, or the bucket probe fails (`/readyz` names the check) | Look at the `checks` in the `/readyz` body, then the database connection limit or the bucket's credentials and endpoint; `/healthz` stays `200` throughout |
| `502` during deploys | The balancer sends requests to a copy that already closed its listener, or the runtime killed the process before the grace period ended | Set `PYN_SHUTDOWN_DRAIN_DELAY_SECS` above the balancer's health check interval times its unhealthy threshold, and a stop timeout above delay plus `PYN_SHUTDOWN_GRACE_SECS`; a balancer that ignores `/readyz` still needs deregistering first ([draining](#draining-and-the-stop-grace-period)) |
| Web app loads but sign-in is refused with a cross-origin error | `PYN_PUBLIC_URL` is the old `http://` address, or the web app's origin is not in `PYN_ALLOWED_ORIGINS` | Set `PYN_PUBLIC_URL` to the balancer's https address on every server |
| A `/readyz` check always passes, or does not show the database failing | The web image is older than the one that proxies `/readyz`, so the path is answered with the app's page | Update the web image, or point the check at the server's port |
