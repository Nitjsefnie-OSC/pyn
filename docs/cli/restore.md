---
title: "pyn restore"
description: "Put files back to the last commit or to an older revision, or with --staged take paths out of the staged changes."
audience: user
---

# pyn restore

Put files back to the last commit or to an older revision, or with --staged take paths out of the staged changes.

Paths alone go back to what is staged, else to the last commit, as in git. On a pyn server only an exclusive file can be restored to an older revision; for a shared file in a workspace, `--source <commit>` puts that commit's version back to commit again. In a workspace this follows `git restore --source`: the working copy (with --staged the index) takes the revision's content, for you to commit and push. Outside a workspace, or in one without local commits, it makes the revision the new head on the server at once, which needs the lock and the restore permission and asks for confirmation. In a git repository this follows `git restore`.

See also: [Commits, snapshots and diff](../concepts/commits.md).

## Usage

```text
pyn restore [OPTIONS] [ARGS]...
```

## Arguments

- `[<ARGS>...]`: The paths to put back (with --staged, to unstage), or one path and its older revision (or use --source). A second word that reads as a revision is one, also where a file has that name.

## Options

- `--pathspec-from-file <FILE>`: Read the pathspecs from this file (`-` for standard input) instead of the command line, one per line.
- `--pathspec-file-nul`: Separate the pathspecs in that file with NUL and read them as written, without quoting.
- `-s, --source <SOURCE>`: The older revision to restore from, as in `git restore --source`; a commit for a shared file or one the commit lacks (which removes it), in a git repository and with no server. A number that names no commit is a revision of an exclusive file.
- `-S, --staged`: Unstage the paths: put the staged changes back to the last commit, or with a revision stage its content.
- `-W, --worktree`: Restore the work tree files (with --staged, both); on a pyn server a revision only in a workspace with local commits.
- `--ours`: Take the current branch's version of unmerged paths (a git repository only).
- `--theirs`: Take the merged-in version of unmerged paths (a git repository only).
- `--merge`: Recreate the conflicted merge of unmerged paths (a git repository only).
- `--ignore-skip-worktree-bits`: Restore paths outside the sparse-checkout patterns too (a git repository only).
- `-p, --patch`: Choose the hunks to restore, one at a time (a git repository only).
- `-m, --message <MESSAGE>`: The restore's commit message, where the restore is made on the server.
- `--yes`: Skip the typed confirmation.
