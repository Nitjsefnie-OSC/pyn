---
title: "Docker Compose"
description: "Run the server, PostgreSQL and the web app with Docker Compose: shapes, first run, production settings, email and compatibility."
audience: operator
---

# Docker Compose

Part of [Deployment](../deployment.md). One node with Docker Compose: the deployment shapes, first run, production settings, email, the web app and version compatibility.

## Single node with Compose

[`docker-compose.yml`](https://github.com/avalon-initiative/pyn/blob/main/docker-compose.yml) runs the server, PostgreSQL 16 and two named volumes: `pyn-db` (database)
and `pyn-objects` (`/data`, the object store), plus two small ones for the [database certificate](#database-tls).

```bash
cp .env.example .env
# fill in the two secrets
sed -i "s/^POSTGRES_PASSWORD=.*/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env
sed -i "s/^PYN_SECRET_KEY=.*/PYN_SECRET_KEY=$(openssl rand -hex 32)/" .env
# set PYN_PUBLIC_URL in .env to the address people will use
# set PYN_IMAGE in .env to a release, for example ghcr.io/avalon-initiative/pyn-core:v1.0.0
docker compose pull server
docker compose up --detach --wait
```

Without `PYN_IMAGE` the Compose file builds the image from the checkout (`docker compose up --build --detach --wait`).

`.env` holds secrets and is git-ignored; `.env.example` holds placeholders only. Every variable in
[configuration](../configuration.md) can be added to `.env`. Keep `PYN_SECRET_KEY` with the backups: webhook secrets in the
database, and the seeds of two-factor authenticator apps, cannot be decrypted without it.

### Database TLS

The server and the bundled PostgreSQL talk TLS 1.3 only, with nothing to set up, and the database refuses unencrypted
TCP connections. At each start the database container
makes a certificate for the name `db` from a certificate authority of its own, and the server connects with
`sslmode=verify-full`, which checks both the certificate and the name.

| Volume | Holds | Mounted in |
| --- | --- | --- |
| `pyn-db-ca-key` | The authority's certificate and private key, made at the first start and then kept | `db` only |
| `pyn-db-ca` | The authority's certificate alone | `db`, and read-only in `server` |

- The database certificate lasts 10 years from the last start of `db`, so restarting it renews it. The authority lasts
  100 years and does not change, so the server keeps running through a renewal.
- Neither volume needs a backup. If `pyn-db-ca-key` is removed, a new authority is made when `db` starts: restart `server`
  too (`docker compose restart server`), since it reads the authority once.
- The database refuses unencrypted TCP connections from every client. An access rules file made at each start does
  this and then applies the data folder's own `pg_hba.conf`, so its authentication methods and your own rules still
  hold. Nothing in the data folder is changed. Before PostgreSQL 16 that file is copied, so restart `db` after editing it.
- The local socket inside the container (health check, `backup.sh`, `restore.sh`) is not affected. The file publishes no
  database port.
- The `db` service makes the certificate with `bash` and `openssl` from the `postgres` image, so an override that
  replaces the image needs both (the Alpine images lack them).
- The certificate names `db`, `localhost` and `127.0.0.1`. A renamed service is refused.
- To use another database, set `PYN_DATABASE_URL` for `server` in a `docker-compose.override.yml`
  ([database connection](../configuration.md#database-connection)); a value in `.env` does not replace the file's.

To allow unencrypted connections to the bundled database, override `db`. The second part is needed only if the server
itself should connect without TLS; leave it out to open the database to another client while the server stays on TLS.

```yaml
# docker-compose.override.yml
services:
  db:
    command: [postgres, -c, hba_file=/var/lib/postgresql/data/pg_hba.conf]
  server:
    environment:
      PYN_DATABASE_URL: postgres://pyn:${POSTGRES_PASSWORD}@db:5432/pyn?sslmode=disable
      PYN_DATABASE_ALLOW_PLAINTEXT: "true"
```

### Internal traffic

Traffic between the parts of the bundled setup is encrypted too, with nothing to set up. A one-shot `tls-init` service
makes a certificate authority of its own (kept) and, at each start, a server certificate for `server-api`, `server`,
`localhost` and `127.0.0.1`. The server serves the API over TLS 1.3 on port 7879 with it
([`PYN_TLS_ADDR`](../configuration.md)), beside the plain port 7878, which stays for health checks and for
proxies and installs that already use it. The web container calls `https://server-api:7879` and checks the certificate
against the authority (`PYN_API_CA_FILE`), so it needs a web release that reads that setting (releases after v0.4.2).

| Volume | Holds | Mounted in |
| --- | --- | --- |
| `pyn-internal-ca-key` | The authority's certificate and private key, made at the first start and then kept | `tls-init` only |
| `pyn-internal-tls` | The authority's certificate, and the server certificate and key | `tls-init`, and read-only in `server` and `web` |

- The server certificate lasts 10 years from the last `docker compose up`; the server notices a renewed pair within a
  minute. The authority lasts 100 years. Neither volume needs a backup.
- `docker-compose.server.yml` also publishes the TLS port, on `PYN_SERVER_TLS_PUBLISH` (default `127.0.0.1:7879`). A proxy
  or web app on another machine connects to it and trusts `ca.crt`, which is in the `pyn-internal-tls` volume. For a
  name other than the defaults, `PYN_INTERNAL_TLS_SAN=DNS:pyn.example.com,IP:10.0.0.5` in `.env` adds names to the
  certificate.
- The service also makes a certificate for the web container (`web`, key readable by its user, uid 101), in every Compose
  file. The web app serves it only with `PYN_INTERNAL_WEB_TLS=true` in `.env`, for web releases that read
  `PYN_TLS_CERT_FILE` and `PYN_TLS_KEY_FILE` and serve TLS 1.3 on 8443 beside the plain 8080: the Caddyfile the installer writes then
  reaches the web container over `https://web:8443`, checking the internal authority (a kept Caddyfile is rewritten after you delete it).
  `PYN_INTERNAL_TLS_WEB_SAN` adds names, as `PYN_INTERNAL_TLS_SAN` does for the server.
- The service uses `bash` and `openssl` from the `postgres` image, like the database.

To opt out, set both in `.env`: `PYN_INTERNAL_TLS=` (empty) stops the generator and the TLS port, and
`PYN_INTERNAL_API_URL=http://server-api:7878` points the web container back at the plain port.

### Deployment shapes

`deploy/` holds one self-contained Compose file per shape, each with its own env example, so there are no profiles or
extra flags: download the pair, save them as `docker-compose.yml` and `.env`.

| Shape | Compose file | Env example | Notes |
| --- | --- | --- | --- |
| Server and web app | `docker-compose.yml` | `.env.example` | The default; the web app proxies the API |
| Server only | `docker-compose.server.yml` | `.env.server.example` | API published on `PYN_SERVER_PUBLISH` (default `127.0.0.1:7878`); no web app |
| Web app only | `docker-compose.web.yml` | `.env.web.example` | Needs `PYN_API_URL`; no database or secrets |
| Client only | none | none | Install the `pyn` command |

For web-app-only, the server behind `PYN_API_URL` must list the web app's origin in `PYN_ALLOWED_ORIGINS` (see below).
Healthchecks: the database and server files wait on PostgreSQL and the server image's check; `docker compose up --wait`
on the web-only file waits on the web image's own check, if it has one. These files have not been run against a release yet.

### Web app only and the server connection

The web container forwards the API to `PYN_API_URL`. With an `http://` address on another machine, passwords, tokens and
content cross the network unencrypted; the installer and `check-env.sh` warn, and nothing is refused.

With an `https://` address, what is checked depends on the web app release:

- **v0.4.2 and earlier** encrypt the connection but do not check the server's certificate, and ignore the settings below.
- **Releases after v0.4.2** require TLS 1.3 and a certificate that names the host in `PYN_API_URL` and is signed by a public
  authority, or by the one you give. Otherwise the API paths answer 502 ([the image](https://github.com/avalon-initiative/pyn-web/blob/main/docs/image.md)).
  Before upgrading to one, an install whose server has a private or self-signed certificate needs `PYN_API_CA_FILE`.

| Setting in `.env` | Meaning |
| --- | --- |
| `PYN_API_CA_FILE` | A PEM file **on this machine** (absolute, or relative to the Compose file) holding the authorities that may sign the server's certificate, in place of the public ones. The Compose file mounts it read-only and tells the web app where. It must be readable by uid 101 (`chmod 644`), and it does not excuse a certificate for another name. Recreate the container after replacing the file |
| `PYN_API_ALLOW_TLS12` | `true` also accepts TLS 1.2 |
| `PYN_API_ALLOW_UNVERIFIED` | `true` skips the certificate check: anyone on the path can read and change the traffic |

An older `docker-compose.yml` passes none of them: refresh it (`scripts/install.sh --reuse refresh`).

### First run

The easiest way is the browser: `docker compose up -d`, read the setup token from the logs, open the address, enter the token
and step through the wizard. The line printed under the token says where: with `PYN_PUBLIC_URL` set it reads
`finish setup in the browser at <PYN_PUBLIC_URL>, or run: pyn setup <username>`, and without it
`finish setup with the CLI: pyn setup <username>`.
[Getting started](../getting-started.md#5-set-up-the-server-first-administrator) walks through it. The `pyn` command works too,
from a computer that has it (it is not inside the server container). A new server serves only setup and `/healthz` until the first administrator exists ([first-run
setup](../concepts/access/joining.md#first-run-setup)). The setup token is printed once on standard error at first start, or set
`PYN_SETUP_TOKEN` (at least 16 characters, for example `openssl rand -hex 16`) in `.env` beforehand.

```bash
docker compose logs server | grep -A4 "one-time setup token"     # when PYN_SETUP_TOKEN is not set
curl -fsS http://127.0.0.1:7878/healthz
PYN_SETUP_TOKEN="$TOKEN" pyn --server http://127.0.0.1:7878 setup admin --public-url https://pyn.example.com --registration invite
```

Pass the token in `PYN_SETUP_TOKEN` or on standard input (`--setup-token -`), not as a plain argument. Remove `PYN_SETUP_TOKEN` from `.env` after setup; the server
warns while it is still set.

### Bootstrap from secrets

For an install with no manual step, write the [bootstrap file](../configuration.md#bootstrap-file) as a secret, mount it read-only and point `PYN_BOOTSTRAP_FILE` at it. The server then creates the first administrator and its service credentials at start, and the services that use the credentials read the same secret. Start order does not matter, and every copy of the server runs the same idempotent step.

```yaml
services:
  server:
    environment:
      PYN_BOOTSTRAP_FILE: /run/secrets/pyn-bootstrap.toml
    secrets: [pyn-bootstrap.toml]
secrets:
  pyn-bootstrap.toml:
    file: ./pyn-bootstrap.toml   # never committed
```

Compose mounts a file secret with the owner and mode it has on the host, and the server runs as uid 10001, so give the
file to that user: `sudo chown 10001 pyn-bootstrap.toml && sudo chmod 400 pyn-bootstrap.toml`. The same applies to a
`password_file` or `secret_file` mounted beside it.

On Kubernetes the same file is a `Secret` key mounted as a volume (set `defaultMode: 0400`) with `PYN_BOOTSTRAP_FILE` pointing at the mounted path. A Secret is only encrypted at rest when the cluster enables it, so enable that, or draw the Secret from an external secret store, and restrict who can read it. Keep the password and each credential secret in the file or, to rotate them separately, in their own keys referenced by `password_file` and `secret_file`.

- Rotating a service credential: add an entry under a new name, roll the services to the new secret, then run `pyn admin service-credential revoke <old-name>` and remove the old entry. Removing an entry never revokes it.
- After setup, remove the administrator's password from the secret (and the `[administrator]` entry): it is ignored once the server is set up, and the administrator should change it at first sign-in.
- A name that exists under a different secret stops the server at start naming the credential; fix the file or use a new name. Run `pyn-server --check-config` with the same mount to validate the file before a rollout.

### Production settings

| Setting | Why |
| --- | --- |
| `PYN_PUBLIC_URL=https://...` | Marks session cookies `Secure` and is used in links; setup records the address too. |
| `PYN_WEBAUTHN_RP_ID` | Optional. [Passkeys](../concepts/access/sign-in.md#passkeys-and-security-keys) use `PYN_PUBLIC_URL`'s host as the WebAuthn relying-party id and its origin as the allowed origin, so that address must be a host name over `https://` (an IP address, or `http://` other than `localhost`, leaves authenticator apps as the only second factor). Set this to a parent domain of the host to share passkeys across subdomains. Choose it before people register passkeys: changing the host or the id makes them unusable |
| `PYN_SECRET_KEY` | Encrypts webhook secrets and two-factor seeds at rest; compose refuses to start without it |
| `PYN_ACCESS` | `private` (default) refuses every signed-out request except sign-in, sign-up and setup; `public` lets signed-out visitors read public repositories and profiles. Used by first-run setup and as the default until it; after setup the stored value wins and an administrator changes it at runtime (see [server access mode](../concepts/access/joining.md#server-access-mode)) |
| `PYN_REGISTRATION` | `invite` (default) or `closed` for a private server; `open` needs the [sign-up protections](../concepts/access/joining.md#protecting-open-registration). After setup the stored value wins and an administrator changes it at runtime (see [changing the registration mode](../concepts/access/joining.md#changing-the-registration-mode)) |
| `PYN_TRUSTED_PROXY_ADDRESSES` | The proxies whose `X-Forwarded-For` the server believes, so rate limits see client addresses. The files under `deploy/` set it (the web and caddy containers, or this host for a server-only file); add every other proxy: see [the layouts](https.md#public-address-and-client-addresses-per-layout) |
| `PYN_BEHIND_PROXY=true` | For a TLS proxy or tunnel of your own in front of the web container, so it passes `X-Forwarded-Proto` and `-Host` on; set already with the Caddy option |
| `PYN_ALLOWED_ORIGINS` | Required for a web app served from another origin, such as a web-only deployment pointing here (its address, no path) |
| `PYN_DISABLED_ACCOUNT_RETENTION_DAYS` | Disabled accounts are [deleted](../concepts/access/accounts.md#deleting-an-account) after 90 days by default (`0` keeps them forever); the server runs the task itself (hourly), so nothing is scheduled outside it |
| never `PYN_DEV_AUTH` | It accepts any user header with every permission |

The server logs to standard output, as plain text by default; read the logs with `docker compose logs`. The API port
7878 is published on loopback only; browsers reach the web container, with a proxy in front for https ([HTTPS](https.md#https)).

### Checking the configuration

Before `docker compose up`, or after editing `.env`, run `scripts/check-env.sh` ([below](#checking-your-env-before-an-upgrade)), which also runs `docker compose run --rm --no-deps server --check-config` on a release that has it. It starts nothing and lists every wrong or inconsistent `PYN_*` setting, and any `PYN_` variable the server does not read. See [checking a configuration](../configuration.md#checking-a-configuration).

### Checking your .env before an upgrade

`scripts/check-env.sh [DIR]` (or `scripts/install.sh --check [--dir DIR]`, which is the same check and can be run from a copy of the installer) reads `DIR/.env` (default: the current folder) and the Compose file next to it, and prints every problem and warning with what to change, such as `PYN_TRUSTED_PROXY_ADDRESSES entry proxy.lan is not an IP address or CIDR block`. It exits 0 when there are no problems and 1 when there are; warnings alone do not fail unless you pass `--strict`. Run it before an upgrade, after editing `.env`, and before `docker compose up`; the installer runs it on the `.env` it has written before it starts anything (`--no-check` skips that, and problems stop the install while warnings are shown and it goes on).

It checks, without Docker:

- `.env` exists and is not readable by group or others (a warning, with the `chmod 600` command);
- the keys the Compose file needs are set: `POSTGRES_PASSWORD`, `PYN_SECRET_KEY`, `PYN_SERVER_VERSION`, `PYN_WEB_VERSION` for the full stack, without the web version for a server-only file, and `PYN_WEB_VERSION` with `PYN_API_URL` for a web-only file; `PYN_PUBLIC_URL` is needed unless `PYN_SITE` supplies it;
- version tags are written as the image tag, `v` and the version with no title suffix: `v0.2.0`, not `0.2.0` or `v0.2.0-alpha`;
- renamed or removed keys: `PYN_VERSION` (now `PYN_SERVER_VERSION` and `PYN_WEB_VERSION`), `PYN_IMAGE` and `PYN_WEB_IMAGE` (the same tags), and `PYN_TLS`, `PYN_TRUSTED_PROXY_RANGES`, `PYN_TRUSTED_PROXIES`, `PYN_TRUST_FORWARDED_FOR`, `PYN_CF_TOKEN_FILE` and `PYN_EMAIL`, which are not settings, each with what to do instead;
- a Compose file older than the installer's expectations (it still reads `PYN_VERSION`, or has Caddy without the persistent `caddy-data` volume);
- with a server newer than 0.4.0, a Compose file whose bundled database has no [TLS](#database-tls) (a problem, or a warning when `PYN_DATABASE_ALLOW_PLAINTEXT` is set);
- with the `caddy` profile on: `./Caddyfile`, `PYN_SITE` as a bare host, a Compose file with the `caddy` service, an https `PYN_PUBLIC_URL` (an https address without Caddy is only a warning, since a TLS proxy elsewhere is valid), a `PYN_TRUSTED_PROXY_ADDRESSES` of your own that still lists the web and caddy containers (a warning), and ports 80 and 443 free (a warning, skipped while this install's own `caddy` container is running);
- for a web-only file: a `PYN_API_URL` that is `http://` to another machine (a warning), and the [server connection settings](#web-app-only-and-the-server-connection): a `PYN_API_CA_FILE` that is not a file (a problem) or not readable by others, `PYN_API_ALLOW_UNVERIFIED` on, and a web release or Compose file that ignores them (warnings);
- `PYN_TRUSTED_PROXY_ADDRESSES` entries are addresses or CIDR blocks, and a Compose file that sets no trusted proxies is a warning;
- `PYN_*` keys the server does not read, with a suggestion for a misspelling. The known names are a list inside the script, kept equal to the server's by a test, so the server's own check stays authoritative.

Then, when Docker and the Compose file are available and `PYN_SERVER_VERSION` is a release that has `--check-config` (0.2.0 or later), it runs `docker compose run --rm --no-deps -T server --check-config` with a 60 second limit and shows its output ([checking a configuration](../configuration.md#checking-a-configuration)); exit 1 from it counts as problems. An older release treats an unknown argument as a start-up request, so the script never calls it there: it says the server-side check needs a newer release and skips it. The server-side check also runs only after the file checks pass, and it pulls the image first if it is missing, so run it after setting the new tag you are upgrading to.

### Email

pyn sends email for address verification on an open-registration server, a short welcome message, and a [server invitation](../concepts/access/joining.md#server-invitations-and-adding-an-account) an administrator addresses to someone. It is optional, and nothing is sent unless you configure it:

- **none** (default): no mailer. Open sign-up then needs no email address and does no verification, so a second person can create an account at once. Pair open registration with `PYN_REQUIRE_APPROVAL=true` if you want a gate.
- **log** (`PYN_MAILER=log`): for trying things out. Each message, with its verification link, is written to the server log (`docker compose logs server | grep -A8 PYN-MAILER-LOG`); nothing is delivered. The links are secrets, so the server warns at start and refuses it on a non-loopback `PYN_ADDR`. The container listens on `0.0.0.0`, so under Compose it also needs `PYN_MAILER_LOG_ALLOW_NON_LOOPBACK=true`, which is safe only while the port stays published on loopback and nobody else reads the log.
- **smtp** (`PYN_MAILER=smtp`): real delivery through any SMTP server you can use, such as your provider's. Set `PYN_SMTP_HOST`, `PYN_SMTP_FROM`, usually `PYN_SMTP_USER` and `PYN_SMTP_PASSWORD`, and optionally `PYN_SMTP_PORT` (587) and `PYN_SMTP_TLS` (`starttls`, `tls` or `none`). Verification turns on by itself; the settings are in [configuration](../configuration.md) and `deploy/.env.example`.

The welcome message goes out whenever a mailer is configured and an address is known, whether or not verification is on: when the setup wizard creates the first administrator with an address (followed by the confirmation link when verification is on), at sign-up without verification, for an invited sign-up that gives an address, and after an address is confirmed. It is plain text with no tracking: what PYN is, where the security settings and two-factor are (`/_/settings/security`) and that an administrator can help. An administrator can resend a confirmation link (`POST /v1/admin/users/{user}/resend-confirmation`, limited to three messages per address and hour) and sees which mailer is on, never its host or credentials, in `GET /v1/admin/settings` (`email.mailer` `none`, `log` or `smtp`, `email.verification`, and since the server started `email.last_sent_at` and `email.last_failure` with its time and reason), so the web app can say when no email will be sent.

A message that cannot be sent never blocks the sign-up that asked for it; the failure is logged (`email delivery failed`, the recipient's domain and the reason, never the password or the address) and shown as `email.last_failure` in the admin settings, so a wrong app password or a blocked port is visible there and in the log, and the person asks an administrator.

The server also checks the mailer at start, in the background so a slow mail server never delays it: with `PYN_MAILER=smtp` it connects and signs in without sending, logs `mailer check passed` or a warning that says in plain words what is wrong (refused credentials, unreachable host, TLS mismatch, or a host that does not fit the account's provider, such as `smtp.mail.com` for a Gmail address), and keeps the result as `email.last_check` (`at`, and `error` when it failed) in `GET /v1/admin/settings`. `pyn-server --check-config` runs the same check ([configuration](../configuration.md#checking-a-configuration)). An administrator can send a test message to their own primary verified address with `POST /v1/admin/email/test` (service credentials need `manage_accounts`): the answer is `{ delivered, error }`, the outcome also lands in `email.last_sent_at` or `email.last_failure`, and `400 invalid_request` says that the mailer sends nothing (none or log) or that the account has no verified address.

### The web app

The web app is its own image, `ghcr.io/avalon-initiative/pyn-web:<tag>`, versioned and released on its own, separately from `pyn-core` (its tags are its own). It serves the
app and proxies `/v1`, `/openapi.json`, `/healthz` and `/readyz` to the server, so people use one address. It is optional in the Compose file (profile `web`); without `PYN_WEB_IMAGE` the profile cannot pull an image, and a server-only deployment never reads it:

```
# in .env
PYN_WEB_IMAGE=ghcr.io/avalon-initiative/pyn-web:v1.0.0
PYN_PUBLIC_URL=https://pyn.example.com       # the address people use, in front of the web container
PYN_TRUSTED_PROXY_ADDRESSES=172.18.0.5       # an example: the web container's address, as this server sees it
```

Then start it:

```bash
docker compose --profile web up -d --wait
```

The web container listens for plain HTTP on `127.0.0.1:8080` by default (`PYN_WEB_PUBLISH` changes it); put the TLS proxy in front of it ([HTTPS](https.md#https)), not in front of
the server. `PYN_API_URL` (set to `http://server-api:7878`, the server's name on the proxy network, in the released Compose file) is where it forwards to; it must have no path.
The two images are set separately (`PYN_IMAGE` and `PYN_WEB_IMAGE` here; `PYN_SERVER_VERSION` and `PYN_WEB_VERSION` in the
released files under `deploy/`), their tags need not match, and either can be upgraded alone: change its line, then
`docker compose pull` and `docker compose up -d`.

### Compatibility

The server and the web app are released independently, and no release requires a specific version of the other.

- The HTTP API is additive within `/v1`: fields and routes are added, never removed or changed. A newer server never breaks an older web app.
  The one exception is v0.4.8, which leaves a revision's `message` and `created_at` out where the commit holds them
  ([upgrading to v0.4.8](operations.md#upgrading-to-v048)).
- A web app that is newer than its server may use endpoints the server lacks. Each web release states the oldest server it needs
  (`min_server`) in its release notes, and the app shows a notice when the server it talks to is older than that.
- `GET /v1/capabilities` reports the server's release in `version` (readable signed out, in both access modes), which is what the
  web app compares against.
