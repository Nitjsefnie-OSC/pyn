---
title: "Colours"
description: "When the CLI paints its output, how to switch colour off or on, and how to change a colour."
audience: user
---

# Colours

The CLI paints its output where the terminal can show it, with the 16 colours of the terminal, so a person's own theme applies and
the text reads on a light and on a dark background. Colour never says something the text does not say too: without it nothing is
missing, and the text is the same letter for letter.

## When there is colour

One place decides for every command, in this order. The first step that applies wins.

1. `--color=always|never|auto`, and `--no-color`. They work on every command; the last one on the command line wins.
   `--color` alone is `--color=always`. `auto` skips the next two steps and goes straight to the terminal check.
2. The environment. `NO_COLOR` set to a value turns colour off; `CLICOLOR_FORCE` set to a value other than `0` turns it on.
   `NO_COLOR` wins when both are set.
3. The settings, in git's configuration (or the store's, in a repository with a local store): the one of the command
   (`color.status`, `color.branch`, `color.diff`), then `color.ui`. Each is `always`, `never` or `auto`; `true` is `auto`
   and `false` is `never`, as in git.
4. Otherwise `auto`: colour on a terminal that can show it, plain text for a pipe, a file, `TERM=dumb`, and when `TERM` is not
   set (outside Windows).

Standard output and standard error are decided apart: `pyn status | less` shows the table without colour and still paints an
`error:` on a terminal. `--json` and the machine formats (`--porcelain`, `-z`, the raw and numeric diff formats) are never
painted, with `--color=always` too. On Windows the console is switched to colour where it allows it and stays plain where not.

## Switching colour off or on

- Off for one command: `pyn status --no-color`. Off for every command: `NO_COLOR=1` in the environment, or
  `pyn config --global color.ui never`.
- On when the output goes to a pipe: `pyn log --color=always`, `CLICOLOR_FORCE=1`, or `pyn config --global color.ui always`.
- Off for one command only: `pyn config --global color.status never`.

## What is painted

| Where | What |
| --- | --- |
| `status` | Staged (green), changed and untracked (red), unmerged (red), and the branch line, as git paints them |
| `branch` | The current branch (green), local and remote ones, the upstream in `-vv`, the work tree of a branch |
| Modes | `shared` green and `exclusive` yellow, in every table |
| Locks | Your own (cyan), someone else's (magenta) and one that ends within the hour (red) |
| Tables | The heading (bold), and a state in a column of states: `open` and `active` green, `merged` magenta, `closed`, `expired` and `revoked` red, `draft` quiet |
| Messages | Only the word: `error:` and `fatal:` red, `warning:` yellow, `hint:` quiet |
| `--help` | Headings, commands and placeholders |
| `diff`, `log`, `show`, `blame` | As git paints them; see [diffs](diff.md) |

Columns line up with and without colour. Text that comes from a repository or a server (a path, a name, a message) has its
control characters removed before it is painted, so it cannot bring colours of its own.

## Changing a colour

Every colour is a setting named as in git, `color.<command>.<slot>`, with a value such as `blue`, `bold red` or `brightblack`.
Only the 16 colours and the attributes `bold`, `dim`, `ul`, `reverse` are meant; a value that does not parse is ignored and the
default stays.

| Setting | Slots (default) |
| --- | --- |
| `color.status.<slot>` | `header`, `added` or `updated` (green), `changed` (red), `untracked` (red), `unmerged` (red), `branch`, `nobranch` (red), `localBranch` (green), `remoteBranch` (red) |
| `color.branch.<slot>` | `current` (green), `local`, `remote` (red), `upstream` (blue), `worktree` (cyan) |
| `color.diff.<slot>`, `color.decorate.<slot>`, `color.blame.*` | As in git |
| `color.lock.<slot>` | `shared` (green), `exclusive` (yellow), `mine` (cyan), `theirs` (magenta), `expiring` (red), `blocked` (red) |
| `color.state.<slot>` | `open` (green), `merged` (magenta), `closed` (red), `draft` (bright black) |
| `color.table.heading` | The heading of a table (bold) |
| `color.message.<slot>` | `error` (red), `fatal` (red), `warning` (yellow), `hint` (bright black) |

```sh
pyn config --global color.status.changed "bold blue"
pyn config --global color.lock.theirs red
```

## Where this differs from git

- git reads neither `NO_COLOR` nor `CLICOLOR_FORCE`; pyn does, ahead of the settings, as above. Everywhere else the order is
  git's: the command's own setting before `color.ui`, and `color.ui=always` painting even when `TERM=dumb`.
- A value of a colour setting that git refuses (`color.ui=bogus`, `color.status.added=loud`) stops git with an error; pyn
  treats the first as `auto` and keeps the default for the second.
- `color.status.added` and `color.status.updated` name the same slot in git and the last one written wins; pyn reads
  `added` first.
- Messages are painted by the setting `color.ui` alone, not by `color.advice` or `color.remote`.
- `status` without `-s` is pyn's table, not git's long format: its colours follow the same slots.
