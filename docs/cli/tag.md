---
title: "pyn tag"
description: "Create, list and delete tags; on a pyn server `pyn push` publishes them."
audience: user
---

# pyn tag

Create, list and delete tags; on a pyn server `pyn push` publishes them.

See also: [Tags and signing](../concepts/git/tags-and-signing.md).

## Usage

```text
pyn tag [OPTIONS] [NAMES]...
```

## Arguments

- `[<NAMES>...]`: `<name> [<commit>]` creates a tag; with -d the tags to delete; with -l the patterns to list.

## Options

- `-a, --annotate`: Make an annotated tag, which has a message and a tagger (implied by -m).
- `-m, --message <MESSAGE>`: The tag message; repeat for more paragraphs.
- `-d, --delete`: Delete the named tags.
- `-l, --list`: List tags, all or those matching the patterns (the default with no arguments).
- `-f, --force`: Replace a tag that exists.
- `-s, --sign`: Make a signed annotated tag with `user.signingkey` (a git repository only).
- `-u, --local-user <KEYID>`: Make a signed annotated tag with this key id (a git repository only).
- `--no-sign`: Do not sign, whatever `tag.gpgsign` says.
