---
title: "pyn issue"
description: "Open, discuss and close a repository's issues."
audience: user
---

# pyn issue

Open, discuss and close a repository's issues.

See also: [Issues](../concepts/issues.md).

## Usage

```text
pyn issue [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn issue list`](#pyn-issue-list)
- [`pyn issue view`](#pyn-issue-view)
- [`pyn issue create`](#pyn-issue-create)
- [`pyn issue edit`](#pyn-issue-edit)
- [`pyn issue close`](#pyn-issue-close)
- [`pyn issue reopen`](#pyn-issue-reopen)
- [`pyn issue comment`](#pyn-issue-comment)

## pyn issue list

List issues, newest first, or best matches first with `--search`.

### Usage

```text
pyn issue list [OPTIONS]
```

### Options

- `-s, --state <STATE>`: `open` (the default), `closed` or `all`. Default: `open`.
- `-A, --author <AUTHOR>`: Only this account's issues; `@me` for yours.
- `-a, --assignee <ASSIGNEE>`: Only issues assigned to this account; `@me` for yours.
- `-l, --label <LABEL>`: Only issues with this label.
- `--type <TYPE>`: Only `epic`, `issue`, `task` or `bug`.
- `-m, --milestone <MILESTONE>`: Only issues in this milestone (number or title), `none` or `*` for any.
- `-S, --search <SEARCH>`: Words to find in titles, descriptions and comments; best matches come first.
- `-L, --limit <LIMIT>`: The most issues to list. Default: `30`.

## pyn issue view

Show an issue: its state, labels, assignees, milestone, description, comments and timeline.

Also available as `show`.

### Usage

```text
pyn issue view [OPTIONS] <NUMBER>
```

### Arguments

- `<NUMBER>`

## pyn issue create

Open an issue.

### Usage

```text
pyn issue create [OPTIONS] --title <TITLE>
```

### Options

- `-t, --title <TITLE>`
- `-b, --body <BODY>`: The description.
- `-F, --body-file <BODY_FILE>`: Read the description from a file (`-` for standard input).
- `--type <TYPE>`: `epic`, `issue` (the default), `task` or `bug`.
- `--internal`: Show it only to people with a role in the repository.
- `-l, --label <LABELS>`: Labels to put on it, comma-separated or repeated.
- `-a, --assignee <ASSIGNEES>`: People to assign, comma-separated or repeated; `@me` for yourself.
- `-m, --milestone <MILESTONE>`: The milestone to put it in, by number or title.

## pyn issue edit

Change an issue's text, type, visibility, labels, assignees or milestone.

### Usage

```text
pyn issue edit [OPTIONS] <NUMBER>
```

### Arguments

- `<NUMBER>`

### Options

- `-t, --title <TITLE>`
- `-b, --body <BODY>`: The new description.
- `-F, --body-file <BODY_FILE>`: Read the new description from a file (`-` for standard input).
- `--type <TYPE>`: `epic`, `issue`, `task` or `bug`.
- `--internal`: Show it only to people with a role in the repository.
- `--public`: Show an internal issue to everyone who can read the repository.
- `--add-label <ADD_LABELS>`: Labels to put on it, comma-separated or repeated.
- `--remove-label <REMOVE_LABELS>`: Labels to take off it.
- `--add-assignee <ADD_ASSIGNEES>`: People to assign; `@me` for yourself.
- `--remove-assignee <REMOVE_ASSIGNEES>`: People to unassign.
- `-m, --milestone <MILESTONE>`: The milestone to move it into, by number or title.
- `--remove-milestone`: Take it out of its milestone.

## pyn issue close

Close an issue.

### Usage

```text
pyn issue close [OPTIONS] <NUMBER>
```

### Arguments

- `<NUMBER>`

### Options

- `-r, --reason <REASON>`: `completed` (the default), `not planned` or `duplicate`.
- `-c, --comment <COMMENT>`: Add this comment.

## pyn issue reopen

Reopen a closed issue.

### Usage

```text
pyn issue reopen [OPTIONS] <NUMBER>
```

### Arguments

- `<NUMBER>`

### Options

- `-c, --comment <COMMENT>`: Add this comment.

## pyn issue comment

Comment on an issue.

### Usage

```text
pyn issue comment [OPTIONS] <NUMBER>
```

### Arguments

- `<NUMBER>`

### Options

- `-b, --body <BODY>`
- `-F, --body-file <BODY_FILE>`: Read the comment from a file (`-` for standard input).
- `--internal`: Show it only to people with a role in the repository.
