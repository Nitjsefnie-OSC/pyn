---
title: "Resolve a merge conflict"
description: "Finish a pull or merge that stopped on conflicting changes, or give it up."
audience: user
---

# Resolve a merge conflict

Goal: finish a `pyn pull` or `pyn merge` that stopped because both sides changed the same lines, then publish the result.

## Before you start

- A workspace where a pull or merge stopped. The command printed `CONFLICT (...)` lines and `Automatic merge failed`.
- Conflicts happen on shared files. An exclusive file is locked while someone edits it, so it conflicts only when changed on two
  branches; resolving it needs your lock (step 4).

## Steps

1. See what is left to resolve:

   ```bash
   pyn status
   ```

   You see `You have unmerged paths`, and the `STATE` column says `unmerged (...)` for each conflicted path and `merged` for the
   paths that merged cleanly.

2. Resolve each conflicted path. Either edit the file and remove the markers:

   ```text
   <<<<<<< HEAD
   your lines
   ||||||| base
   the lines both sides started from
   =======
   their lines
   >>>>>>> origin/main
   ```

   or keep one side as a whole (the only choice for a binary file, which keeps your version until you pick):

   ```bash
   pyn checkout --theirs -- Source/Arena.cpp
   pyn checkout --ours -- Source/Arena.cpp
   ```

3. Stage each resolved path:

   ```bash
   pyn add Source/Arena.cpp
   ```

   `warning: <path> still has conflict markers` means markers are left in the file; fix it and add it again.

4. For an exclusive path, take its lock before concluding (the conflict message names it):

   ```bash
   pyn lock Content/Maps/Arena.umap
   ```

   If it answers `not_exclusive`, the server shares the file: go on without the lock.

5. Conclude the merge:

   ```bash
   pyn commit
   ```

   `pyn commit` refuses while any conflicted path is not staged. What happens next depends on what stopped:

   The merge commit is local (`pyn merge --continue` and `pyn pull --continue` do the same). Publish it with `pyn push`.
   In a workspace without local commits the server makes a `pyn merge`, so `pyn commit` sends your resolutions and there
   is nothing to push.

## Start over instead

```bash
pyn merge --abort       # or: pyn pull --abort
```

The files the merge touched go back to how they were, and the record is forgotten. Nothing was sent to the server, so there is
nothing to undo there.

`pyn pull --rebase` stops the same way at each conflicting commit: resolve, `pyn add`, then `pyn pull --continue`, or
`pyn pull --skip` to drop that commit.

## Related

- [Conflicts in a pull](../concepts/commits.md#conflicts-in-a-pull): how a pull merges, rebases and stops.
- [Merging in the workspace](../concepts/workspace.md#merging): the in-progress state and `.pyn/local_only/state/merge.toml`.
- [Merging](../concepts/merging.md#conflicts-and-resolution): conflict kinds, and [exclusive paths](../concepts/merging.md#exclusive-paths) in a merge.
- [Take, renew and release a lock](locks.md).
