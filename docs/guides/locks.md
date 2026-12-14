---
title: "Take, renew and release a lock"
description: "Lock an exclusive file to edit it, extend the lease during a long session, and give it up."
audience: user
---

# Take, renew and release a lock

Goal: edit an exclusive file safely, keep the lock for as long as the work takes, and free it when you are done.

## Before you start

- A workspace of the repository (`pyn clone owner/name`).
- The `lock` permission in the repository ([access](../concepts/access/roles.md#permissions-and-roles)).
- The file is `exclusive`: `pyn status` or `pyn files` shows its mode.

## Take the lock

1. See who holds what:

   ```bash
   pyn locks
   ```

   You see an `OWNER EXPIRES PATH` table, or `no locks`.

2. Lock the file:

   ```bash
   pyn lock Content/Maps/Arena.umap
   ```

   You see `locked Content/Maps/Arena.umap until <time>`, and the file becomes writable. Several paths in one command are
   locked each on its own. If the copy was only behind, you also see `updated <path> to revision <n>`.

   - Refused with `lock_held`: someone else holds it; the message names them and when the lease ends.
   - Refused with `path_is_folder`: the path is a folder (letter case ignored), and locks are per file; name the files inside it. A token that may not read contents is never told this, and the holder of a live lock on the path can still renew it.
   - Refused with `lock_limit_reached`: you already hold the most locks the policy allows; unlock one first.
   - You had already changed the file on an older revision: the lock is still taken, and the command asks which side to
     keep (or pass `--keep-mine` or `--take-theirs`); see [working in a workspace](../concepts/workspace.md#working-in-a-workspace).

3. Edit the file in your tool as usual.

## Renew during a long session

A lock lasts the repository's lease (8 hours by default). Before it ends, extend it:

```bash
pyn lock --renew                          # every lock you hold in this repository
pyn lock --renew Content/Maps/Arena.umap  # only this one
```

You see `renewed <path> until <time>` for each. A lock already held as long as the policy's
[lease cap](../concepts/pyn-toml.md#lease-cap) allows prints `not renewed ...`; commit or unlock it, then lock again.
`pyn locks --watch` prints a line per lock change, including the `lock.expiring` warning before a lease ends.

## Release it

Either publish the change, which releases the lock:

```bash
pyn add Content/Maps/Arena.umap
pyn commit -m "Arena: new spawn points"
pyn push
```

or give the lock up without committing:

```bash
pyn unlock Content/Maps/Arena.umap
```

You see `unlocked Content/Maps/Arena.umap`, and the file is read-only again. `pyn locks --mine` lists any locks you still hold,
in every repository.

## Someone left a lock behind

The lease lapses by itself. To remove it at once, a user with the `force_unlock` permission runs:

```bash
pyn unlock --force --reason "Ana is away until Monday" Content/Maps/Arena.umap
```

You see `removed <holder>'s lock on <path>`. The reason is recorded in the audit log.

To find and clear locks across a whole organization (someone left, or is on leave):

```bash
pyn locks --all --owner studio --holder ana --older-than 2d
pyn unlock --force --all --owner studio --holder ana --reason "Ana left the team"
```

The second command lists what it would remove and asks first. Each lock is removed in its own repository, with the
reason in that repository's audit log; one you may not remove is reported and the others still go. See
[across an owner's repositories](../concepts/README.md#across-an-owners-repositories).

## Related

- [Exclusive files and locks](../concepts/README.md#exclusive-files-and-locks), [leases and renewal](../concepts/README.md#leases-and-renewal)
  and [force unlock](../concepts/README.md#force-unlock-and-the-audit-log).
- [Shared and exclusive paths](../concepts/shared-and-exclusive.md#what-the-server-enforces): what the server enforces.
- [Work with coding agents](work-with-coding-agents.md): locks of their own for each agent.
- [Lock limit](../concepts/pyn-toml.md#lock-limit) and [lease cap](../concepts/pyn-toml.md#lease-cap).
- [Lock events](../concepts/events/locks.md#lock-events) and [troubleshooting locks](../troubleshooting.md#locks-and-commits).
