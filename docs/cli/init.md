---
title: "pyn init"
description: "Start a pyn repository in a folder that is not tracked yet (`pyn convert` adopts a git repository)."
audience: user
---

# pyn init

Start a pyn repository in a folder that is not tracked yet (`pyn convert` adopts a git repository).

With no server set it is complete on its own: commits, branches and merges are local, and only sharing and locks need a server. With one set (`--server`, `PYN_SERVER` or the user setting) it is a workspace for that server.

See also: [Starting a repository](../concepts/workspace.md#starting-a-repository).

## Usage

```text
pyn init [OPTIONS] [DIRECTORY]
```

## Arguments

- `[<DIRECTORY>]`: The folder to start the repository in; created if missing. The current folder if omitted.

## Options

- `-b, --initial-branch <NAME>`: Name the first branch this instead of `main`.
- `-q, --quiet`: Print nothing but errors.
- `--create-on-server`: Create the repository named by `--repo` on the server without asking.
- `--no-create-on-server`: Never ask to create the repository on the server.
