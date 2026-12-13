---
title: "pyn checkout"
description: "Switch branches, or restore files from the workspace's revisions or from another commit (`pyn lock` takes a lock)."
audience: user
---

# pyn checkout

Switch branches, or restore files from the workspace's revisions or from another commit (`pyn lock` takes a lock).

On a pyn server, `-B`, `-q`, `-p`, `-t`, `--no-track` and `--recurse-submodules` are refused.

See also: [Branches](../concepts/branches.md).

## Usage

```text
pyn checkout [OPTIONS] [ARGS]... [-- <PATHS>...]
```

## Arguments

- `[<ARGS>...]`: A branch to switch to, or with `--` the branch or commit to take the files from; with -b, where the new branch starts.
- `[<PATHS>...]`: Files to restore: to what is staged or the last commit has, or to what the named commit has.

## Options

- `-b <CREATE>`: Create the branch and switch to it.
- `-B <RESET>`: Create the branch, or reset it if it exists, and switch to it (a git repository only).
- `-f, --force`: Discard local changes that the switch would overwrite.
- `--detach`: Check out a commit with a detached HEAD (needs the local store).
- `--ours`: During a merge, take the current branch's version of the conflicted files.
- `--theirs`: During a merge, take the merged-in version of the conflicted files.
- `--yes`: Skip the typed confirmation before a checkout from a commit or branch overwrites an untracked or edited file, or before it discards an edit to an exclusive file.
- `--ignore-skip-worktree-bits`: Restore paths outside the sparse-checkout patterns too (a git repository only).
- `-p, --patch`: Choose the hunks to take from the index or the named commit, one at a time (a git repository only).
- `--recurse-submodules`: Update the checked-out submodules to the commits the result records (a git repository only).
- `--no-recurse-submodules`
- `--guess`: Create a branch tracking the one remote-tracking branch of that name when the branch is missing (the default).
- `--no-guess`
- `-q, --quiet`: Suppress informational messages (a git repository only).
- `-t, --track[=<direct|inherit>]`: Set the new branch's upstream to its start point, or with `=inherit` to the start point's own upstream. Values: `direct`, `inherit`.
- `--no-track`: Do not set an upstream, whatever `branch.autoSetupMerge` says.
- `--pathspec-from-file <FILE>`: Read the pathspecs from this file (`-` for standard input) instead of the command line, one per line.
- `--pathspec-file-nul`: Separate the pathspecs in that file with NUL and read them as written, without quoting.
