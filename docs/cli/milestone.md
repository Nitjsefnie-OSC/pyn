---
title: "pyn milestone"
description: "Group a repository's issues into milestones."
audience: user
---

# pyn milestone

Group a repository's issues into milestones.

See also: [Issues](../concepts/issues.md).

## Usage

```text
pyn milestone [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn milestone list`](#pyn-milestone-list)
- [`pyn milestone view`](#pyn-milestone-view)
- [`pyn milestone create`](#pyn-milestone-create)
- [`pyn milestone edit`](#pyn-milestone-edit)
- [`pyn milestone close`](#pyn-milestone-close)
- [`pyn milestone reopen`](#pyn-milestone-reopen)
- [`pyn milestone delete`](#pyn-milestone-delete)

## pyn milestone list

List milestones by due date, the undated last.

### Usage

```text
pyn milestone list [OPTIONS]
```

### Options

- `-s, --state <STATE>`: `open` (the default), `closed` or `all`. Default: `open`.

## pyn milestone view

Show a milestone: its state, due date, issue counts and description.

Also available as `show`.

### Usage

```text
pyn milestone view [OPTIONS] <MILESTONE>
```

### Arguments

- `<MILESTONE>`: Number or title.

## pyn milestone create

Create a milestone.

### Usage

```text
pyn milestone create [OPTIONS] <TITLE>
```

### Arguments

- `<TITLE>`

### Options

- `-d, --description <DESCRIPTION>`
- `--due-on <DATE>`: The day it is due, as `YYYY-MM-DD`.

## pyn milestone edit

Change a milestone's title, description or due date.

### Usage

```text
pyn milestone edit [OPTIONS] <MILESTONE>
```

### Arguments

- `<MILESTONE>`: Number or title.

### Options

- `-t, --title <TITLE>`: The new title.
- `-d, --description <DESCRIPTION>`
- `--due-on <DATE>`: The day it is due, as `YYYY-MM-DD`.
- `--remove-due-on`: Take its due date off.

## pyn milestone close

Close a milestone.

### Usage

```text
pyn milestone close [OPTIONS] <MILESTONE>
```

### Arguments

- `<MILESTONE>`: Number or title.

## pyn milestone reopen

Reopen a closed milestone.

### Usage

```text
pyn milestone reopen [OPTIONS] <MILESTONE>
```

### Arguments

- `<MILESTONE>`: Number or title.

## pyn milestone delete

Delete a milestone; its issues stay, in no milestone.

### Usage

```text
pyn milestone delete [OPTIONS] <MILESTONE>
```

### Arguments

- `<MILESTONE>`: Number or title.

### Options

- `--yes`: Do not ask first.
