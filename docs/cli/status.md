---
title: "pyn status"
description: "Show what changed in this workspace, and what differs from the server when there is one."
audience: user
---

# pyn status

Show what changed in this workspace, and what differs from the server when there is one.

Takes `--json`: see [CLI JSON output](../cli-json.md#status) for the document it prints.

See also: [Working in a workspace](../concepts/workspace.md#working-in-a-workspace), [Log, show and status](../concepts/git/log-and-status.md).

## Usage

```text
pyn status [OPTIONS] [PATHS]...
```

## Arguments

- `[<PATHS>...]`: Only these files and folders, taken relative to where you stand.

## Options

- `--revision <REVISION>`: Compare with the repository as of this commit (`HEAD~N`, a commit hash) instead of the newest (a pyn server only).
- `-s, --short`: Two-column `XY <path>` lines instead of the table. On a pyn server, lock state is shown in the default table and by `pyn lock`/`pyn locks`, not in `-s`/`--porcelain` output.
- `--porcelain[=<PORCELAIN>]`: Like `--short`, with paths from the repository root and no branch line unless `-b` is given.
- `-b, --branch`: With `--short` or `--porcelain`, a `## <branch>...<upstream>` line first.
- `--ignore-submodules[=<WHEN>]`: Ignore changes in submodules: `none`, `untracked`, `dirty` or `all` (the default for a bare flag); a git repository only.
- `--renames`: Detect renames in the short formats whatever `status.renames` says.
- `--no-renames`: Turn rename detection off whatever `status.renames` says.
- `-M, --find-renames[=<N>]`: Turn rename detection on, optionally with a similarity threshold (`-M90%`).
