---
title: "Route reach and errors"
description: "Which credential kind reaches which API route, and how errors are answered."
audience: user
---

# Route reach and errors

Part of [Access](../access.md). The declared reach of every API route for each credential kind, and the shape of error responses.

## Error responses

`storage` and `history_corrupt` errors answer `500` with a generic message and their stable `code`; the detail is written to
the server log with the method and path of the request. Every other error keeps its message.

## Route reach

Every route declares which credentials it accepts, in one table (`crates/pyn-server/src/routes.rs`) that also builds the
router. The OpenAPI document publishes each declaration as `x-pyn-reach` on the operation; the LFS and tus routes are in
the table but not in the document. A handler learns who is calling only through an extractor tied to its declared reach
(`crates/pyn-server/src/caller.rs`), so it cannot read an identity without declaring what it needs. The checks inside the
core (full scope, namespace management, administrator and service scopes, per-repository permissions) stay as a second line.

| Reach (`x-pyn-reach`) | Accepts |
| --- | --- |
| `open` | everyone, in both access modes; no credential is read |
| `public` | everyone on a `public` server; on a `private` one a valid credential. No credential is read otherwise |
| `optional_sign_in` | signed out or any user credential on a `public` server; any user credential on a `private` one |
| `optional_full_scope` | like `optional_sign_in`, but a signed-in caller needs full scope: a repository-scoped or otherwise narrower token is `403 forbidden`, a service credential `403 service_credential_not_allowed` (the people directory) |
| `session` | a web session cookie only |
| `any_credential` | any user credential; the response narrows to the credential's scope |
| `full_scope` | a session, a full-scope token or the development identity |
| `full_scope_pending` | `full_scope`, also while the account is scheduled for deletion |
| `full_scope_enrolment` | `full_scope`, also an account that must set up a [second factor](sign-in.md#requiring-two-factor-authentication) and has not (the enrolment routes); every other kind refuses such an account with `403 two_factor_enrolment_required` |
| `namespace` | full scope, or a token of the caller's own account for all repositories holding `administration` write. An [agent token](tokens.md#agent-tokens) needs full access to all repositories, and then creates repositories and forks, never organizations |
| `org_scoped:<resource>:<level>` | a full-scope credential, or a token owned by the organization in the path holding the organization resource at the level; the creator's organization role still applies (see [organization and account routes](#organization-and-account-routes)). A personal token with repository `administration` write no longer reaches these routes |
| `account_scoped:<resource>:<level>` | a full-scope credential, or a token owned by the caller's own account holding the account resource at the level |
| `admin_only` | a server administrator; service credentials and [access sessions](tokens.md#administrator-access-sessions) are refused |
| `admin_session` | a server administrator on their own web session cookie: a token or the development identity is `403 web_session_required` (starting an [access session](tokens.md#administrator-access-sessions)) |
| `service:<scope>` | a server administrator, or a service credential holding the scope |
| `full_scope_or_service:<scope>` | a full-scope user (the core limits it to its own owner), or a service credential holding the scope |
| `repo_scoped:<resource>:<level>` | a signed-in credential holding the resource at the level in the named repository (see [repository routes](#repository-routes)) |
| `public_repo_read:<resource>:<level>` | like `repo_scoped`, and a public repository's reads need no credential on a `public` server; a `private` one needs a credential and answers a signed-out caller `404 repo_not_found` |
| `public_lfs_read:<resource>:<level>` | the Git LFS download routes (`POST .../info/lfs/objects/batch`, `GET .../info/lfs/objects/{oid}`): like `public_repo_read`, answered in the LFS error format, and a signed-out batch is accepted only for `operation: "download"` (an upload batch signed out is `401`); a private server answers a signed-out caller `401` |

A session or token of an account whose password is [one-time](joining.md#joining-a-server) is refused on every route with
`403 password_change_required`, whatever the reach, except `GET /v1/me` and `PUT /v1/me/password`.

### What each credential kind reaches

The same rules as a matrix, by reach and credential kind. "Session" is a web session or a sign-in token (full scope), "access session" an [administrator access session](tokens.md#administrator-access-sessions), "dev" the
development identity (full scope, administrator on its own header). A repository-scoped token is any token limited to
repositories or holding fine-grained grants; a service credential holds only `service` scopes. On a `private` server a signed-out
caller is refused wherever the table says "public servers only"; a credential that is sent must be valid on every route.

| Reach | Signed out | Session, full-scope token, dev | Repository-scoped token | Service credential | Access session |
| --- | --- | --- | --- | --- | --- |
| `open` | yes | yes | yes | yes | yes |
| `public` | public servers only | yes | yes | yes, public servers only | yes |
| `optional_sign_in` | public servers only | yes | yes (the same public answer) | no | yes, as the account |
| `optional_full_scope` | public servers only | yes | no | no | no |
| `session` | no | session cookie only | no | no | the administrator's own session, never the account's |
| `any_credential` | no | yes | yes, narrowed to its repositories (no profile fields beyond the public view) | no | yes, as the account |
| `full_scope`, `full_scope_pending`, `full_scope_enrolment`, `namespace` | no | yes | no | no | no |
| `org_scoped`, `account_scoped` | no | yes | only a token owned by that organization or account holding the grant | no | no |
| `admin_only` | no | administrators | no | no | no |
| `admin_session` | no | administrators, session cookie only | no | no | no |
| `service:<scope>` | no | administrators | no | holding the scope | no |
| `full_scope_or_service:<scope>` | no | yes | no | holding the scope | no |
| `repo_scoped` | no | yes, by role | only its repositories, holding the resource at the level | no | yes, except `members:write` and `administration:write` |
| `public_repo_read`, `public_lfs_read` | public repositories on public servers | yes, by role | its repositories by grant, other public repositories read-only | no | yes, as the account |

An [agent token](tokens.md#agent-tokens) is a repository-scoped token with three differences. Its repositories may have any owner. With
full access it holds every repository resource, and with full access to all repositories it also reaches the `namespace` routes
that create a repository or a fork; `account_scoped` and every full-scope, session, administrator and service reach refuse it always.
Its writes on `org_scoped` routes, on `members` resources, on the other `namespace` routes, and the few repository ones that delete,
manage roles or touch secrets are refused with `403 agent_not_allowed` whatever it holds: `agent_class` decides it from one list of the
writes an agent may make, so a new write route is refused to agents until it is listed, and `reach.rs` keeps its own list to prove it. And a request that writes needs the `write` level of the route's resource even where the route declares
`read`, so a read-only agent is refused on every route that writes (`403 forbidden`).

A repository-scoped token never reaches an account, organization or server-wide listing, another account's non-public profile
fields, an audit log outside its repositories, or any settings route. `GET /v1/orgs/{org}` and the organization profile are the
exceptions that answer only the public view, as do single-name profiles and avatars (an organization's name is not secret). `crates/pyn-server/tests/reach.rs` keeps this table
and the route table in step: every reach label must appear in it.

### Repository routes

A repository route declares the resource and level of the [token catalog](tokens.md#tokens) that it needs. The extractor checks it
twice, and a repository that the credential cannot see is answered `404 repo_not_found` before either:

- A fine-grained token must hold the resource at the level (`403 forbidden`, "the token needs write access to contents"). Holding
  another resource does not stand in for it: a token with only `locks` read cannot read files. A sign-in token holds every grant.
- Every credential, tokens included, must then hold the internal permission the level adds, as `permissions_of` derives it
  (contents write: `checkin`, or `restore` on the restore route; locks write: `lock`; locks admin: `force_unlock`; policy write:
  `edit_policy`; members write: `manage_users`; administration write: `manage_roles`; audit read: `view_audit`; any read of
  contents, locks, members or issues: `read`). A session, the development identity and a sign-in token have no grants to check, so only their
  role decides. Metadata read and administration read add no internal permission, so a route that needs only one of
  them is open to anyone who can see the repository.

A read of a public repository skips the grant check: any caller, signed out or with any token, may read it.

| Resource and level | Routes |
| --- | --- |
| `metadata:read` | `GET /v1/repos/{owner}/{name}`, `.../me`, `.../icon`, `.../forks` (forking itself is `POST .../forks`, a `namespace` route like creating a repository) |
| `contents:read` | usage, files, collisions, tree, summary, content, lines, the active policy (`GET policy`), history and its authors, verify, commits and their diffs, diff, snapshot, branches, tags, compare, archive, fetch, objects, merge preview, the review rule, and the LFS batch and object download (an upload batch needs `contents:write`, checked in the handler). Pull requests: reading them, and also commenting, editing, closing, reopening, reviewing, review threads, requesting reviewers and listing who can be asked, which the core then limits further ([pull requests](../pull-requests.md)) |
| `contents:write` | checkin, changesets, restore, branch create, rename and delete, tag create and delete, push, merge, opening and merging a pull request, object upload (also packed), chunk, missing and assemble, LFS object upload, verify and tus |
| `issues:read` | [issues](../issues.md), their comments and timeline, labels, milestones and the issue settings |
| `issues:write` | every issue, comment, label and milestone write, and the list of who can be assigned, all of which the core then limits by role; the issue settings need `administration:write` |
| `locks:read` | the lock lists: `.../locks`, `.../locks/summary`, the lock change stream `.../locks/events`, LFS lock list and verify |
| `locks:write` | checkout, release, renew, LFS lock create and unlock; a checkout naming `base_commit` also needs `contents:read` (`403 forbidden` otherwise), as it reads history |
| `locks:admin` | force-unlock, here or through the owner-wide forced release |
| `policy:write` | policy preview |
| `members:read` | list roles |
| `members:write` | list members, invitations and teams, and read the base role; add a member, an invitation or a team; remove or change them; set the base role; add a user (an invitation and a new user also need a full-scope credential, so no token reaches them) |
| `administration:write` | rename and change settings, delete, set and remove the icon, define roles, the usage breakdown, set the review rule, dismiss a review |
| `audit:read` | the audit log |

The listings under `members:write` and the usage breakdown are guarded at the write level because the core requires
`manage_users` and `manage_roles` for them and no read-level grant adds those. Members read lists roles only,
and administration read grants nothing yet. A token holding contents read also holds locks read, so a read-only token keeps
listing locks; a token holding only locks read lists locks and reads no files, tree or history. Policy offers write only: the
rules are `.pyn/pyn.toml`, read with `contents:read`.

### Organization and account routes

An `org_scoped` or `account_scoped` route declares the organization or account resource and level it needs.
The extractor checks the token's owner (the organization named in the path, or the caller's own account) and the grant, and the core
repeats it before the role checks, so a token of another owner or without the grant is refused with `403 forbidden` ("the token needs
write access to org_members"). A session, the development identity and a sign-in token have no grants and are decided by the
creator's role alone, as before.

| Resource and level | Routes |
| --- | --- |
| `org_members:read` | `GET /v1/orgs/{org}/members` |
| `org_members:write` | `GET /v1/orgs/{org}/invitations`, `POST /v1/orgs/{org}/members`, `PATCH` and `DELETE /v1/orgs/{org}/members/{user}`, `DELETE /v1/orgs/{org}/invitations/{user}` |
| `org_teams:read` | `GET /v1/orgs/{org}/teams`, `GET /v1/orgs/{org}/teams/{team}` |
| `org_teams:write` | create, `PATCH` and `DELETE` a team, `PUT` and `DELETE` a team member |
| `org_administration:read` | `GET /v1/orgs/{org}/repo-policy`, `GET /v1/orgs/{org}/settings`, `GET /v1/orgs/{org}/two-factor`, `GET` of the [organization webhooks](../webhooks.md#organization-webhooks) routes |
| `org_administration:write` | `PUT /v1/orgs/{org}/profile`, `PUT` and `DELETE /v1/orgs/{org}/avatar`, `DELETE /v1/orgs/{org}`, `PUT /v1/orgs/{org}/repo-policy`, `PUT` and `DELETE` its `rules/{effect}/{kind}/{subject}`, `PUT /v1/orgs/{org}/settings`, `PUT /v1/orgs/{org}/two-factor`, `POST`, `PATCH` and `DELETE` of the [organization webhooks](../webhooks.md#organization-webhooks) routes |
| `org_audit:read` | `GET /v1/orgs/{org}/audit`, `GET /v1/orgs/{org}/audit/verify` |
| `account_profile:write` | `PUT /v1/me/profile`, `PUT` and `DELETE /v1/me/avatar` |
| `account_ssh_keys:read` | `GET /v1/keys` |
| `account_ssh_keys:write` | `POST /v1/keys`, `DELETE /v1/keys/{id}` |

The organization write routes used to accept a personal token for all repositories holding repository `administration` write
(`namespace`). They now need an organization-owned token with the matching organization grant, so such
a personal token gets `403 forbidden` on them. `GET /v1/orgs/{org}/profile`, `GET /v1/orgs/{org}/avatar` and `GET /v1/orgs/{org}` stay as
they were (any credential, the public view; the caller's `role` only for a full-scope credential). `GET /v1/me/locks` stays
`any_credential`: a repository token lists the locks in its repositories, and a token holding `account_locks` read lists the creator's
locks everywhere. Accepting an organization invitation, declining one, listing one's own invitations and organizations, and creating
an organization are not organization permissions and keep their `full_scope` and `namespace` reaches.

A repository-scoped token reaches only `open`, `public`, `optional_sign_in` (single-name public profiles and avatars), `any_credential` and the repository kinds; a service
credential reaches only `open`, `public` (on a `public` server), the `service` kinds and `full_scope_or_service`. `crates/pyn-server/tests/reach.rs` checks that the table and the
document agree and calls every route with each credential kind, so a new route with no declaration, or one that a credential
reaches against its declaration, fails the build.
