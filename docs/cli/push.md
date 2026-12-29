---
title: "pyn push"
description: "Upload commits and refs to a git remote, or publish local commits to the pyn server."
audience: user
---

# pyn push

Upload commits and refs to a git remote, or publish local commits to the pyn server.

On a pyn server the only remote is `origin`, `--force` moves tags and never a branch, and the other options are `-u`, `-d` (`:<name>` deletes too) and `--tags`. A workspace cloned with `--no-local-store` has nothing to push, as `pyn commit` already publishes. In a repository with no server, the first push that sends a branch to the `origin` that `pyn remote add` recorded connects it to that server; a push that fails or stops leaves it local.

See also: [Pull, clone and push](../concepts/git/pull-clone-push.md).

## Usage

```text
pyn push [OPTIONS] [REPOSITORY] [REFSPECS]...
```

## Arguments

- `[<REPOSITORY>]`: A remote name or a URL; the default is the current branch's push remote.
- `[<REFSPECS>...]`: What to push, as `[+]<src>[:<dst>]`, `:<dst>` to delete, or `tag <name>`.

## Options

- `-f, --force`: Update refs even when that is not a fast-forward.
- `--force-with-lease[=<REF[:EXPECT]>]`: Refuse to update a ref unless it is where expected: `--force-with-lease[=<ref>[:<expect>]]`.
- `--no-force-with-lease`
- `-d, --delete`: Delete the named remote refs.
- `--tags`: Push every tag.
- `--follow-tags`: Also push the annotated tags that point into the history being pushed.
- `--no-follow-tags`
- `--all`: Push every branch. Also `--branches`.
- `-u, --set-upstream`: Make the pushed branch track the remote one.
- `-n, --dry-run`: Show what would be pushed and change nothing.
- `--atomic`: Update all refs or none.
- `-v, --verbose`
- `-q, --quiet`
- `--progress`: Accepted; only the server's own messages are shown.
- `--no-progress`
- `--porcelain`: Machine-readable output on standard output.
- `--verify`: Run the `pre-push` hook (the default).
- `--no-verify`: Skip the `pre-push` hook.
- `--mirror`: Send every ref and delete the remote refs that are gone here.
- `--prune`: Delete remote refs the refspecs map from a local ref that is gone.
