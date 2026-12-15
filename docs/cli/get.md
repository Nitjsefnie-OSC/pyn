---
title: "pyn get"
description: "Fetch a file's content at a revision (the head if omitted)."
audience: user
---

# pyn get

Fetch a file's content at a revision (the head if omitted).

See also: [Commits, snapshots and diff](../concepts/commits.md).

## Usage

```text
pyn get [OPTIONS] <PATH>
```

## Arguments

- `<PATH>`

## Options

- `--rev <REV>`
- `--commit <COMMIT>`: Read the file at a commit, branch or tag instead (`HEAD`, `HEAD~N`, a hash, also of an unpublished commit).
- `-o, --output <OUTPUT>`: Write to this file instead of stdout. A link at the file is replaced, a link on the way to it is followed, and an existing file keeps its permissions.
