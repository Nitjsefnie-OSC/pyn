---
title: "Roles and permissions"
description: "Permissions, roles, the effective role in a repository, the lock rule and restricting a repository."
audience: user
---

# Roles and permissions

Part of [Access](../access.md). Who may do what in a repository: permissions, roles and how the effective role is decided.

## Permissions and roles

| Permission | Allows |
| --- | --- |
| `read` | list files, folders and locks, see the repository summary, fetch any revision, see history |
| `lock` | lock and unlock exclusive files |
| `checkin` | upload content (recorded for the repository it goes to) and check in; create, rename and delete [branches](../branches.md) |
| `restore` | make an older revision the head again |
| `force_unlock` | remove someone else's lock (`unlock --force`) |
| `edit_policy` | change `.pyn/pyn.toml` |
| `manage_users` | add members, assign roles, invite people, list or revoke members' tokens limited to the repository (never their SSH keys) |
| `manage_roles` | change what a role grants |
| `view_audit` | read the audit log |

Roles are named bundles. Each default role includes everything below it:

| Role | Adds |
| --- | --- |
| `reader` | `read` |
| `writer` | `lock`, `checkin` |
| `maintainer` | `restore`, `force_unlock`, `edit_policy`, `view_audit` |
| `admin` | `manage_users`, `manage_roles` |

A repository owner can change what any role grants. An owner of the [organization](../repositories.md#organizations) that
owns a repository is an implicit `admin` of it. The `admin` role always keeps `manage_users` and `manage_roles`, and
nobody can give a member or team a role containing a permission they do not hold themselves. Editing what a role grants
follows the rule below, with one exemption.

Changing a member's role also needs every permission the member's current role holds, so a manager cannot change the
role of a member who ranks above them. The account that owns a user-owned repository keeps its `admin` role there: only
that account or a server administrator changes it. A server administrator and an owner of the owning organization are
exempt from the rank check. The same rule applies to changing or removing a team's role in a repository.

Changing what a role grants follows the same two rules: you must hold every permission you add, and every permission the
role already holds, so a role that ranks above yours cannot be edited, not even to remove something. A server
administrator, an owner of the owning organization (whatever other grant they have) and the account that owns a
user-owned repository are exempt from the rank rule. They are exempt from the adding rule too, so permissions removed from
`admin` can be given back, but only with a full-scope credential (a web session or a `pyn login` sign-in): their narrowed
tokens add only what they hold. An edit that finds the role changed since it was checked is refused with `409
role_changed`; one that changes nothing writes nothing.

## Exclusive paths and the lock

A change to an exclusive file is published only by an account that holds a live lock on it (the `lock` permission takes one).
Another holder always blocks a push, and for an existing or deleted file so does no lock at all, even when the push would be a clean
fast-forward; the refusal is `lock_held` or `lock_required`. Adding a new file needs no lock
([new files](../enforcement.md#new-files-need-no-lock)). The CLI is a convenience on top of that rule: `pyn add`, `pyn commit` and `pyn edit` work
on an exclusive file without the lock, so work can start before the lock is taken (`pyn edit` names a holder and asks first), `pyn status` marks what will be refused, and `pyn push`
checks the locks before sending and hints at `pyn lock <path>`. The server's own refusals stay the guarantee ([workspace](../workspace.md#working-in-a-workspace)).

## Effective role

What someone may do in a repository is decided by one function in the server: the highest role among the sources below.

1. A direct grant on the repository (members, invitations, the creator of a user's repository, or of an organization's
   repository when they are not an owner).
2. A grant to a [team](../repositories.md#teams) the person is in (the highest, when several teams hold a role).
3. Owning the organization that owns the repository: `admin`.
4. The repository's [base role](#base-role), for any member of the organization that owns it.

The account that owns a personal repository always holds `admin` on it, whatever its stored role (so a repository cannot
be left without anyone to manage it); setting a lesser role on the owner, or removing it, is `409 last_admin`.

A token or session then narrows the result, and reading a [public repository](../repositories.md#visibility) needs no role at
all. Every lookup (the repository's `me`, the repository list, token creation, role checks) uses this one function. Being a
plain organization member grants nothing by itself unless the repository has a base role; a direct grant on an
organization's repository goes only to a member of that organization (see
[organizations](../repositories.md#organizations)). The repository list (`GET /v1/repos`) includes those reached through a
team or a base role. Nothing caches a role: it is read on every request, so removing a direct role, adding or removing a team member, changing a
team grant or a base role, leaving the organization or demoting an organization owner applies at once, to tokens as well.

`GET /v1/repos/{owner}/{name}/roles` lists what each role grants and is for members only: someone who can merely read a
[public repository](../repositories.md#visibility) and holds no role gets `403 not_repo_member`.

`GET /v1/repos/{owner}/{name}/members` (needs `manage_users`) lists everyone with access, one row per person,
[paged](../repositories.md#paged-lists) as `{members, next_after}` by user name. Each row is `{user, role, source}`, where
`role` is the effective role and `source` is what decides it: `direct`, `team`, `org_owner` or `base` (on a tie, direct
comes first, then team, then owner, then base). With a base role every member of the organization is listed. The teams that hold roles are listed at `GET /v1/repos/{owner}/{name}/teams`.

`PUT /v1/repos/{owner}/{name}/members/{user}` gives a direct role and `DELETE` on the same route takes it away. Both need
`manage_users`; changing or removing a role also needs every permission it grants (an organization owner and a server
administrator are exempt, and so is anyone changing their own). `DELETE` answers `204`, also when the person holds no direct role, and `404 user_not_found` for an
unknown account (on an organization's repository `409 user_not_org_member`, for an unknown account and for one outside the
organization alike, as giving a role does). Both answer `409 role_changed`, and change nothing, when the person's role changed
while the request was checked, except that asking for the role the person now has succeeds. A role on an organization's
repository is never given to someone who leaves the organization at the same moment: the request is refused, or their
removal takes the role with it. `DELETE` is recorded as `member_removed` and raises [`member.changed`](../events/changes.md#memberchanged).
A role the person has through a team, as an organization owner or as the base role stays in force. Someone with `manage_users` may
remove their own role.

Their live locks stay, as they do when someone leaves a team or the organization: without the `lock` permission the former holder can neither renew
nor release them, so each one ends when its lease does or when someone with `force_unlock` removes it.

On the command line, `pyn member set <user> <role>` and `pyn member remove <user>` do the same, `pyn member list` prints the list as `ROLE SOURCE USER`, `pyn repo base-role <owner>/<repo> [<role>|none]`
shows or sets the base role, and `pyn team access [<owner>/<repo>]` lists the
teams. Teams are managed with `pyn team ...` (see [teams](../repositories.md#teams)). Who may create repositories in an organization is managed with `pyn org policy ...` (see
[repository creation policy](../repositories.md#repository-creation-policy)).

### Base role

An organization's repository may have a base role: one of the repository roles that every member of the organization
holds on it, so access does not need a grant per person or a team holding everyone. It is a floor, never a cap: a direct or
team grant above it still wins, and an organization owner is still `admin`. Without one (the default) a plain member has
no access beyond public reading. A user-owned repository has no base role.

| Route | |
| --- | --- |
| `GET /v1/repos/{owner}/{name}/base-role` | `{role}`, `null` for none; needs `manage_users` |
| `PUT /v1/repos/{owner}/{name}/base-role` | `{role}` sets it, `null` or left out removes it; `200` with the result. Needs `manage_users` and, like a team grant, every permission of the new role and of the one it replaces; `400 not_org_repo` for a user's repository |

A change is recorded in the repository's audit log as `base_role_changed` (`base role: none -> reader`). The base role
counts as managing who may reach the repository, so an [access session](tokens.md#what-a-session-reaches) cannot change it.

The organization's `base_role` [setting](../repositories.md#organization-settings) is the base role a new repository of the
organization starts with, including a fork into it, recorded as `base role: none -> reader (organization default)`. It is a
default at creation only: changing or clearing it leaves existing repositories as they are, and each repository's own base
role is the one in force (provisional: a later change may add applying the default to existing repositories on request).

## Restricting a repository

A server administrator, or a service credential with the `manage_freeze` scope, can restrict one repository without
deleting anything and without touching the rest of its owner (an [owner freeze](../limits.md#freezing-an-owner) covers
everything an owner has). It is meant for a copyright notice or a policy report about a single repository. A restriction
has a mode, a reason and a time:

- **`read_only`**: every write to the repository is refused with `403 repo_read_only`, whoever asks and by whatever route,
  exactly the writes an owner freeze refuses for that repository: check-in, changesets, restore, push, merge, branches and
  tags, pull requests and reviews, uploads (objects, chunks, LFS and tus), taking or renewing a lock (also through the LFS
  locks API), renaming, settings, visibility, the icon and deleting it, and its members, roles, invitations, team access and
  base role. Reading, cloning, fetching, archives, the lock stream, forking it (a fork is a new repository) and
  **releasing or force-unlocking a lock** continue, and a lease still lapses on its own.
- **`disabled`**: every route of the repository, reads included, is refused with `403 repo_disabled`: browsing, history,
  archives, fetch, the lock stream, the LFS routes, locks and every write above. Its locks, history and members are kept
  as they are. Listings (`GET /v1/repos`) still show it, so its members find the reason.

The check runs after the visibility check, so a private repository stays `404` to everyone who cannot see it. Both errors
carry the administrator's `reason` in the error body beside `code` and `message`; `RepoInfo.restriction` is
`{mode, reason, restricted_at}` (null when unrestricted) for everyone who can see the repository, and `pyn repo show`
prints it. As with a freeze, the write check runs in the core service right before each write, so a restriction applies to
requests in flight at their next write, and a refused write leaves nothing behind. Writes in the owner's other
repositories are unaffected. Taking content out of a single path while keeping the repository open is not part of this
(provisional): restrict the repository, and the owner removes the content.

| Route | Notes |
| --- | --- |
| `PUT /v1/admin/repos/{owner}/{name}/restriction` | `{mode: disabled \| read_only, reason}` (1 to 512 bytes); restricts, or replaces the mode, reason and time of a restriction in force. `400 invalid_request`, `404 repo_not_found`, `403 server_admin_required` or `service_scope_required` |
| `DELETE /v1/admin/repos/{owner}/{name}/restriction` | lifts it; a repository that is not restricted is left as it is, with no audit entry |
| `GET /v1/admin/repos/{owner}/{name}/restriction` | `{repository, repo_id, restriction}`; administrators and `manage_freeze` credentials |

A renamed repository is also found at an old address its rename left. Each change is recorded as `repo_disabled`,
`repo_made_read_only` or `repo_restriction_lifted` in the repository's audit log and in the server audit log.

```bash
pyn admin repo read-only alice/game --reason "copyright notice"
pyn admin repo disable alice/game --reason "policy report"
pyn admin repo restriction alice/game
pyn admin repo enable alice/game
```
