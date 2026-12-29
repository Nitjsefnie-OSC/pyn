---
title: "pyn label"
description: "List and manage the labels of a repository's issues."
audience: user
---

# pyn label

List and manage the labels of a repository's issues.

See also: [Issues](../concepts/issues.md).

## Usage

```text
pyn label [OPTIONS] <COMMAND>
```

## Subcommands

- [`pyn label list`](#pyn-label-list)
- [`pyn label create`](#pyn-label-create)
- [`pyn label edit`](#pyn-label-edit)
- [`pyn label delete`](#pyn-label-delete)

## pyn label list

List the repository's labels.

### Usage

```text
pyn label list [OPTIONS]
```

## pyn label create

Create a label.

### Usage

```text
pyn label create [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `-c, --label-color <LABEL_COLOR>`: Six hex digits, such as `d73a4a`. Default: `ededed`.
- `-d, --description <DESCRIPTION>`

## pyn label edit

Rename a label, or change its color or description.

### Usage

```text
pyn label edit [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `-n, --name <NEW_NAME>`: The new name.
- `-c, --label-color <LABEL_COLOR>`: Six hex digits.
- `-d, --description <DESCRIPTION>`

## pyn label delete

Delete a label and take it off every issue.

### Usage

```text
pyn label delete [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--yes`: Do not ask first.
