---
title: "Make a folder exclusive"
description: "Change the policy so every file under a folder needs a lock to edit."
audience: user
---

# Make a folder exclusive

Goal: every file under a folder (here `Content/Maps/`) becomes `exclusive`, so only the holder of a lock can publish a change to it.

## Before you start

- A workspace of the repository on its default branch (`pyn clone owner/name`), with nothing unpublished on that branch.
- The `edit_policy` permission in the repository ([access](../concepts/access/roles.md#permissions-and-roles)).
- The policy file `.pyn/pyn.toml` is always exclusive, so you also need to be able to lock it.

## Steps

1. Bring the workspace up to date:

   ```bash
   pyn pull
   ```

2. Lock the policy file:

   ```bash
   pyn lock .pyn/pyn.toml
   ```

   You see `locked .pyn/pyn.toml until <time>`, and the file becomes writable. If someone else holds it, the command is refused
   with `lock_held` and names them.

3. Add the folder, with a trailing slash, to the `[exclusive]` list in `.pyn/pyn.toml`:

   ```toml
   [exclusive]
   paths = [
     ".pyn/pyn.toml",
     "Content/Maps/",
   ]
   ```

   A trailing slash means everything beneath the folder. A more specific `[shared]` entry (an exact file, a glob, or a deeper
   folder) still wins over it; see [precedence](../concepts/pyn-toml.md#precedence).

4. Preview the change before committing it:

   ```bash
   pyn policy preview .pyn/pyn.toml
   ```

   You see a `CHANGE PATH` table with a `shared -> exclusive` row for each file under the folder, and a list of the shared
   versions on other branches that the change would strand, if any. Nothing is applied yet.

5. Commit and publish the new policy:

   ```bash
   pyn add .pyn/pyn.toml
   pyn commit -m "Lock the maps"
   pyn push
   ```

   The push prints `To <server>/<owner>/<name>` and the branch update. The server validates the file first: a file that does not
   parse is refused with `invalid_rules` and nothing changes. On success the new policy applies at once, the push releases
   your lock on `.pyn/pyn.toml`, and any versions it stranded on other branches are listed.

6. Check the modes:

   ```bash
   pyn files
   ```

   Every path under `Content/Maps/` shows `exclusive` in the `MODE` column. From now on each file there is read-only in a
   workspace until someone runs `pyn lock` on it.

## Related

- [`pyn.toml` specification](../concepts/pyn-toml.md): entries, precedence, and [changing policy](../concepts/pyn-toml.md#changing-policy).
- [Stranded versions](../concepts/pyn-toml.md#stranded-versions): what happens to diverged copies on other branches.
- [Shared and exclusive paths](../concepts/shared-and-exclusive.md): choosing a mode.
- [Using pyn for a game project](../engines.md): policy starters for Godot, Unity and Unreal.
