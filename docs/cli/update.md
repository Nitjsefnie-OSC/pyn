---
title: "pyn update"
description: "Fetch new and newer files; files with local changes are left alone."
audience: user
---

# pyn update

Fetch new and newer files; files with local changes are left alone.

For a pyn server workspace; in a git repository use `pyn pull`. With local history, shared files are not brought from a commit older than `HEAD`: use `pyn checkout <commit> -- <path>` for that.

See also: [Working in a workspace](../concepts/workspace.md#working-in-a-workspace).

## Usage

```text
pyn update [OPTIONS] [PATHS]...
```

## Arguments

- `[<PATHS>...]`: Only these paths; everything if omitted.

## Options

- `--revision <REVISION>`: Bring the files to the repository as of this commit (`HEAD~N`, a commit hash), older or newer than the workspace.
