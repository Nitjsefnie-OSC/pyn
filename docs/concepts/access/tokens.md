---
title: "Tokens and credentials"
description: "Access tokens, full-scope credentials, administrator access sessions and service credentials."
audience: user
---

# Tokens and credentials

Part of [Access](../access.md). Credentials for automation and administration: tokens and their grants, full-scope credentials, administrator access sessions and service credentials.

## Tokens

Tokens are modelled on GitHub's fine-grained tokens. A token is built once, for one **resource
owner**, one set of repositories and a list of per-resource permissions, and is never widened or edited afterwards; to use one
on a new repository, make a new token. It is shown once when created; only a hash is stored.

| Choice | Values |
| --- | --- |
| Name, description | a label; the description is optional |
| Resource owner | the creator's own account, or an organization the creator belongs to (`403 not_org_member` otherwise). The token acts only on what that owner owns: its repositories, and the organization or account itself |
| Expiry | an `expires_at` date, `never: true`, or neither, which means 30 days. Both together is `400 invalid_request` |
| Repository access | `public` (no repository beyond the public ones every token can read), `all` (every repository the owner has now and later) or `selected` (the listed `repos`, each owned by the owner) |
| Permissions | a list of `{resource, level}`: repository, organization and account resources, each only where the owner fits (see below) |

**Repository permissions** apply to the token's repositories. Each is `read` or `write` (write includes read); `locks` also has `admin`
(includes write); `policy` has no read level (`400 invalid_request`). Metadata read is required with `all` or `selected` and is added
when left out; `public` takes no repository permissions (`400 invalid_request`), and `all` or `selected` need at least one beyond metadata.

| Resource | Read | Write | Admin | Internal permissions |
| --- | --- | --- | --- | --- |
| `metadata` | repository info and the caller's own role | (none) | | none by itself |
| `contents` | clone, fetch, read files and history | check in, restore | | read; checkin and restore |
| `locks` | list locks | take and release one's own locks | force-unlock another person's lock | read; lock; force_unlock |
| `policy` | (none) | edit the rules (`.pyn/pyn.toml`) | | edit_policy |
| `members` | list roles | list members, teams and invitations; add and remove members, change roles | | read; manage_users |
| `administration` | (none yet) | rename, delete, define roles, the usage breakdown | | manage_roles |
| `audit` | read the repository audit log | (none) | | view_audit |
| `issues` | read [issues](../issues.md), internal ones too | open, comment, edit, label, assign and manage milestones, as the role allows | | read |

A server of v0.4.8 cannot read a token that was given `issues`: the token fails there, and so does listing its owner's tokens.
This matters only while v0.4.8 runs beside a newer release, or after going back to it.

Which resource and level each repository route needs is in [repository routes](route-reach.md#repository-routes).

**Organization permissions** are for a token whose resource owner is an organization. Their wire names carry an `org_` prefix so
they never clash with the repository resources of the same topic.

| Resource | Read | Write |
| --- | --- | --- |
| `org_members` | list members | list invitations; invite, change a role, remove a member, cancel an invitation |
| `org_teams` | list and get teams | create, edit and delete teams, add and remove their members |
| `org_administration` | read the repository-creation policy, the organization's repository settings, the [two-factor requirement](sign-in.md#requiring-two-factor-authentication) and the [organization webhooks](../webhooks.md#organization-webhooks) | edit the profile and avatar, change the creation policy and its rules, change the repository settings and the two-factor requirement, manage the organization webhooks, delete the organization |
| `org_audit` | read the organization audit log | (none) |

**Account permissions** are for a token whose resource owner is the creator's own account. Their names carry an `account_` prefix.

| Resource | Read | Write |
| --- | --- | --- |
| `account_profile` | (none) | edit the profile and avatar |
| `account_ssh_keys` | list the account's keys | add and remove its keys |
| `account_locks` | list one's locks across repositories (`GET /v1/me/locks`) | (none) |

Creation rules for these, all with existing error codes:

- Organization resources are accepted only when the owner is an organization the creator belongs to, account resources only when
  the owner is the creator's own account (`400 invalid_request` otherwise). Repository resources need repository access `all` or
  `selected`; organization and account resources go with any repository access, `public` included, and then no metadata read is added.
- `org_audit` and `account_locks` take `read` only; `account_profile` takes `write` only (`read` is `400 invalid_request`, as for `policy`); every other one takes `read` or `write` (`400 invalid_request` for a higher level).
- An organization grant must add something the creator holds in that organization. Listing members or teams (`read` of `org_members` or
  `org_teams`) is open to any member; everything else (every write, `org_administration` read, `org_audit` read) needs an owner, so a
  member who is not an owner is refused (`403 not_org_owner`). Listing invitations is owner-only in the core and so needs
  `org_members` write; `org_members` read lists members only. An account grant is always held by its own account.

Deleting an organization revokes the tokens others made for it. An organization token is tied to that organization's
account, not its name: a later organization or account of the same name is another one. Upgrading from v0.4.7 revokes
organization tokens whose organization is gone, or is younger than the token.

At use time an organization token acts with the intersection of its grants and its creator's current organization role, as a
repository token does with the repository role: demoting an owner to member makes an `org_teams` write token answer `403 not_org_owner`
on its next use, while reads that a member may make keep working. A token owned by one organization, or by an account, is refused on
another owner's routes (`403 forbidden`). `account_ssh_keys` reaches the account's own keys only, never another member's through
`manage_users`. `account_locks` read lists the creator's locks in every repository the creator can read, not only a token's
repositories, which is what the permission is for; a repository token keeps seeing its own repositories' locks.

A token never gets, whatever it holds: creating or revoking tokens, the password, external identities, two-factor factors, account
deletion, the hidden fields of the people directory, server administration, and creating an organization (that keeps the `namespace`
reach). Those routes stay `full_scope`, `admin_only` or `namespace`.

The server turns the grants into the nine [permissions](roles.md#permissions-and-roles) with one mapping and keeps the grants as the
record of what the token may do. A token authenticates with the **intersection** of those permissions and its creator's
current role in the repository the request is for, so demoting the creator narrows their tokens, and a revoked token stops
working at once. A token never holds more than its creator: each grant must add something the creator holds in every selected
repository, and the role cuts off the rest at use time (contents `write` carries both check-in and restore, so a writer's
token checks in but cannot restore). A token used on a repository it does not cover (another owner's, or outside `selected`)
is told the repository does not exist (`404 repo_not_found`); on a public one it holds `read` only. A token can rename or delete a
repository, or create repositories and organizations, only when it is a token of its own account for all repositories and holds
`administration` write. A listed token names only the `selected` repositories the caller may still see; one it has lost access
to is left out, under its old or new name. Tokens are meant for automation and CI; [OpenID Connect](../external-sign-in.md) is for signing people in
(and, once the SSH transport arrives, [SSH keys](sign-in.md#ssh-keys)), and resolves to the same users and permissions.

A token for `all` repositories is also refused at creation (`403 forbidden`) when, for one of its grants, the creator holds none of the
permissions the grant adds in any repository the owner has now: a token that could never do anything is an error, not a silent
success. The account itself, and an owner of the organization, need no repository yet, since they hold everything in those to
come. The refusal names the permission and the resource owner. It is a convenience; the intersection at use time is what keeps a token
within its creator. A member whose role is only in repository X therefore cannot select Y (a repository they
cannot see is `404 repo_not_found`, as everywhere), and an `all` token of theirs acts only in X, only up to their role there, and
answers any other repository as a missing one.

A creator's own account is the usual owner, which means a collaborator's token cannot reach a repository somebody else owns; a
collaborator works with a sign-in token or an organization-owned repository.

**Sign-in tokens** (`pyn login`, `sign_in: true` in the listing) are not fine-grained tokens. They keep reaching every repository
the account belongs to, whoever owns it, with every permission, and stay [full-scope credentials](#full-scope-credentials).

```bash
pyn token create ci --permissions contents:write,locks:write --repos alice/game --expires-days 30
pyn token create teams --permissions org_teams:write,org_members:read --owner acme --expires 2027-06-30
pyn token create keys --permissions account_ssh_keys:write --never
pyn token list
pyn token revoke <id>
```

`pyn token create` takes the choices above as flags, and a token cannot be edited afterwards:

| Flag | Meaning |
| --- | --- |
| `--permissions` | comma-separated `resource:level` grants, such as `contents:write`, `locks:admin`, `org_members:read` or `account_ssh_keys:write` (required) |
| `--owner` | the resource owner: your own account by default, or an organization you belong to; taken from `--repos` when those are given |
| `--access` | `public`, `all` or `selected`. Without it, `selected` when `--repos` is given or a repository resource is granted, `public` otherwise |
| `--repos` | the repositories (`owner/name`, one owner) of a `selected` token; the current repository by default |
| `--expires-days`, `--expires`, `--never` | expire after N days, at the end of a UTC date (`YYYY-MM-DD`), or not at all; 30 days when none is given |

The CLI checks the grammar (resources, levels, the access and owner fit, the expiry) to fail early with a clear message; the server
checks everything again and is the authority, including what the creator may grant. `pyn token list` shows each token's owner,
expiry, repository access (`selected:` then its repositories) and grants, and the secret is printed once, when it is created. The API takes the
grants directly:

```json
POST /v1/tokens
{
  "name": "ci",
  "description": "builds",
  "owner": "alice",
  "expires_at": null,
  "never": false,
  "repository_access": {"mode": "selected", "repos": ["alice/game"]},
  "permissions": [{"resource": "contents", "level": "write"}, {"resource": "locks", "level": "write"}]
}
```

`GET /v1/tokens` returns the same fields plus `user` (the creator) and `sign_in`.

## Agent tokens

For a walk-through, see [work with coding agents](../../guides/work-with-coding-agents.md).

An **agent token** is for a coding agent, script or bot that works beside you. It is created with `agent: true`, its name is the
agent's name, and **the locks it takes are its own**: another agent of yours is refused like anyone else, and so are you until
the lock is released or you take it over ([agents and locks](../README.md#agents-and-locks)). Without `agent` nothing changes: the
locks of every other credential (a session, a sign-in token, an ordinary token) are yours.

```json
POST /v1/tokens
{
  "name": "agent-1",
  "agent": true,
  "repository_access": {"mode": "selected", "repos": ["alice/game", "studio/arena"]},
  "permissions": [{"resource": "contents", "level": "write"}, {"resource": "locks", "level": "write"}]
}
```

| Choice | Values |
| --- | --- |
| Name | unique among your working agent tokens, ignoring case (`409 agent_token_exists`); free again once that token is revoked or has expired. Control characters and surrounding spaces are refused |
| Repository access | `selected` (at least one) or `all` (every repository you can use, now and later). Both reach across owners: your own, your organizations', and other people's you collaborate on. `public` is refused, and so is an `owner`: an agent token has no resource owner |
| Permissions | any **repository permissions** of the table above, or `full_access: true` and no list. Organization and account permissions are refused |
| Expiry | as for every token: 30 days unless told otherwise |

Each wrong choice is `400 invalid_request`. A chosen repository must be one you have a role in, and each permission must add
something you hold in at least one of them.

**You are the ceiling.** On every request, and for each repository on its own, the agent may do what it was given *and* you may do
there at that moment. With write in one repository and read in another, an agent given `contents:write` writes to the first and
reads the second. When you lose a role, your agents lose it at once.

**Read only** means no permission at `write`. Such an agent changes nothing anywhere: where a route asks other callers only to
read (a comment, a review or a reopening of a pull request), an agent needs `write` on that resource.

**Full access** is everything you may do in its repositories, except what is listed under *Never* below. With `all` repositories it also
creates repositories and forks. Give it on purpose: an agent with full access, `locks:admin` or `policy:write` can get around other
people's locks as far as you can. A forced unlock by an agent is an ordinary one, with a reason and an audit entry under your name.

**Settings.** An agent changes a repository's ordinary settings only when it was given `administration: write` (custom access) or
full access, and only as far as you may: description, links and topics, merge and branch settings, the default branch, lock and lease
limits, the read-only default, the icon and webhooks. Read only and read and write do not include them.

**Never, whatever it was granted** (`403 agent_not_allowed`, "the person has to do it"): deleting, transferring, renaming or
archiving a repository, or changing who can see it (a `PATCH` of the repository that carries a `name` or `visibility` is refused
whole); leaving, deleting, renaming, transferring or changing an organization, and creating, joining or declining one; people,
roles, teams, invitations and grants; credentials and secrets (tokens and agents, SSH keys, webhook secrets, service credentials);
owner limits; the password, two-factor factors, linked identities, the profile and account settings, deleting the account,
administrator sessions, server administration, adding accounts and invitation codes. The refusal comes before the route's own
checks, from one table of write routes ([route reach](route-reach.md)) in which every route is classified. An agent token is never a
[full-scope credential](#full-scope-credentials).

**An organization can refuse agents.** Its owners turn `agent_tokens` off in the [organization settings](../repositories.md#organization-settings)
(`pyn org settings set <org> --agent-tokens off`). An agent token is then refused with `403 agent_tokens_blocked`
on everything the organization owns, over routes and git, and a push or lock under way is whole before the change or refused. Two
exceptions: in a public repository it still reads what anyone reads (every write, a comment or a fork included, is refused), and a
private repository where its person holds no role answers as a name that does not exist. The agents' locks there are released in the
same step, as a lapsed lease would be. No agent can change the setting, and nobody is told who uses agents.

**When it ends.** Revoking an agent token releases its locks in the same step, as if you had released each by hand: a `lock.released`
event and an entry in the repository's log under your name. Every other way it stops working releases them as a lapsed lease does,
with a `lock.expired` event and no entry in anyone's log: the token running out, the sweep, disabling or deleting the account, ending
all credentials on the server, and a host recovery of the account. A push under way at that moment either lands before the locks go
or is refused (`401 unauthenticated`). No lease lasts longer than the token that holds it, whoever renews it.

A server that makes agent tokens has `agent_tokens: true` in `GET /v1/capabilities`. An older one ignores `agent` and would make an
ordinary token, so a client checks first.

**Who knows.** Nobody but you. `GET /v1/tokens` lists your agent tokens with `agent: true` and the grants or `full_access`; every
other listing leaves them out, administrators' included, and revoking one that is not yours reads as `404 token_not_found`. Creating
and revoking one is written to your account's security log alone, never to a repository, organization or server log. What an agent
does is logged, shown and sent as events exactly as your own action, with no mark of a credential. Commits, history and pull requests
are yours and say nothing about an agent. An administrator can still end agents without seeing them: disabling the account and
revoking all its credentials cover them, and the counts they report are of ordinary tokens only. When one ends other than by your
revoking it, its locks are released as when a lease lapses: a `lock.expired` event and no entry in anyone's log. The server's process log leaves out its
creation and revocation. `GET /v1/me` with an agent token describes it in `credential.agent` (`id`, `name`, `repository_access`,
`permissions` or `full_access`, `expires_at`).

**On the command line.** `pyn token create agent-1 --agent --repos alice/game,studio/arena` (or `--all-repos`; the current repository
by default) makes a **read-only** agent. `--read-write` gives it `contents:write` and `locks:write`, `--permissions` the
repository permissions of other tokens, and `--full-access` everything its person may do in the daily work on its repositories. At most
one of the three; more is a usage error. `--full-access` prints what it means and asks, or needs `--yes` without a terminal
(`confirmation_required`). The secret is printed alone on standard output. A server without `agent_tokens` in its capabilities is
refused (`agent_tokens_unsupported`). `pyn token list` has a `KIND` column, `pyn whoami` run as an agent says so with its
repositories and access, and a read-only agent is refused by `lock`, `unlock` and `push` before anything is sent
(`agent_read_only`). `pyn lock --take-over <path>` takes a lock from your own agent; `pyn unlock <path>` releases it. In an
organization that blocks agent tokens the server answers `agent_tokens_blocked`, and for what only a person may do,
`agent_not_allowed`; the CLI says so.

## Full-scope credentials

Account management is limited to a full-scope credential: a web session or a sign-in token from `pyn login`. A fine-grained
token is never full-scope, even one for every repository holding every grant. It covers tokens (create, list, revoke), the
password, [two-factor](sign-in.md#two-factor-authentication) factors, linking or unlinking an external identity, creating an account with `POST /v1/repos/{owner}/{name}/users`, and creating an invitation. A fine-grained token is refused with `403 forbidden`; it keeps working for its own scope. SSH keys, the profile and avatar, and the
organization routes of the [organization and account permissions](#tokens) are the exception: a token holding the matching grant reaches them. A sign-in token cannot create a token that
outlives it: the new token's expiry is capped at its own (so `never` from a sign-in token lasts as long as the sign-in does), and a
web session may create any token its owner could.

Two reads follow the same rule. `GET /v1/account/deletion` (the deletion status) needs a full-scope credential, like scheduling and
restoring a deletion (a pending account's own session and sign-in tokens are full-scope, so they still reach it). `GET /v1/me` is open
to every credential because a CI token may ask who it is, but a narrower one gets only the account name and id and the public profile
view, never the owner's hidden fields, visibility settings or `has_password` ([profiles](../profiles.md)).

A service that signs its own users in through `GET /v1/me` must check what they presented: `credential` is `{kind,
full_scope}`, with `kind` one of `session`, `access_session`, `token` or `development` (a server with development auth).
`full_scope` is true for a web session, a sign-in token and the development identity, and false for a fine-grained token
and an access session. Require it before an account-level action; treat a response without `credential` (an older server)
as not full scope.

A fine-grained token may still read any public repository, but it learns nothing of the owner's standing outside its grant:
the `role` on `GET /v1/repos/{owner}/{name}`, `GET /v1/explore/repos` and `GET /v1/users/{user}` is absent for a repository the
token does not name (as for a stranger), the `role` on `GET /v1/orgs/{org}` is absent unless the credential is full-scope (the lookup itself still
succeeds), and `GET /v1/me/locks` lists only locks in the token's repositories, those of a private one only with `locks:read`
(or the `account_locks` grant).

The organization-wide reads need the same credential, because they expose data beyond one repository: the organization list
(`GET /v1/orgs`, `GET /v1/me/orgs`), and members, audit log, teams and the repository-creation policy, which a token owned by the
organization reaches only with the matching `org_*` read grant. Any other token or a service credential is refused (`403`). A team's `repos` hold only repositories the caller could open (public ones, or any in which they hold a
role), so a member never learns the name of a private repository they cannot see.

The owner-level reads of [limits, usage and freeze](../limits.md#seeing-limits-and-usage) (`GET /v1/owners/{owner}/limits`,
`/usage` and `/freeze`) need it too: they are account-level, and the usage report names every repository of the owner. A
narrower token gets `403 forbidden`; a service credential keeps its `manage_limits` and `manage_freeze` scopes.

## Administrator access sessions

An administrator sometimes has to see what an account sees: a repository with an inappropriate name, tooling its owner keeps
private. By default an administrator sees what any other viewer sees ([profiles](../profiles.md)); an **access session** is
the one way in, modelled on GitHub Enterprise Server's impersonation and not covert: the account is told
and every use is audited. It is a distinct credential kind, never a standing grant, and it exists only in the web app: the
server sets it as a cookie that no script and no other client can read or send as a token.

| | |
| --- | --- |
| Start | `POST /v1/admin/users/{user}/access-sessions {reason, notes?}`, from the web app. Server administrators on their own web session only, with the CSRF header: a token or the development identity is `403 web_session_required`, and service credentials and access sessions are refused. There is no CLI command. `201` with `{csrf_token, info}`; the credential is set as the `pyn_access_session` cookie (HttpOnly, SameSite=Lax, Secure over HTTPS) and is never in a body. It is stored only as a hash |
| Using it | the browser sends both cookies, and the server then answers as the account. The access cookie works only beside the web session that started it, and as `Authorization: Bearer` it is `401 unauthenticated`. `GET /v1/me` reports it in `access_session` (`id`, `admin`, `reason`, `notes`, `started_at`, `expires_at`, `csrf_token`); `GET /v1/session` stays the administrator's own |
| CSRF token | each access session has its own, returned by the start and in `access_session.csrf_token`. While the access cookie is held, a write needs that token in `X-Pyn-CSRF`; the web session's token is `403 csrf_failed`. A request carrying an access session's token without its cookie (read or write) is `403 access_session_ended`, never answered as the administrator. Leaving and signing out also accept the web session's token |
| Several tabs | the cookies are shared by every tab, so a read from a tab that does not send the token is answered as whoever the browser is at that moment: a tab opened before the start reads as the account, and one still showing the account reads as the administrator once the session is left. A web app reloads its other tabs when a session starts or stops |
| Leaving | `DELETE /v1/session/access` ends it, clears the cookie and leaves the administrator signed in. Signing out ends both, and signing in again (password, passkey or an external provider) ends it |
| Once over | requests carrying the cookie are `403 access_session_ended` until `DELETE /v1/session/access` clears it |
| Reason | chosen for each session from `abuse_report`, `security_incident`, `support_request`, `legal_request` or `other`; `other` needs `notes` (at most 500 characters). Notes are optional otherwise. `400 invalid_request` for anything else |
| Length | one hour, fixed at start. Using the session never extends it and nothing renews it: a further session is a new start with its own reason, and its own notification |
| End | `POST /v1/admin/access-sessions/{id}/end` (`pyn admin access-session end <id>`): any server administrator may end any session, at once. A session that ran out stops working at `expires_at` without anyone acting, and one whose web session was signed out, revoked or expired stops with it |
| List | `GET /v1/admin/access-sessions?user=&limit=` (`pyn admin access-session list`): newest first, each with the routes it called |
| Who | the target must be an active user account (`404 user_not_found`, `403 account_inactive`), never the administrator's own (`400`). One administrator may act as another: the two are the actor and the target, and there is no separate approval step |
| Stops early | for good when the administrator's web session ends (which disabling the administrator does). While the administrator is no longer a server administrator (`403 access_session_ended`) or the account is no longer active (disabled, scheduled for deletion: `403`), it is refused, and works again if that is undone before the hour is over |

### What a session reaches

A session carries the same access as the account where the account's repositories are concerned (GitHub's model: read and
act). It is not read-only. Everything that manages the account itself, access to it, or the server is refused with `403
access_session_not_allowed`, because a session must neither outlast itself nor widen. The rule is an allowlist by [route reach](route-reach.md#route-reach):
a reach the session is not listed for refuses it, so a new route is closed to sessions until it is declared otherwise.

| Reach | An access session |
| --- | --- |
| `open`, `public`, `optional_sign_in` | reaches them, as the account (the account's private repositories and fields, where the route narrows by viewer) |
| `any_credential` | reaches them, as the account: `GET /v1/me` (without the security fields, below), the repository list, `/v1/me/locks`, an organization lookup, and the [owner-wide lock list and forced release](../README.md#across-an-owners-repositories), which check each repository's own grant |
| `repo_scoped`, `public_repo_read`, `public_lfs_read` | reach them as the account's role allows: files, history, locks, check-in and restore, branches, policy and audit where the role holds the permission. Refused: `members:write` and `administration:write` (adding or changing members, invitations, teams, the base role and roles, renaming or deleting the repository, the usage breakdown), because they decide who can reach a repository afterwards or whether it exists; creating accounts and invitations in a repository is also refused (full scope) |
| `optional_full_scope` | refused: the people directory is not for a narrower credential |
| `session` | answers with the administrator's own web session (user, CSRF token, expiry); nothing of the account's |
| `full_scope`, `full_scope_pending`, `full_scope_enrolment`, `namespace` | refused. These are the account's own credentials and standing: tokens, SSH keys, [passwords](accounts.md#accounts-and-signing-in), [two-factor](sign-in.md#two-factor-authentication) and passkeys, emails and username, [deleting the account](accounts.md#deleting-an-account), creating and forking repositories and creating organizations, accepting invitations, the account's own sessions, sign-in identities and preferences |
| `org_scoped`, `account_scoped` | refused: organization administration (members, teams, settings, repository policy, audit) and the account's own profile, avatar and SSH keys. The account's role in an organization still applies to the organization's repositories through the repository routes |
| `admin_only`, `admin_session`, `service:*`, `full_scope_or_service:*` | refused, whether or not the account is an administrator: a session never administers the server, starts another session, changes the freeze or limits of an owner, or reads the server audit log |

**No security side.** A session neither changes nor sees how the account is secured. Passwords, emails, two-factor,
passkeys, recovery state, SSH keys, tokens, sign-in identities, web sessions and the account's own list of access sessions
are all `403 access_session_not_allowed`, reads included. `GET /v1/me` leaves out `has_password`, `two_factor_required`,
`commit_email` and the profile's visibility settings, and reports `password_change_required` as false. A web app hides
the security settings pages during a session.

Each refusal is one of: managing credentials (a session could mint one and keep access after it ends), managing who may
reach a repository (the same), changing the account's identity or recovery (lockout), or acting as the account in the
server's administration (the administrator already has that with their own credential, which is audited under their own name).
Two-factor is not asked of the account for a session: the administrator proved theirs to start it, and a requirement the
account has not met yet does not apply to the administrator.

**Frozen owner.** A session on a [frozen](../limits.md#freezing-an-owner) account is allowed, because reading is the point: it
reads what the owner's members read and every write under the owner is refused `owner_frozen`, exactly as for the account. A
session cannot lift or change the freeze (administrator route). **Organizations.** The account's memberships and team roles apply as
they do for the account, so the session reads and works in the organization's repositories by the account's role, and no
further; it cannot administer the organization, and a frozen organization is frozen for it. **Scoped credentials**
([tokens](#tokens)). A session is not a token and holds no grants: it has the account's full role reach, not that of a
fine-grained token the account also holds, and it never reads, lists, creates or revokes the account's tokens. The account's
tokens are untouched and keep working as before while a session runs and after it ends.

### The record

- **Server audit log**: `access_session_started` (reason, notes, expiry), `access_session_reached` and
  `access_session_ended` ([audit](audit.md#audit)), with the administrator as actor.
- **Account security log**: the same events, in a second hash-chained log kept for the affected account, keyed by its
  stable account id so a rename keeps it (`@account:<id>`). It is the same append-only chain as the others, so a break is
  detectable ([integrity](../integrity.md)). Today it holds access sessions; it is where later account security events can go.
- **What was reached**: every request of a session is counted by method and route template (never a body), and the *first*
  call to each method, route and repository (`owner/name` for a repository route) writes one `access_session_reached` entry,
  as does the first refused call to a route (`refused:`). Later calls only add to the count, so a script cannot flood the
  logs. At most 200 distinct entries are itemised per session; the rest are counted under one `(further routes)` entry. The end
  entry carries the total (`N requests over M routes`). A call that cannot be recorded is not served. What the session *does* is
  recorded under the account, whose access it is, with the administrator beside it (below). An expired session is recorded as ended, at its expiry time, by a
  sweep that runs every minute and by any read of the sessions.
- **Acting administrator**: every audit event and [lock webhook event](../events/locks.md#lock-events) a session produces carries
  `acting_admin`, the administrator's name, next to `actor` (the account). It appears in the repository's audit log
  (`GET /v1/repos/{owner}/{name}/audit`, and `pyn audit` as `alice (as administrator root)`), in the `acting_admin` field of the structured audit line
  ([configuration](../../configuration.md#log-fields)), and in `lock.acquired`, `lock.released` and `lock.forced`. It is part of the event's
  hash, so it cannot be added, changed or removed without breaking the chain ([integrity](../integrity.md)).
  An ordinary request has no field at all, not a null one, and hashes exactly as before. Which routes a session reaches is
  fixed by the table above, so the audited writes it can make are the repository ones: check-out, release, check-in, restore,
  force unlock, deletions, policy changes and the conversions they cause, and branch create, rename, delete and merge. Everything that
  would audit under another scope (members, tokens, organizations, the account) is refused to a session. A client shows such an entry
  as the account, "as administrator `acting_admin` in an access session".
- **Notification**: `GET /v1/me/access-sessions` lists every access session on the signed-in account, newest first, with the
  administrator, reason, notes, times, state (`active`, `ended`, `expired`) and the routes it called. It cannot be turned off or
  dismissed: there is no setting, and no route that edits or deletes an entry, so a session started on an account always
  appears there, including one that has ended. It needs a full-scope credential and is refused to a session. No email is sent for an
  access session. A web app
  shows a banner while a session is `active`, and the list as the account's security history.

## Service credentials

A service credential lets a trusted external service administer a server without being a person. A server
administrator creates it with a unique name and a list of scopes; it has no account, no password, no tokens and no
repository roles, so it cannot sign in, appears in no member list and cannot read or change repository content. Its
secret (`pyns_<id>_<secret>`) is shown once and only a hash is stored. Revoking it ends it at once; the revoked record
stays listed and its name is never reused.

| Scope | Allows |
| --- | --- |
| `manage_accounts` | list accounts, and approve, disable and enable those that are not server administrators (`/v1/admin/users*`) |
| `delete_accounts` | delete a disabled account that is not a server administrator, at once or after the recovery window (`POST /v1/admin/users/{user}/delete`) |
| `manage_organizations` | create an organization for an existing user who is not an administrator and delete an empty one (`/v1/admin/orgs*`) |
| `manage_limits` | set per-owner [limits](../limits.md) and read any owner's limits and usage (`/v1/admin/limits`, `/v1/admin/owners/{owner}/limits`, `/v1/owners/{owner}/limits`, `/v1/owners/{owner}/usage`), manage [resource owners](../limits.md#resource-owners) (`/v1/admin/resource-owners*`) and set a repository's storage cap (`PUT /v1/repos/{owner}/{name}/storage-cap`) |
| `manage_freeze` | [freeze](../limits.md#freezing-an-owner) and unfreeze an owner, and read any owner's frozen state (`/v1/admin/owners/{owner}/freeze`, `/v1/owners/{owner}/freeze`); [restrict a repository](roles.md#restricting-a-repository) and lift it (`/v1/admin/repos/{owner}/{name}/restriction`) |
| `manage_webhooks` | create, change and delete [webhook subscriptions](../webhooks.md) and rotate their secrets (`/v1/admin/webhooks*`) |

Scope names are only ever added, and a credential holds exactly the scopes it was given. Server administrators pass every
scope check. A credential is accepted only on the routes its scopes cover (the ones in the table above) and the [open routes](route-reach.md#route-reach). A route
reserved for server administrators answers it `403 server_admin_required` (so it can neither manage service credentials nor
read the server log), a route of another scope `403 service_scope_required`, and a route for people
`403 service_credential_not_allowed`.

Creating and revoking a credential, and every action taken with one, go to the [server audit log](joining.md#protecting-open-registration)
with the actor `@service:<name>`; organization actions also appear in that organization's log.

| Route | Notes |
| --- | --- |
| `POST /v1/admin/service-credentials` | `{name, scopes, expires_at?, allowed_sources?, rate_limit_per_minute?}` gives `201 {secret, info}`; `400 invalid_request` for a bad name, no scope, an unknown scope, an expiry not in the future, a malformed range or a rate limit below 1; `409 service_credential_exists` |
| `GET /v1/admin/service-credentials` | `[{name, scopes, created_by, created_at, revoked_at, last_used_at, last_used_from, expires_at, allowed_sources, rate_limit_per_minute}]`, oldest first |
| `DELETE /v1/admin/service-credentials/{name}` | `204`; `404 service_credential_not_found` |
| `POST /v1/admin/orgs` | `{name, owner}` gives `201`; the owner must be an existing active user (`404 user_not_found`); `409 user_exists` |
| `DELETE /v1/admin/orgs/{org}` | `204`; `404 org_not_found`, `409 org_not_empty` |

No scope lets a credential change a server administrator's account or namespace. Each of these answers
`403 server_admin_required` and changes nothing:

- approving, disabling, enabling or deleting an administrator;
- creating an organization owned by an administrator;
- freezing or unfreezing an administrator, and restricting a repository under one or lifting the restriction;
- changing an administrator's limits or the storage cap of a repository under one;
- changing a [resource owner](../limits.md#resource-owners) that has an administrator in it (its limit or its members),
  and moving an administrator into or out of any.

Reading stays allowed: a credential with the matching scope still sees administrators in the account list, their limits,
usage, freeze state and repository restrictions. An organization is its own namespace, so one that an administrator
belongs to is managed like any other.

The server settings (`GET /v1/admin/settings`) and the test email (`POST /v1/admin/email/test`)
are for server administrators only, and answer a credential `403 server_admin_required`.

`manage_accounts` credentials created before `delete_accounts` existed no longer delete accounts (neither at once nor
scheduled), read the settings or send the test email, and are not given the new scope. Their other actions on accounts that
are not administrators are unchanged. Scopes are fixed at creation, so a service that deletes accounts needs a new
credential.

A credential missing the scope gets `403 service_scope_required`; a revoked, expired or unknown one gets `401 unauthenticated`.

### Blast radius of each scope

A service credential has no repository access and no account, but each scope is a lever over everyone on the server. Grant
the fewest scopes a service needs, and use one credential per service so a leak is revoked on its own.

| Scope | What an attacker holding the secret can do |
| --- | --- |
| `manage_accounts` | list every account with its email and status, approve pending accounts, and disable any account that is not an administrator, locking its owner out until it is enabled again, or enable one. It cannot set a password, sign in as anyone, or grant the administrator flag |
| `delete_accounts` | permanently delete any disabled account that is not an administrator and owns nothing. On its own it cannot disable an account first |
| `manage_organizations` | create an organization owned by any existing active user who is not an administrator, which is how a squatted name or a surprise owner appears, and delete an organization that owns no repositories. It cannot touch an organization's content or members |
| `manage_limits` | read every owner's limits and usage (the usage report names every repository and its size) and lift or lower the limits of any owner that is not an administrator, which removes a quota meant to bound storage and cost, or starves an owner |
| `manage_freeze` | freeze any owner that is not an administrator read-only (a denial of service against that owner's writes) or lift a freeze the operator set, and read any owner's frozen state; disable any repository outside an administrator's namespace or make it read-only, or lift such a restriction |
| `manage_webhooks` | create subscriptions that send events to a host the attacker picks (limited by `PYN_WEBHOOKS_ALLOWED_HOSTS` when set, and never to private addresses), read what they carry, rotate or delete subscriptions and so cut a legitimate integration off |

None of the scopes reads file content, or reads or writes the server audit log and the credential list. Every use is
logged under `@service:<name>`.

### Hardening a service credential

All of these are optional at creation and none changes a credential that already exists. They are checked on the server
for every request, after the secret itself.

| Control | Behaviour |
| --- | --- |
| Expiry | `expires_at` is an absolute RFC 3339 time that must be in the future; from that instant the credential is refused with `401 unauthenticated`. An expired credential stays in the listing with its `expires_at` (the CLI shows `expired`); it is not revoked and cannot be extended, so make a new one (rotation in place is tracked separately) |
| Source restriction | `allowed_sources` lists addresses or CIDR blocks, IPv4 or IPv6, at most 64 (`10.0.0.0/8`, `192.0.2.7`, `2001:db8::/32`), stored in canonical form. A request from another address is refused with `401 unauthenticated`. A restricted credential is also refused when the server cannot tell the address, so it fails closed. Empty or omitted allows any address |
| Rate limit | A credential may make `rate_limit_per_minute` requests a minute (a fixed window, like the other [rate limits](joining.md#protecting-open-registration)); the next gets `429 too_many_attempts` with `Retry-After`. Without its own value the server default applies, `PYN_RATE_SERVICE_CREDENTIAL` (default `0`: no limit). Requests refused for their source do not count, so a thief elsewhere cannot use up the real service's allowance |
| Last use | The listing shows `last_used_at` and `last_used_from`, the address of the last accepted request (absent when the address is unknown). A request from the same address is recorded at most once a minute, so `last_used_at` can be up to a minute behind; a change of address is recorded at once. A token's `last_used_at` can likewise be up to a minute behind |
| Audit | A refused request of an identified credential (revoked, expired, from a disallowed source, a missing scope, or a route a service credential cannot reach) adds a `service_credential_refused` entry to the server audit log with actor `@service:<name>`, the reason and the address. It never contains the secret. A wrong or unknown secret identifies nobody and is not logged, and rate-limit refusals are not logged either, so a flood cannot fill the log |

The address is the one used for every other rate limit: the connection's peer, or, when that peer is listed in
`PYN_TRUSTED_PROXY_ADDRESSES`, the first `X-Forwarded-For` entry from the right that is not itself listed. Set `allowed_sources`
(`--allow-from`) with that setting in mind: list only your proxies in it, and never a range the service or other clients call from,
because a listed address is taken for a proxy and its header is believed.

### Recommended deployment

A service that calls the API with a service credential should reach the server over a private network path, so that
traffic never needs the API to be reachable from the internet:

- Give the service its own address range (a private network, VPN or peering link) and set `allowed_sources` to exactly
  that range; if the server sits behind a reverse proxy, list the proxy in `PYN_TRUSTED_PROXY_ADDRESSES`.
- Expose `/v1/admin/*` only on that path where the proxy can route it separately, and keep TLS on the link.
- One credential per service and per environment, only the scopes it uses, an `expires_at` (a quarter or a year) with a
  reminder to replace it, and a `rate_limit_per_minute` a little above its real peak.
- Store the secret in the service's secret manager, never in a repository or a log, and revoke it at the first sign of a leak.
- Watch `service_credential_refused` entries and `last_used_from` for use from an address that is not the service's.
