---
title: "pyn lock"
description: "Take the lock on exclusive files (not folders), each on its own; with --renew, extend the leases of locks you already hold."
audience: user
---

# pyn lock

Take the lock on exclusive files (not folders), each on its own; with --renew, extend the leases of locks you already hold.

Takes file names, not patterns. A path with no file on the branch or in the workspace is locked with a warning.

In a git repository this takes a Git LFS lock on the remote's LFS server; `--base` and `--renew` need a pyn server. `--repo` or `PYN_REPO` locks in that repository on a pyn server instead.

Takes `--json`: see [CLI JSON output](../cli-json.md#success) for the document it prints.

See also: [Shared and exclusive paths](../concepts/shared-and-exclusive.md), [Git LFS](../concepts/git/lfs.md).

## Usage

```text
pyn lock [OPTIONS] [PATH]...
```

## Arguments

- `[<PATH>...]`: The files to lock; with --renew, the locks to renew (by default every lock you hold in the repository).

## Options

- `--base <BASE>`: Revision your copy is at; by default the workspace's, or the server's head outside a workspace. One path only.
- `--keep-mine`: For a copy edited on an older revision: keep your changes as the next revision of the head.
- `--take-theirs`: For a copy edited on an older revision: take the head and set your copy aside as `<file>.mine`.
- `--renew`: Extend the lease of locks you hold instead of taking one; takes no new slot.
- `--take-over`: Take the lock from one of your own agents that holds it, in one step. Anyone else's lock still refuses.
