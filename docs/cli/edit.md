---
title: "pyn edit"
description: "Make a read-only exclusive file writable without taking its lock."
audience: user
---

# pyn edit

Make a read-only exclusive file writable without taking its lock.

When the server can be reached and someone else holds the lock, it names them and asks first; `--yes` skips the question, which is needed without a terminal.

See also: [Shared and exclusive paths](../concepts/shared-and-exclusive.md).

## Usage

```text
pyn edit [OPTIONS] <PATHS>...
```

## Arguments

- `<PATHS>...`

## Options

- `--yes`: Make the files writable even when someone else holds their lock, without asking.
