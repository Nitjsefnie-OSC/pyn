---
title: "pyn commit"
description: "Commit the staged changes as one unit of work (or the named paths as they are). On a pyn server the commit is local until `pyn push`, which releases their locks. Only a workspace that opted out (`--no-local-store`) publishes at once."
audience: user
---

# pyn commit

Commit the staged changes as one unit of work (or the named paths as they are). On a pyn server the commit is local until `pyn push`, which releases their locks. Only a workspace that opted out (`--no-local-store`) publishes at once.

See also: [Commits, snapshots and diff](../concepts/commits.md).

## Usage

```text
pyn commit [OPTIONS] [PATHS]...
```

## Arguments

- `[<PATHS>...]`: Commit only these paths, as they are on disk, instead of the staged changes.

## Options

- `--file <FILE>`: Local file to upload for a single path; in a workspace, the file at the path by default. On a git repository it is the commit message file, as `-F`.
- `--base <BASE>`: What your copy is at: a revision, or a commit holding it (a shared file has no revision number).
- `-m, --message <MESSAGE>`: The commit message; repeat for more paragraphs. A merge in progress has its own.
- `-a, --all`: Stage every changed tracked file first, as in git; new files are not included.
- `-u, --untracked`: Stage the untracked files that are not ignored first (a pyn extension; git's `commit -u` is `--untracked-files`).
- `-F <FILE>`: Read the commit message from a file (`-` is standard input); `--file` does the same on a git repository.
- `--allow-empty`: Commit even when nothing changed (a git repository only).
- `--author <AUTHOR>`: The author, as `Name <email>`.
- `--date <DATE>`: The author date: `<seconds> <+hhmm>`, ISO 8601, RFC 2822 or a day.
- `-s, --signoff`: Add a `Signed-off-by:` line for the committer (a git repository only).
- `--amend`: Replace the tip commit with a new one, keeping its message unless `-m` or `-F` gives another.
- `-e, --edit`: Open the editor on the message even when `-m`, `-F` or `-C` gave one (a git repository only).
- `--no-edit`: Keep the message and do not open the editor.
- `-S, --gpg-sign[=<KEYID>]`: Sign the commits with `user.signingkey` or the given key id (git repository only).
- `--no-gpg-sign`: Do not sign, whatever `commit.gpgsign` says (git repository only).
- `-q, --quiet`: Print nothing on success.
- `-v, --verbose`: Accepted for scripts (the message template shows no diff).
- `-n, --no-verify`: Skip the `pre-commit` (`pre-merge-commit`) and `commit-msg` hooks.
- `--verify`: Opposite of `--no-verify`.
- `--status`: Accepted for scripts (there is no message template to add the status to).
- `--no-status`: Opposite of `--status`.
- `--allow-empty-message`: Allow a commit whose message is empty (a git repository only).
- `--cleanup <MODE>`: How the message is cleaned: `strip`, `whitespace`, `verbatim`, `scissors` or `default` (a git repository only).
- `--reset-author`: With `--amend` or `-C`, take the author from now on instead of the commit's (a git repository only).
- `--trailer <TRAILER>`: Add a trailer, `Token: value` or `Token=value`; repeatable (a git repository only).
- `-C, --reuse-message <COMMIT>`: Reuse the message and the author of a commit (a git repository only).
