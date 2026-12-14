---
title: "pyn config"
description: "Read and write settings, per workspace or for your user; on a git repository also git's `config` flag forms."
audience: user
---

# pyn config

Read and write settings, per workspace or for your user; on a git repository also git's `config` flag forms.

`init`, `list`, `get` and `set` work on pyn's own settings. Without a subcommand, `pyn config` behaves as `git config`: it reads and writes git configuration files, whose keys are written `section.name`. A pyn server workspace has no repository git file, so writing that way there needs `--global`, `--system` or `--file`.

See also: [Settings](../concepts/workspace.md#settings), [The user configuration file](../concepts/workspace.md#the-user-configuration-file).

## Usage

```text
pyn config [OPTIONS] [KEY_VALUE]...
       pyn config <COMMAND>
```

## Arguments

- `[<KEY_VALUE>...]`: `<key>` to read it, `<key> <value>` to set it.

## Options

- `-l, --list`: List every setting as `key=value`.
- `--get`: Print the last value of a key.
- `--get-all`: Print every value of a key.
- `--add`: Add a value without replacing the ones the key has.
- `--unset`: Remove a key that has one value.
- `--unset-all`: Remove every value of a key.
- `--global`: Use the user's git config file.
- `--system`: Use the system git config file.
- `--local`: Use the repository's git config file.
- `-f, --file <FILE>`: Use this config file.

## Subcommands

- [`pyn config init`](#pyn-config-init)
- [`pyn config list`](#pyn-config-list)
- [`pyn config get`](#pyn-config-get)
- [`pyn config set`](#pyn-config-set)
- [`pyn config unset`](#pyn-config-unset)
- [`pyn config trust`](#pyn-config-trust)

## pyn config init

Ask for the user settings and write them to the user configuration file.

### Usage

```text
pyn config init [OPTIONS]
```

## pyn config list

Show the settings that are set (the effective values unless --global or --local is given).

### Usage

```text
pyn config list [OPTIONS]
```

### Options

- `--global`
- `--local`

## pyn config get

Show one setting.

### Usage

```text
pyn config get [OPTIONS] <KEY>
```

### Arguments

- `<KEY>`

### Options

- `--global`
- `--local`

## pyn config set

Set one setting for this workspace or git repository (--local, the default), or for your user with --global.

### Usage

```text
pyn config set [OPTIONS] <KEY> <VALUE>
```

### Arguments

- `<KEY>`
- `<VALUE>`

### Options

- `--global`
- `--local`

## pyn config unset

Remove one setting of this workspace or git repository (--local, the default), or of your user with --global.

### Usage

```text
pyn config unset [OPTIONS] <KEY>
```

### Arguments

- `<KEY>`

### Options

- `--global`
- `--local`

## pyn config trust

Approve the server, editor and store settings this folder asks for, after showing each one and where it is from.

### Usage

```text
pyn config trust [OPTIONS]
```
