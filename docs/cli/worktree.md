---
title: "pyn worktree"
description: "Manage linked work trees of a repository (a git repository, or a pyn repository with the local store)."
audience: user
---

# pyn worktree

Manage linked work trees of a repository (a git repository, or a pyn repository with the local store).

See also: [Work trees and submodules](../concepts/git/work-trees.md).

## Usage

```text
pyn worktree [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn worktree add`](#pyn-worktree-add)
- [`pyn worktree list`](#pyn-worktree-list)
- [`pyn worktree lock`](#pyn-worktree-lock)
- [`pyn worktree unlock`](#pyn-worktree-unlock)
- [`pyn worktree move`](#pyn-worktree-move)
- [`pyn worktree prune`](#pyn-worktree-prune)
- [`pyn worktree remove`](#pyn-worktree-remove)
- [`pyn worktree repair`](#pyn-worktree-repair)

## pyn worktree add

Create a work tree at &lt;path&gt; for a branch or commit.

### Usage

```text
pyn worktree add [OPTIONS] <PATH> [COMMIT_ISH]
```

### Arguments

- `<PATH>`
- `[<COMMIT_ISH>]`

### Options

- `-f, --force`: Create the work tree even if the branch is checked out elsewhere or the path is registered but missing.
- `-b <new-branch>`: Create a new branch at the commit.
- `-B <new-branch>`: Create the branch, or reset it when it exists.
- `-d, --detach`: Detach HEAD at the commit.
- `--no-checkout`: Do not populate the work tree.
- `--checkout`: Populate the work tree (the default).
- `--lock`: Lock the work tree after creating it.
- `--reason <REASON>`: Why the work tree is locked (needs --lock).
- `--orphan`: Make an unborn branch with an empty work tree.
- `-q, --quiet`: Print nothing.

## pyn worktree list

List the repository's work trees.

### Usage

```text
pyn worktree list [OPTIONS]
```

### Options

- `--porcelain`: Machine-readable output.
- `-z`: End each porcelain field with a NUL instead of a newline.
- `-v, --verbose`: Also show why a work tree is locked or prunable.
- `--expire <EXPIRE>`: Treat a work tree whose folder went missing before this time as prunable.

## pyn worktree lock

Lock a work tree so it is not pruned, moved or removed.

### Usage

```text
pyn worktree lock [OPTIONS] <WORKTREE>
```

### Arguments

- `<WORKTREE>`

### Options

- `--reason <REASON>`: Why the work tree is locked.

## pyn worktree unlock

Unlock a work tree.

### Usage

```text
pyn worktree unlock [OPTIONS] <WORKTREE>
```

### Arguments

- `<WORKTREE>`

## pyn worktree move

Move a work tree to a new location.

### Usage

```text
pyn worktree move [OPTIONS] <WORKTREE> <NEW_PATH>
```

### Arguments

- `<WORKTREE>`
- `<NEW_PATH>`

### Options

- `-f, --force`: Move a locked work tree when given twice.

## pyn worktree prune

Remove the administrative files of work trees whose folder is gone.

### Usage

```text
pyn worktree prune [OPTIONS]
```

### Options

- `-n, --dry-run`: Show what would be removed.
- `-v, --verbose`: Report each removal.
- `--expire <EXPIRE>`: Only prune work trees whose folder went missing before this time.

## pyn worktree remove

Remove a work tree.

### Usage

```text
pyn worktree remove [OPTIONS] <WORKTREE>
```

### Arguments

- `<WORKTREE>`

### Options

- `-f, --force`: Remove with local changes, and a locked work tree when given twice.

## pyn worktree repair

Fix the links between the repository and its work trees after either was moved by hand.

### Usage

```text
pyn worktree repair [OPTIONS] [PATHS]...
```

### Arguments

- `[<PATHS>...]`
