---
title: "Oversee a repository"
description: "For repository owners and maintainers: who can do what, force-releasing a lock, reading the audit log and changing what a role grants."
audience: user
---

# Oversee a repository

Goal: see who can do what in a repository, remove a lock that is in the way, check what happened and adjust the roles.

## See who has access

```bash
pyn member list      # ROLE SOURCE USER, needs manage_users
pyn role list        # what each role grants here
pyn team access      # teams that hold a role (organization repositories)
```

By default each role includes the one above it in this table:

| Role | Adds |
| --- | --- |
| `reader` | read files, locks and history |
| `writer` | lock and check in |
| `maintainer` | restore, force-release locks, edit the policy, read the audit log |
| `admin` | manage members, change what roles grant |

Someone's role is the highest of: a direct grant, a team's grant, the organization's base role, and `admin` for an owner
of the owning organization. The `SOURCE` column says which one decides it. Give a person a role with
`pyn member set <user> <role>` and take it away with `pyn member remove <user>`: what a team or the organization gives them
stays, and so do the locks they hold (see below for removing one). The exact rules are in [roles and permissions](../concepts/access/roles.md).

## Force-release a lock

Needs the `force_unlock` permission (`maintainer` and up by default).

```bash
pyn locks
pyn unlock --force --reason "Ana is away until Monday" Content/Maps/Arena.umap
```

In the web app, open the repository's **Locks** page and choose **Force release** next to the lock; it asks for the reason.
The reason is recorded in the audit log. To clear many locks across a user's or organization's repositories, see
[take, renew and release a lock](locks.md#someone-left-a-lock-behind).

A token needs `locks:admin` to do this.

## Read the audit log

Needs `view_audit` (`maintainer` and up by default); a token needs `audit:read`.

```bash
pyn audit                                   # newest first, 50 entries
pyn audit --action force_unlock
pyn audit --actor ana --limit 200
pyn audit --path Content/Maps/Arena.umap
pyn audit --before <id>                     # older entries
```

`pyn audit --collisions` is a separate report, readable by anyone who can read the repository: the files that would be one
file on Windows or macOS ([paths that name one file](../concepts/pyn-toml.md#paths-that-name-one-file)).

In the web app: the repository's **Settings**, then **Audit log**. An entry marked `(as administrator <name>)` was made by a
server administrator in an [access session](../concepts/access/tokens.md#administrator-access-sessions) on that account.

What is recorded, and the other logs, are in [audit and integrity](audit-and-integrity.md).

## Change what a role grants

Needs `manage_roles` (`admin` by default); a token needs `administration:write`. The change applies to this repository
only, to everyone holding the role, at once.

`pyn role set` replaces the role's whole list, so start from `pyn role list` and include everything the role should keep:

```bash
pyn role set writer --permissions read,lock,checkin,view_audit
```

The permissions are `read`, `lock`, `checkin`, `restore`, `force_unlock`, `edit_policy`, `manage_users`, `manage_roles` and
`view_audit`. The `admin` role always keeps `manage_users` and `manage_roles`. In the web app: **Settings**, then **Roles**.
The change is recorded in the audit log with what was added and removed.

## Related

- [Roles and permissions](../concepts/access/roles.md), [tokens](../concepts/access/tokens.md#tokens).
- [Oversee an organization](oversee-an-organization.md).
