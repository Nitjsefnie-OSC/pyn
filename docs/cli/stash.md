---
title: "pyn stash"
description: "Save uncommitted changes, list them and put them back."
audience: user
---

# pyn stash

Save uncommitted changes, list them and put them back.

See also: [Stash](../concepts/stash.md), [Stash and choosing hunks on a git home](../concepts/git/stash-and-hunks.md).

## Usage

```text
pyn stash [OPTIONS] [-- <PATHS>...]
       pyn stash <COMMAND>
```

## Arguments

- `[<PATHS>...]`: Stash only what these pathspecs match.

## Options

- `-u, --include-untracked`: Stash untracked files too (they are removed from the work tree).
- `-m, --message <MESSAGE>`: The stash's message.
- `-S, --staged`: Stash only what is staged (a pyn workspace only).
- `-q, --quiet`: Print nothing but errors.
- `-k, --keep-index`: Keep the staged changes in the index and work tree.
- `--no-keep-index`: Take the staged changes out of the index too (with `--patch` they stay unless this is given).
- `-p, --patch`: Choose the hunks to stash, one at a time.
- `--pathspec-from-file <FILE>`: Read the pathspecs from this file (`-` for standard input) instead of the command line, one per line.
- `--pathspec-file-nul`: Separate the pathspecs in that file with NUL and read them as written, without quoting.

## Subcommands

- [`pyn stash push`](#pyn-stash-push)
- [`pyn stash list`](#pyn-stash-list)
- [`pyn stash pop`](#pyn-stash-pop)
- [`pyn stash apply`](#pyn-stash-apply)
- [`pyn stash drop`](#pyn-stash-drop)
- [`pyn stash clear`](#pyn-stash-clear)
- [`pyn stash show`](#pyn-stash-show)
- [`pyn stash branch`](#pyn-stash-branch)
- [`pyn stash create`](#pyn-stash-create)
- [`pyn stash store`](#pyn-stash-store)

## pyn stash push

Save the local changes (the default).

### Usage

```text
pyn stash push [OPTIONS] [PATHS]...
```

### Arguments

- `[<PATHS>...]`: Stash only what these pathspecs match.

### Options

- `-u, --include-untracked`: Stash untracked files too (they are removed from the work tree).
- `-m, --message <MESSAGE>`: The stash's message.
- `-S, --staged`: Stash only what is staged (a pyn workspace only).
- `-q, --quiet`: Print nothing but errors.
- `-k, --keep-index`: Keep the staged changes in the index and work tree.
- `--no-keep-index`: Take the staged changes out of the index too (with `--patch` they stay unless this is given).
- `-p, --patch`: Choose the hunks to stash, one at a time.
- `--pathspec-from-file <FILE>`: Read the pathspecs from this file (`-` for standard input) instead of the command line, one per line.
- `--pathspec-file-nul`: Separate the pathspecs in that file with NUL and read them as written, without quoting.

## pyn stash list

List the stashes, newest first.

### Usage

```text
pyn stash list [OPTIONS]
```

## pyn stash pop

Apply a stash and drop it (the newest if none is named).

### Usage

```text
pyn stash pop [OPTIONS] [STASH]
```

### Arguments

- `[<STASH>]`

### Options

- `--index`: Restore the staged state too.
- `-q, --quiet`: Print nothing but errors.

## pyn stash apply

Apply a stash and keep it.

### Usage

```text
pyn stash apply [OPTIONS] [STASH]
```

### Arguments

- `[<STASH>]`

### Options

- `--index`: Restore the staged state too.
- `-q, --quiet`: Print nothing but errors.

## pyn stash drop

Remove a stash.

### Usage

```text
pyn stash drop [OPTIONS] [STASH]
```

### Arguments

- `[<STASH>]`

### Options

- `-q, --quiet`: Print nothing but errors.

## pyn stash clear

Remove every stash.

### Usage

```text
pyn stash clear [OPTIONS]
```

## pyn stash show

Show what a stash changed.

### Usage

```text
pyn stash show [OPTIONS] [STASH]...
```

### Arguments

- `[<STASH>...]`: The stash to show (the newest if none is named).

### Options

- `-u, --include-untracked`: Include the untracked files the stash saved.
- `--only-untracked`: Show only the untracked files the stash saved.
- `-U, --unified <N>`: Lines of context around each change. Default: `3`.
- `--stat[=<WIDTHS>]`: Show a diffstat instead of the patch, optionally `=<width>[,<name-width>[,<count>]]`.
- `--shortstat`: Show only the totals line of the diffstat.
- `--numstat`: Show added and deleted line counts per file.
- `--check`: Report trailing whitespace and space before tab in added lines; exit with 2 if any.
- `--name-only`: Show only the names of changed files.
- `--name-status`: Show the names and the kind of change (A, M, D, and R or C with a similarity) of changed files.
- `--summary`: Show creations, deletions, renames and mode changes.
- `-M, --find-renames[=<N>]`: Detect renames, optionally with a similarity threshold (`-M90%`); on by default in a git repository.
- `-C, --find-copies[=<N>]`: Detect copies as well as renames, optionally with a threshold.
- `-B, --break-rewrites[=<N>]`: Split a file that is mostly rewritten into a deletion and an addition: `-B<n>/<m>`.
- `--no-renames`: Turn rename detection off.
- `--find-copies-harder`: Also take unmodified files as copy sources (`-C -C`).
- `-l <N>`: Give up exhaustive rename detection beyond this many files on a side (`diff.renameLimit`).
- `-w, --ignore-all-space`: Ignore whitespace when comparing lines.
- `-b, --ignore-space-change`: Ignore changes in the amount of whitespace.
- `--ignore-space-at-eol`: Ignore whitespace at the end of a line.
- `--ignore-cr-at-eol`: Ignore a carriage return at the end of a line.
- `--ignore-blank-lines`: Ignore changes that only add or remove blank lines.
- `-W, --function-context`: Show the whole function around each change.
- `--inter-hunk-context <N>`: Merge hunks that are at most this many lines apart beyond the context.
- `--full-index`: Show whole object ids on the `index` lines.
- `--src-prefix <PREFIX>`: Prefix for the old file names in the patch (`a/` by default).
- `--dst-prefix <PREFIX>`: Prefix for the new file names in the patch (`b/` by default).
- `--no-prefix`: Leave the `a/` and `b/` prefixes off the file names in the patch.
- `-a, --text`: Treat every file as text.
- `--no-textconv`: Show a patch of the files as they are, without running their `textconv` commands.
- `--textconv`: Run the `textconv` commands of the files (the default).
- `--minimal`: Spend extra time to find the smallest set of changes.
- `--diff-algorithm <ALGORITHM>`: Choose the algorithm that finds the changes: `default` (`myers`), `minimal`, `patience` or `histogram`.
- `--patience`: Same as `--diff-algorithm=patience`.
- `--histogram`: Same as `--diff-algorithm=histogram`.
- `--indent-heuristic`: Slide changed blocks to where they read best (the default).
- `--no-indent-heuristic`: Leave changed blocks where the diff first put them.
- `--ext-diff`: Run the external diff programs of the files (`diff` does by default).
- `--no-ext-diff`: Do not run external diff programs.
- `-R`: Swap the two sides of the comparison.
- `--diff-filter <KINDS>`: Keep only the files changed in these ways: `A` added, `C` copied, `D` deleted, `M` modified, `R` renamed, `T` type changed; lower case leaves them out.
- `--color[=<WHEN>]`: Color the output: `always`, `never` or `auto` (a terminal); `always` without a value.
- `--no-color`: Do not color the output.
- `--word-diff[=<MODE>]`: Show changes word by word: `plain`, `color`, `porcelain` or `none`; `plain` without a value.
- `--word-diff-regex <REGEX>`: What counts as a word in word diff output (an extended regular expression); implies `--word-diff`.
- `--color-words[=<REGEX>]`: `--word-diff=color`, optionally with a word regular expression.
- `--ws-error-highlight <KIND>`: Where whitespace errors are painted in colored output: `new`, `old`, `context`, `all`, `none`.
- `--stat-width <N>`: Width of the whole diffstat.
- `--stat-name-width <N>`: Width of the file names in the diffstat.
- `--stat-graph-width <N>`: Width of the graph in the diffstat.
- `--stat-count <N>`: Number of files the diffstat lists.
- `--compact-summary`: Note creations, deletions and mode changes next to the names in the diffstat.
- `--dirstat[=<PARAMS>]`: Show where the change falls by folder, optionally `=<params>` (`lines`, `files`, `cumulative`, a cut-off).
- `--dirstat-by-file[=<PARAMS>]`: `--dirstat=files`, optionally with more parameters.
- `--cumulative`: `--dirstat=cumulative`.
- `--raw`: Show each change as a line of modes, ids and a status letter.
- `-z`: End each record with a NUL instead of a newline (with `--raw`, `--name-only`, `--name-status` and `--numstat`).
- `--abbrev[=<N>]`: Minimum object-id width; a bare flag uses the configured default on a git home.
- `--no-abbrev`: Show full object ids on a git home.
- `-p, --patch`: Show the patch (the default).
- `--patch-with-stat`: Show the diffstat, then the patch.
- `--patch-with-raw`: Show the raw lines, then the patch.

## pyn stash branch

Create a branch at the commit a stash was made on, apply the stash there and drop it.

### Usage

```text
pyn stash branch [OPTIONS] [NAME] [STASH]
```

### Arguments

- `[<NAME>]`
- `[<STASH>]`

## pyn stash create

Make a stash commit without storing it or touching the work tree; prints its id.

### Usage

```text
pyn stash create [OPTIONS] [MESSAGE]...
```

### Arguments

- `[<MESSAGE>...]`

## pyn stash store

Put a commit made by `stash create` on the stash list.

### Usage

```text
pyn stash store [OPTIONS] [COMMIT]...
```

### Arguments

- `[<COMMIT>...]`

### Options

- `-m, --message <MESSAGE>`
- `-q, --quiet`
