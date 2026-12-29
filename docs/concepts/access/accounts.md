---
title: "Accounts"
description: "Accounts and signing in, deleting an account, email addresses, the commit email and renaming."
audience: user
---

# Accounts

Part of [Access](../access.md). An account from creation to deletion: signing in, email addresses, the commit email and changing the name.

## Accounts and signing in

People have accounts: a unique user name (2 to 39 lowercase letters, digits, `-` or `_`, after [normalising](../repositories.md#addresses-and-namespaces) a typed name: spaces become `-` and case is ignored, so `Ada Lovelace` registers as `ada-lovelace`; not one of the
[reserved names](../repositories.md#addresses-and-namespaces)) and a password of at least ten
characters (at most 256), stored only as a salted argon2id hash. `pyn login <name>` checks the password and saves an expiring session
for that server in your user configuration directory (`~/.config/pyn/credentials.toml`, readable only by you: the directory is `0700`, the file `0600`, written atomically under an advisory lock file, `.credentials.lock`, so concurrent commands lose no entry), the way a git
credential helper would; the CLI uses it when no token is given, and `pyn logout` ends the session and removes it. A
session is a token that reaches every repository you belong to, with your role there as its limit, and it lasts 30 days by
default (`PYN_SESSION_DAYS`). Signing in needs no role anywhere: a new account with no repository can sign in and create its own.

## Deleting an account

An account can be deleted three ways. All three end in one **purge**.

**Self-service.** `pyn account delete` (`POST /v1/account/deletion {password}`) asks for the password again, then disables the account
and schedules its purge after a **recovery window** of 30 days (`PYN_ACCOUNT_DELETION_WINDOW_DAYS`); the answer carries `purge_at`. Every status answer (including `GET /v1/account/deletion` before anything is scheduled) carries `window_days`, the effective recovery window, so a regular user sees it without admin settings.
An account with no password (external sign-in only) is deleted from a signed-in web session, which needs no password. While the
window runs the account is *pending deletion*:

- Signing in still works (`POST /v1/login`, `POST /v1/session`, external sign-in), so the owner can come back.
- The credentials of a pending account reach only `GET /v1/account/deletion` (status: `{user, pending, scheduled_at, purge_at, window_days}`),
  `POST /v1/account/deletion/restore` and `GET /v1/session` (so a web app can load the session and its CSRF token). Every other route,
  Git/SSH access included, answers `403 account_pending_deletion` with the deadline in the message.
- `pyn account restore` (`POST /v1/account/deletion/restore`) cancels the deletion and enables the account again; it is refused once
  `purge_at` has passed. `pyn account status` shows the deadline.
- An administrator's disable is not a pending deletion: that account cannot sign in (`account_disabled`) and only an administrator
  enables it.

**Administrators** delete a *disabled* account (`409 account_not_disabled` otherwise) with a reason that goes to the audit log:
`pyn admin user delete <user> --reason <text>` (`POST /v1/admin/users/{user}/delete {reason, immediately?}`) schedules the purge after
the same window and `--now` (`immediately`) purges at once. An administrator cannot delete their own account this way, and
`pyn admin user enable <user>` cancels a scheduled deletion. A service credential with `delete_accounts` may delete, and one with
`manage_accounts` may enable, accounts that are not server administrators.

An account that owns repositories, or is the only owner of an organization, cannot be deleted (`409 account_owns_resources`). The error
body carries `blockers: {repositories: ["owner/name"], organizations: ["org"]}` next to the message. The account list at
`GET /v1/admin/users` gives each disabled account's `purge_at`, and `GET /v1/admin/settings` the window and retention in days, plus how many administrators are active.

**Automatic deletion.** An account disabled for `PYN_DISABLED_ACCOUNT_RETENTION_DAYS` days (default 90, `0` turns it off) is purged
by the server. A background task runs at start and then hourly; it keeps no state of its own (schedules and disable times are in the
database), so a restart loses nothing, a pass can run twice, and an account it cannot purge is logged and tried again on the next pass.
The same pass purges accounts whose recovery window ended, drops a schedule left behind by an account that is enabled again, and
settles name reservations. Automatic purges are audited under the actor `@account-deletion`.

**What a purge does.** It deletes the account's stored avatars and removes the account's sessions, tokens, SSH keys, linked identities, invitations (those it created and those
addressed to it; the unused server invitations it created are revoked, already at [disable](joining.md), and its addresses
are cleared from [server invitations](joining.md#server-invitations-and-adding-an-account), whose records stay), memberships, team seats, per-user creation rules and [preferences](../profiles.md#preferences), and releases its email address. The server refuses (`409`) while:

- the account owns repositories, or is the only owner of an organization: `account_owns_resources`, the message lists them; transfer
  or delete each first (an organization with another owner does not block, the account just leaves it);
- the account is the last active administrator (`last_server_admin`; an administrator account is also kept while no other active
  administrator exists);
- the account is a frozen owner (`account_frozen`): unfreeze it first.

Self-service deletion is refused for the same reasons when requested. A refusal changes nothing.

**Names and history.** History and audit entries keep the user name they were written with; there is no tombstone name, and authors are
identified by account id internally. So a purged name is **reserved** and nobody can register, create, or be renamed to it
(`409 name_reserved`; registration, administrator creation, organization creation and the name picked for an external sign-in all check it):

- for 90 days after the purge, whatever the name appears in;
- after that, for as long as it appears as the author of a revision, the pusher of a commit, a person on an issue (its
  author or closer, a commenter, in its timeline or assigned) or the actor of an audit entry (the reservation then
  becomes permanent); a name found in none of these is released, by the first check that needs it or by the background task.

Because deleting an account is itself audited under the account's name (self-service) the name of anyone who deleted themself, or ever
acted on the server, stays reserved; an account an administrator removed that never acted is free again after 90 days.

Webhook events: `account.deletion_scheduled`, `account.deletion_restored` and `account.deleted` ([events](../events.md)). Audit actions
(`GET /v1/admin/audit`): `account_deletion_scheduled`, `account_deletion_restored`, `account_deleted`.

## Your email addresses

An account can hold several email addresses, and only its owner ever sees them (no other user, no organization, no public
profile; server administrators see an account's primary address in the admin account list, as before). Commits are the one
exception, and only by choice: by default they carry a [private commit address](#your-commit-email), never one of these. One is the **primary**:
the address the server uses for the account. The rules:

- **Adding** an address (`POST /v1/me/emails`) leaves it **pending**: the server sends the same `{PYN_PUBLIC_URL}/verify-email?token=...`
  link as at sign-up, valid once for 24 hours, and the web page behind it calls the same `POST /v1/register/verify {token}`
  (the answer is the account's status). Delivery goes through the same sender as sign-up (see [email delivery](joining.md#protecting-open-registration)); with no mailer
  the link is not sent anywhere. A pending address is not usable: it cannot be the primary and
  is never written anywhere. `POST /v1/me/emails/{address}/resend` mails a fresh link (`404 email_not_found` once the address is
  verified); it counts against the same per-recipient mail limit as sign-up.
- **Unique across accounts**, ignoring case (addresses are lowercased). An address another account holds, or has pending, is
  refused with `409 email_unavailable`, the one generic answer, so it never says whose address it is or whether it is
  verified. An address already on your own account is `409 email_refused`. An account holds at most 10.
- **The primary must be verified** (`PUT /v1/me/emails/{address}/primary`, `409 email_refused` otherwise). The old primary stays on
  the account as an additional verified address. The first address an account verifies becomes its primary if it has none.
- **Removing** (`DELETE /v1/me/emails/{address}`): removing the primary promotes the oldest other verified address. Where the
  server requires a verified address to sign up (open registration with `PYN_EMAIL_VERIFICATION`), the last verified address
  cannot be removed (`409 email_refused`); elsewhere it can.
- Adding, verifying, choosing and removing an address are each recorded in the server audit log
  (`email_added`, `email_verified`, `email_primary_changed`, `email_removed`), and so is a change of the
  [commit email](#your-commit-email) (`commit_email_changed`).

On the command line: `pyn account email list` (columns `PRIMARY STATUS ADDED ADDRESS`), `add <address>`, `primary <address>`,
`remove <address>`, `resend <address>`.

## Your commit email

Every account has a **private commit address**, `<account id>+<name>@users.noreply.<host>`, as on other hosts (for example
`u3f9c0d2e8a41b7c6d5e0f1a2+alice@users.noreply.pyn.example.org`). The host is that of the public URL (the address given in
first-run setup, else `PYN_PUBLIC_URL`, whose default is `http://<PYN_ADDR>`), without its port. When that host is an IP
address (the default on a server with no public URL) the domain is `users.noreply.pyn.invalid`, a reserved name that never
receives mail. The id never changes, so the address stays recognisably the account's; the name part follows a rename. Nobody
receives mail there.

The setting **keep my email private** is on by default: the commits the server records on the account's behalf (web edits,
check-ins, merges, reverts, policy changes, anything the server writes as the signed-in account) carry the private address as
author and committer email. Turning it off chooses one of the account's **verified** addresses instead (the primary when none
is named); a pending address is refused. Removing the chosen address from the account turns the setting back on, and adding
it again does not choose it again.

- `GET /v1/me/commit-email` gives `{keep_private, private_address, chosen?, address}`: `address` is what commits carry now.
- `PUT /v1/me/commit-email {keep_private, address?}` changes it and answers the same shape. `keep_private: true` with an
  `address` is `400 invalid_request`; an address the account does not hold (or no primary to default to) is `404
  email_not_found`; an unverified one is `409 email_refused`. The change is recorded in the server audit log
  (`commit_email_changed`).
- `GET /v1/me` carries `commit_email`, the address commits carry now, to every credential of the account (it is what
  history shows anyway), so the CLI can author [local commits](../workspace.md#local-commits) the same way.

Both routes need a full-scope credential, like the address routes. The setting covers only what the server writes: commits a
client builds and pushes keep the author the client wrote ([pushed commits](../commits.md#pushed-commits)), as in git. The development identity gets an account on first use, so it has a private address too; only a caller
with no account at all would get the `<name>@pyn.invalid` placeholder. Changing the setting
does not rewrite commits already recorded.

## Changing your username

`PUT /v1/me/username {username, password}` renames your account (`pyn account rename <new-name> [--yes]`), as on GitHub.
It needs the current password again (an account with none can confirm from a signed-in web session), counted like the
password check of `PUT /v1/me/password`. The name follows the [username rules](../repositories.md#addresses-and-namespaces)
and must be free: a user or organization holding it gives `409 user_exists`, and an organization name can never be taken
by renaming. Renaming organizations is not supported. An account that is [frozen](../limits.md#freezing-an-owner) cannot rename
(`403 owner_frozen`).

**Warning, shown by the CLI and the web app before the rename is confirmed.** The old name is not reserved. Anyone may take it
right away. Your repositories move to the new name and each old `old-name/repo` address keeps working, but a redirect stops,
repository by repository, as soon as someone under the old name creates a repository with the same name: that live
repository always wins over the redirect, and links and remotes using the old name then reach the new holder's repository.
Update remotes and links after renaming. The old profile address is not redirected, and neither are `@mentions` of the old name.

What follows the rename: the account id (which is how integrations should key accounts), sessions, tokens (every token
stays valid), SSH keys, memberships and roles in repositories, organizations and teams, held locks, repository ownership,
pending invitations, the namespace a fine-grained token is limited to, and your part in pull requests (author, reviewer,
review requests, threads, comments and timeline), so renaming never lets you approve your own pull request and whoever takes
the old name gets none of it. [Redirects](../repositories.md#renamed-owners-and-address-redirects) are kept per repository.
Revisions and commits keep the author name they were written with, because their hashes cover it; every history response
carries the account's name now: `author_current` on revisions, commits and stranded versions (history, tree and folder
`last_change`, push, fetch, merge and policy responses) and `actor_current` on activity and audit entries, shown by clients so one
person appears under one name across history. The CLI prints the current name and, when it differs, the written one
(`alicia (written as alice)`) in `pyn log`, `pyn show`, `pyn ls`, `pyn summary` and the audit and stranded listings. Locks show
their holder's current name. The same responses carry the holder's [public identity](../profiles.md#public-identity-in-lists). For an account that was deleted there is no current name and the last name stays. Audit logs keep
names as written. The server log records a rename as `account_renamed` with actor the old name and detail `old renamed to new`;
each repository that moved gets the same action in its own log, under the new name, with detail `owner old renamed to new`. The
`account.renamed` [event](../events/accounts.md#accountrenamed) announces it to webhooks.

A name check for a new account, an organization or a rename goes through one server function (`ensure_name_free`, with
`name_is_free` for renames), so the reservation of a deleted account's name applies to all of them.
