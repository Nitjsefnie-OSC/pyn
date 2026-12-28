---
title: "Sessions, two-factor and SSH keys"
description: "Web sessions, two-factor authentication with codes, passkeys and security keys, and SSH keys."
audience: user
---

# Sessions, two-factor and SSH keys

Part of [Access](../access.md). How a person proves who they are: web sessions, two-factor authentication and SSH keys.

## Forgotten password

A person who cannot sign in resets the password with a link mailed to a verified address of the account, with no administrator.

- `POST /v1/password-reset` takes `{account}`, a user name or a verified address, and answers `202` with the same empty body
  whether or not an account matched, so it never says which names or addresses exist. Only an active account that has a
  password and a verified address gets a message; an address still waiting for its confirmation never does. Asking again replaces the
  earlier link. Attempts count against the same per-client and per-name limits as sign-in (`429 too_many_attempts`, with `Retry-After`), whether or not the name exists, and one address gets at most three mails an hour.
- The link is `{public_url}/reset-password?token=...`, works once and expires after 30 minutes. It also stops working when its address leaves the account.
- `POST /v1/password-reset/confirm` takes `{token, new}` and answers `204`. The new password follows the sign-up rules; one that does not
  (`400 invalid_request`) leaves the link usable. An unknown, used or expired link is `400 invalid_password_reset`. The reset ends every
  web session and sign-in token of the account, as a password change does, and starts no session: the person signs in again.
  A second factor stays in force at that sign-in, so a reset never replaces it, and access tokens, SSH keys and passkeys are untouched.
  The address gets a notice that the password was reset.
- The server audit log records `password_reset_requested` and `password_reset`, with the account as actor. Ending every session of the server with
  `pyn-server revoke-all-sessions` ([recovery](../../deployment/recovery.md)) also drops open reset links.
- It is on by default and needs a mailer that sends (`PYN_MAILER` other than `none`) and password sign-in for everyone. `PYN_PASSWORD_RESET=false` turns it
  off; `GET /v1/sign-in-options` reports `password_reset`, which is false when it is off or no mail can be sent, and a client then
  hides its "Forgot password?" link. While off, both routes answer `404 password_reset_off`.
- The reset is tied to mail: with `PYN_MAILER=log` the link is written to the server log, which is why that sender is refused on a
  non-loopback address.

## Web sessions

The web signs in with `POST /v1/session` (user name and password, throttled like `pyn login`). The server keeps the session
(only a hash of its cookie value is stored) and sets an `HttpOnly`, `SameSite=Lax` cookie, `pyn_session`, that page scripts
cannot read; it is also `Secure` when the request arrived over HTTPS (`X-Forwarded-Proto: https` from a [trusted](../../deployment/https.md#public-address-and-client-addresses-per-layout) TLS-terminating
proxy) or when `PYN_PUBLIC_URL` (or the address recorded by setup) is `https://`. A `Secure` cookie is named
`__Host-pyn_session`: a browser lets only the server's own host set that name, and the server then ignores a plain
`pyn_session`. The [access session](tokens.md#administrator-access-sessions), [known device](#known-devices) and
[external sign-in](../external-sign-in.md) cookies are named the same way. A request carrying two cookies for one session
is refused with `401 unauthenticated`; clearing the site's cookies recovers. Over plain HTTP the names have no prefix, and
a host sharing a parent domain with the server can plant a cookie there, so use HTTPS where other hosts share the domain. The server warns at startup when that address
is not https and it is bound beyond loopback. A session lasts `PYN_SESSION_DAYS` (30 by default), or `PYN_SESSION_REMEMBER_DAYS` (90 by default, never shorter) when the sign-in sent `"remember": true` ("stay signed in"; `POST /v1/session` and the passkey sign-in finish take it, and absent or false keeps the usual lifetime). The lifetime is fixed when the session starts: using it never extends it, and `SessionInfo.expires_at` and the cookie's `Max-Age` both report it. A session that makes no request for 14 days ends sooner. After a [rollback](../../deployment/kubernetes.md#migrations-and-rollback) to a release without this limit, requests served by it are not recorded, so on upgrading again a session used only through it can count as idle and its holder signs in again. A session resolves to the user's current role in the repository being
used on every request, so a role change applies at once. `GET /v1/session` returns the signed-in user and a CSRF token
(what the user may do in one repository is `GET /v1/repos/{owner}/{name}/me`); `DELETE /v1/session` signs out and removes
the session on the server. Without a live session `GET /v1/session` answers `401 unauthenticated`; a page that only wants to
know whether someone is signed in asks `GET /v1/session?optional=true`, which answers `200` with `null` instead, on a `private`
server too. Every other answer is the same with and without the parameter.

A request authenticated by the cookie alone must carry the CSRF token in an `X-Pyn-CSRF` header on every POST, PUT, PATCH
and DELETE, or the server answers 403 `csrf_failed`. The check is skipped only when the request is authenticated by a bearer
token, or by the `X-Pyn-User` header on a server with development auth on; other `Authorization` schemes or a header the
server does not honour do not skip it. While a browser is in an
[access session](tokens.md#administrator-access-sessions), the token is that session's own.

Sign-in and every cookie-authenticated POST, PUT, PATCH and DELETE also have their origin checked. The browser's `Origin`
header (the `Referer`'s origin when there is none) must be the origin of `PYN_PUBLIC_URL` (or the address recorded by
setup) or an entry of `PYN_ALLOWED_ORIGINS`, such as the Vite dev server, or the server answers 403 `origin_not_allowed`.
A cookie write with neither header, or with `Origin: null`, is refused too. A sign-in with neither header is accepted,
because browsers always send one on a cross-site POST and a header-less sign-in is a script such as the CLI, which holds
no cookie to abuse. Requests authenticated by a bearer token or the development header are not checked, and `GET`
requests never are. Origins compare by scheme, host and port, ignoring case and a default port.
The account pages (SSH keys, personal access tokens, password, [profile](../profiles.md)) are the same endpoints used with a session.

Failed sign-ins are throttled by client address: five wrong passwords for a user name (which need not exist) from one
address stop that address trying that name for 15 minutes, and 30 failures from one address stop it for the same time,
whatever names it tries. A [known device](#known-devices) is not affected by other devices. Past five attempts on one name in 15 minutes from unfamiliar devices, counted
across all addresses, each further such attempt on it, a right password included, is delayed before it is checked: 1 second,
then 2, 4 and at most 8. Every attempt is counted before the password is checked (the address first, so a refused address creates no per-name counter), so attempts past a limit are refused without any password work,
even when they arrive together. A success clears the count for that name and address and gives its own attempt back to the
other two counts. The window is fixed: attempts made while refused do not extend it. User names and addresses longer than 64 characters are keyed by their
SHA-256 digest. The error never says whether the name or the password was wrong, and
a user name that does not exist costs the same work as one that does. Only a right password learns that the account cannot
sign in yet (`email_not_verified`, `approval_pending`, `account_disabled`, all 403). `pyn password` changes your own password and ends your other web sessions (the one making the change stays signed in) and the sign-in tokens that `pyn login` issued, including the one the CLI itself was using: the CLI then says so, forgets the saved sign-in and tells you to run `pyn login` again; tokens you created and SSH keys keep working. An operator's password reset ends all sessions and sign-in tokens too. The current password is always required when the account has one, and wrong guesses are limited like sign-in: five per account in 15 minutes (`PYN_RATE_SIGN_IN_ACCOUNT`), counted before the check, cleared by a right password, then `429 too_many_attempts`; an account with no password yet (created through an external provider) can set its first only from a signed-in web session.

### Known devices

Guessing spread over many addresses has a ceiling: all devices that have not signed in to an account share a cap of 20
failed password sign-ins per 15 minutes on that name (`PYN_RATE_SIGN_IN_UNFAMILIAR`, `0` turns it off). Past it, a
password sign-in from such a device is refused with `429 too_many_attempts`, a right password included. So during an
attack, signing in with a password from a new device can be refused; use a device that signed in before, a passkey or
the external provider.

A successful sign-in leaves a device proof that lasts 90 days and is renewed by every later one. The web keeps it in an
HttpOnly cookie, one per account; `pyn login` receives it as `device_proof`, keeps it with its saved credentials (a
sign-out keeps it) and sends it with the next sign-in. A proof belongs to one account name and stops working when the
password changes, by the owner, an operator or host recovery, when its stored hash is [upgraded](../../security.md), when the account is renamed, or when [every session on the server is revoked](../../deployment/recovery.md#after-a-suspected-compromise). The device that changes
its own password gets a new one: `PUT /v1/me/password` sets the cookie, which `pyn password` and the one-time password
step of `pyn login` keep too. See [recovery](../../deployment/recovery.md#signing-in-during-a-password-guessing-attack)
for an administrator locked out by an attack. A known device is outside
the cap and the delay; the per-address limits still apply, and each proof has its own limit of five wrong passwords per
15 minutes across addresses. Passkey and provider sign-ins are never capped.

A server can also sign people in through an external OpenID Connect provider, and turn password sign-in off (server
administrators keep it); see [signing in with an external provider](../external-sign-in.md).

An account can add a second step to password sign-in; see [two-factor authentication](#two-factor-authentication).

### Listing and ending sessions

These need a [full-scope credential](tokens.md#full-scope-credentials); they cover web sessions, not tokens.

| Route | Notes |
| --- | --- |
| `GET /v1/me/sessions` | the live sessions, newest first: `[{id, created_at, last_used_at, expires_at, current}]`. `current` marks the session making the request; `last_used_at` can be up to a minute behind |
| `DELETE /v1/me/sessions/{id}` | `204`; ends one, clearing the cookie when it is the caller's own. `404 session_not_found`, also for another account's session |
| `DELETE /v1/me/sessions` | `204`; signs out everywhere, the calling session included |

**Changes to how the account signs in end its other web sessions.** The session that makes the change stays; a change made
with a sign-in token ends them all. This covers a password change, adding (confirming) or removing an authenticator app,
new recovery codes, adding or removing a passkey, and linking or unlinking a provider identity. Cancelling an unconfirmed
enrolment and renaming a passkey change nothing. An administrator's [reset](#requiring-two-factor-authentication) of
another account's factors ends all of that account's sessions.

## Two-factor authentication

An account can require a second factor at password sign-in. Today that is an authenticator app (a time-based
one-time password, RFC 6238: SHA-1, six digits, 30 seconds), a [passkey or security key](#passkeys-and-security-keys) (WebAuthn),
and single-use recovery codes. It is opt-in until a [server administrator or an organization owner requires it](#requiring-two-factor-authentication). Nothing here needs email or a paid service.

**Turning it on.** `POST /v1/me/two-factor/totp {label?, password}` starts an enrolment and returns the seed (`secret`, in
base32, and an `otpauth://` `uri` for a QR code) once; an account that has a password must send it. Nothing changes until
`POST /v1/me/two-factor/totp/{id}/confirm {code}` proves the app shows the right code. Starting again replaces an unconfirmed
enrolment. The account's first confirmed factor also returns **ten recovery codes**, shown only then: they are stored as
hashes, each works once, and `POST /v1/me/two-factor/recovery-codes` replaces all ten with a new set (the old ones stop
working). An account may hold up to five factors, each with its own name. `GET /v1/me/two-factor` lists the confirmed factors
and how many recovery codes are left, never the seed or a code. `DELETE /v1/me/two-factor/{id}` removes a factor; removing the
last one turns two-factor authentication off and drops the recovery codes.

Each code carries 140 random bits, too many to search for from a copy of the database. Releases before v0.4.1 issued
shorter codes (`xxxxx-xxxxx`, 50 bits), which are no longer accepted from v0.4.2: if your codes have that shape,
generate new ones with another factor still in hand.

**Signing in.** `POST /v1/login` and `POST /v1/session` take an optional `code`: the app's six digits, or a recovery code
(seven groups of four characters, `xxxx-xxxx-xxxx-xxxx-xxxx-xxxx-xxxx`; case, dashes and spaces do not
matter). For an account with a factor, a right password without a code answers `401
second_factor_required` (a wrong password still gets the one generic `401`, so this reveals nothing to someone without the
password), and a wrong code `401 second_factor_invalid`. The `second_factor_required` body lists what the account can pass
the step with in `methods`, and nothing else about it: `totp` with an authenticator app, `passkey` with a passkey while the
server can run passkey ceremonies (the client then [signs in with the passkey](#passkeys-and-security-keys), which stands for
both steps), and `recovery` while unused recovery codes remain. The list is empty when none of them is usable on this server.
A client asks for the code, or offers the passkey, and sends the request again. An app code
works once: the server remembers the latest time step it accepted and accepts one step of clock drift either way. Signing in
with a recovery code is recorded in the server audit log. [External sign-in](../external-sign-in.md) brings its own second
factor and is not challenged, and neither are tokens or SSH keys: they are credentials for automation, except that a sign-in token (what `pyn login` makes) counts as a sign-in and is held to a [requirement](#requiring-two-factor-authentication) like a session.

`pyn login` asks for the code after the password when the server answers `second_factor_required` (an authenticator code, a recovery code or either, from `methods`), and asks again (up to three codes) after `second_factor_invalid`. The prompt takes one line from standard input, so a script that already pipes the password with `--password-stdin` sends the code as the next line; there is no code flag or environment variable, as a code would show in the process list, and unattended use should sign in with a token instead. A `429 too_many_attempts` is reported with its `Retry-After` wait. Passkeys are a browser ceremony and the CLI does not run one: an account whose only second factor is a passkey signs in on the CLI with a recovery code, and is told to sign in on the web once none is left.

**Fresh check (sudo mode).** An account that has a factor must pass it again, recently, before a sensitive action:
changing the password or the factors (adding, removing, new recovery codes), creating or revoking a token, adding or removing
an SSH key, scheduling the account's deletion, linking or unlinking a provider identity, adding an email address or changing the
primary one, and, for administrators, granting or revoking administrator, creating or revoking a service credential, starting
an access session, creating a server invitation, changing the server access mode or the registration mode, creating a webhook, changing its URL or event types and adding or retiring its secrets. Linking is checked when it starts and again when the
provider sends the browser back (`/login?error=fresh_check_required` if the window has closed). The link is written only while the
session or sign-in token that started it still works, checked in the same transaction. A linked identity signs in
without a second factor, so the account gets an `identity_linked` notice and a message at its primary address. `POST
/v1/me/two-factor/verify {code}` takes an app code or a recovery code and keeps those actions open for 15 minutes on the
credential that sent it, a session or a sign-in token (the window belongs to that credential, not to the account), and answers
`{fresh_until}`. A sign-in that passed the second factor starts with the window open. Without it the action answers `403
fresh_check_required` and changes nothing. The CLI handles that answer for `pyn token create` and `revoke`, `pyn key add` and `remove`, `pyn password`, `pyn account delete`, `pyn account email add` and `primary`, `pyn admin webhook create`, `update`, `rotate` and `retire`, `pyn admin grant` and `revoke`, `pyn admin registration <mode>`, and the administrator's invitation and service credential commands: it asks for a code (one line of standard input), calls `verify` and repeats the command once. An account with no factor is never asked. A fine-grained token is not challenged
(decision #1097 leaves automation alone), but it can only be created by a credential that passed the check, and it never
reaches the factor routes, which are [full-scope](tokens.md#full-scope-credentials) only like the password.

**Limits on attempts.** Every code check, at sign-in, at `confirm` and at `verify`, counts against the account, whichever factor
or recovery code it targets, and is counted before it is checked. The first four wrong attempts wait for nothing; from the
fifth on the next attempt waits 30 seconds, then 60, doubling up to an hour (`429 too_many_attempts` with `Retry-After`). The
delay locks the attempt, not the account: the password, tokens and SSH keys keep working, and a right code during the delay
is refused too. A success clears the count, and so does 24 hours without attempts. This is on top of the password limits
under [accounts and signing in](accounts.md#accounts-and-signing-in).

**Seeds at rest.** A seed has to be readable to check a code, so it cannot be hashed. It is stored encrypted with
AES-256-GCM under `PYN_SECRET_KEY` (the same key as webhook secrets, with its own context), so a copy of the database alone does
not leak the seeds. Without the key the server starts and warns, but enrolling an authenticator app (begin and confirm) answers
`501 secret_key_required`; passkeys, which store only public keys, can still be added. A
[two-factor requirement](#requiring-two-factor-authentication), for the server or an organization, cannot be turned on there
(`501 secret_key_required`); one already on is reported by a warning at start, and until the key is set only a passkey can meet it. Seeds an earlier
release stored without a key are encrypted when the server starts with `PYN_SECRET_KEY` set; until then they keep working
and the server warns how many there are. `pyn-server rotate-secret-key` re-encrypts the seeds with the webhook secrets. A seed encrypted under a key the server no longer has cannot check codes (a recovery code still
signs in): see [Lost secret key](../../deployment/recovery.md#lost-secret-key).

**Recovery without email.** A recovery code signs in; so does any other registered factor. `pyn-server recover-admin` on the host
also removes the account's factors, which is how an administrator who lost both the device and the codes gets back in. Resetting
another account's factors as an administrator is a [reset](#requiring-two-factor-authentication), which does not apply to an administrator's account.

Audit actions in the server log (`GET /v1/admin/audit`): `two_factor_added`, `two_factor_removed`,
`recovery_codes_regenerated`, `recovery_code_used`, `two_factor_reset`, `passkey_added`, `passkey_removed`, `passkey_clone_suspected`, `server_two_factor_requirement_changed`; an organization's requirement changes are
`org_two_factor_requirement_changed` in its [organization log](../repositories.md#organizations).

| Route | Notes |
| --- | --- |
| `GET /v1/me/two-factor` | `{enabled, factors: [{id, kind, label, created_at}], passkeys: [Passkey], passkeys_available, recovery_codes_left, required?}`; `enabled` is true with a factor or a passkey; `required` is the [requirement](#requiring-two-factor-authentication) still unmet |
| `POST /v1/me/two-factor/totp` | `{label?, password?}` gives `201 {id, secret, uri}`; `401` for a missing or wrong password, `403 fresh_check_required` when a factor exists |
| `POST /v1/me/two-factor/totp/{id}/confirm` | `{code}` gives `{factor, recovery_codes?, fresh_until}`; `recovery_codes` only with the first factor. `401 second_factor_invalid`, `404 factor_not_found`, `429` |
| `DELETE /v1/me/two-factor/{id}` | `204`; `403 fresh_check_required`, `404 factor_not_found` |
| `POST /v1/me/two-factor/recovery-codes` | `{recovery_codes}`, ten new ones shown once; `400` when two-factor authentication is off, `403 fresh_check_required` |
| `POST /v1/me/two-factor/verify` | `{code}` gives `{fresh_until}`; `400` when it is off, `401 second_factor_invalid`, `429` |

### Passkeys and security keys

A passkey or security key (WebAuthn, decision #1127, built in house in `pyn-webauthn`: no OpenSSL, `none` attestation only,
ES256 and EdDSA keys) is a second factor and, because the authenticator checks the person (PIN or biometrics), a sign-in that
needs no password. An account may hold up to ten, each with a name, the time it was added and last used, the transports the
browser reported, the signature counter and whether the passkey is synced (`backup_eligible`, `backup_state`). A passkey counts
wherever a second factor counts: `has_second_factor` is the one place the [requirements](#requiring-two-factor-authentication),
the fresh check and the recovery codes ask, so a passkey meets a requirement and the account's first one (like its first
authenticator app) brings the ten recovery codes.

**The relying party is the server's public address.** WebAuthn binds a credential to a relying-party id and an origin, so the
server derives them from `PYN_PUBLIC_URL` (or the address recorded at setup): the id is its host, the allowed origin its
origin, and each `PYN_ALLOWED_ORIGINS` entry inside the id's scope (the host or a subdomain of it) is allowed too.
`PYN_WEBAUTHN_RP_ID` may widen the id to a parent domain of that host (`git.example.com` served as `example.com`). Changing the
host or the id later orphans every registered passkey, so choose it before people register. A server whose public address has
no usable host (empty, an IP address, or `http://` other than `localhost`) offers authenticator apps only: `GET /v1/capabilities`,
`GET /v1/sign-in-options` and `GET /v1/me/two-factor` report `passkeys: false` / `passkeys_available: false`, and every
ceremony route answers `501 passkeys_unavailable`. Listing, renaming and removing still work, and the passkeys an account already
holds still count as a second factor, so a changed address never turns two-factor authentication off.

Before setup completes `GET /v1/sign-in-options` answers `503 not_initialised`, like every route but setup. A client that
read it before setup finished must ask again afterwards: the web app does so when the setup wizard hands over to sign-in and
after a sign-out, so the passkey button and the second-factor step's passkey option follow what the server reports.

**Ceremonies.** Each is two calls around one browser call, and the bodies are the WebAuthn JSON forms (`credential.toJSON()` of
the browser's result goes in `credential` as it is; binary fields are base64url). `begin` returns a `ceremony` id and `public_key`
options; `finish` takes the `ceremony` back. A challenge is random, good for one `finish` and for five minutes, and spent whatever
the outcome (`401 passkey_ceremony_expired` when it is unknown, used, expired or issued for another purpose or account). The server
asks for user verification and a discoverable credential at every ceremony, and refuses an authenticator that did not verify
the person. The `user.id` offered at registration is derived from the account, so the `userHandle` a discoverable sign-in returns
matches the stored one.

**Refusals.** Every refused ceremony answers `401` with its own code, and the server log records the code and reason (never the
answer's bytes): `passkey_ceremony_expired`, `passkey_not_registered`, `passkey_user_handle_mismatch`, `passkey_origin_not_allowed`,
`passkey_rp_id_mismatch`, `passkey_challenge_mismatch`, `passkey_user_verification_required`, `passkey_signature_invalid`,
`passkey_counter_regressed`, `passkey_replayed`, `passkey_already_registered`; `passkey_invalid` stays for malformed or unsupported data.

**Counter.** An authenticator whose counter did not increase, while either value is non-zero, may be a copy: the sign-in or check is
refused with `passkey_counter_regressed`, the stored counter is left as it was, the server log records `passkey_clone_suspected` and the
account gets a [notice](#requiring-two-factor-authentication) (`passkey_clone_suspected`) so it can remove the passkey. Authenticators
that keep no counter (always zero, typical of synced passkeys) are accepted.

**Removing.** `DELETE /v1/me/passkeys/{id}` needs a fresh check like removing any factor. Removing the last second factor turns
two-factor authentication off and drops the recovery codes; an account under a requirement is then held to it again once its
grace period is over. An account that has only passkeys passes the fresh check with a passkey (`verify`), with a recovery code,
or by signing in with a passkey, which opens the window. Password sign-in with only a passkey as the second factor answers
`second_factor_required` with `methods` `["passkey", "recovery"]` and accepts a recovery code; sign in with the passkey instead.

| Route | Notes |
| --- | --- |
| `GET /v1/me/passkeys` | `[{id, name, created_at, last_used_at, transports, sign_count, backup_eligible, backup_state}]`, oldest first; never a key or a credential id |
| `POST /v1/me/passkeys/register/begin` | `{password?}` gives `{ceremony, public_key: {rp, user, challenge, pubKeyCredParams, timeout, excludeCredentials, authenticatorSelection, attestation}, expires_at}` (`PublicKeyCredentialCreationOptionsJSON`). The password is needed while the account has no second factor, a fresh check once it has one: `401`, `403 fresh_check_required`; `400` at ten passkeys; `501 passkeys_unavailable` |
| `POST /v1/me/passkeys/register/finish` | `{ceremony, name?, credential}` gives `201 {passkey, recovery_codes?, fresh_until}`; `recovery_codes` only with the account's first second factor. `401` with a refusal code above (`passkey_already_registered` for an authenticator already registered), `501` |
| `PATCH /v1/me/passkeys/{id}` | `{name}` gives the passkey; `404 passkey_not_found` |
| `DELETE /v1/me/passkeys/{id}` | `204`; `403 fresh_check_required`, `404 passkey_not_found` |
| `POST /v1/me/passkeys/verify/begin`, `.../verify/finish` | the fresh check with a passkey: `begin` gives `{ceremony, public_key}` (`PublicKeyCredentialRequestOptionsJSON`, the account's passkeys in `allowCredentials`; `400` when it has none), `finish {ceremony, credential}` gives `{fresh_until}`; `401` with a refusal code, `429` (the same delay as codes) |
| `POST /v1/session/passkey/begin` | open; `{username?}` gives `{ceremony, public_key, expires_at}`. `allowCredentials` is always empty and the browser offers a discoverable passkey; a `username` is ignored, so the answer says nothing about any account. Same origin check as sign-in |
| `POST /v1/session/passkey/finish` | open; `{ceremony, credential}` signs in as `POST /v1/session` does (cookie and `SessionInfo`) with the fresh window open. `401` with a refusal code, `403` for an account that cannot sign in or a foreign origin, `429` (the client's sign-in limit), `501` |

Registration, rename and removal are on the [enrolment routes](#requiring-two-factor-authentication) (`full_scope_enrolment`);
`verify` is `full_scope`. Passkeys are not available to tokens, only full-scope credentials, like the other factors.

### Requiring two-factor authentication

A server administrator can require a second factor of every account, and an organization owner of the organization's members. Both come with a **grace period** of 0 to 90 days (default 7).

| Route | Notes |
| --- | --- |
| `GET /v1/admin/two-factor`, `PUT /v1/admin/two-factor` | `{required, since?, grace_days?}`; `PUT {required, grace_days?}` sets or lifts the server-wide requirement. Administrators only, never a service credential; `403 fresh_check_required` for an administrator who has a factor and no fresh check |
| `GET /v1/orgs/{org}/two-factor`, `PUT /v1/orgs/{org}/two-factor` | the same for one organization: `org_administration` read and write, and the creator must be an owner of that organization (`403 not_org_owner` otherwise, so an owner of another organization or a plain member is refused) |
| `POST /v1/admin/users/{user}/two-factor/reset` | `204`; removes every factor and recovery code of the account. Administrators only; `400 invalid_request` for an administrator's account (use `recover-admin` on the host), `404 user_not_found` |
| `POST /v1/admin/revoke-all-sessions {include_tokens?}` | ends every session and sign-in token on the server and leaves each account a `sessions_revoked` notice ([after a suspected compromise](../../deployment/recovery.md#after-a-suspected-compromise)) |
| `GET /v1/me/notices`, `DELETE /v1/me/notices/{id}` | the account's notices, oldest first `[{id, kind, detail, created_at}]`, and dismissing one (`404 notice_not_found`) |

**Grace and enforcement.** The grace period runs from the later of the moment the requirement was set and the account's
creation, so a new account always gets its full grace. An account with several requirements (the server's and its
organizations') is held to the earliest deadline. Setting the same requirement again changes nothing; a different grace period
starts the clock again. Until the deadline the account works as before, and the API says what is due: `GET /v1/me` carries
`two_factor_required: {by: "server"|"organization", organization?, deadline, enforced: false}` and so does `required` in `GET
/v1/me/two-factor`, so a client can nag. From the deadline `enforced` is true and an account that holds no factor can reach
only the **enrolment routes** (reach `full_scope_enrolment`): `GET /v1/me/two-factor`, `POST /v1/me/two-factor/totp`, `POST
/v1/me/two-factor/totp/{id}/confirm`, `DELETE /v1/me/two-factor/{id}` (to cancel a pending enrolment), the `/v1/me/passkeys` routes (list, register, rename, remove), `GET /v1/me/notices`, `DELETE
/v1/me/notices/{id}` and `GET`/`DELETE /v1/session`. Everything else answers `403 two_factor_enrolment_required` until it
confirms a factor; the requirement is met as soon as it holds one. Lifting the requirement, or leaving the organization, lifts the block.
An administrator is held to a server-wide requirement like anyone, so enrol before the deadline; if none can, `recover-admin`
on the host remains the way back in.

**Who is held to it.** Sessions and sign-in tokens (what `pyn login` makes), which are people signing in. Other tokens, SSH
keys and service credentials are automation and are not challenged: they keep working after the deadline, and
cannot be made or revoked by a blocked account because token creation is not an enrolment route.

**Reset.** An administrator resets an account that lost its device and recovery codes. The reset removes the factors and
recovery codes and ends the account's web sessions (tokens stay), is recorded as `two_factor_reset` in the server audit log, and leaves the account a
notice (`kind: "two_factor_reset"`, naming the administrator) that its web app shows until dismissed; there is no email. A reset
does not lift a requirement: an account that must have a factor, past its deadline, signs in and can only enrol again.


## SSH keys

Today a key can be linked, listed and removed, and nothing more: link a public key to your account with `pyn key add` (it uses
`~/.ssh/id_ed25519.pub`, `id_ecdsa.pub` or `id_rsa.pub` if you do not name a file), see them with `pyn key list`, and remove one
with `pyn key remove <id>`. Adding a key needs a fresh [second-factor](#two-factor-authentication) check when the account has a second factor. The command line signs in with
`pyn login` (a password, and a second-factor code when the account has one) or with a token.

Provisional: signing in and cloning over SSH wait for the SSH transport ([#68](https://github.com/avalon-initiative/pyn/issues/68)).
The intent is that a linked key then authenticates people at the command line and for clone and push, as with git; until it
ships, a linked key opens no session and authenticates no request.

As on GitHub, a key belongs to exactly one account: its fingerprint, the same `SHA256:...` that `ssh-keygen -l` prints,
is unique across the server, and linking a key that another account has is refused. Ed25519, ECDSA, security keys and RSA
of 2048 to 8192 bits (counted exactly) are accepted; DSA, RSA keys outside that range, and any key whose signatures could never verify (an even RSA modulus, an RSA exponent above 2^33 - 1, a point that is not on the curve) are refused with the reason when linked. A key linked earlier stays listed, and commits it signed keep verifying (an RSA key of 2041 to 2047 bits included). Keys belong to the account: only its holder reaches them, and a
[server administrator](joining.md#protecting-open-registration) can list and remove another account's keys with `?user=`. A
repository role, `manage_users` included, never reaches an account's keys; with it someone lists and revokes only the
tokens limited to repositories they manage (below).

Token management for another person is bounded by the same reach. A manager lists and revokes only the `selected` tokens whose
repositories are all ones where the manager holds `manage_users`, and the repositories shown are those. Any other token
(another repository, `all` or `public` access, or a sign-in token) is left out of the listing and revoking it reads
as `404 token_not_found`. A server administrator reaches every token of a person, `all`, `public` and sign-in ones included,
but only for a person who belongs to a repository where the administrator also holds `manage_users`; without that the listing answers
`403 forbidden`. A token id that does not exist, or that belongs to someone the caller cannot manage, gets the same
`404 token_not_found`. A bearer token with an unknown id and one with a wrong secret get
the same `401`.
