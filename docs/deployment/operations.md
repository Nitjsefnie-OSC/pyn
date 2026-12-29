---
title: "Running and upgrading"
description: "Request body limits, health and monitoring, stopping and restarting, shipping logs and upgrading."
audience: operator
---

# Running and upgrading

Part of [Deployment](../deployment.md). Keeping a server running: request limits, health checks, restarts, logs and upgrades.

## Request body limits

A proxy or tunnel in front of the server often caps the size of one request body and answers a larger one with `413
Payload Too Large` before the server sees it. Common limits:

| Front | Default limit | Setting |
| --- | --- | --- |
| Cloudflare proxy and tunnel | 100 MB (Free and Pro), 200 MB (Business), 500 MB (Enterprise) | the plan |
| nginx | 1 MiB | `client_max_body_size` (`0` lifts it, as in the [HTTPS recipe](https.md#choosing-a-recipe)) |
| Caddy | none | `request_body { max_size }` |
| Traefik | none | the `buffering` middleware's `maxRequestBodyBytes` |

The CLI keeps every request under such a limit: a file over 1 MiB goes up as chunks of at most 4 MiB each
([chunked transfer](../concepts/storage.md#chunked-transfer)), and a [packed push](../concepts/commits.md#packed-transfer) holds at
most `upload_part_size` (32 MiB by default) and sends the small files that do not fit in packs of their own, each within
the same size, as `pyn convert --home pyn` does with the files of a history. So a front
must allow at least 4 MiB per request, and with a limit under 32 MiB set the CLI's `upload_part_size` below it, for example
`pyn config set --global upload_part_size 16MiB`. `pyn` sends Git LFS objects in parts of at most `upload_part_size` when the
server offers the [tus transfer](../concepts/lfs.md#the-tus-transfer-adapter), as a pyn server does. Stock git-lfs sends each
object in one request, and so does `pyn` over the `basic` transfer (a server without tus, or `lfs.tustransfers = false`):
there a front needs a limit above the largest LFS file.

When a front refuses an upload, the CLI names the file and its size and says that the refusal came from in front of the
server (a `413` without the server's error body). A refusal by the server itself carries its `object_too_large` code, or for an LFS
object the server's message.

## Health and monitoring

`GET /healthz` answers 200 once the process is up, including before setup. Docker uses it for the container health
(`docker compose ps`); point an uptime monitor at the public URL. It is a liveness check only and never looks at the
database or the object store.

`GET /readyz` is the readiness check: whether this copy should be sent traffic. It needs no credentials, is exempt from rate limits and
answers before setup too. The body is `{"status": ..., "checks": [{"name": ..., "status": ..., "detail": ...}]}` with no secrets or addresses:

| Answer | Meaning |
| --- | --- |
| `200` `status: "ok"` | The metadata store answered a cheap query (a 2 second limit, the answer reused for 3 seconds so a storm of probes costs one query) and the object store is not `degraded` (the probe behind `GET /v1/admin/settings`, about every 30 seconds for a bucket; the memory and filesystem stores have no probe and count as ok). |
| `503` `status: "unavailable"` | A check failed; the one in `checks` with `status: "failing"` names it (`metadata_store` or `object_store`). |
| `503` `status: "draining"` | The server got a stop signal and is shutting down ([below](#stopping-and-restarting)). |

Which to point at what:

- A container health check or a process supervisor that restarts on failure: `/healthz`. A database or bucket outage
  should not restart pyn, because a restart fixes neither.
- A load balancer, Kubernetes `readinessProbe` or other thing that decides where to send requests: `/readyz`, so a copy
  that cannot reach its stores, or is shutting down, gets no traffic. With several copies a shared outage makes every copy
  not ready at once; that is the check working, though a balancer that treats "none ready" as an emergency should be set
  to keep serving or show its own error page.
- A Kubernetes `livenessProbe` and `startupProbe`: `/healthz`.

For rates, errors, latency and background work, set `PYN_METRICS_LISTEN` and have Prometheus or VictoriaMetrics scrape
it; the server sends nothing anywhere itself. The names are listed under [metrics](../configuration.md#metrics). Scrape
each copy on its own, not through a balancer. Things worth an alert:

- `pyn_ready == 0` for a few minutes, or the target not answering.
- A rising share of `pyn_http_requests_total` with a `5..` status.
- `time() - pyn_job_last_success_timestamp_seconds` well past the job's interval.
- `pyn_webhook_deliveries_pending` that keeps growing, or `failed` mail and object store operations.
- `pyn_certificate_days_left` under 14.

With Docker Compose, add `PYN_METRICS_LISTEN=0.0.0.0:9090` to the server's environment and put the scraper on the same
network without publishing the port. For Kubernetes see [the chart's metrics](kubernetes.md#metrics).

Watch free space on the `pyn-objects` and `pyn-db` volumes (with an S3 bucket, `GET /v1/admin/settings` reports whether
the store answers). Content leaves the store only when its repository, account or organization is deleted, and
[limits](../concepts/limits.md) on stored content are off by default.

The balancer's own health check interval decides how soon it stops sending. Without a drain delay the server answers `503` only on connections that are still open when
it starts draining, and then closes its listener, so a new probe gets a refused connection, which balancers also count as a failure. With `PYN_SHUTDOWN_DRAIN_DELAY_SECS` the listener stays open and `/readyz` answers `503 draining` on new connections too, until the delay ends.

## Stopping and restarting

On `SIGTERM` (what `docker stop`, `docker compose stop`, systemd and Kubernetes send) or `SIGINT` (Ctrl-C) the server:

1. marks itself draining, so `/readyz` answers `503 draining` at once;
2. keeps accepting connections for `PYN_SHUTDOWN_DRAIN_DELAY_SECS` (default 0; whole seconds, at most 3600), then stops
   accepting. During the delay every request other than the readiness probe is served in full and counts as in flight,
   so a balancer that has not noticed yet still gets answers. A second signal during the delay skips the rest of it;
3. lets requests already running finish, for up to `PYN_SHUTDOWN_GRACE_SECS` (default 30; whole seconds; `0` means no
   grace: stop at once after step 2). The grace counts from the moment the listener closes, not from the signal, so
   the longest a stop takes is delay plus grace;
4. ends [lock streams](../concepts/events.md) (`GET /v1/repos/{owner}/{name}/locks/events`) immediately with the page it has,
   without holding the shutdown for the rest of its wait. `pyn locks --watch` reconnects from its cursor on its own,
   retrying with backoff until a server answers, so a restart is a short pause, not a lost event. This happens in step 1,
   at the start of the delay;
5. stops the background loops (webhook delivery, the expiry and cleanup sweeps, the object store probe and the update
   check) so they start no new pass. A pass already running is not waited on: webhook deliveries are claimed with a
   lease and are picked up again, and the sweeps are idempotent;
6. exits `0`.

If the grace period ends first, or a second signal arrives during it, the server exits immediately with status `1` and logs how many requests were
cut off. Idle keep-alive connections are not requests: when none was running the exit is `0`. A cut-off upload
is simply retried by the client; no partial state is committed.

The container runtime must wait longer than the delay plus the grace period before it kills the process, or the settings mean nothing.
Docker's default `stop_grace_period` is 10 seconds and Kubernetes' default `terminationGracePeriodSeconds` is 30, both
too short for the default grace; set them above `PYN_SHUTDOWN_DRAIN_DELAY_SECS` plus `PYN_SHUTDOWN_GRACE_SECS`:

```yaml
# docker-compose.yml, on the server service (the compose files here set it)
stop_grace_period: 45s
```

```yaml
# Kubernetes pod spec
terminationGracePeriodSeconds: 45
```

systemd waits 90 seconds by default (`TimeoutStopSec`), which already covers the default grace. Keep the grace
at least as long as your longest push or upload you want to let finish.

Behind a load balancer that needs time to notice a copy is leaving, set `PYN_SHUTDOWN_DRAIN_DELAY_SECS` a little above the balancer's
health check interval times its unhealthy threshold (for example 5 seconds times 3 failures is 15, so 20). The copy then fails
its readiness checks while it still answers, the balancer takes it out of rotation, and no request meets a closed listener. The default is `0`, so nothing
changes until you set it, and the `stop_grace_period: 45s` in the Compose files is unchanged (it covers the default 30 second grace). If you set a delay, raise it to above delay plus grace:

```yaml
# delay 20 plus grace 30, with margin
stop_grace_period: 60s
```

```yaml
# Kubernetes pod spec, with PYN_SHUTDOWN_DRAIN_DELAY_SECS=20 and PYN_SHUTDOWN_GRACE_SECS=30
terminationGracePeriodSeconds: 60
```

## Failed uploads

Failed, lapsed and cancelled uploads count toward no storage limit; each repository has a ceiling of its own for them
(`PYN_MAX_LEFTOVER_UPLOAD_BYTES`, [limits](../concepts/limits.md#failed-uploads)). If a repository refuses uploads
because of it, run on the server host, against the database in
`PYN_DATABASE_URL`:

```sh
pyn-server reclaim-failed-uploads (--owner NAME | --repo OWNER/NAME) --older-than AGE
```

`AGE` is `30m`, `12h`, `7d` or `45s`; only counts recorded at least that long ago are cleared. The bytes themselves
stay in the object store until garbage collection removes them.

## Shipping logs

The server writes logs to standard output and does not know where they go. For a collector, set `PYN_LOG_FORMAT=json`
(one object per line; the fields are in [log fields](../configuration.md#log-fields)), and optionally `PYN_AUDIT_LOG=true`
to put audit events in the same stream. The access line has the request and operation ids, route template, status, latency and the
signed-in account, so "who did what, and which request" is one search. Set `RUST_LOG=info` or finer: the `access` and
`audit` lines are `info`. Requests to `/healthz` (the compose health check calls it every few seconds) are never
logged. To quiet the log further, set `PYN_ACCESS_LOG=false` to drop the access lines, or raise the `RUST_LOG` level
(`warn`) to drop every `info` line; the access log stays on by default.

The compose files under `deploy/` keep Docker's `json-file` driver and rotate it: each container keeps at most 5 files of
10 MB, so the logs of a long-running server cannot fill the disk. Change `max-size` and `max-file` in the `x-logging` block at
the top of the file, or switch the driver to send logs elsewhere.

With Compose, a collector reads the container's output through Docker's logging driver or the file under
`/var/lib/docker/containers`. A [Fluent Bit](https://fluentbit.io/) configuration that sends it to a Splunk HTTP Event
Collector (the token is the collector's, set in `SPLUNK_HEC_TOKEN`):

```
[INPUT]
    Name         tail
    Path         /var/lib/docker/containers/*/*-json.log
    Parser       docker
    Tag          pyn

[FILTER]
    Name         parser
    Match        pyn
    Key_Name     log
    Parser       json
    Reserve_Data On

[OUTPUT]
    Name         splunk
    Match        pyn
    Host         splunk.example.com
    Port         8088
    TLS          On
    Splunk_Token ${SPLUNK_HEC_TOKEN}
    Event_Index  pyn
    Event_Sourcetype _json
```

`docker` and `json` are Fluent Bit's stock parsers; add a `Path` or container-name filter when other containers share
the host. [Vector](https://vector.dev/) reads the same output with a `docker_logs` source, a `remap` step that parses
the `message` as JSON, and a `splunk_hec_logs` sink.

Datadog, Loki, CloudWatch and an OpenTelemetry Collector take the same shape: read the container's standard output,
parse each line as JSON, and forward it with the destination's output.

## Upgrading

Migrations run at server start and take a database lock, so an upgrade is a restart on the new image.

1. [Back up](backups.md#backups).
2. Set the new tag in `.env`: `PYN_SERVER_VERSION` (and `PYN_WEB_VERSION` for the web app) with the files under `deploy/`,
   or `PYN_IMAGE` with the repository's `docker-compose.yml`. Then `docker compose pull && docker compose up --detach --wait`
   (`docker compose pull server` when `PYN_IMAGE` is the only image set).
3. Check `docker compose logs server` for the migration lines and `curl -fsS http://127.0.0.1:7878/healthz`.

A resumable upload that is open during the upgrade may have to start again.

### Supported versions

- Before 1.0, security fixes go to the newest release only, and the release notes say so: to get a fix, upgrade.
- From 1.0, the newest minor release and the one before it get security fixes.
- A setting, command or API field is announced as deprecated at least one minor release before it goes, and the server logs
  its use.
- There is no long-term support release.

To report a vulnerability, follow the [security policy](https://github.com/avalon-initiative/.github/blob/main/SECURITY.md).

### Upgrading to v0.4.8

v0.4.8 has no way back: a v0.4.7 server cannot run on the upgraded database. From v0.4.8 a new revision takes its
message and time from its commit and stores neither itself, and v0.4.7 cannot read such a row. Before upgrading:

- [Back up](backups.md#backups). Going back means [restoring](backups.md#restore) that backup onto v0.4.7, which loses
  everything written since it was taken.
- Before the server is upgraded, push the commits in every v0.4.7 workspace
  ([unpushed commits](#unpushed-commits-made-by-v047)).
- Upgrade every `pyn` with the server. Against a v0.4.8 server a v0.4.7 `pyn` can still push commits that change only
  exclusive files. A commit or push that writes a shared file ends with `error decoding response body` although the
  server has made it, and a push keeps the commit as unpublished until `pyn pull`. A pull that needs a merge fails, and
  so does the next push. `log` of a branch, `show`, `diff` between commits and `verify` fail with the same error, as
  `ls`, `lock` and `log -- <path>` can. A clone leaves out shared files first written after the upgrade, and
  `repo create --policy` reports that the policy was not accepted although it was.
- Check organization tokens after the upgrade. One that cannot be tied to the organization it was made for, such as
  a token left by a deleted organization, is revoked and has to be created again.
- Check scripts and integrations that read the API. A revision leaves out `message` and `created_at` where its commit
  holds them; a shared version has no `id`, `hash` or `hash_version`; the history of a path is newest first only
  (`order=oldest` is `400`), and its `next_cursor` is opaque.
- From v0.4.8 a write to a shared path makes no revision: its commit is the only record of it. Name its versions by
  commit (`base_commit`, `--source <commit>`); a revision number names only a version of an exclusive path, or one a
  shared path got before the upgrade.
- While the server indexes old commits after the upgrade, the log of one path can leave out new versions of shared files.
- Upgrade the web app to a release newer than v0.4.10: that one and earlier ones do not read a revision's message and
  time from its commit.
- Stop every v0.4.7 server before v0.4.8 starts, with no rolling update or slot swap ([object record](#object-record)).
- A database on another machine needs a verified certificate, or v0.4.8 refuses to start
  ([upgrading to a verified database certificate](#upgrading-to-a-verified-database-certificate)).
- The server no longer starts without `PYN_DATABASE_URL`, or with neither `PYN_DATA_DIR` nor `PYN_S3_BUCKET`, unless
  `PYN_DATABASE_ALLOW_IN_MEMORY=true` or `PYN_DATA_ALLOW_IN_MEMORY=true` asks for memory, for demos and tests only.
  Content that a server held only in memory is lost when the old server stops.
- A resumable upload that is open during the upgrade may start again from the beginning. Finished files are not affected.
- Compose: remove any `PYN_DATA_DIR` from `.env` unless you use a bucket. v0.4.7 ignored it; now an empty value without a
  bucket stops the server, a path outside the `/data` volume fails (the container is read-only), and a folder under `/data`
  starts on an empty store.

#### Unpushed commits made by v0.4.7

In every work tree and on every branch, push with the v0.4.7 `pyn` before the server is upgraded and before running a
v0.4.8 `pyn` there. Against an upgraded server, a push that writes a shared file ends with
`error decoding response body` although the server has made it; `pyn pull` then clears the commit. The v0.4.8 `pyn`
refuses an unpushed v0.4.7 commit that changes or deletes an existing exclusive file (`edited on an older revision`),
because v0.4.7 did not record which revision the file was edited from.

If it refuses one, or the v0.4.7 `pyn` cannot push or lock any more, recover with the v0.4.8 `pyn`. Do not go back to
v0.4.7 in that workspace.

1. `pyn status` gives the number of local commits not yet published. Undo all of them with `pyn reset HEAD~<that number>`;
   your changes stay in the files.
2. For each exclusive file, run `pyn log -- <path>`. If it lists commits you do not have, someone else changed the file:
   run `pyn diff <newest of them> -- <path>` and put their changes into your file. pyn may not notice that your copy is
   older, so this comparison is the check against overwriting their work.
3. `pyn lock <path>` each exclusive file, deleted ones too. If it asks for `--keep-mine` or `--take-theirs`, use
   `--keep-mine` only once their changes are in your file.
4. `pyn add` the changed, new and deleted files, then `pyn commit`, `pyn pull` and `pyn push`. Without the pull, the
   push is rejected when the server has commits that the workspace lacks.

### Forwarded addresses

From v0.4.0 the server believes `X-Forwarded-For` only from the addresses in `PYN_TRUSTED_PROXY_ADDRESSES`, and the
earlier proxy settings are ignored. Set it before upgrading behind a proxy
([upgrading an existing install](https.md#upgrading-an-existing-install)).

### Recovery codes

From v0.4.2 the shorter two-factor recovery codes issued before v0.4.1 are no longer accepted. Before upgrading, ask
people who enrolled before v0.4.1 to [make new codes](../concepts/access/sign-in.md#two-factor-authentication).

### Containerised bucket backups

From v0.4.0 `backup-bucket.sh` removes deleted content from the backup copy, which reads the database. Coming from v0.3.3,
a `SERVER_BIN` that runs in a container with only the object store settings writes the backup and then exits 1. Give it
[database access](backups.md#a-deployment-on-a-bucket) before the next backup runs.

### Recorded object format

Releases after v0.4.0 record the object format of each repository (a database column that defaults to `sha256`) and the
hash of the object store (a `.pyn-hash` object at its root, [hash record](../concepts/storage.md#hash-record)). No step is
needed and no hash or key changes. The server writes the record at start, so its store credentials must be able to
create that object, as for any upload. v0.4.0 keeps working on the same database and store, alongside newer copies or
after going back.

### Object record

v0.4.8 records every stored object in the database (migration 0117) and is the one release that cannot run beside
the one before it: stop every v0.4.7 server first, then start v0.4.8. A v0.4.7 server that keeps writing after the
migration leaves merge results and uploads without a record until the next start, and the migration waits up to a
minute for a v0.4.7 fork or delete to finish before it fails; start again and it runs. The server answers requests
at once and names the objects of existing history in the background, so storage totals for large old repositories
settle some minutes after the start; the log says when it has finished. In a two-slot Helm install, scale the idle
slot down before the swap and do not swap back to a v0.4.7 slot. The chart's default rolling update starts the new
pod beside the old one (`maxSurge: 1`, `maxUnavailable: 0`), so a plain `helm upgrade` would run v0.4.8 next to v0.4.7:
for this upgrade scale the old server to 0 first, or set the `Recreate` strategy, then upgrade.

### Removed policy files

Up to v0.4.3 a merge could remove `.pyn/pyn.toml` from a default branch, and the server went on enforcing the removed
file. Releases after v0.4.7 do not: such a repository has no policy file, so its initial policy applies. No step is
needed. The first start applies the change to each repository in that state once, as any change of policy: locks on
paths that become shared are released, existing files that become exclusive get a conversion revision, and the
repository's audit log has the same entries, with the actor `@policy-upgrade`; a start that fails for a repository
leaves it for the next one, which completes the same entries and summary. If a policy file was committed before
that start, locks and conversions follow it, nothing it already converted or reported as stranded is done again, and the
log also records each path's change from the initial policy to it, by that file's commit. The server log has a warning
that names each repository; commit a policy file there to set other rules. While copies of the older release still run,
they keep enforcing the removed file.

### Owner keys

Repositories and locks are keyed to the account that owns them, so a rename moves them with it. The migration deletes
lock rows whose owner has no account, and validates the repository key only when every repository has an owner account.
Repositories are never deleted: if some name an owner with no account (for example the `default` owner of a very old
database), the migration leaves the key `NOT VALID` (new rows are still checked) and logs a notice with the count. Find
them with `SELECT id, owner FROM repositories WHERE owner NOT IN (SELECT id FROM users)`, give each an owner or remove it,
then run `ALTER TABLE repositories VALIDATE CONSTRAINT repositories_owner_fk`.

### Repository keys and value checks

The history, locks, branches, trees, objects and pull requests of a repository carry a foreign key to `repositories`
(`<table>_repo_fk`, `ON DELETE CASCADE`), and the enum-like columns (`memberships.role`, `users.kind`, `users.signup`,
`repositories.visibility`, `repositories.object_format`, `tokens.repo_access`) a `CHECK`. They are added `NOT VALID` and
validated in a following migration without blocking writes. Where existing rows break one (rows of a repository that no
longer exists, a value no release wrote), it stays `NOT VALID`, still checks new rows, and a notice names it. Repair the
rows, then run `ALTER TABLE <table> VALIDATE CONSTRAINT <name>`. Indexes on the large tables (`revisions`, `locks`,
`audit_events`, `webhook_deliveries`, `watch_notifications`, `lfs_objects`) are built `CONCURRENTLY`, so a migration on a
big database takes time but does not block writes; the server drops an index left `INVALID` by an interrupted build at the
next start, and the migration builds it again.

The other indexes and the keys take one table's lock at a time and commit after each, never waiting for a second lock
while holding one, so they cannot deadlock with a server still running the release before. A step that cannot get its
lock within a few seconds lets go and tries again, with growing pauses, up to 120 times. Every step commits, so a
restart after a failure or a kill resumes where it stopped. Servers starting together take turns on the migrations.

A migration waits for what holds a table, so the server can take minutes to answer its health check after an upgrade
(it answers only once the migrations are done; the chart's startup probe allows five minutes). A running `pg_dump` or an
anti-wraparound autovacuum on a large table holds builds up the longest: do not upgrade during a backup, and give a
very large database a longer startup probe.

### Upgrading to a verified database certificate

Releases after v0.4.7 refuse to start on a database on another machine (any host but `localhost` and loopback, a container
name or Service name included) whose certificate is not verified: `PYN_DATABASE_URL` with `sslmode=require`, `prefer`,
`allow` or no `sslmode`. The same goes for `pyn-server`'s backup, restore and migration commands. Before upgrading, either:

- add `sslmode=verify-full` to the URL, with `sslrootcert=/path/ca.crt` for a private authority (a Helm install can mount
  it and pass `--set-file server.env.PGSSLROOTCERT=ca.crt`); or
- set `PYN_DATABASE_ALLOW_UNVERIFIED=true` (a Helm install: `server.env.PYN_DATABASE_ALLOW_UNVERIFIED: "true"`) for a
  database on a network you control. The connection stays encrypted and the server logs a warning at start.

The bundled Compose database already verifies. `scripts/check-env.sh` reports a URL in `.env` that would be refused (unless the
Compose file gives the server a URL of its own), and a native `scripts/install.sh` stops before it installs or upgrades to such
a release with a URL it would refuse; the URL in an existing env file is the one that counts, not `--database-url`.

### Upgrading to TLS 1.3 by default

Releases after v0.4.0 require TLS 1.3 on the connections they open, and TLS to a database on another machine. Check these
before upgrading:

- **Database on another machine** (any host name or address but `localhost` and loopback, a container name such as `db`
  included): without TLS the server refuses to start unless `PYN_DATABASE_ALLOW_PLAINTEXT=true`. With TLS but only 1.2, set
  `PYN_DATABASE_ALLOW_TLS12=true`. A Helm install whose database has no TLS needs
  `server.env.PYN_DATABASE_ALLOW_PLAINTEXT: "true"`.
- **Object storage over `http://` on another machine** (a container or Service name included): the server, and the backup,
  restore and migration commands, refuse it. Switch to `https://`, or set `PYN_S3_ALLOW_PLAINTEXT=true`
  (`PYN_BACKUP_S3_ALLOW_PLAINTEXT=true` for the backup bucket); a Helm install sets it in `server.env`.
  `scripts/check-env.sh` reports it.
- **`http://` from the `pyn` command to another machine**: a PYN server, git remote or LFS endpoint is now refused, so
  scripts and CI jobs stop until they use `https://` or set `PYN_ALLOW_PLAINTEXT=true`
  ([plain HTTP](../configuration.md#plain-http-from-the-cli)). A `pyn` older than this cannot read a settings file that
  holds `allow_plaintext`.
- **`PYN_SMTP_TLS=none` to another machine** (a container name included): the server refuses to start. Use `starttls` or
  `tls`, or set `PYN_SMTP_ALLOW_PLAINTEXT=true`; a Helm install sets it in `server.env`. `scripts/check-env.sh` reports it.
- **Bundled Compose database**: the new Compose files give it TLS with no manual step
  ([database TLS](compose.md#database-tls)), and the data volume is used as it is. The database then refuses unencrypted
  TCP connections, so any other client of it must use TLS (or see that section to allow them). Replace your Compose file before
  starting the new server: `scripts/install.sh --reuse refresh`, or download the file for the new release, then
  `docker compose up --detach --wait` (which recreates `db` too, so `docker compose pull server` alone is not enough).
  Carry your own edits over from the copy of the old file. `scripts/check-env.sh` reports a file that was not replaced.
- **Other services that only speak TLS 1.2**: set `PYN_SMTP_ALLOW_TLS12`, `PYN_S3_ALLOW_TLS12`,
  `PYN_BACKUP_S3_ALLOW_TLS12`, `PYN_OIDC_ALLOW_TLS12` or `PYN_WEBHOOKS_ALLOW_TLS12`
  ([configuration](../configuration.md#tls-versions)).
- **The proxy in front** must offer TLS 1.3, or the new `pyn` command cannot connect
  ([TLS 1.3 at the front](https.md#tls-13-at-the-front)).
- **Git remotes** that only speak TLS 1.2 need `git config http.https://<host>/.sslVersion tlsv1.2`.

A server started with `PYN_SECRET_KEY` set encrypts any webhook signing secret or two-factor seed that an earlier release
stored unencrypted, and logs how many. An earlier release can still read them as long as the same key stays set. Without
the key they are left as they are, and each start warns how many remain.

Migrations only move forward. Except from [v0.4.8](#upgrading-to-v048), a release after v0.3.3 starts on a database a newer release has migrated, so going back to
one is a change of the image tag, as long as no later release has dropped or renamed something it uses
([migrations and rollback](kubernetes.md#migrations-and-rollback); the release notes say when). To go back to v0.3.3 or
earlier, or past such a change, restore the backup taken in step 1 onto the older image.

### Upgrading to host-bound session cookies

On a server reached over HTTPS, the cookies are now named with a `__Host-` prefix and the old names are ignored. Everyone
signed in to the web app is signed out once and signs in again; the browser is also no longer a
[known device](../concepts/access/sign-in.md#known-devices) until that sign-in. Tokens, `pyn login` and plain-HTTP servers
are not affected. A service that reads the session cookie or forwards it to the API has to use the new name.
