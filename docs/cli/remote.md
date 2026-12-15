---
title: "pyn remote"
description: "List and edit remotes; a pyn server has one, `origin`, set by `pyn config`."
audience: user
---

# pyn remote

List and edit remotes; a pyn server has one, `origin`, set by `pyn config`.

On a pyn server, listing (also with `-v`) and `get-url` work; the other subcommands are refused there. A repository with no server takes `add origin <url>/<owner>/<name>`, which only records the server until the first push; until then `set-url origin` changes it and `remove origin` forgets it.

See also: [Remotes](../concepts/git/remotes.md).

## Usage

```text
pyn remote [OPTIONS] [COMMAND]
```

## Options

- `-v, --verbose`: Show the URLs of each remote.

## Subcommands

- [`pyn remote add`](#pyn-remote-add)
- [`pyn remote remove`](#pyn-remote-remove)
- [`pyn remote rename`](#pyn-remote-rename)
- [`pyn remote set-url`](#pyn-remote-set-url)
- [`pyn remote get-url`](#pyn-remote-get-url)
- [`pyn remote show`](#pyn-remote-show)
- [`pyn remote update`](#pyn-remote-update)
- [`pyn remote prune`](#pyn-remote-prune)
- [`pyn remote set-head`](#pyn-remote-set-head)
- [`pyn remote set-branches`](#pyn-remote-set-branches)

## pyn remote add

Define a remote with one URL and the default fetch refspec.

### Usage

```text
pyn remote add [OPTIONS] <NAME> <URL>
```

### Arguments

- `<NAME>`
- `<URL>`

### Options

- `-f, --fetch`: Fetch the remote after adding it.
- `--mirror[=<fetch|push>]`: Mirror the remote: `fetch` stores every ref, `push` makes `pyn push` send every ref.
- `-t, --track <branch>`: Fetch only this branch; repeatable.
- `-m, --master <master>`: Make `refs/remotes/<name>/HEAD` point at this branch.
- `--create-on-server`: In a repository with no server: create the repository on the server without asking.
- `--no-create-on-server`: In a repository with no server: never ask to create the repository on the server.

## pyn remote remove

Delete a remote, its remote-tracking branches and the tracking set up for it.

Also available as `rm`.

### Usage

```text
pyn remote remove [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

## pyn remote rename

Rename a remote, its remote-tracking branches and its tracking configuration.

### Usage

```text
pyn remote rename [OPTIONS] <OLD> <NEW>
```

### Arguments

- `<OLD>`
- `<NEW>`

## pyn remote set-url

Change, add or delete a remote's URLs.

### Usage

```text
pyn remote set-url [OPTIONS] <NAME> <URL> [OLD]
```

### Arguments

- `<NAME>`
- `<URL>`: The new URL (with --delete, the URL to delete).
- `[<OLD>]`: Replace the URLs that contain this one.

### Options

- `--push`: Work on the push URLs.
- `--add`: Add `<newurl>` as one more URL.
- `--delete`: Delete the URLs that contain `<newurl>`.

## pyn remote get-url

Print a remote's URL.

### Usage

```text
pyn remote get-url [OPTIONS] <NAME>
```

### Arguments

- `<NAME>`

### Options

- `--push`: Print the push URLs.
- `--all`: Print every URL, not the first.

## pyn remote show

Describe a remote: its HEAD, its branches against the local refs, and the pull and push setup.

### Usage

```text
pyn remote show [OPTIONS] [NAMES]...
```

### Arguments

- `[<NAMES>...]`

### Options

- `-n`: Do not ask the remote; describe it from the stored refs.

## pyn remote update

Fetch the named remotes and groups, or the default set.

### Usage

```text
pyn remote update [OPTIONS] [NAMES]...
```

### Arguments

- `[<NAMES>...]`

### Options

- `-p, --prune`: Delete remote-tracking refs the remote no longer has.
- `--no-prune`

## pyn remote prune

Delete the remote-tracking refs whose branch the remote no longer has.

### Usage

```text
pyn remote prune [OPTIONS] <NAMES>...
```

### Arguments

- `<NAMES>...`

### Options

- `-n, --dry-run`: Report what would be deleted and change nothing.

## pyn remote set-head

Set, find or delete `refs/remotes/<name>/HEAD`.

### Usage

```text
pyn remote set-head [OPTIONS] <NAME> [BRANCH]
```

### Arguments

- `<NAME>`
- `[<BRANCH>]`

### Options

- `-a, --auto`: Take the branch the remote's HEAD points at.
- `-d, --delete`: Delete the ref.

## pyn remote set-branches

Replace (or with --add, extend) the branches a remote fetches.

### Usage

```text
pyn remote set-branches [OPTIONS] <NAME> <BRANCHES>...
```

### Arguments

- `<NAME>`
- `<BRANCHES>...`

### Options

- `--add`: Keep the fetch refspecs already there.
