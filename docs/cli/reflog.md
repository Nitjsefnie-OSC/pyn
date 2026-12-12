---
title: "pyn reflog"
description: "Show, check and prune the reflog: where `HEAD` and each branch have been."
audience: user
---

# pyn reflog

Show, check and prune the reflog: where `HEAD` and each branch have been.

See also: [The reflog](../concepts/workspace.md#the-reflog), [Reflogs on a git home](../concepts/git/inspection.md#reflogs).

## Usage

```text
pyn reflog [OPTIONS] [NAME]
       pyn reflog <COMMAND>
```

## Arguments

- `[<NAME>]`: The ref whose log to show (default `HEAD`).

## Options

- `-n, --max-count <MAX_COUNT>`: Show at most this many lines.

## Subcommands

- [`pyn reflog show`](#pyn-reflog-show)
- [`pyn reflog list`](#pyn-reflog-list)
- [`pyn reflog exists`](#pyn-reflog-exists)
- [`pyn reflog expire`](#pyn-reflog-expire)
- [`pyn reflog delete`](#pyn-reflog-delete)

## pyn reflog show

Show a ref's reflog, newest first (the default).

### Usage

```text
pyn reflog show [OPTIONS] [NAME]
```

### Arguments

- `[<NAME>]`: The ref whose log to show (default `HEAD`).

### Options

- `-n, --max-count <MAX_COUNT>`: Show at most this many lines.

## pyn reflog list

List the refs that have a reflog.

### Usage

```text
pyn reflog list [OPTIONS]
```

## pyn reflog exists

Exit with status 1 unless the full ref name has a reflog.

### Usage

```text
pyn reflog exists [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

## pyn reflog expire

Remove old reflog lines.

### Usage

```text
pyn reflog expire [OPTIONS] [REFS]...
```

### Arguments

- `[<REFS>...]`: The refs to process.

### Options

- `--expire <EXPIRE>`: Remove lines older than this (`never`, `all`, a date, `2.weeks.ago`).
- `--expire-unreachable <EXPIRE_UNREACHABLE>`: Remove lines older than this whose commits the ref no longer reaches.
- `--all`: Process every ref that has a reflog.
- `-n, --dry-run`: Show what would be removed and change nothing.
- `--verbose`: Print each line kept or removed.
- `--rewrite`: Make each kept line start from the value the line before it ended at.
- `--updateref`: Set the ref to the newest kept line's value.

## pyn reflog delete

Remove single reflog lines, named `<ref>@{<n>}`.

### Usage

```text
pyn reflog delete [OPTIONS] [SELECTORS]...
```

### Arguments

- `[<SELECTORS>...]`: The lines to remove, as `<ref>@{<n>}`.

### Options

- `-n, --dry-run`: Show what would be removed and change nothing.
- `--verbose`: Print each line kept or removed.
- `--rewrite`: Make each kept line start from the value the line before it ended at.
- `--updateref`: Set the ref to the newest kept line's value.
