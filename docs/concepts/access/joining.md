---
title: "Server access and joining"
description: "The server access mode, first-run setup, registration, server invitations, announcements and protecting open sign-up."
audience: user
---

# Server access and joining

Part of [Access](../access.md). How a server is set up and how people get an account on it: access mode, registration, invitations and abuse protection.

## Server access mode

A server is `private` or `public`; the setting is stored with the server, separate from the registration mode below.
A new server is `private` unless first-run setup (or `PYN_ACCESS` before it) says `public`, and so is every server that
existed before the setting did.

| Mode | What a signed-out caller can read |
| --- | --- |
| `private` (default) | nothing, except what a visitor needs to sign in or sign up (listed below) |
| `public` | what a signed-out caller reads on any server: public repositories (tree, files, history, fetch, Git LFS object download), public profiles and avatars, the people directory (full-scope credentials only when signed in; rate limited, see [protecting open registration](#protecting-open-registration)), organization avatars and the repository explore list |

On a `private` server every route declared `public`, `optional_sign_in`, `optional_full_scope`, `public_repo_read` or `public_lfs_read`
(see [route reach](route-reach.md#route-reach)) refuses a request that carries no credential: `401 unauthenticated`, except on a
repository route, which answers `404 repo_not_found` exactly as it does for a private repository, so it neither
confirms nor denies that a repository exists (a `public_lfs_read` route answers `401` in the LFS error format with `WWW-Authenticate`, so git-lfs asks for credentials). That covers anonymous clone and fetch of a public repository, profiles,
avatars, the people directory, the explore list and organization avatars. A request that carries a credential is judged as on a `public` server: a signed-in account sees what it
sees there (a public repository stays readable by any signed-in account), a bad credential is still `401`, and a
service credential is still refused where it was. Stored data and repository visibility flags are never touched by the mode, and
existing tokens keep working. LFS uploads, verify, locks and tus, and the organization lookups, need a credential on both modes; LFS download is the one LFS operation a `public` server gives a signed-out caller, from a public repository.

These stay open in both modes, because a signed-out visitor needs them to reach a server at all: `GET /healthz`, `GET /readyz`,
`GET /openapi.json`, `GET /v1/capabilities`, `GET`/`POST /v1/setup`, `GET /v1/registration`,
`POST /v1/register`, `POST /v1/register/verify`, `POST /v1/register/resend`, `POST /v1/password-reset`, `POST /v1/password-reset/confirm`, `POST /v1/login`, `POST`/`DELETE /v1/session`,
`POST /v1/session/passkey/begin` and `finish`, `DELETE /v1/session/access`,
`GET /v1/sign-in-options`, `GET /v1/oidc/authorize`, `GET /v1/oidc/callback`, and the tus `OPTIONS` preflight. Accepting an
organization or repository invitation needs a signed-in account on both modes. They carry reach `open`.

Anyone can read the mode without a credential: `GET /v1/setup` returns `access_mode`, so a client can choose its
signed-out pages. A server administrator changes it with `PUT /v1/admin/access` and `{"access_mode": "private"|"public"}`
(a full-scope administrator credential; a scoped token, a service credential or an ordinary account gets
`403 server_admin_required`) and, for an account with a second factor, a
[fresh check](sign-in.md#two-factor-authentication) (`403 fresh_check_required`). The change applies to the next request
on that server copy, and to other copies within a minute (the settings are re-read every minute). It is recorded in the
[server audit log](#protecting-open-registration) as `server_access_mode_changed` with the actor and both modes, and in
the server log at `info`. Setting the stored mode again changes nothing and records nothing.

First-run setup takes an optional `access_mode`. When it is omitted, `PYN_ACCESS` (`private` or `public`) is used, else
`private`. After setup the stored value wins: `PYN_ACCESS` is only the default for a server that has no stored value,
so changing it on a set-up server does nothing. The web panel that warns about each direction (what becomes readable
signed out, and what stops working at once) is a client concern; the API only does what it is told.

## Joining a server

The registration mode says who can create an account. It is chosen at [first-run setup](#first-run-setup) and a server
administrator can [change it](#changing-the-registration-mode) afterwards:

| Mode | Who can create an account |
| --- | --- |
| `invite` (default) | anyone with an invitation: from a member who has `manage_users` in a repository, or a [server invitation](#server-invitations-and-adding-an-account) from an administrator |
| `open` | anyone; the account has no role in any repository (it can read public ones) until someone adds it. Meant for a public server; see [protecting open registration](#protecting-open-registration) before exposing it to the internet |
| `closed` | nobody on their own; someone with `manage_users` adds people with `pyn user add`, or an administrator [adds an account](#server-invitations-and-adding-an-account) |

### Changing the registration mode

Registration and the [server access mode](#server-access-mode) are separate settings: every combination is valid, for
example a `public` server that is `invite` only. A server administrator changes registration with
`PUT /v1/admin/registration` and `{"registration": "open"|"invite"|"closed"}`, or `pyn admin registration <mode>`
(`pyn admin registration` alone shows the mode and the protections). It needs a full-scope administrator credential (a scoped token,
a service credential or an ordinary account gets `403 server_admin_required`) and, for an account with a second factor, a
[fresh check](sign-in.md#two-factor-authentication) (`403 fresh_check_required`). `GET /v1/admin/registration` and
the answer to the change both report the configured [protections](#protecting-open-registration) in every mode, so they
can be checked before registration is opened (the public `GET /v1/registration` reports them only while it is open).
Opening registration also logs the warnings the server logs at start.

The stored mode replaces `PYN_REGISTRATION`, which is only the default of a server that has none stored: one not yet set
up, or one created before setup existed. Upgrading changes neither the stored value nor the default. The change applies to
the next request on that server copy and to other copies within a minute. It is recorded in the
[server audit log](#protecting-open-registration) as `server_registration_mode_changed` with the actor and both modes, and
in the server log at `info`; setting the stored mode again records nothing.

Changing the mode leaves accounts and codes as they are. Invitation codes work only in `invite` mode: they are kept
while it is `open` or `closed` and work again if it returns, until they expire or are revoked. A sign-up accepted while the
server was `open` can still follow its verification link, and one waiting for approval can still be approved.

Someone with `manage_users` in a repository can add people to it by hand with `POST /v1/repos/{owner}/{name}/users`, but
that creates an account, so it follows the registration policy: on a `closed` or `invite` server, or an `open` one that
requires approval or email verification, only a server administrator may (everyone else gets `403 forbidden`). On a plain
`open` server it is allowed and rate limited like sign-up. Creating an account is server-wide, not an action on the
repository, so the route needs a [full-scope credential](tokens.md#full-scope-credentials) as well as `manage_users`: a token limited
to repositories or to fewer permissions is refused with `403 forbidden`, even one that holds `manage_users` there and even
one of an administrator, and a service credential with `403 service_credential_not_allowed`. The administrator path
likewise needs a full-scope credential of an administrator. Adding an existing person to a repository is not account
creation and needs only `manage_users`. Giving a role (`PUT /v1/repos/{owner}/{name}/members/{user}`, `pyn member set`) never creates an
account, for any credential: the name must already be an account, or the answer is `404 user_not_found` and nothing is written.
To bring in someone new, register them (`POST .../users`, `pyn user add`) or send an invitation. An invitation is a one-time code
(`pyn invite create --role writer`) for one repository that carries the role the new person will get there and an expiry of 1 to 8760 hours; it
is shown once, can be revoked only in the repository it belongs to, and cannot grant a role above the level of the person
creating it. The new person runs `pyn register <name> --invite <code>` and gets that role in that repository.

An invitation lets someone create an account on an `invite` server without any approval (a `closed` server refuses every
registration, with a code or without), so creating one is not an action
on the repository: it needs a [full-scope credential](tokens.md#full-scope-credentials) as well as `manage_users`. A token limited to
repositories or to fewer permissions is refused with `403 forbidden`, even one that holds `manage_users` there and even one
of a server administrator, and a service credential with `403 service_credential_not_allowed`. Listing and revoking a
repository's invitations stay `manage_users` actions in that repository.

On a public server, `PYN_MAX_INVITES_PER_ACCOUNT` bounds how many accounts one person can bring in: the codes an account
created that were used or are still open count, across all its repositories, and past the cap creating one is `409
invite_limit_reached`. Revoking an unused code, or letting it expire, frees its place. The default is no cap.

### Server invitations and adding an account

A repository invitation needs a repository and a role in it, so it cannot bring a person onto the server on its own terms. A
server administrator therefore has a second kind, a **server invitation**: a one-time code (`pynv_`, then 12 hex digits of id
and 64 of secret) for the server itself, with an optional role in one repository or one organization. It is a separate
record from a repository invitation, not a wrapper over one, and `pyn register <name> --invite <code>` and the sign-up form take either kind. It
works only in `invite` mode, like any code. Creating, listing and revoking are administrator actions on a full-scope
credential; a service credential or a narrower token is refused with `403 server_admin_required`.

| Route | Does |
| --- | --- |
| `POST /v1/admin/invitations` | `{email?, expires_in_days?, grant?}` gives `201 {code, emailed, invitation}`. `expires_in_days` is 1 to 90 and defaults to 7. `grant` is `{repository: "owner/name", role}` or `{organization, role}` (a repository role `reader`, `writer`, `maintainer` or `admin`, an organization role `member` or `owner`; the OpenAPI schema declares them as the enums `Role` and `OrgRole`, as it does for every other role field, so a client takes the names from the contract); an organization's repository is granted through the organization. The code is shown once and never stored. `400 invalid_request` for a bad address, expiry, role or grant, `404 repo_not_found` or `org_not_found` for the target, `409 member_limit_reached` for an organization without a free seat |
| `GET /v1/admin/invitations` | every invitation, newest first, as `{id, email, grant, created_by, created_at, expires_at, status, used_at, used_by, revoked_at}` with `status` `pending`, `used`, `revoked` or `expired`; never the code |
| `DELETE /v1/admin/invitations/{id}` | `204`, and the code stops working; revoking twice is harmless. `404 server_invitation_not_found`, and `400 invalid_request` for one already used |

An address is optional. When one is given and a [mailer](../../deployment/compose.md#email) is configured, the server emails the code
with the `pyn register` command (plain text, no tracking, limited like other mail to three messages per address and hour: `429 too_many_attempts`), and `emailed` says
whether a mailer took it. Without an address or a mailer nothing is sent and the administrator passes the code on. The address is kept only
to tell invitations apart in the list, and [purging](accounts.md#deleting-an-account) an account clears it from every invitation sent to one
of its addresses or used by it (the code of an unused one still works until it expires or is revoked). With the `log` mailer
the message goes to the server log, not to a person.

Registering with a code consumes it, so a second use, a revoked code and an expired one are each `400 invalid_invite`
(`it has already been used`, `it has been revoked`, `it has expired`), the same code as for a repository invitation. The new
account is active at once (an invitation does not require address verification), and the grant is applied: a repository
role is set and logged in the repository's log as `member_added`, an organization membership is added (counting against the organization's member
limit) and logged in the organization's log as `org_member_added`. Creating, revoking and using an invitation are server-log entries
`server_invitation_created`, `server_invitation_revoked` and `server_invitation_used` (never the code).

Creating an invitation into an organization is refused when the organization's members plus its pending invitations already fill its
[member limit](../limits.md#organization-members) (`409 member_limit_reached`); nothing is stored or sent. A code for an organization that is at its member limit when the person registers, for example because the limit was lowered or members were added directly, is refused the same way and stays unused. A repository
or organization deleted after the code was made does not stop the person: the account is created without that role, and the
`server_invitation_used` entry says which role was skipped. The same holds for a repository invitation, or a `POST
.../users`, whose repository is deleted at that very moment; the latter is logged as `account_added_by_admin`.
A code belongs to the organization or repository it was made for, not to its name: a new organization that takes the name of a
deleted one gets nobody from the earlier one's codes, which hold no seat there.

An administrator can also add an account directly, with `POST /v1/admin/users` and `{username, password}` (`201`, the account as `GET /v1/admin/users` lists it;
`400 invalid_request` for a bad name or a password under 10 characters, `409 user_exists`). The account is active and has no
role anywhere. The password is **one-time**: the account is marked as needing a new one, `POST /v1/session` and `GET /v1/session` answer
`password_change_required: true` for it, and the mark clears when the person changes the password (`PUT /v1/me/password`) or the host recovers the administrator account with `pyn-server recover-admin`. The mark is enforced: while it is set, every session, sign-in token and API token of the account is refused on every route
with `403 password_change_required`, except sign-in and session reads (`POST`, `GET` and `DELETE /v1/session`, `POST /v1/login`),
`GET /v1/me` (which shows `password_change_required`) and `PUT /v1/me/password`; creating a token is refused too. Service
credentials carry no mark and are unaffected. Git LFS requests with a token as the Basic password are refused the same way. Administrator [access sessions](tokens.md#administrator-access-sessions) are exempt, because they are not the account's credential. `pyn login` sees the mark, asks for a new password and signs in again with it;
any other command that meets the error points at `pyn password`. The server log has an `account_added_by_admin` entry.

## Instance announcements

A server administrator publishes announcements (planned maintenance, a new release, a welcome) that every signed-in
user reads, for example in the web app's dashboard. They are server-wide and unrelated to an account's own
[notices](sign-in.md#requiring-two-factor-authentication) (`/v1/me/notices`). An announcement has a title, an optional Markdown
body long enough for a post, an optional link, an optional expiry and the time and administrator that published it.
A list shows the title and an excerpt; the body is read on the announcement's own page, rendered like an issue or a
README.

An announcement expires 7 days after it is published unless the administrator sets another lifetime (1 hour to 365
days, in hours) or none, in which case it stays until removed. An expired announcement drops out of the list and its
own page at once for everyone but administrators: the server compares the expiry with its clock on every read, with no
cleanup job. Administrators still see it, marked `expired`, and can remove it or extend it, which brings it back.

| Route | Reach | Does |
| --- | --- | --- |
| `GET /v1/announcements?before=&limit=` | `any_credential` | `{announcements: [{id, title, excerpt, body, link, created_by, created_at, expires_at, expired}], next_before}`, the ones that have not expired, newest first (ids increase, so newest is highest). In a list `body` is null and `excerpt` is the start of the body as one line of plain text, with the Markdown syntax removed (links and images keep their text, code keeps its content), at most 200 characters and an ellipsis (empty when the body holds no text, null without a body). `limit` is 20 by default and at most 100; pass `next_before` as `before` for the next, older page; it is null on the last page |
| `GET /v1/announcements/{id}` | `any_credential` | the announcement with its whole `body`. `404 announcement_not_found`, also for an expired one unless the caller is a server administrator |
| `GET /v1/admin/announcements?before=&limit=` | `admin_only` | every announcement, expired ones included with `expired: true`, in the same page shape |
| `POST /v1/admin/announcements` | `admin_only` | `{title, body?, link?, expires_in_hours?}` gives `201` with the announcement. The title is trimmed, 1 to 200 characters, without control characters; the body is trimmed Markdown of at most 65536 bytes without control characters other than newline and tab, and a blank one means none; the link is an `http` or `https` address of at most 200 bytes with no user name or password, and a blank one means none; `expires_in_hours` is 1 to 8760, 168 (7 days) when left out and no expiry when `null`. `400 invalid_request` otherwise |
| `PATCH /v1/admin/announcements/{id}` | `admin_only` | `{title?, body?, link?, expires_in_hours?}` with the bounds of `POST`; a field left out stays. `null` or blank removes the body or link; `expires_in_hours` counts from now, which extends, shortens or revives the announcement, and `null` removes the expiry. `200` with the announcement; `404 announcement_not_found` |
| `DELETE /v1/admin/announcements/{id}` | `admin_only` | `204`; it is gone for everyone. `404 announcement_not_found` |

A service credential, a narrower token and an access session cannot publish, edit or remove (`403 server_admin_required`,
or the session's refusal). Publishing, editing and removing are server-log entries `announcement_created`,
`announcement_updated` and `announcement_deleted`, with the id and title. The title is plain text: a client shows it as
text, never as markup, and the body goes through the same Markdown pipeline as issues and READMEs. Renaming the
administrator's account renames `created_by`; deleting the account keeps its announcements.

## Protecting open registration

An open server attracts bots and password guessing, so it layers these protections. Each is server-side; clients only
display what the server says. The mode default is `invite`.

**Email verification** (`PYN_EMAIL_VERIFICATION`; on when a [mailer](../../deployment/compose.md#email) is configured, off without one unless set explicitly, and `true` without a mailer is refused at start). With it on, an open sign-up must carry an `email`. The
account is created `pending_verification` and cannot sign in. The server mails a link,
`{PYN_PUBLIC_URL}/verify-email?token=...`, that works once for 24 hours; the web page behind it calls
`POST /v1/register/verify {token}`. A pending account that never verifies, and has no live link, gives its name back after
24 hours. Addresses are lowercased; an address can be verified by only one account. Invite-only and closed servers do not
verify: the invitation or the administrator vouches for the person. An open server with no mailer does not verify either: sign-up
needs no address and the account is active at once (or waits for approval), which is how a fresh open server can create a
second account before email is set up; `GET /v1/registration` reports `email_verification: false` then, and the server warns at start
that sign-ups are not checked. If a message cannot be delivered the action that asked for it still succeeds and the failure is
logged (one attempt, no retry); the person asks an administrator, who can see the log.

**Approval** (`PYN_REQUIRE_APPROVAL=true`, off by default). After the address is verified (or at sign-up when verification
is off) the account waits as `pending_approval` until a server administrator approves it.

**Rate limits** (fixed windows, per client address and per target; limits are counted before any password work):

| What | Limit | Setting |
| --- | --- | --- |
| failed sign-ins per user name and client address | 5 per 15 minutes | `PYN_RATE_SIGN_IN_ACCOUNT` |
| sign-in attempts per user name from [unfamiliar devices](sign-in.md#known-devices), all addresses together | past 5 in 15 minutes each attempt is delayed 1, 2, 4, then 8 seconds | `PYN_RATE_SIGN_IN_ACCOUNT` |
| failed sign-ins per user name from unfamiliar devices, all addresses together | 20 per 15 minutes; `0` means no cap | `PYN_RATE_SIGN_IN_UNFAMILIAR` |
| failed sign-ins per client address | 30 per 15 minutes | `PYN_RATE_SIGN_IN_CLIENT` |
| wrong current passwords in `PUT /v1/me/password`, per account | 5 per 15 minutes | `PYN_RATE_SIGN_IN_ACCOUNT` |
| second-factor code attempts, per account | the fifth attempt on starts a delay of 30 seconds that doubles up to an hour | fixed, see [two-factor authentication](sign-in.md#two-factor-authentication) |
| sign-up and resend attempts per client address | 10 per hour | `PYN_RATE_REGISTER_CLIENT` |
| verification emails per recipient address | 3 per hour | `PYN_RATE_MAIL_PER_EMAIL` |
| signed-out people directory requests (`GET /v1/users`) per client address | 60 per minute | `PYN_RATE_PEOPLE_CLIENT` |

A refused request is 429 `too_many_attempts` with a `Retry-After` header in seconds. The per-recipient limit never
changes the response: past it a sign-up still answers as usual and simply sends nothing. The client address is the
connection's peer address; behind a reverse proxy listed in `PYN_TRUSTED_PROXY_ADDRESSES` it is taken from `X-Forwarded-For`
([how](../../deployment/https.md#public-address-and-client-addresses-per-layout)). From any other peer the header is ignored. IPv6 addresses are
limited per /64. Counters are in memory, or in PostgreSQL when `PYN_DATABASE_URL` is set, so restarts and several servers
do not reset them. Ended windows and expired passkey challenges are swept once a minute by a background pass (the stores index their expiry time), so no request scans those tables.

**No user enumeration.** Sign-in answers the same for a wrong password and an unknown user, with the same hashing work.
Signing up with an email address that already belongs to a verified account gets the same `201` as a fresh one (and the
hashing work is the same); the address's owner gets a notice instead of a link, and no account is created.
`POST /v1/register/resend` always answers `202`. A taken user name is `409 user_exists`, as on GitHub, since names are public.

**Server administrators** approve, disable and enable accounts. The account created by [first-run setup](#first-run-setup) is the first; a token
acts as one only if it is a [full-scope credential](tokens.md#full-scope-credentials) of an administrator account. An administrator grants the flag to another active account and revokes it from
any account, their own included; the last active administrator cannot be revoked (`409 last_server_admin`), so the server is
never left without one; disabling the last active administrator is refused the same way. A service credential cannot grant or revoke (`403 server_admin_required`). Grants and revokes are
recorded with who and whom in the audit log. A disabled account cannot sign in, its sessions end at once, and its tokens
and SSH keys stop working (403 `account_disabled`) until it is enabled. The server invitations it created that nobody used are revoked and the organization invitations it sent are removed, and enabling it does not bring them back; its email address stays reserved until the account is [deleted](accounts.md#deleting-an-account), which happens on its own after
`PYN_DISABLED_ACCOUNT_RETENTION_DAYS` (default 90). Administrators
cannot disable themselves. Approvals, disables and enables are recorded with the actor and reason in a server-wide audit
log, read at `GET /v1/admin/audit`. The server warns once at start when only one active administrator exists, `GET /v1/admin/settings` reports it, and `pyn setup` and the installer suggest adding a second one. An administrator's own sign-in has no emailed or self-service recovery beyond the account's [recovery codes](sign-in.md#two-factor-authentication) (decision #968: host control is the only recovery path). If none is
reachable, `pyn-server recover-admin <username>` run on the host creates or repairs one; it needs host control and has no
API route ([recovery](../../deployment/recovery.md#lost-administrator)).

**Password hashing** runs on a blocking thread pool, at most `PYN_PASSWORD_HASHES` at a time (default: the number of CPUs;
each argon2id hash uses about 19 MiB), so heavy sign-in or sign-up traffic cannot stall other requests. A request that finds every slot taken for 2 seconds is refused with `503 server_busy` and `Retry-After`, never queued behind the others, and a refused attempt is not a wrong password.

**Email delivery.** `PYN_MAILER` chooses the sender: `none` (the default) sends nothing, `smtp` sends through the server in
`PYN_SMTP_*` (STARTTLS by default; see [configuration](../../configuration.md)), and `log` writes each whole message, links included, to the
server log under `PYN-MAILER-LOG`. `log` is for testing: the links are secrets, so the server warns at every start and
refuses it on a non-loopback `PYN_ADDR` unless `PYN_MAILER_LOG_ALLOW_NON_LOOPBACK=true`. Only the logging sender writes recipients and links to the log; the SMTP sender
never logs a message body or the password. The server logs a warning at startup when registration is open and verification
is off, or on but nothing is delivered (the `log` sender).

### Contract for clients

| Route | Notes |
| --- | --- |
| `GET /v1/registration` | `{registration, email_verification, approval}`; the last two are true only for `open` servers that use them |
| `GET /v1/admin/registration` | the same shape with the configured protections in every mode. Administrators only, never a service credential |
| `POST /v1/register` | `{username, password, email?, invite?}` gives `201 {user, status}`; `status` is `active`, `pending_verification` or `pending_approval` |
| `POST /v1/register/verify` | `{token}` gives `200 {user, status}`; `400 invalid_verification` for an unknown, used or expired link |
| `POST /v1/register/resend` | `{email}` gives `202`, always |
| `POST /v1/admin/users/{user}/resend-confirmation` | an administrator resends the confirmation link to an account still waiting on its address: `202`. `409 email_already_confirmed` for an account past that step, `409 email_verification_off` on a server that does not verify addresses, `404 user_not_found`, `429 too_many_attempts` (the three-per-address-and-hour mail limit). Admin only; a `account_confirmation_resent` entry goes to the server log |
| `POST /v1/admin/users` | `{username, password}`: [add an account](#server-invitations-and-adding-an-account) with a one-time password |
| `GET`/`POST /v1/admin/invitations`, `DELETE /v1/admin/invitations/{id}` | [server invitations](#server-invitations-and-adding-an-account) |
| `GET /v1/announcements`, `GET /v1/announcements/{id}`, `GET`/`POST /v1/admin/announcements`, `PATCH`/`DELETE /v1/admin/announcements/{id}` | [instance announcements](#instance-announcements): any signed-in user reads the ones that have not expired, administrators publish, edit and remove and see expired ones |
| `POST /v1/login`, `POST /v1/session` | `{username, password, code?}`; `403` `email_not_verified`, `approval_pending` or `account_disabled` after a right password; `401` `second_factor_required` (with `methods`) or `second_factor_invalid` for an account with a [second factor](sign-in.md#two-factor-authentication); an account scheduled for deletion by its owner signs in, with a credential that reaches only the deletion routes |
| `GET /v1/me/emails`, `POST /v1/me/emails {address}`, `POST /v1/me/emails/{address}/resend`, `PUT /v1/me/emails/{address}/primary`, `DELETE /v1/me/emails/{address}` | [your addresses](accounts.md#your-email-addresses); `POST` gives `201` with the pending address |
| `GET /v1/me/commit-email`, `PUT /v1/me/commit-email {keep_private, address?}` | `{keep_private, private_address, chosen?, address}`; see [your commit email](accounts.md#your-commit-email) |
| `PUT /v1/me/username` | `{username, password}` gives `200 {old_name, new_name, repositories}`; see [changing your username](accounts.md#changing-your-username) |
| `GET /v1/me` | `{id, user, admin, commit_email?}`; `commit_email` is the address the account's commits carry ([your commit email](accounts.md#your-commit-email)) |
| `GET /v1/admin/users?status=&limit=` | accounts oldest first: `{id, user, email, email_verified, status, disabled_at, disabled_reason, purge_at, admin, created_at}`; `purge_at` is the scheduled deletion time, as in `GET /v1/account/deletion`, or null |
| `GET /v1/admin/repositories?q=&after=&limit=` | every repository on the server, private ones included, for a picker: `{repos: [{id, owner, name, visibility, created_at}], next_after}` ordered by owner then name. `q` matches `owner/name` case-insensitively (at most 64 characters), `after` is the `owner/name` of the last entry seen, `limit` is 50 by default and at most 200; `next_after` is null on the last page. Server administrators only, never a service credential (`403 server_admin_required`); `400 invalid_request` for a malformed `after` or a long `q` |
| `GET /v1/admin/organizations?q=&after=&limit=` | every organization: `{organizations: [{id, name, created_at, member_count}], next_after}` ordered by name, paged and filtered the same way (`after` is a name). Same reach and errors |
| `GET /v1/admin/settings` | `{account_deletion: {window_days, disabled_retention_days}, administrators: {active, single}, storage: {kind, bucket, status}, certificate: {state, host, trusted, not_before, not_after, days_left, names, issuer, last_checked, last_error}, email: {mailer, verification}}`: the effective deletion window and disabled-account retention, read-only (set by the environment variables below), the count of active administrators (`single` is true when exactly one exists, so a client can warn), and the content store (`kind` `memory`, `filesystem` or `s3`; `bucket` for `s3`; `status` `ok` or `degraded`, see [storage](../storage.md#s3-compatible-store)), the TLS certificate served at the public address (`state` `ok`, `expiring`, `expired`, `unreachable` or `unchecked`; see [HTTPS](../../deployment/https.md#the-server-watches-the-certificate)), and whether email is sent (`mailer` `none`, `log` or `smtp`, never a host or a credential; `verification` whether sign-up confirms addresses), so a client can say plainly that no mail will go out. Server administrators only, never a service credential |
| `POST /v1/admin/users/{user}/approve` | `{}`; the updated account |
| `POST /v1/admin/users/{user}/disable` | `{reason?}`; the updated account. `409 last_server_admin` if the account is the only active administrator |
| `POST /v1/admin/users/{user}/enable` | the updated account; also cancels a scheduled deletion |
| `POST /v1/admin/users/{user}/delete` | `{reason, immediately?}` for a disabled account: `{user, deleted, purge_at}`; see [deleting an account](accounts.md#deleting-an-account). `409` `account_not_disabled`, `account_owns_resources`, `account_frozen`, `last_server_admin` |
| `GET /v1/account/deletion`, `POST /v1/account/deletion`, `POST /v1/account/deletion/restore` | the signed-in account's own deletion: status, schedule (`{password}`) and restore; they also answer for a pending account |
| `PUT /v1/admin/users/{user}/admin` | grants the flag; the updated account. `400 invalid_request` if the account is not active; granting again changes nothing |
| `PUT /v1/admin/access` | `{access_mode}`: the [server access mode](#server-access-mode) now in force; administrators only, never a service credential; `403 fresh_check_required` |
| `PUT /v1/admin/registration` | `{registration}`: [change who can create an account](#changing-the-registration-mode); the answer is that of `GET /v1/admin/registration`. Administrators only, never a service credential; `403 fresh_check_required` |
| `GET`/`PUT /v1/admin/two-factor`, `POST /v1/admin/users/{user}/two-factor/reset` | [requiring two-factor authentication](sign-in.md#requiring-two-factor-authentication) and an administrator's reset of an account's factors |
| `DELETE /v1/admin/users/{user}/admin` | revokes the flag; the updated account. `409 last_server_admin` if no other active administrator would remain; revoking from a non-administrator changes nothing |
| `GET /v1/admin/audit?before=&limit=` | the server audit log, same page shape as a repository's: `account_approved`, `account_disabled`, `account_enabled`, `account_renamed`, `account_deletion_scheduled`, `account_deletion_restored`, `account_deleted`, `account_added_by_admin`, `account_confirmation_resent`, `email_added`, `email_verified`, `email_primary_changed`, `email_removed`, `commit_email_changed`, `two_factor_added`, `two_factor_removed`, `recovery_codes_regenerated`, `recovery_code_used`, `two_factor_reset`, `passkey_added`, `passkey_removed`, `passkey_clone_suspected`, `server_two_factor_requirement_changed`, `all_sessions_revoked`, `admin_granted`, `admin_revoked`, `access_session_started`, `access_session_reached`, `access_session_ended`, `token_created`, `token_revoked`, `service_credential_created`, `service_credential_bootstrapped`, `service_credential_revoked`, `service_credential_refused`, `owner_limits_changed`, `owner_frozen`, `owner_unfrozen`, `resource_owner_created`, `resource_owner_deleted`, `resource_owner_limits_changed`, `resource_owner_member_set`, `resource_owner_member_removed`, `repo_disabled`, `repo_made_read_only`, `repo_restriction_lifted`, `server_setup_completed`, `server_access_mode_changed`, `server_registration_mode_changed`, `external_account_created`, `external_identity_linked`, `external_identity_unlinked`, `server_invitation_created`, `server_invitation_revoked`, `server_invitation_used`, `announcement_created`, `announcement_updated`, `announcement_deleted` and the `webhook_*` [webhook](../webhooks.md) events |

On the command line (server administrators; each listing is an aligned table with the name last):

| Command | Does |
| --- | --- |
| `pyn admin user list [--status S] [--limit N]` | columns `STATUS ROLE CREATED EMAIL USER` |
| `pyn admin user delete <user> [--now] --reason <text>` | deletes a disabled account after the recovery window, or at once with `--now` |
| `pyn account delete [--password-stdin]`, `pyn account restore`, `pyn account status` | your own account: schedule its deletion (password again), cancel it, show the deadline |
| `pyn admin user approve <user>`, `disable <user> [--reason R]`, `enable <user>` | the account routes above |
| `pyn admin user add <name> [--password-stdin]`, `pyn admin user resend-confirmation <user>` | [add an account](#server-invitations-and-adding-an-account) with a one-time password (asked twice, or one line on standard input), and resend a confirmation link |
| `pyn admin invite create [--email E] [--days N] [--repo owner/name \| --org O] [--role R]`, `list`, `revoke <id>` | [server invitations](#server-invitations-and-adding-an-account); `create` prints the code alone on stdout and says on stderr that it is shown once; `list` columns `STATE EXPIRES BY EMAIL GRANT ID` |
| `pyn admin announcement add <title> [--link URL] [--body TEXT \| --body-file F] [--expires-in 12h\|3d \| --no-expiry]`, `update <id> [--title T] [--link URL] [--body TEXT \| --body-file F] [--expires-in 12h\|3d \| --no-expiry]`, `show <id>`, `list [--limit N] [--all]`, `remove <id>` | [instance announcements](#instance-announcements); `--body-file -` reads standard input, a blank `--link` or `--body` on `update` removes it, and `--expires-in` counts from now. `show` and `list` (any signed-in user may run them; `--all`, administrators only, adds expired ones) print the body and the columns `ID POSTED EXPIRES BY LINK TITLE`, newest first, `EXPIRES` being a time, `never` or `expired` |
| `pyn admin registration [open\|invite\|closed]` | show or [change](#changing-the-registration-mode) who can create an account, with whether verification and approval are on for open sign-up. Administrators only |
| `pyn admin grant <user>`, `pyn admin revoke <user>` | grant or revoke the administrator flag |
| `pyn admin service-credential create <name> --scopes manage_accounts,manage_organizations,manage_limits,manage_webhooks,manage_freeze,delete_accounts [--expires-at T] [--allow-from ADDR,CIDR] [--rate-limit N]` | prints the secret alone on stdout; it is shown once. The options are [hardening](tokens.md#hardening-a-service-credential) |
| `pyn admin service-credential list`, `revoke <name>` | columns `STATE CREATED LAST USED FROM BY SCOPES NAME`; `STATE` is `active`, `expired` or `revoked`, and revoked and expired ones are listed |
| `pyn admin limits list`, `show <owner>`, `set <owner> [--repos N] [--members N] [--storage SIZE]` | optional [limits](../limits.md); `default` drops an owner's own value |
| `pyn admin freeze <owner> --reason R`, `unfreeze <owner>`, `frozen <owner>` | [freeze](../limits.md#freezing-an-owner) a user or organization read-only, lift it, or show it |
| `pyn admin repo disable <owner/name> --reason R`, `read-only <owner/name> --reason R`, `enable <owner/name>`, `restriction <owner/name>` | [restrict one repository](roles.md#restricting-a-repository), lift it, or show it |
| `pyn admin webhook create`, `list`, `show`, `update`, `delete`, `rotate`, `retire` | [webhook subscriptions](../webhooks.md) and their secrets |
| `pyn admin org create <name> --owner <user>`, `pyn admin org delete <name> [--yes]` | on behalf of an owner; delete asks to type the name |

Automation signs in with `--token` or `PYN_TOKEN` set to a service credential's secret; it is limited to its scopes. A `--token`
value is visible in the process list (the CLI warns), so use `--token -` to read the token from one line of standard input, or `PYN_TOKEN` (the same goes for `pyn setup --setup-token` and `PYN_SETUP_TOKEN`).

The admin routes answer `403 server_admin_required` to anyone else and `404 user_not_found` for an unknown account.
`pyn register --email <address>` signs up on a server that verifies.

## First-run setup

A new server is uninitialised. Until setup completes it serves only `GET /v1/setup`, `POST /v1/setup`, `GET /healthz` and `GET /readyz`;
every other route answers `503 not_initialised`. Setup creates the first administrator and records the essentials, and it
can never run again (`409 already_initialised`).

To stop whoever reaches a fresh server first from claiming it, setup needs a one-time **setup token**. On first start the server prints
one to standard error in a delimited block (never through the log), or an operator sets `PYN_SETUP_TOKEN` (at least 16 characters, no
whitespace) ahead of time for unattended installs. The token is compared in constant time, wrong tries are rate limited
per client (10 per 15 minutes) and, at a much higher ceiling (1000), for the whole server (`429 too_many_attempts`), so one client or a few addresses cannot use up everyone's budget before the operator runs setup, and it is discarded when setup completes, after which it is never printed again. Attempts are counted before the comparison and a right token gives its count back. A server that is
already set up ignores `PYN_SETUP_TOKEN` and warns about it. With several server copies on one database, set the same
`PYN_SETUP_TOKEN` on all of them; otherwise each prints its own token and any one of them completes setup. Server name and
public address are re-read from the database every minute, so a copy picks up changes made through another.

| Route | Notes |
| --- | --- |
| `GET /v1/setup` | `{initialised, server_name?, public_url, registration, access_mode}`; no secrets. Before setup `public_url`, `registration` and `access_mode` are the configured defaults |
| `POST /v1/setup` | `{token, username, password, email?, server_name?, public_url?, registration, access_mode?}` gives `201 {user}`; `403 invalid_setup_token`, `400 invalid_request`, `409 already_initialised`, `429 too_many_attempts` |

`registration` is `open`, `invite` or `closed`; `access_mode` is `private` or `public` (see [server access mode](#server-access-mode)). What setup records replaces `PYN_REGISTRATION`, `PYN_ACCESS` and `PYN_PUBLIC_URL` (an administrator can later change the
[registration](#changing-the-registration-mode) and [access](#server-access-mode) modes); the
other registration settings (`PYN_EMAIL_VERIFICATION`, `PYN_REQUIRE_APPROVAL`) stay environment settings. The
administrator signs in with the password it set (`pyn login`, or on the web) and creates repositories like anyone else.
Setup is written to the [server audit log](#protecting-open-registration) as `server_setup_completed` with the
administrator as actor. A server created before setup existed counts as set up if it already has accounts.

On the command line: `pyn setup <username> [--setup-token T] [--email E] [--server-name N] [--public-url U] [--registration
open|invite|closed] [--password-stdin]`. The token also comes from `PYN_SETUP_TOKEN`, or is asked for (hidden) on a terminal; the
password is asked for twice, or read from standard input. `--registration` defaults to what the server reports. Setup does not
sign the administrator in: run `pyn login <username>` next. On a server that is already set up it stops before asking anything.

A deployment can also declare the first administrator and the setup choices ahead of time in a [bootstrap file](../../configuration.md#bootstrap-file) (`PYN_BOOTSTRAP_FILE`): while the server is not set up the server performs setup from it, with the password hashed as `POST /v1/setup` does, no setup token is needed, and the entry is ignored once the server is set up. The audit event is `server_setup_completed` with `@bootstrap` as actor.

`make dev` starts a server with a fixed demo `PYN_SETUP_TOKEN`, and the demo script completes setup with it before
seeding; see [Build and run from a checkout](../../architecture.md#build-and-run-from-a-checkout).

`PYN_DEV_AUTH=true` is a test-only escape hatch: it lets any request name itself with an `X-Pyn-User` header and grants it
every permission. Never set it on a server others can reach.

The server refuses to start with `PYN_DEV_AUTH=true` unless `PYN_ADDR` is a loopback address (`127.0.0.1`, `::1` or
`localhost`). To run it on another address anyway (a throwaway container, say), also set
`PYN_DEV_AUTH_ALLOW_NON_LOOPBACK=true`. The server logs a warning with the address on every start with the flag on, and
`/healthz` carries an `X-Pyn-Dev-Auth: on` response header (`off` otherwise). A bearer token always wins over the
header, and the flag never changes what a service credential may do.
