---
title: "Configuration"
description: "Every environment variable for the server and the CLI."
audience: operator
---

# Configuration

Environment variables for the server and the CLI. Everything is optional for the local demo (`make dev`); a server you
keep needs at least `PYN_DATABASE_URL` (the server does not start without it) and either `PYN_DATA_DIR` or an S3 bucket (`PYN_S3_BUCKET`, below).

| Variable | Meaning |
| --- | --- |
| `PYN_DATABASE_URL` | PostgreSQL connection URL. Without it the server does not start and `--check-config` reports a problem, unless `PYN_DATABASE_ALLOW_IN_MEMORY=true` |
| `PYN_DATABASE_ALLOW_IN_MEMORY` | `true` lets the server start without `PYN_DATABASE_URL` and keep repositories, accounts and locks in memory, all lost when it stops; for demos and tests only. The server warns at start. Ignored when `PYN_DATABASE_URL` is set; any other value than `true` or `false` stops the server |
| `PYN_CREATE_DATABASE` | `true` creates the database if it does not exist; any other value than `true` or `false` stops the server |
| `PYN_DATA_DIR` | Directory for uploaded content; without it (and no `PYN_S3_BUCKET`) the server does not start and `--check-config` reports a problem, unless `PYN_DATA_ALLOW_IN_MEMORY=true`. The server keeps nothing else there, laid out per owner and repository ([layout](concepts/storage.md#layout)); a directory that holds objects of the earlier flat layout is refused. Set together with `PYN_S3_BUCKET` it stops the server; an empty value counts as unset beside a bucket, and without one it stops the server too. The container image sets it to `/data`, so a container that uses a bucket needs it [set to an empty value](deployment/several-copies.md#several-copies-on-a-bucket). The Compose files pass on the value in `.env`; there only `/data` is a volume, so leave it out of `.env` unless you use a bucket |
| `PYN_DATA_ALLOW_IN_MEMORY` | `true` lets the server start with neither `PYN_DATA_DIR` nor `PYN_S3_BUCKET` and keep file content in memory, lost when it stops; for demos and tests only. The server warns at start. Ignored when either of those is set; any other value than `true` or `false` stops the server |
| `PYN_DB_MAX_CONNECTIONS`, `PYN_DB_ACQUIRE_TIMEOUT_SECS`, `PYN_DB_STATEMENT_TIMEOUT_SECS` | The PostgreSQL pool requests share: most connections, default 32, at least 1 (keep it plus `PYN_DB_BACKGROUND_CONNECTIONS` under the database's `max_connections` divided by the copies); seconds a request waits for a free connection, default 5, at least 1, after which it is `503 server_busy` with `Retry-After` instead of an internal error; and the longest one statement may run, default 60, after which its request is `503 server_busy` too, `0` for no limit (a push of 50,000 new files in five commits, the most one push may change, ran no statement longer than 20 s on a small database host; a much slower one may need more). The statement timeout applies to the serving pool only, never to migrations and the start-up data migrations, which use a pool of their own. Read at start |
| `PYN_DB_BACKGROUND_CONNECTIONS` | Connections of the separate pool of background work (the webhook worker and the periodic sweeps), so it and requests cannot starve each other: default 4, at least 1, opened as needed and counted on top of `PYN_DB_MAX_CONNECTIONS`. The same statement timeout applies; background work waits at least 30 s for a connection. Read at start |
| `PYN_INSTANCES` | How many server copies share the database, default 1; above 1 the server refuses to start without `PYN_DATABASE_URL` and shared content storage (`PYN_S3_BUCKET`, or `PYN_DATA_DIR` on a shared volume), and every copy needs the same `PYN_SETUP_TOKEN` until set up |
| `PYN_CONFIG` | Initial policy of every repository created while it is set (stored with the repository), and the fallback of older repositories that have no `.pyn/pyn.toml`; unset means new repositories start shared and older ones are all-exclusive; a repository `pyn convert` creates uses its [import policy](concepts/pyn-toml.md#the-import-policy) until it has a policy file (`make dev` uses `scripts/demo.pyn.toml`) |
| `RUST_LOG` | Log filter in `tracing` syntax (`debug`, `pyn_server=debug,info`); default `info`. An unparsable value falls back to the default |
| `PYN_LOG_FORMAT` | `text` (default) or `json`: json writes one object per line on standard output with the fields in [log fields](#log-fields); any other value stops the server. The host-admin commands (`create-admin` and the like) keep writing logs to standard error whatever the format |
| `PYN_ACCESS_LOG` | On unless `false`: one `info` line per request with target `access`; any other value stops the server. `RUST_LOG` must let the `access` target through (`info` does). Requests to `/healthz` (health checks) are never logged |
| `PYN_ACCESS_LOG_CLIENT` | `true` adds the client address (taken from `X-Forwarded-For` behind a `PYN_TRUSTED_PROXY_ADDRESSES` proxy) and the user agent to the access line; default `false`; any other value stops the server |
| `PYN_AUDIT_LOG` | `true` also writes each audit event as a log line with target `audit`, so a log collector gets one stream; default `false`; any other value stops the server |
| `PYN_OUTBOUND_IDS` | `false` keeps [request and operation ids](#request-and-operation-ids) out of webhooks, lock streams and calls to the object store and sign-in provider; default `true`; any other value stops the server |
| `PYN_ADDR` | Listen address, default `127.0.0.1:7878`; port `0` takes a free port, which the `listening on` log line names |
| `PYN_TLS_ADDR` | A second listen address that serves the same API over TLS 1.3 only (no TLS 1.2), for a proxy or web app on another machine or network; `PYN_ADDR` stays plain HTTP. Needs `PYN_TLS_CERT_FILE` and `PYN_TLS_KEY_FILE`, and must differ from `PYN_ADDR`; unset or empty means no TLS listener. Port `0` takes a free port, named in the `listening with TLS` log line. Key exchange follows the TLS library's defaults, so the hybrid post-quantum group is preferred. See [internal traffic](deployment/compose.md#internal-traffic) |
| `PYN_TLS_CERT_FILE` | PEM certificate chain (leaf first) the TLS listener presents. The server reads it at start, checks that it matches the key, and again about once a minute: a changed pair is swapped in without a restart, and an unusable one is logged and the previous kept |
| `PYN_TLS_KEY_FILE` | PEM private key (PKCS#8, PKCS#1 or SEC1) for `PYN_TLS_CERT_FILE` |
| `PYN_DEV_AUTH` | `true` accepts the `X-Pyn-User` header with every permission; for server tests only, not used by `make dev`; any other value than `true` or `false` stops the server |
| `PYN_DEV_AUTH_ALLOW_NON_LOOPBACK` | `true` lets `PYN_DEV_AUTH=true` start on a `PYN_ADDR` that is not loopback; without it the server refuses to start. Never set it on a server others can reach |
| `PYN_DEV_CLOCK_SPEED` | Development only: a number of at least 1 that makes the server's clock run that many times faster than real time, so a lease expires in seconds (`3600` turns the one-hour minimum lease into one second). Refused unless `PYN_DEV_AUTH=true`; unset means the real clock. Sessions and rate-limit windows run on the same clock, so they also expire faster, and a Postgres store takes its time from the server instead of the database, so do not share that database with other copies of the server |
| `PYN_SETUP_TOKEN` | The one-time token that authorises first-run setup, at least 16 characters; unset, the server generates one and prints it on standard error at start. Ignored once the server is set up |
| `PYN_BOOTSTRAP_FILE` | Path of a [bootstrap file](#bootstrap-file) that declares the first administrator, the setup choices and service credentials; read at start, after the migrations. Unset means nothing is bootstrapped |
| `PYN_TOKEN` | Token the CLI signs in with, instead of the sign-in saved by `pyn login` (`PYN_USER` with `PYN_DEV_AUTH`); set but empty, it is ignored and the saved sign-in applies. Preferred over `--token`, whose value shows in the process list (the CLI warns); `--token -` reads the token from one line of standard input. The CLI [refuses](#plain-http-from-the-cli) an `http://` server on another machine unless allowed |
| `PYN_ALLOW_PLAINTEXT` | CLI only: `true` or `false`. `true` allows a [pyn server, git remote or LFS endpoint](#plain-http-from-the-cli) on another machine over `http://`; unset, the `allow_plaintext` setting (pyn server) and `http.<url>.pynAllowPlaintext` (git and LFS) decide |
| `PYN_ACCESS` | `private` (default) or `public`: whether signed-out visitors can read public things; the choice made in first-run setup or later by an administrator replaces it. See [server access mode](concepts/access/joining.md#server-access-mode) |
| `PYN_REGISTRATION` | `invite` (default), `open` or `closed`: how people create accounts; the choice made in first-run setup or later by an administrator replaces it. See [changing the registration mode](concepts/access/joining.md#changing-the-registration-mode) |
| `PYN_ORG_CREATION` | `anyone` (default) or `admins`: who may create organizations; `admins` limits it to server administrators |
| `PYN_OWNED_ORGS_CAP_ADMINS` | `true` applies the owned-organization [limit](concepts/limits.md#owned-organizations) to server administrators too; unset or `false` (default) exempts them; any other value than `true` or `false` stops the server |
| `PYN_ORG_MEMBER_ADD` | `invite` (default) or `direct`: how adding an organization member works. `invite` creates a pending [invitation](concepts/repositories.md#invitations) the user accepts or declines; `direct` lets a server administrator who owns the organization add without consent (everyone else still invites) |
| `PYN_ORG_INVITATION_DAYS` | Days an organization invitation stays open, default 30; 1 to 36500 |
| `PYN_MAX_LOCKS_ALLOWED_PER_USER` | How many locks one user may hold in a repository, default 5; a repository setting or its `pyn.toml` can override it |
| `PYN_DEFAULT_MAX_REPOSITORIES`, `PYN_DEFAULT_MAX_ORG_MEMBERS`, `PYN_DEFAULT_MAX_OWNED_ORGS`, `PYN_DEFAULT_MAX_STORAGE_BYTES` | Optional defaults for per-owner [limits](concepts/limits.md); unset (the norm for a self-hosted server) means unlimited |
| `PYN_MAX_INVITES_PER_ACCOUNT` | Most repository [invitation codes](concepts/access/joining.md) one account may have open or used, a whole number; unset means unlimited, `0` lets nobody create one |
| `PYN_MAX_UNREFERENCED_UPLOAD_BYTES` | Most bytes one repository may hold in uploads no revision names yet, a whole number of bytes, default 34359738368 (32 GiB); `0` refuses every non-empty upload; an invalid value stops the server at start, and the effective value is logged. See [limits](concepts/limits.md#unreferenced-uploads) |
| `PYN_MAX_LEFTOVER_UPLOAD_BYTES` | Most bytes of failed uploads one repository may hold before new uploads are refused, a whole number of bytes, default 34359738368 (32 GiB); `0` refuses every upload; an invalid value stops the server at start, and the effective value is logged. See [limits](concepts/limits.md#failed-uploads) |
| `PYN_REQUEST_TIMEOUT_SECS` | Seconds a read route (and a read-only `POST`: fetch, merge and policy previews, the missing-objects check) has to answer, default 60; `0` turns the limit off; an answer that is late is `503 request_timeout`. Writes and streamed object routes are not cut off. See [limits](concepts/limits.md#per-request-bounds) |
| `PYN_SHUTDOWN_GRACE_SECS` | Seconds requests already running get to finish after `SIGTERM` or `SIGINT`, default 30, a whole number; `0` stops at once. After it, or on a second signal, the server exits with status 1 and logs how many requests it cut off; a clean stop exits 0. The grace counts from the moment the listener closes, which is after `PYN_SHUTDOWN_DRAIN_DELAY_SECS`. Set the container's stop grace period above delay plus grace. See [deployment](deployment/operations.md#stopping-and-restarting) |
| `PYN_SHUTDOWN_DRAIN_DELAY_SECS` | Seconds the server stays up but not ready after `SIGTERM` or `SIGINT` before it closes its listener, default 0 (close at once), a whole number up to 3600; anything else stops the server at start. During it `/readyz` answers `503 draining`, lock streams end, and every other request is still served, so a balancer that has not yet noticed keeps working. A second signal ends the delay early. Set it a little above the balancer's health check interval times its unhealthy threshold. See [deployment](deployment/operations.md#stopping-and-restarting) |
| `PYN_BODY_IDLE_TIMEOUT_SECS` | Seconds an upload body (object, chunk, assemble, push) may send nothing before the request fails, default 30; `0` turns it off |
| `PYN_MAX_CONCURRENT_EXPENSIVE` | Most fetch, history, verify, snapshot, summary, compare, diff, collision listing, pull-request diff, merge-preview and archive requests, and the database and merge work of pushes, merges and pull-request merges, running at once (an archive holds its slot until its last byte is sent), default four times the number of CPUs, at least 1; a request that cannot start within the request timeout is `503 server_busy` |
| `PYN_MAX_LOCK_WAITERS`, `PYN_MAX_LOCK_WAITERS_PER_CLIENT` | Most lock-event long-polls (`locks/events?wait=`) that wait at once on this server process and per client address, defaults 1000 and 20, at least 1; one past either is `503 server_busy` with `Retry-After`. See [limits](concepts/limits.md#per-request-bounds) |
| `PYN_MAX_UPLOADS_PER_USER`, `PYN_MAX_UPLOADS` | Most uploads one user, and this server process, may run at once, defaults 8 and 64, at least 1; past either an upload is refused with `429 uploads_busy` and a `Retry-After`. Counted per process on purpose, so with several copies each enforces its own. See [limits](concepts/limits.md#concurrent-uploads) |
| `PYN_LOCK_EXPIRING_MINUTES` | Minutes before a lock's lease ends that the server raises `lock.expiring`, default 30, a whole number from 0 to 1440; `0` raises none; anything else stops the server. Raised once per lease, also with several server copies. See [leases and renewal](concepts/README.md#leases-and-renewal) |
| `PYN_BRANCH_STALE_DAYS` | Days without a commit after which a branch other than the default counts as stale in the branch list, default 90; at least 1. See [branches](concepts/branches.md#the-branch-list) |
| `PYN_MAX_FORKS_PER_REPO` | Forks one repository may have, default 1000; 0 turns forking off. See [forks](concepts/repositories.md#forks) |
| `PYN_MAX_FORKS_PER_OWNER` | Forks one user or organization may own, default 100; 0 turns forking off. See [forks](concepts/repositories.md#forks) |
| `PYN_ARCHIVE_MAX_FILES`, `PYN_ARCHIVE_MAX_BYTES` | Most files, and content bytes before compression, one [downloaded archive](concepts/browsing.md#downloading-an-archive) may hold, defaults 100000 and 2147483648 (2 GiB), whole numbers; past either the download is `413 archive_too_large` |
| `PYN_MAX_CONCURRENT_MERGES` | Most text merges computed at once across all repositories, default twice the number of CPUs, at least 1; more wait for a free slot. See [merging](concepts/merging.md) |
| `PYN_OIDC_ISSUER`, `PYN_OIDC_CLIENT_ID`, `PYN_OIDC_CLIENT_SECRET` | Optional sign-in with an OpenID Connect provider; unset (the norm) means password only. See [external sign-in](concepts/external-sign-in.md), which also covers `PYN_OIDC_NAME`, `PYN_OIDC_USERNAME_CLAIM`, `PYN_OIDC_CREATE_ACCOUNTS`, `PYN_OIDC_REDIRECT_URL` and `PYN_PASSWORD_SIGN_IN` |
| `PYN_PASSWORD_RESET` | `true` (default) or `false`. On: `POST /v1/password-reset` mails a single-use link, valid 30 minutes, to a verified address so a forgotten password can be reset (see [sessions and sign-in](concepts/access/sign-in.md#forgotten-password)); it also needs a mailer that sends, and `GET /v1/sign-in-options` reports `password_reset: false` when it cannot work. Any other value stops the server |
| `PYN_EMAIL_VERIFICATION` | `true` or `false`. Default: on when a mailer is configured (`PYN_MAILER` other than `none`), off otherwise. On: open sign-up needs an email address and the account stays inactive until its link is followed. Off: open sign-up needs no address, as on an invite server. `true` without a mailer stops the server at start, because the links could never arrive. Any other value stops the server. `GET /v1/registration` reports what is in force |
| `PYN_REQUIRE_APPROVAL` | `true` holds new open sign-ups until a server administrator approves them; any other value than `true` or `false` stops the server |
| `PYN_SECRET_KEY` | 32 random bytes as 64 hex characters (`openssl rand -hex 32`): encrypts webhook signing secrets and [two-factor](concepts/access/sign-in.md#two-factor-authentication) seeds at rest with AES-256-GCM. Unset, the server starts and warns, but refuses authenticator-app enrolment and new or rotated webhook secrets (`501 secret_key_required`); an invalid value stops the server. See [webhooks](concepts/webhooks.md#encryption-at-rest) |
| `PYN_NEW_SECRET_KEY` | Read only by `pyn-server rotate-secret-key`: the key to re-encrypt webhook secrets and two-factor seeds under. See [recovery](deployment/recovery.md#lost-secret-key) |
| `PYN_MAX_WEBHOOKS_PER_REPO`, `PYN_MAX_WEBHOOKS_PER_OWNER` | Webhooks one repository may have, default 20, and the repositories of one user or organization together, default 200; past either, creating one is refused with `409 webhook_limit_reached`. 0 allows none. See [repository webhooks](concepts/webhooks.md#repository-webhooks) |
| `PYN_MAX_WEBHOOKS_PER_ORG` | Webhooks one organization may have of its own, default 20; past it, creating one is refused with `409 webhook_limit_reached`. 0 allows none. See [organization webhooks](concepts/webhooks.md#organization-webhooks) |
| `PYN_WEBHOOKS_ALLOW_HTTP` | `true` lets webhook subscription URLs use `http` (development only); default `false`, https only; any other value stops the server |
| `PYN_WEBHOOKS_ALLOW_LOOPBACK` | `true` lets the webhook sender reach loopback receivers (`127.0.0.0/8`, `::1`), for local development and end-to-end tests only; private, link-local and metadata ranges stay refused. The server refuses to start unless `PYN_WEBHOOKS_ALLOW_HTTP=true` is set too, and logs a warning at start. Default `false`; any other value stops the server |
| `PYN_WEBHOOK_WORKER` | `false` stops this server copy from delivering queued webhooks; default `true`; any other value stops the server. See [delivery](concepts/webhooks.md#delivery) |
| `PYN_WEBHOOKS_ALLOWED_HOSTS` | Comma separated hosts (`example.com`, `*.example.com`); when set, webhooks are delivered only to them. It never allows private addresses |
| `PYN_WEBHOOKS_CONCURRENCY` | Webhook sends in flight at once in one server; default 16, at least 1 |
| `PYN_UPDATE_CHECK` | `on` or `off` (default): `on` makes the server ask `api.github.com` about once a day for the latest pyn releases, so administrators can see whether a newer one exists (`GET /v1/admin/update`); off, nothing is contacted. Any other value stops the server |
| `PYN_PUBLIC_URL` | Where the web app lives, for links in emails, the `Secure` flag of cookies (an `https://` address sets it) and the host of [private commit addresses](concepts/access/accounts.md#your-commit-email) (`users.noreply.<host>`; `users.noreply.pyn.invalid` for an IP address); default `http://<PYN_ADDR>`; the address given in first-run setup replaces it |
| `PYN_METRICS_LISTEN` | Serves [metrics](#metrics) on `GET /metrics` at this address (`host:port`), on a listener of its own; unset or empty (the default) serves none. It must differ from `PYN_ADDR` and `PYN_TLS_ADDR`. Port `0` takes a free port, named in the `metrics listening on` log line |
| `PYN_CERT_CHECK_INTERVAL_SECS` | How often the server handshakes with the host of an `https://` `PYN_PUBLIC_URL` to read the TLS certificate's expiry and report it in `GET /v1/admin/settings` as `certificate`; default 21600 (6 hours), `0` turns it off, otherwise 60 to 604800 (anything else stops the server at start). Nothing is checked for an http address or a localhost or loopback host. See [deployment](deployment/https.md#the-server-watches-the-certificate) |
| `PYN_WEBAUTHN_RP_ID` | The WebAuthn relying-party id for [passkeys](concepts/access/sign-in.md#passkeys-and-security-keys) when it is not `PYN_PUBLIC_URL`'s host: a parent domain of that host (`example.com` for `https://git.example.com`). Default: the host. Passkeys need a public address with a host name over `https://` (or `localhost`); without one the server offers authenticator apps only. An id that is not a parent of the host turns passkeys off and is logged at start |
| `PYN_ALLOWED_ORIGINS` | Comma-separated origins (`scheme://host[:port]`, no path) besides `PYN_PUBLIC_URL`'s that may sign in and send cookie-authenticated writes, such as the Vite dev server (`make dev` allows `http://localhost:5173` and `http://127.0.0.1:5173`); default none; an invalid entry stops the server at start. See [access](concepts/access/sign-in.md#web-sessions) |
| `PYN_MAILER` | How the server sends email: `none` (default: nothing is sent), `log` (testing only: the whole message, links included, is written to the server log under the marker `PYN-MAILER-LOG`, nothing is delivered) or `smtp`. Any other value stops the server. See [email](deployment/compose.md#email) |
| `PYN_MAILER_LOG_ALLOW_NON_LOOPBACK` | `true` lets `PYN_MAILER=log` start on a `PYN_ADDR` that is not loopback; without it the server refuses to start, because the verification links in the log take over accounts. The server also logs a warning at every start with `log` on. Never set it on a server whose log others can read |
| `PYN_SMTP_HOST`, `PYN_SMTP_FROM` | Needed with `PYN_MAILER=smtp`: the SMTP server, and the sender address (`noreply@example.org` or `pyn <noreply@example.org>`) |
| `PYN_SMTP_PORT` | Default 587 (use 465 with `PYN_SMTP_TLS=tls`) |
| `PYN_SMTP_USER`, `PYN_SMTP_PASSWORD` | Credentials for SMTP AUTH; set both or neither. The password is never logged, printed or returned by the API |
| `PYN_SMTP_TLS` | `starttls` (default: upgrade the connection, and refuse to send when the server will not), `tls` (encrypted from the first byte) or `none` (no encryption, and credentials travel in the clear; to another machine only with `PYN_SMTP_ALLOW_PLAINTEXT`). Certificates are checked against the bundled public roots, so a server with a private certificate authority needs `none` on a trusted network or a relay with a public certificate |
| `PYN_SMTP_ALLOW_PLAINTEXT` | `true` or `false` (default). `PYN_SMTP_TLS=none` works for a relay on this machine (`localhost` or loopback); on any other host, a container name included, the server refuses to start unless this is `true` |
| `PYN_RATE_SIGN_IN_ACCOUNT`, `PYN_RATE_SIGN_IN_CLIENT`, `PYN_RATE_REGISTER_CLIENT`, `PYN_RATE_MAIL_PER_EMAIL`, `PYN_RATE_PEOPLE_CLIENT` | Rate limits, defaults 5, 30, 10, 3 and 60 (the last is signed-out people directory requests per client address per minute; the first counts failed sign-ins per user name and client address, sets when attempts on one name start being delayed, and limits wrong current passwords when changing a password); see [access](concepts/access/joining.md#protecting-open-registration) |
| `PYN_RATE_SIGN_IN_UNFAMILIAR` | Failed password sign-ins one user name may get in 15 minutes from [devices that have not signed in to it](concepts/access/sign-in.md#known-devices), all addresses together, default 20; `0` means no cap |
| `PYN_RATE_ARCHIVE_CALLER` | [Archive downloads](concepts/browsing.md#downloading-an-archive) one account, or one client address when signed out, may start per minute, default 10; `0` means no limit |
| `PYN_RATE_SEARCH_CALLER` | [Issue searches](concepts/issues.md#search) one account, or one client address when signed out, may make per minute, default 120; `0` means no limit |
| `PYN_RATE_ISSUES_OUTSIDER`, `PYN_RATE_ISSUES_MEMBER`, `PYN_RATE_COMMENTS_OUTSIDER`, `PYN_RATE_COMMENTS_MEMBER` | [Issues and comments](concepts/issues.md#limits) one account may write per hour, without and with a role in the repository, defaults 10, 60, 60 and 300; `0` means no limit |
| `PYN_RATE_SERVICE_CREDENTIAL` | Requests per service credential per minute, default `0` (no limit); a credential's own `rate_limit_per_minute` overrides it; see [service credentials](concepts/access/tokens.md#hardening-a-service-credential) |
| `PYN_TRUSTED_PROXY_ADDRESSES` | Comma-separated IP addresses and CIDR blocks of the reverse proxies in front of the server, default none. `X-Forwarded-For` is read only when the connection comes from one of them: its entries are walked from the right past every listed proxy, and the first other entry is the client (when all are listed, the leftmost). From any other peer, and with the setting unset, the connection's address is used. The address drives rate limits and service credential source restrictions, and a listed peer's `X-Forwarded-Host` and `X-Forwarded-Proto` shape the [LFS](concepts/lfs.md) URLs. An entry that is not an address or block stops the server at start. The Compose files set it; the Helm chart requires `config.trustedProxyAddresses` when its ingress is on. See [deployment](deployment/https.md#public-address-and-client-addresses-per-layout) |
| `PYN_PASSWORD_HASHES` | Most password hashes at once, default the number of CPUs |
| `PYN_SESSION_DAYS` | Days a `pyn login` lasts, default 30; 1 to 36500 |
| `PYN_SESSION_REMEMBER_DAYS` | Days a web session lasts when the person chose "stay signed in", default 90, 1 to 36500; never shorter than `PYN_SESSION_DAYS` (a smaller value is raised to it). See [access](concepts/access/sign-in.md#web-sessions) |
| `PYN_ACCOUNT_DELETION_WINDOW_DAYS` | Days a self-service (or scheduled) [account deletion](concepts/access/accounts.md#deleting-an-account) can be undone, default 30, 0 to 36500; `0` purges at the next pass; administrators read the effective value at `GET /v1/admin/settings` |
| `PYN_DISABLED_ACCOUNT_RETENTION_DAYS` | Days a disabled account is kept before the server deletes it, default 90, 0 to 36500; `0` turns automatic deletion off; administrators read the effective value at `GET /v1/admin/settings` |
| `PYN_CONFIG_DIR` | Where the CLI keeps `credentials.toml` and `approvals.toml` (the values of a folder's settings you [approved](concepts/workspace.md#approving-what-a-folder-asks-for)), default `~/.config/pyn` (`$XDG_CONFIG_HOME/pyn` when set, `%APPDATA%\pyn` on Windows); the directory is made `0700` and the file `0600` (on Windows the folder's default access applies), and a file that cannot be parsed is an error, never replaced |
| `PYN_CLI_CONFIG` | The CLI's user settings file, default `config.toml` in the `PYN_CONFIG_DIR` folder (not the server's `PYN_CONFIG`); `pyn config init` creates it, and the first command in a terminal offers to |
| `PYN_REPO` | The repository (`owner/name`) the CLI acts on, unless a workspace or `--repo` says otherwise |
| `PYN_SERVER` | CLI only: the server address, like `--server`; both win over the `server` setting, and with one set a folder's `server` is not used and needs no [approval](concepts/workspace.md#approving-what-a-folder-asks-for): set it in a container or a CI job that works in a folder it did not set up |
| `PYN_DIR` | CLI only: a `.pyn` folder kept somewhere else ([workspace](concepts/workspace.md)) |
| `PYN_EDITOR` | CLI only: the editor for messages, after `GIT_EDITOR` and before the `editor` setting ([the editor](concepts/workspace.md#the-editor)); an editor variable also means a folder's `editor` is not used and needs no [approval](concepts/workspace.md#approving-what-a-folder-asks-for) |

`pyn-server --healthcheck` does not start a server: it requests `/healthz` on `PYN_ADDR` (an unspecified address such as `0.0.0.0` is probed on loopback) with a 3 second timeout and exits 0 if it answers, non-zero otherwise. It never touches the database, so a container image can use it as its healthcheck without `curl`.

`pyn-server migrate-objects` copies the object store between a data directory and the bucket named by the `PYN_S3_*` variables below (in either direction) and exits; it takes no new variables. It reads `PYN_S3_*` for the bucket side and the directory from its own `--from-data-dir` / `--to-data-dir` flag (it does not read `PYN_DATA_DIR`, so both can be set up for the move), and `PYN_ADDR` to notice a running server. See [moving the object store](deployment/several-copies.md#moving-the-object-store).

`pyn-server backup-objects`, `restore-objects`, `check-objects`, `prune-backup-objects`, `prune-deleted-objects` and `prune-orphaned-objects` copy the server's object store (the bucket named by `PYN_S3_*`, or `PYN_DATA_DIR`) to and from a backup copy and check it against the database in `PYN_DATABASE_URL`, or remove from either what that database records as deleted or has no record of at all, then exit. None of them migrates that database. `pyn-server skip-revision-numbers` is separate: it applies pending migrations and makes new exclusive revisions number above the current time, after a [restore the server cannot notice](deployment/backups.md#revision-numbers-after-a-restore). A backup copy in a second bucket is named by the `PYN_BACKUP_S3_*` variables below, which nothing else reads. See [a deployment on a bucket](deployment/backups.md#a-deployment-on-a-bucket).

`pyn-server --help` and `pyn-server --version` print the usage and the version without starting anything, and an unknown argument is refused. `pyn-server recover-admin <username> [--password-stdin]`, `pyn-server rotate-secret-key` and `pyn-server revoke-all-sessions [--include-tokens]` (and `pyn-server reclaim-failed-uploads`, see [operations](deployment/operations.md#failed-uploads)) are host-level recovery commands that work on the database in `PYN_DATABASE_URL` and exit; see [recovery](deployment/recovery.md#recovery).

`make test-live` runs the tests that need a database (`PYN_DATABASE_URL`); each uses its own temporary schema. It sets `PYN_DATABASE_ALLOW_UNVERIFIED=true`, so a test database on another machine needs no certificate check; running those tests with `cargo test` directly needs it set too.

`make e2e` runs the end-to-end suites (`crates/pyn-cli/tests/e2e.rs` and `e2e_second.rs`): it spawns the real `pyn-server` (in-memory stores, `PYN_DATABASE_ALLOW_IN_MEMORY=true` and `PYN_DATA_ALLOW_IN_MEMORY=true`) and drives the real `pyn` binary through init, clone, locks, policy changes, add and commit, a plain git repository, branches and merge, `verify`, policy preview and `local_store` commits pushed and pulled between clones, on temporary folders. It is part of `make test` too, and needs `git` on the path only as an oracle.

> **Not for production.** Never run with `PYN_DEV_AUTH=true` on a network you do not control.

## Colour in the CLI

The CLI paints its output where the terminal can show it. `NO_COLOR` turns colour off and `CLICOLOR_FORCE` turns it on; `--color` and the `color.*` settings of git's configuration come before the terminal check and change each colour. See [colours](concepts/colours.md).

## TLS versions

Every TLS connection PYN opens needs TLS 1.3. Each of these allows TLS 1.2 for one kind of third party; each takes `true`
or `false` (default).

| Variable | Connection |
| --- | --- |
| `PYN_DATABASE_ALLOW_TLS12` | PostgreSQL on another machine |
| `PYN_SMTP_ALLOW_TLS12` | The SMTP relay |
| `PYN_S3_ALLOW_TLS12` | The object store bucket |
| `PYN_BACKUP_S3_ALLOW_TLS12` | The backup bucket |
| `PYN_OIDC_ALLOW_TLS12` | The OpenID Connect provider |
| `PYN_WEBHOOKS_ALLOW_TLS12` | Webhook receivers, all of them |
| `PYN_API_ALLOW_TLS12` | The web app container to an `https://` `PYN_API_URL`. Web releases after v0.4.2 only; earlier ones neither require TLS 1.3 nor check the certificate. With `PYN_API_CA_FILE` and `PYN_API_ALLOW_UNVERIFIED`: [web app only](deployment/compose.md#web-app-only-and-the-server-connection) |

The release check (`PYN_UPDATE_CHECK`, api.github.com) and the certificate check of `PYN_PUBLIC_URL` have no override.
The `pyn` command has none towards a PYN server; towards a git or Git LFS remote it follows git's own setting
(`git config http.https://<host>/.sslVersion tlsv1.2`, or `GIT_SSL_VERSION=tlsv1.2`).

## Database connection

A database on this machine (`localhost`, a loopback address or a local socket) is used as `PYN_DATABASE_URL` says. Any
other host, a container name included, is another machine:

- TLS is required. A URL with no `sslmode`, `prefer` or `allow` is treated as `sslmode=require`; `disable` is refused.
- The certificate must be verified: use `sslmode=verify-full` (with `sslrootcert=` for a private authority);
  `verify-ca` and `verify-full` are used as written. `require`, `prefer`, `allow` and no `sslmode` encrypt but do not
  check who answers, so an on-path attacker could pose as the database: the server, and the backup, restore and
  migration commands, refuse to start on them. `PYN_DATABASE_ALLOW_UNVERIFIED=true` allows it for a database on a
  network you control (one warning at start); `sslmode=disable` is a different case, see the next item.
- `PYN_DATABASE_ALLOW_PLAINTEXT=true` removes the requirement: `sslmode` then means what PostgreSQL says it means,
  so `prefer` uses TLS when offered and clear text when not.
- TLS 1.3 is required unless `PYN_DATABASE_ALLOW_TLS12=true`. The database library cannot set a minimum version, so the
  server checks with a handshake of its own when it starts (and when a maintenance command connects), then connects. A
  database or pooler that stops offering TLS 1.3 while the server runs is not noticed until the next start. The check
  appears in the database's log as a connection that closed without signing in. To enforce the minimum on every
  connection, set `ssl_min_protocol_version = 'TLSv1.3'` on the database.
- `PYN_DATABASE_ALLOW_UNVERIFIED` takes `true` or `false` (default). A local socket or loopback address never needs it.
- The database bundled with the Compose files is already set up this way ([database TLS](deployment/compose.md#database-tls)).

## Plain HTTP from the CLI

`localhost` and loopback addresses are always usable over `http://`. On any other host `pyn` refuses `http://` before it
sends anything, unless you opt out; passwords, tokens and content then cross the network unencrypted.

| Connection | Opt-out |
| --- | --- |
| A PYN server | `PYN_ALLOW_PLAINTEXT=true`, or `pyn config set allow_plaintext true` (this workspace; `--global` for your user, needed before a clone) |
| A git remote or Git LFS endpoint, redirects and LFS transfer addresses included | `PYN_ALLOW_PLAINTEXT=true`, or `pyn config --global http.http://host:port/.pynAllowPlaintext true` (git configuration; without `--global`, this repository) |

The variable beats the setting. A folder's own `allow_plaintext` counts only once approved for the server it is for, which
`pyn config set allow_plaintext true` does and `pyn config trust` does for a folder you did not set up
([approvals](concepts/workspace.md#approving-what-a-folder-asks-for)). With `--json` a refused PYN server gives the error code `plaintext_refused`. `pyn clone`
with an `http://` address first asks that host for its public API document, without credentials, to tell a PYN server from
a git host.

## S3-compatible object store

An endpoint on another machine must use `https://`. For a certificate from a private authority, point `SSL_CERT_FILE` at a
PEM file holding it; the file replaces the system's certificates, so include any public ones other connections need.

A bucket with versioning on needs a lifecycle rule that expires noncurrent versions, or deleted content stays in it
([bucket versioning](deployment/backups.md#bucket-versioning)).

Setting `PYN_S3_BUCKET` keeps file content in a bucket of any S3-compatible service (AWS S3, DigitalOcean Spaces, Cloudflare R2, MinIO) instead of `PYN_DATA_DIR`; see [storage](concepts/storage.md#s3-compatible-store) and [several copies on a bucket](deployment/several-copies.md#several-copies-on-a-bucket). Settings are checked at start and a bad one stops the server; an error names the variable and never prints a secret or the endpoint. An empty value counts as unset. Any `PYN_S3_*` variable without `PYN_S3_BUCKET` is an error, and so is `PYN_S3_BUCKET` together with a non-empty `PYN_DATA_DIR`.

| Variable | Meaning |
| --- | --- |
| `PYN_S3_BUCKET` | The bucket name; selects the S3 store. The endpoint, the access key id and the secret access key are then required |
| `PYN_S3_ENDPOINT` | The service address: `https://` (for example `https://nyc3.digitaloceanspaces.com`), or `http://` for a server on this machine (see `PYN_S3_ALLOW_PLAINTEXT`). No user name or password in it, and no bucket name unless you use `PYN_S3_PATH_STYLE` |
| `PYN_S3_ALLOW_PLAINTEXT` | `true` or `false` (default). An `http://` endpoint on this machine (`localhost` or a loopback address) is always used; on any other host, a container name included, it is refused unless this is `true`, and content then crosses the network unencrypted |
| `PYN_S3_REGION` | The region requests are signed for, default `us-east-1`. Spaces and R2 take their own region codes (`nyc3`, `auto`) |
| `PYN_S3_ACCESS_KEY_ID`, `PYN_S3_SECRET_ACCESS_KEY` | The credentials. Each has a `_FILE` variant (`PYN_S3_ACCESS_KEY_ID_FILE`, `PYN_S3_SECRET_ACCESS_KEY_FILE`) naming a file that holds the value, for Docker and Kubernetes secrets; one trailing newline is dropped. Setting both a variable and its `_FILE` variant, an unreadable file, or an empty one stops the server (the error names the variable and the path, never the contents) |
| `PYN_S3_PREFIX` | Optional key prefix, so one bucket can hold several installations; a trailing `/` is added when missing. Keys under it are laid out per owner and repository, and a prefix that holds objects of the earlier flat layout is refused ([layout](concepts/storage.md#layout)) |
| `PYN_S3_PATH_STYLE` | `true` or `false` (default): `false` addresses `https://<bucket>.<host>/<key>` (virtual-host), `true` addresses `https://<host>/<bucket>/<key>`. Use `true` for MinIO and other servers without wildcard DNS |
| `PYN_S3_SPOOL_DIR` | Where content over the threshold waits while it is hashed before upload. Default: a `pyn-s3-spool` folder in the system temporary directory (`PYN_DATA_DIR` is unset or empty with a bucket, so it plays no part). In the Compose image `/tmp` is memory-backed; point this at a volume if large files are expected |
| `PYN_S3_SPOOL_THRESHOLD` | Bytes held in memory per upload before spilling to the spool directory, default 8388608 (8 MiB) |
| `PYN_S3_REQUEST_TIMEOUT_SECS` | Whole-request limit in seconds for calls without a large body, default 30; at least 1 |
| `PYN_S3_MAX_RETRIES` | Times a throttled or failed request is tried again after the first, default 4; 0 to 20 |

The backup commands name a second bucket with the same settings under `PYN_BACKUP_S3_`, read the same way and checked only when a command uses them; an error names the backup variable. Each one mirrors the setting above:

| Variable | Mirrors |
| --- | --- |
| `PYN_BACKUP_S3_BUCKET`, `PYN_BACKUP_S3_ENDPOINT`, `PYN_BACKUP_S3_REGION`, `PYN_BACKUP_S3_PREFIX`, `PYN_BACKUP_S3_PATH_STYLE` | The bucket, address, region, key prefix and addressing of the backup bucket. Its bucket and prefix at the same endpoint as `PYN_S3_*` are refused: the copy must live elsewhere |
| `PYN_BACKUP_S3_ALLOW_PLAINTEXT` | Allows an `http://` backup endpoint on another machine; `PYN_S3_ALLOW_PLAINTEXT` does not cover it |
| `PYN_BACKUP_S3_ACCESS_KEY_ID`, `PYN_BACKUP_S3_SECRET_ACCESS_KEY`, `PYN_BACKUP_S3_ACCESS_KEY_ID_FILE`, `PYN_BACKUP_S3_SECRET_ACCESS_KEY_FILE` | Its credentials, with the same `_FILE` variants |
| `PYN_BACKUP_S3_SPOOL_DIR`, `PYN_BACKUP_S3_SPOOL_THRESHOLD`, `PYN_BACKUP_S3_REQUEST_TIMEOUT_SECS`, `PYN_BACKUP_S3_MAX_RETRIES` | Spooling and request limits while writing to it |

At start and every 15 minutes the server sweeps spool files older than an hour, left by a process that died. At start it also runs a check: it writes, reads back and deletes a small marker object under the prefix, and stops with a message naming the failed operation and its status if any step fails. While running, the check repeats every 30 seconds, and `GET /v1/admin/settings` reports `storage.status` as `degraded` while it fails; the server keeps running and `GET /healthz` is unchanged (it is a liveness check).

## Bootstrap file

`PYN_BOOTSTRAP_FILE` names a TOML file that a deployment writes ahead of time, so a new server needs no manual step: no setup token to read from the log, no `pyn setup`, no `pyn admin service-credential create`. The server reads it at every start, after the database migrations and before it serves requests, and applies it idempotently. It is meant to be one mounted secret (a Kubernetes Secret, a Compose secret) that the server and the services using the credentials read from the same place.

```toml
[server]                                  # optional; needs [administrator]
name = "Studio PYN"                       # server name
public_url = "https://pyn.example.com"    # http:// or https:// address
registration = "invite"                   # open, invite or closed; default PYN_REGISTRATION
access = "private"                        # private or public; default PYN_ACCESS

[administrator]                           # optional
username = "root"
email = "root@example.com"                # optional
password = "a long initial password"      # or: password_file = "admin-password"

[[service_credentials]]                   # any number
name = "provisioner"                      # lowercase letters, digits, - and _, 1 to 64 characters
scopes = ["manage_accounts"]              # at least one
secret = "pyns_0123456789ab_<64 hex>"     # or: secret_file = "provisioner-secret"
expires_at = 2027-06-30T00:00:00Z         # optional, with a zone
allowed_sources = ["10.0.0.0/8"]          # optional addresses or CIDR blocks
rate_limit_per_minute = 600               # optional
```

Unknown tables and fields are errors, so a misspelt name never passes silently. `password_file` and `secret_file` name a file instead of holding the value (give one or the other, never both); a relative path resolves against the directory of the bootstrap file, and the value is the file's content without surrounding whitespace.

**First administrator and setup choices.** While the server is not set up, the `[administrator]` entry performs setup exactly as `pyn setup` does: the server hashes the password with its own password hashing, creates the administrator, records the `[server]` choices and finishes setup, so the setup token is never needed (and none is printed). The password is the plain initial password, used once and kept nowhere. Once the server is set up the entry and `[server]` are ignored entirely: they are not even read or validated, so the password file or key may be deleted and a later edit changes nothing; change the settings through the API instead. They are checked, and a missing or unreadable password is an error naming the field, only at the start that actually performs setup. With several copies starting together one of them performs setup and the others find the server set up. The administrator should change the password after the first sign-in, and the secret that held it can be removed once the server is set up.

**Service credentials.** A secret is the full credential string that clients present, `pyns_` followed by 12 hex characters, `_` and 64 hex characters (a 256-bit secret); anything else is refused. A check against obviously degenerate secrets also refuses one with fewer than 10 distinct hex digits (case ignored) or a repeating pattern of 16 characters or fewer, such as `0123456789abcdef` repeated; it is a sanity check, not a measure of entropy, and a value from a random source passes (a false refusal is vanishingly unlikely). Generate one from a random source:

```bash
printf 'pyns_%s_%s\n' "$(openssl rand -hex 6)" "$(openssl rand -hex 32)"
```

For each entry the server inserts the credential if no credential of that name exists, storing only the SHA-256 of the secret, as `pyn admin service-credential create` does, with `@bootstrap` as the creator. A name that already exists with the same secret is left alone and its stored settings stay: only the secret is compared. When the file's scopes, expiry, allowed sources or rate limit differ from the stored ones, the start logs a warning naming the credential and the fields that differ (never a secret), and to change them you revoke the credential through the API and add the entry under a new name. A credential that was revoked counts too, because a name is never reused: it stays revoked and the start logs it as revoked. A name that exists with a different secret, or a secret already used by another credential, stops the server with an error naming the credential and never a value. With several copies the insert is the store's own atomic insert: the first copy creates the credential and the others find it present.

Removing an entry from the file does not revoke the credential, and revoking one stays an explicit call (`pyn admin service-credential revoke <name>`). To rotate, add an entry under a new name, switch the services to the new secret, then revoke the old credential and remove its entry.

Each bootstrap action is a server audit event: `service_credential_bootstrapped` for a credential and `server_setup_completed` for setup, both with `@bootstrap` as actor. Nothing is recorded for an entry that was already present. The start logs names only. A secret or password is never logged and never printed by `--check-config`, and the file's error messages name a line and a field, never a value.

`pyn-server --check-config` reads the file and validates the structure and every service credential (names, scopes, source ranges, the secret's form and degeneracy check, duplicates and unreadable `secret_file` references). For the administrator and `[server]` it checks only what needs no password (the user name, email address and the server choices), does not read the password, and says that the administrator entry is checked at the first start only. It prints `bootstrap file ok` with the counts, or a problem line naming `PYN_BOOTSTRAP_FILE`. It does not contact the database, so it cannot tell whether a name already exists under another secret; that surfaces at start. See [secrets for Compose and Kubernetes](deployment/compose.md#bootstrap-from-secrets).

## Checking a configuration

`pyn-server --check-config` runs the same start-up parsing and cross-checks as the real start, without starting anything, and reports every problem at once instead of the first. Run it with the environment you intend to start with, for example before `docker compose up`:

```bash
docker compose run --rm --no-deps server --check-config
```

`--no-deps` keeps Compose from starting the database. Outside Compose, run `pyn-server --check-config` with the same `PYN_*` variables set (a native install: the variables of the service's environment file).

It reads the environment, and the files the real start reads: the policy file named by `PYN_CONFIG`, the bootstrap file and the files it names, and the `_FILE` secrets of the S3 settings. It checks that every value has the right shape and range, and every combination the server enforces: the S3 settings against `PYN_DATA_DIR`, `PYN_INSTANCES` above 1 against a database and shared storage, the shutdown, certificate and request limits, the mailer and its SMTP settings, sign-in and OpenID Connect settings, the setup token, the bootstrap file, and the development-only switches against `PYN_ADDR`. It opens no port and contacts nothing, with one exception: with `PYN_MAILER=smtp` it connects to the SMTP server and signs in (nothing is sent) and says in plain words what is wrong, such as refused credentials, an unreachable host or port, a TLS mismatch, or a host that does not fit the account's provider (`smtp.mail.com` for a Gmail account). A failing mail check prints a `mailer problem:` line and makes the exit status 1; a passing one prints `mailer ok:`.

Each problem is one line on standard output, naming the variable and what is expected (`PYN_S3_PATH_STYLE must be true or false`). A secret is never printed: for `PYN_SECRET_KEY`, `PYN_SETUP_TOKEN`, the bootstrap file's secrets and password, `PYN_SMTP_PASSWORD`, the S3 keys, `PYN_OIDC_CLIENT_SECRET` and the user information in `PYN_DATABASE_URL` or `PYN_S3_ENDPOINT` the output says only what is wrong with the value, never the value. When the configuration is clean it prints `configuration ok` and exits 0; otherwise it prints `N problem(s) found` and exits 1. The last line always lists what was not checked, because it needs the network or the filesystem: that the database is reachable, that the bucket exists and its keys work, that `PYN_DATA_DIR` is writable, and that the address is free to bind.

Every start, and `--check-config`, also reports each environment variable that begins with `PYN_` and that the server does not read, with a "did you mean" suggestion when a known name is within two edits (a misspelt `PYN_PUBLIC_URL` gets `did you mean PYN_PUBLIC_URL?`). In `--check-config` the line starts with `warning:`; at start it is a log warning. It never stops the server. Variables owned by other parts of pyn that share the environment (the CLI's `PYN_TOKEN`, `PYN_SERVER` and `PYN_REPO`, and the Compose, web container and installer variables such as `PYN_SERVER_VERSION`, `PYN_SITE` and `PYN_CADDY_IMAGE`) are not reported.

## Metrics

With `PYN_METRICS_LISTEN` set (for example `127.0.0.1:9090`) the server answers `GET /metrics` there in the
OpenMetrics text format that Prometheus and VictoriaMetrics scrape. The API port never serves it. The listener has no
authentication and no TLS: keep it on a private network and never route a proxy to it.

The names and labels below are a stable contract; metrics and label values are only added. Labels hold fixed words and
route templates, never an owner, repository, account, path or address. Counters restart at zero with the process, and
each copy reports only what it did itself, except where noted.

| Metric | Type | Labels and meaning |
| --- | --- | --- |
| `pyn_build_info` | info | `version` |
| `pyn_http_requests_total` | counter | `method` (`other` for an unusual one), `route` (the route template, such as `/v1/repos/{owner}/{name}`; `unmatched` for no route or a request refused before routing), `status`. Health probes are not counted |
| `pyn_http_request_duration_seconds` | histogram | `method`, `route`: time until the answer starts, not until a download ends. Long polls wait on purpose |
| `pyn_ready` | gauge | `check` (`metadata_store`, `object_store`): 1 when the [readiness check](deployment/operations.md#health-and-monitoring) passes |
| `pyn_draining` | gauge | 1 while the server shuts down |
| `pyn_db_pool_connections` | gauge | `pool` (`serving`, `background`), `state` (`idle`, `used`). PostgreSQL only |
| `pyn_db_pool_max_connections` | gauge | `pool`. PostgreSQL only |
| `pyn_object_store_operations_total` | counter | `operation` (`put`, `read`, `stat`, `delete`, `list`, `assemble`), `result` (`ok`, `error`: the store failed, including an upload that broke off) |
| `pyn_object_store_up` | gauge | 1 when the last probe of the store passed. S3 only |
| `pyn_lock_operations_total` | counter | `operation`: `acquire`, `renew`, `release`, `force_release` (as the audit log records them) and `expire` (locks the sweep removed, for a lapsed lease or an ended agent token) |
| `pyn_job_runs_total` | counter | `job`, `result` (`ok`, `error`) |
| `pyn_job_last_success_timestamp_seconds` | gauge | `job`; absent until the job has succeeded |
| `pyn_webhook_delivery_attempts_total` | counter | `result` (`delivered`, `failed`) |
| `pyn_webhook_deliveries_pending` | gauge | Deliveries of enabled webhooks still waiting. Read from the database, so every copy reports the same figure: take the maximum, not the sum. While a read is slow the last figure stands; absent after a failed one |
| `pyn_mail_messages_total` | counter | `result` (`sent`, `failed`): messages handed to the mailer (`log` included) |
| `pyn_certificate_days_left` | gauge | Days until the certificate at `PYN_PUBLIC_URL` expires; absent until a check has read one |
| `pyn_certificate_state` | gauge | `state` (`ok`, `expiring`, `expired`, `unreachable`, `unchecked`): 1 for the current one |

| `job` | What it does | How often |
| --- | --- | --- |
| `lock_expiry` | Warns about and removes lapsed locks, applies pending policy changes; `error` when any of them fails | 5 seconds |
| `access_session` | Ends expired access sessions, limits and sign-ups | 1 minute |
| `removal_queue` | Retries removing the objects of deleted repositories, owners and avatars; `error` while any removal still fails | 10 minutes |
| `upload_sweep` | Drops abandoned resumable uploads; `error` when a folder cannot be removed | 10 minutes |
| `account_deletion` | Purges accounts whose recovery window ended | 1 hour |
| `webhook_delivery` | Claims and sends due deliveries (`ok` means the pass ran, whatever the receivers answered); absent with `PYN_WEBHOOK_WORKER=false` | 5 seconds |
| `webhook_purge` | Removes old webhook events | 1 hour |

## Log fields

With `PYN_LOG_FORMAT=json` every line is one flat JSON object. The names below are a stable contract; fields are only
added, and an absent value leaves the field out rather than writing `null`.

Every line: `timestamp` (RFC 3339), `level`, `target`, `message`, and, for a line written while a request is handled,
`span.request_id` and `span.operation_id` (see [below](#request-and-operation-ids)).

The access line (`target` `access`, `message` `request`):

| Field | Meaning |
| --- | --- |
| `request_id` | The request id, also returned in the `X-Request-Id` response header |
| `operation_id` | The operation id, also returned in the `X-Operation-Id` response header |
| `method` | HTTP method |
| `route` | The matched route template, such as `/v1/repos/{owner}/{name}/audit`; `unmatched` when no route matched. Never the raw path |
| `status` | HTTP status code |
| `latency_ms` | Milliseconds until the response headers were ready; a streamed body is not included |
| `response_bytes` | Response body size, present when known up front |
| `account` | The signed-in account, present when the request authenticated |
| `repo` | `owner/name`, present when the route names a repository |
| `client_ip`, `user_agent` | Only with `PYN_ACCESS_LOG_CLIENT=true` |

A request handler that panics answers `500` with the code `internal`, is counted like any other `500`, and logs
`request handler panicked` (level `ERROR`) with the panic message as `detail`, inside the request. With
`PYN_LOG_FORMAT=json` every panic, in a request or in a background task, also logs a line with `target` `panic`,
`location` (the source file and line) and `detail`, in place of the plain text the text format prints. If `RUST_LOG`
filters out that line, the plain text is printed instead.

The audit line (`target` `audit`, `message` `audit`, only with `PYN_AUDIT_LOG=true`): `scope` (`owner/name`,
`@org:<name>` or the server), `actor`, `acting_admin` (only when an administrator acted as `actor` in an
[access session](concepts/access/tokens.md#administrator-access-sessions)), `action` and `path` when the event has one. The event's free-text detail is not
written; read it through the audit API.

Never logged: credentials (tokens, cookies, passwords), query strings, request or response bodies, email addresses and
avatar content.

### Request and operation ids

A request id names one HTTP request. An operation id names one user action, which may take many requests; the `pyn`
CLI sends one per command (and one per round of `pyn locks --watch`) to a PYN server only, never to a git or Git LFS
remote. Neither is ever used as a metrics label or for authorization.

A caller may send `X-Request-Id` and `X-Operation-Id`: 1 to 128 visible ASCII characters each (no spaces or control
characters). The server uses a well formed value as is. For anything else, or none, it generates one: a 32 character
hex request id, and a UUID operation id. Both are returned in the response headers and carried by every log line of the
request, so a proxy's id can be followed through the server. The request id is also `request_id` in the body of an error
answer (Git LFS errors have their own shape). For a server error the CLI prints both.

The two ids, their header and field names and the places below are a stable contract: places are only added, and a
missing id leaves its field out.

| Where | What carries them |
| --- | --- |
| Log lines | `span.request_id` and `span.operation_id`, including work the request starts and does not wait for, such as a password reset email (`email send`) |
| Audit events | `request_id` and `operation_id` on every [audit entry](concepts/access/audit.md#request-and-operation-ids) |
| Webhooks and lock streams | `request_id` and `operation_id` in the [event](concepts/events.md#envelope), and the `Pyn-Request-Id` and `Pyn-Operation-Id` delivery headers |
| Calls to the object store and the sign-in provider | `X-Request-Id` and `X-Operation-Id` |

Each periodic job (lock expiry, account deletion, upload and object cleanup, access session expiry) gives every pass
its own operation id, with `span.job` in its log lines and no request id. Work such a pass does later for an earlier
action, such as removing an account when its grace period ends, carries the pass's id, not that action's. These ids
stay on the server.

Only an id shaped like a UUID or 32 hex digits is sent in a webhook or an outbound call, so free text a client put in a
header never reaches another system. `PYN_OUTBOUND_IDS=false` sends none at all; logs and audit events keep them.
Events queued before the setting changed still carry theirs.
