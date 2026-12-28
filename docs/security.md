---
title: "Security model"
description: "Who can do what, the credential kinds, what the server enforces and what clients only advise, secrets at rest, the audit log and the web trust boundary."
audience: operator
---

# Security model

The security model on one page, for operators and reviewers. Each section names the page with the detail. The organization's
[security policy](https://github.com/avalon-initiative/.github/blob/main/SECURITY.md) says how to report a vulnerability.

## The server is the only authority

Every client, the `pyn` command, the web app, editor integrations and stock git or Git LFS clients, is a client of the
server's HTTP API, and the server decides every request on its own: from the credential it received, the caller's role in
the repository, and the repository's policy. Nothing a client claims about itself (its user name, role, or that it holds a
lock) is taken on trust. What clients do on their own side is a convenience:

| Client behaviour | What it is for | What actually decides |
| --- | --- | --- |
| Exclusive files are read-only on disk until locked | Stops an editor from saving a change that cannot be published | The server refuses to publish an exclusive path without the publisher's live lock |
| `pyn push` checks locks before sending | An early, clear message | The server makes the same check when the commits arrive |
| The web app hides controls the person may not use | A tidy page | Every request is checked again ([web trust boundary](#the-web-app)) |
| `pyn commit` refuses an invalid `.pyn/pyn.toml` | An early message | The server validates the policy file before recording it |

## Who can do what

- **Accounts belong to the server; roles belong to repositories.** Being an `admin` of one repository says nothing about
  another. What someone may do in a repository is the highest role among their own grant, their teams' grants, the owning
  organization's base role and organization ownership ([roles and permissions](concepts/access/roles.md)).
- **The server access mode** is `private` by default: a visitor without a credential reaches only what signing in or signing
  up needs. On a `public` server, public repositories and profiles can be read signed out
  ([server access mode](concepts/access/joining.md#server-access-mode)).
- **Every API route declares its reach**, which credential kinds may call it, in one table in the server
  (`crates/pyn-server/src/routes.rs`). A test calls every route with every credential kind in both access modes, so a new
  route without a declaration, or one a credential reaches against its declaration, fails the build
  ([route reach](concepts/access/route-reach.md#route-reach)).
- **Exclusive paths**: changing or deleting one needs a live lock held by the account that publishes, and a change based on
  the path's current revision; adding a file at a path the branch never had needs no lock
  ([new files](concepts/enforcement.md#new-files-need-no-lock)). The lock holder is the authenticated caller; a refusal is `lock_held`, `lock_required` or
  `stale_base`, and a refused operation leaves nothing behind ([what the server enforces](concepts/shared-and-exclusive.md#what-the-server-enforces)).
- **Repository restrictions**: a server administrator can make a repository read-only or disable it, with a recorded reason
  ([restricting a repository](concepts/access/roles.md#restricting-a-repository)).

## Credentials

| Kind | Who holds it | Reach | Stored on the server as |
| --- | --- | --- | --- |
| Web session | A browser, in the `__Host-pyn_session` cookie (`pyn_session` over plain HTTP) | Everything the person may do; account management | SHA-256 of the cookie value |
| Sign-in token | The `pyn` command after `pyn login` | Everything the person may do; account management | SHA-256 of the secret |
| Fine-grained token | Automation, CI | One resource owner, a chosen set of repositories and per-resource permissions, never widened after creation | SHA-256 of the secret |
| Service credential | An operator's service (`pyns_...`) | Server-level scopes only (accounts, organizations, limits, webhooks, freezing); never a person's repositories | SHA-256 of the secret |
| Administrator access session | A server administrator's browser acting as an account, for one hour, in the `__Host-pyn_access_session` cookie (`pyn_access_session` over plain HTTP) beside their own session; never a bearer secret | That account's reach, minus managing the account itself, access to it, or seeing how it is secured; every action is recorded with `acting_admin` | SHA-256 of the secret |
| Bootstrap file | The deployment (a mounted secret), read at every start | Declares the first administrator, setup choices and service credentials; its secrets become ordinary service credentials and the first administrator's password | SHA-256 for credentials, argon2id for the password; nothing from the file is kept as written |
| Setup token | Whoever installs the server, once | Only first-run setup | SHA-256, discarded when setup completes |

A token secret is shown once, when it is made, and compared in constant time. Sessions and access sessions always expire;
a token expires after 30 days unless it was given another date or none.
A change to how a person signs in (password, second factor, passkey, linked identity) ends their other web
sessions, a session idle for 14 days ends, and people can list and end their own sessions. A password change also ends
their sign-in tokens. Details:
[tokens and credentials](concepts/access/tokens.md), [web sessions](concepts/access/sign-in.md#web-sessions),
[first-run setup](concepts/access/joining.md#first-run-setup).
After a suspected compromise an administrator, or the host, can
[end every session and token at once](deployment/recovery.md#after-a-suspected-compromise).

The `pyn` command keeps its sign-in in `credentials.toml` in its configuration folder (`~/.config/pyn` by default, `%APPDATA%\pyn` on Windows), in a
folder only the user can open (`0700`) and a file only the user can read (`0600`).

Nothing in a repository decides where a credential goes. As git lets no commit hold a `.git` folder, no commit holds
`.pyn/local_only` (the workspace's settings, which name the server) at any depth or a `.pyn` link, and the server refuses
both. A `.pyn/local_only/` can still arrive some other way (a `git clone`, a submodule, a link, a leftover, an archive), so
a folder's `server`, `editor` and `allow_plaintext`, and the store's own git configuration beyond names, emails, what a branch
follows and its format, count only once you approved that value on this machine. A command that would use one stops before it
connects or runs anything, names it, and exits `128`; it never asks, so a script cannot be talked into answering. `PYN_SERVER`,
`--server` and the editor variables replace the folder's value and need no approval, and a server you are signed in to is
approved. Approvals are in `approvals.toml` beside `credentials.toml`, with the same permissions, and a file that cannot be
read approves nothing. See [approving what a folder asks for](concepts/workspace.md#approving-what-a-folder-asks-for).
A history that already holds such a path is never written to disk, a link inside `local_only/` is never followed when pyn
writes its own state, and only adding or changing the path is refused: removing it always works.
See [the `.pyn/` folder](concepts/workspace.md#shared-and-local-files).

`PYN_DEV_AUTH` lets a request name its user in a header, for tests only; the server refuses to start with it on an address
other than loopback unless that is acknowledged with a second setting, and says so in its log and on `/healthz`.

## Signing in

- **Passwords** are stored only as argon2id hashes with a random salt per password. A password sign-in rehashes one
  made with other settings than the current ones, which also ends the device proofs of the account's other devices. A
  stored hash that cannot be read refuses the password and is logged as corrupt.
- **Throttling**: wrong passwords are counted before the check, per user name and client address (five in 15
  minutes, whether or not the name exists) and per client address (30 in 15 minutes). A name guessed at from many
  addresses is slowed, and after 20 failures in 15 minutes password sign-in on it is refused to
  [unfamiliar devices](concepts/access/sign-in.md#known-devices); devices that signed in before are not affected. An unknown name costs the same work as a known one, and the error never
  says which part was wrong ([web sessions](concepts/access/sign-in.md#web-sessions)).
- **Two-factor authentication**: time-based codes, single-use recovery codes, and passkeys or security keys (WebAuthn,
  verified by the in-house `pyn-webauthn` crate). Organizations can require it of their members
  ([two-factor authentication](concepts/access/sign-in.md#two-factor-authentication)).
- **External sign-in** through an OpenID Connect provider, optionally with password sign-in turned off for everyone but
  server administrators ([external sign-in](concepts/external-sign-in.md)).
- **First-run setup** needs the one-time setup token printed in the server's log (or set by the operator). Until setup
  completes the server answers only setup, `/healthz` and `/readyz`; wrong tokens are rate limited per client and for the
  whole server.
- **Open registration** has its own protections: email verification, approval and abuse limits
  ([protecting open registration](concepts/access/joining.md#protecting-open-registration)).

## The web app

The web app is an untrusted client. Its session cookie is `HttpOnly` (page scripts cannot read it), `SameSite=Lax`, and
`Secure` when the request arrived over HTTPS or the public address is `https://`, and then named `__Host-`, so no other
host can plant one. Every response carries `Cross-Origin-Resource-Policy: same-origin` (another site, a sibling subdomain
included, cannot embed it), `X-Content-Type-Options: nosniff` and a `Content-Security-Policy` with `frame-ancestors
'none'`, with or without a reverse proxy in front. A request authenticated by the cookie
must carry the session's CSRF token in the `X-Pyn-CSRF` header on every state-changing method, and its `Origin` must be the
server's public address or an entry of `PYN_ALLOWED_ORIGINS`; sign-in is origin-checked too. Requests with a bearer token
skip both checks, since no browser sends one on its own. The web app sends no claim of identity or permission, only the
cookie, the CSRF token and the arguments of the action; it decides what to show from the server's answers, and a modified
copy gains nothing. See [web sessions](concepts/access/sign-in.md#web-sessions) and the web app's
[trust boundary](https://github.com/avalon-initiative/pyn-web/blob/main/docs/trust-boundary.md).

## Secrets at rest

| Secret | How it is kept |
| --- | --- |
| Passwords | argon2id hash with a random salt |
| Tokens, sessions, service credentials, access sessions, the setup token | SHA-256 of the secret; the secret itself is never stored |
| Two-factor recovery codes | SHA-256 of the normalised code (140 random bits); each works once. Shorter codes from releases before 0.4.1 are no longer accepted: [replace](concepts/access/sign-in.md#two-factor-authentication) them |
| Webhook signing secrets and two-factor (TOTP) seeds | Encrypted with AES-256-GCM under `PYN_SECRET_KEY`, with the key's id stored beside each value so the key can be rotated |
| The bootstrap file's service-credential secrets and initial password | Stored as above (SHA-256, argon2id) once applied; the file itself is read at start, never logged, redacted from debug output and never printed by `--check-config`; it is as strong as where it lives, so mount it from an encrypted secret store with a restrictive mode and remove the password after setup ([bootstrap file](configuration.md#bootstrap-file), [secrets](deployment/compose.md#bootstrap-from-secrets)) |
| SMTP password, OpenID Connect client secret | Read from the environment at start, not stored by the server |

Each stored secret names the algorithm behind it, so a stronger one can be added without rewriting what exists
([signature algorithm agility](https://github.com/avalon-initiative/pyn/issues/1987)). An encrypted value records its
scheme (`aes-256-gcm-v1`), an authenticator-app factor its algorithm (`SHA1`, the one authenticator apps use today), and
the digest of every token, session, service credential, email-verification token and recovery code its hash scheme
(`sha256`; `recovery-sha256-v1` for recovery codes). The digests themselves stay the plain hex they always were, with the
scheme in a column beside them. Values stored before the columns existed read as the scheme they were written under. A
scheme this release does not know is refused with a storage error, never guessed at.

`PYN_SECRET_KEY` lives only in the environment (`.env`, or the native install's env file). Keep it in a secret store apart
from backups: a backup holds the encrypted values, and the key is what makes them readable
([backups](deployment/backups.md#backups), [lost secret key](deployment/recovery.md#lost-secret-key)). Without it the server
warns at startup and refuses authenticator-app enrolment and new webhook secrets, so it stores neither unencrypted.

## Encryption in transit

**Outbound.** Where `pyn` or `pyn-server` opens a TLS connection with its own TLS library (rustls with aws-lc-rs), it
offers the hybrid post-quantum key exchange `X25519MLKEM768` first, then the classical groups `secp384r1`, `x25519` and
`secp256r1`. A peer without the hybrid group still connects, with a classical exchange that is not post-quantum
protected.

These connections require TLS 1.3. TLS 1.2 is used only where the operator or user allows it for one third party
([TLS versions](configuration.md#tls-versions)); the hybrid group exists only in TLS 1.3, so such a connection is always
classical. For PostgreSQL the version is checked when the server starts, not on every connection
([database connection](configuration.md#database-connection)).

| Connection | Without TLS |
| --- | --- |
| `pyn` to the server, including the check of what kind of server a clone address names | `http://` to this machine; another machine only with `PYN_ALLOW_PLAINTEXT` or the `allow_plaintext` setting. The clone check asks for the server's public API document without credentials, opt-out or not |
| `pyn` to a git or Git LFS remote over HTTPS | `http://` to this machine; another machine only with `PYN_ALLOW_PLAINTEXT` or `http.<url>.pynAllowPlaintext` |
| Server to S3-compatible storage | `http://` to this machine; another machine only with `PYN_S3_ALLOW_PLAINTEXT` (`PYN_BACKUP_S3_ALLOW_PLAINTEXT` for a backup copy) |
| Server to the OpenID Connect provider | `http://` to this machine only |
| Server webhook deliveries | Only if the operator allows `http` |
| Server release check (GitHub) | Never |
| Server check of the certificate at `PYN_PUBLIC_URL` | Not checked unless the address is `https://` |
| Server to the SMTP relay, STARTTLS or implicit TLS | TLS mode `none` to this machine; another machine only with `PYN_SMTP_ALLOW_PLAINTEXT` |
| Server to PostgreSQL | A local socket or loopback as `sslmode` says; another machine only with `sslmode=verify-full` (or `verify-ca`), or `PYN_DATABASE_ALLOW_UNVERIFIED` for an unverified certificate and `PYN_DATABASE_ALLOW_PLAINTEXT` for no TLS |

For PostgreSQL, `sslmode` values below `verify-ca` encrypt without verifying the database's certificate, and `require` is
what a database on another machine gets when the URL names no stricter mode; the server refuses to start in that case unless `PYN_DATABASE_ALLOW_UNVERIFIED=true`, which logs a warning at start instead. The Compose files' bundled database serves
TLS 1.3, refuses unencrypted TCP, and the server verifies its certificate and name ([database TLS](deployment/compose.md#database-tls)).

**Not covered by the above:**

- Inbound connections. The server does not terminate TLS: the proxy or balancer in front of it decides the protocol
  version and key exchange for browsers, `pyn` and other clients. The shipped Caddy recipes accept TLS 1.3 only
  ([TLS 1.3 at the front](deployment/https.md#tls-13-at-the-front)).
- Git over SSH, which runs the system's `ssh` program with its own settings.
- Connections made by other software: the web browser, external tools and hooks that a workspace runs, and backup tools.
- Authentication. Certificates, signatures, SSH keys, passkeys and identity tokens use classical algorithms.
- Stored data. This is about key exchange on connections only and does not make PYN "quantum secure".

### Between the parts of an install

The shipped setups encrypt the connections between their own parts by default: the server serves TLS 1.3 beside its
plain port, with a generated certificate and no manual step, and the web app, proxy and ingress verify it. Operators can
opt out. How the server terminates TLS was decided in [#2077](https://github.com/avalon-initiative/pyn/issues/2077).

| Connection | Encrypted by default | Plain where |
| --- | --- | --- |
| Web app container to server | The Compose files and the Helm chart, on port 7879, verified against a generated authority ([Compose](deployment/compose.md#internal-traffic), [Kubernetes](deployment/kubernetes.md#internal-traffic)) | A web release that does not read `PYN_API_CA_FILE`, and after the opt-out |
| Caddy, or the ingress controller, to the web app | With `PYN_INTERNAL_WEB_TLS` (Compose) or `internalTls.webListener` (Helm), for web releases that serve a mounted certificate | Until that is set |
| Your own proxy or tunnel to the web app or the server | Not by the shipped files: the server's TLS port 7879 and `PYN_TLS_*` are there for it ([configuration](configuration.md)) | Every layout that uses the plain ports |
| Traefik to the server `Service`s of a canary release | Not covered: canary routing uses port 7878 | Canary releases |
| Load balancer to the web and server hosts, health checks included | Not by the shipped files | [Load balancing](load-balancing.md), where the balancer forwards HTTP |
| Web-only install to its server | When `PYN_API_URL` is `https://`; the installer and `check-env.sh` warn about `http://` to another machine | `http://` |

The bundled database uses TLS, and the object storage and SMTP rules above apply to those connections.

With an `https://` `PYN_API_URL`, web app releases after v0.4.2 require TLS 1.3 and verify the server's certificate and
name, with opt-outs for TLS 1.2 and for verification. v0.4.2 and earlier do not verify it
([web app only](deployment/compose.md#web-app-only-and-the-server-connection)).

## Audit and tamper evidence

Repository changes (members, roles, tokens, invitations, locks, policy, the repository itself), organization changes and
server-wide account and service-credential actions are written to audit logs, with the actor and, for an administrator
acting as an account, `acting_admin` ([audit logs](concepts/access/audit.md)). Token secrets and sign-in sessions are never
recorded.

Every file revision and every audit event is hashed with a frozen SHA-256 encoding and chained to the one before it, so
changing anything in the past changes every later hash. `pyn verify` asks the server to check the chains of a repository
and reports every break; the API also verifies organization, server and own-account logs
([tamper-evident history](concepts/integrity.md)).

## Related

- [Access](concepts/access.md): every page on roles, accounts, sign-in, tokens, route reach and audit.
- [HTTPS and certificates](deployment/https.md): put TLS in front of the server before using it beyond a trusted network.
- [Configuration](configuration.md): every setting, including the sign-in and rate-limit settings.
