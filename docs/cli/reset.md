---
title: "pyn reset"
description: "Drop unpublished local commits, keeping their changes staged (--soft) or in the files (default), or discarding them (--hard, asks for confirmation)."
audience: user
---

# pyn reset

Drop unpublished local commits, keeping their changes staged (--soft) or in the files (default), or discarding them (--hard, asks for confirmation).

See also: [Commits, branches and reset](../concepts/git/commits-and-branches.md).

## Usage

```text
pyn reset [OPTIONS] [REVS]... [-- <PATHS>...]
```

## Arguments

- `[<REVS>...]`: A revision (a workspace: HEAD, HEAD~N, a hash, a tag or `origin/<branch>` naming an unpublished local commit or the last published one; in a repository with no server any commit); default HEAD. Paths may follow it, in a workspace only after the last commit.
- `[<PATHS>...]`: Unstage these paths: reset only their index entries, and leave the branch and the files alone.

## Options

- `--soft`: Move only the branch; the index and files stay (a workspace: keep the dropped commits' changes staged).
- `--mixed`: Reset the index too, keeping the files (the default).
- `--hard`: Reset the index and the files, discarding local changes.
- `--keep`: Git repository: reset, but stop if a file with local changes would be overwritten.
- `--merge`: Git repository: reset, keeping files whose changes are not staged; stop if one would be overwritten.
- `-q, --quiet`: Do not list the changes left unstaged (a workspace: only with paths, where it never does).
- `-p, --patch`: Choose the hunks to unstage, one at a time (a git repository only).
- `--yes`: Workspace: skip the typed confirmation of --hard.
- `--recurse-submodules`: Update the checked-out submodules to the commits the result records (a git repository only).
- `--no-recurse-submodules`
- `--pathspec-from-file <FILE>`: Read the pathspecs from this file (`-` for standard input) instead of the command line, one per line.
- `--pathspec-file-nul`: Separate the pathspecs in that file with NUL and read them as written, without quoting.
