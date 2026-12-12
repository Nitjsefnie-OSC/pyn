---
title: "Stash and choosing hunks"
description: "stash, the patch modes that choose hunks, and interactive add on a git home."
audience: user
---

# Stash and choosing hunks

Part of [Git compatibility](../git-compatibility.md). `stash`, the patch modes that choose hunks and interactive `add` on a git home.

## Stashing

A stash is the commit git makes: the work tree's tracked files as the tree, with `HEAD`, a commit of the index, and with `-u` a
parentless commit of the untracked (not ignored) files as its parents, on `refs/stash` with a reflog line `WIP on <branch>:
<abbreviation> <subject>` (`On <branch>: <message>` with `-m`). The reflog is the list, so pyn writes `logs/refs/stash` (always, as
git does) and keeps its chain consistent when an entry is dropped. After saving, the index and tracked files are reset to `HEAD`
(`ORIG_HEAD` and a `reset: moving to HEAD` line follow, as git's), and with `-u` the untracked files are removed; ignored files
stay. `list` prints `stash@{N}: <message>`. `apply` and `pop` merge the stash's changes onto the current index and work tree
with the same tree merge as `merge` (labels `Updated upstream`, `Stash base` and `Stashed changes`), stage files the stash adds,
leave other changes unstaged, restore untracked files that do not already exist, and print the status; `pop` then drops the entry
(`Dropped <name> (<id>)`, the name as typed or `refs/stash@{N}`). A conflict, or local changes to a file the stash touches, keeps the stash. `drop` and `clear`
remove entries. `stash push -p` is described in [Choosing hunks](#choosing-hunks).

`stash push <paths>` (or `stash -- <paths>`) stashes only the named paths (pathspecs, see [Pathspecs](files.md#pathspecs), relative to where you stand): the stash's work tree
is the index with those paths taken from the work tree, and only they are put back to `HEAD`, with no `ORIG_HEAD` or `HEAD`
reflog line (a whole-tree stash writes both). A name that matches nothing in the index fails with `error: pathspec '...' did not
match any file(s) known to git` (`1`), before anything is saved; with `-u` a name must match a tracked or untracked file, and git's
own order of failures is kept (an unmatched name stops after the stash is saved and before anything is changed). `-k` keeps the
staged changes in the index and work tree and stashes everything as usual. `apply` and `pop` take `--index` to restore the
staged state: the recorded index is merged onto the current one first (a clash is `error: conflicts in index. Try without
--index.`, `1`, and nothing changes), the work tree is merged as usual, and a conflict there prints `Index was not unstashed.`; a
real index restore writes `ORIG_HEAD` and a `reset: moving to HEAD` line, as git does. Where git applies the staged part as a
patch, pyn merges it, so a clash is judged by the tree merge. A stash is named `stash@{N}`, `N`, nothing (the newest) or, for
`apply`, `show` and `branch`, any stash-like commit.

`stash show` prints the diffstat by default (`stash.showStat`), or the patch with `-p`/`--patch` (`stash.showPatch`), both with
`-p --stat`, and takes `--stat`, `--shortstat`, `--numstat`, `--raw`, `--dirstat`, `--name-only`, `--name-status`, `-U<n>` and the other
`diff` options (`-w`, `-W`, `--color`, `--word-diff`, ...); an option without an output format shows the patch rather than the configured default, as git does;
`-u`/`--include-untracked` and `--only-untracked` (or `stash.showIncludeUntracked`) add the untracked files the stash saved. Numeric output has the same
format-combination limits as `diff --numstat`. `stash branch <name> [<stash>]` creates the branch at the commit the stash was
made on, switches to it, applies
the stash with `--index` and drops it (a conflict keeps it). `stash create [<message>]` prints a stash commit without storing it
or changing the work tree (nothing is printed when there is nothing to stash), and `stash store [-m <message>] <commit>` puts
such a commit on the list (`Created via "git stash store".` without `-m`; storing the newest entry again does nothing).

git 2.43 cannot stash in a SHA-256 repository, so the SHA-256 stash is tested for consistency, not against git.

## Choosing hunks

`add -p`, `restore -p`, `checkout -p`, `reset -p` and `stash push -p` share one prompt, with git's header, hunks, keys and texts. For each changed file it
prints the diff header, then each hunk followed by `(<n>/<total>) <Verb> this hunk [<keys>]? `, and reads a line from standard
input. `<Verb>` and the help text follow the command: `Stage` for `add`, `Stash` for `stash`, `Unstage` for `restore --staged` and `reset`,
`Discard ... from worktree` / `from index and worktree` for `restore` from the index or `HEAD`, and `Apply ... to worktree`,
`to index` / `to index and worktree` when `--source` names anything but the literal word `HEAD` (the diff is then shown from the
current state towards the source, with the `a/` and `b/` names swapped, as git does). A mode change, a deletion and an addition
are asked as `mode change`, `deletion` and `addition` (an empty file added or removed has no lines to show, but is still asked about).

The answers are `y`, `n`, `q`, `a`, `d` (upper case too), `j`, `J`, `k`, `K`, `g`, `/`, `s`, `e`, `p`, `P` and `?`, as in git 2.55.
An answer is one letter: a blank line asks again, `Only one letter is expected, got '<text>'` answers a longer one (except `g<n>`
and `/<regex>`, which take their argument at once), and `Unknown command '<c>' (use '?' for help)` a letter that is no key. Only
the keys that can apply are offered and listed in the help. `j` and `k` go to the next and previous undecided hunk and `J` and `K`
to the next and previous one, all rolling over at the ends; they say `No other undecided hunk` or `No other hunk` when there is
nowhere to go. A hunk already decided shows `(was: y)` or `(was: n)` in its prompt. The hunk is printed when the prompt moves to it
(and again by `p` and `P`, which print it the same way without a pager), not after help or a refused key. `g` lists the hunks in
pages of 20 (` ` undecided, `+` chosen, `-` skipped) and asks for a number; `/` takes a regular expression (the `regex` crate's
syntax, not POSIX) matched against the hunk text, from the current hunk on. `s` splits a hunk at the context between its runs of
changes and prints `Split into <n> hunks.` (`Sorry, cannot split this hunk` when it has one run); `e` writes the hunk to
`.git/addp-hunk-edit.diff`, starts [the editor](../workspace.md#the-editor) and takes the hunk back with `#`
lines removed; an edit that leaves nothing keeps the hunk unchanged, one that does not fit the file is reported
(`error: patch failed: <path>:<line>`) and asks `Your edited hunk does not apply. Edit again (saying "no" discards!) [y/n]? `.
Messages about a key go to standard output, errors from applying to standard error. A blank line follows each file's questions;
`q` stops with the choices already made applied, and so does the end of input, which also skips the files not yet asked about.
With nothing to ask about it prints `No changes.` (or `Only binary files changed.`) on standard output and exits `0`.

What a choice does: `add -p` writes the chosen hunks (and mode changes) into the index only. `restore -p` takes them out of the
work tree, the index or both; when the chosen hunks fit the work tree but not the index it says so and asks
`Apply them to the worktree anyway? ` as git does (a mode change that differs from the file's mode only warns, as `git apply` does). `stash push -p` shows `HEAD` against the work tree, ignoring the index and new
files, saves a stash whose work tree is `HEAD` with the chosen hunks, takes them out of the work tree and keeps the index
(`--no-keep-index` also puts the staged changes of the paths back to `HEAD`); `-u` is refused, and with no hunk chosen it prints
`No changes selected` and exits `1`. Each file is applied as soon as its questions are over, as git does. `add -p` cannot be
combined with `-n`, nor `restore -p` with `--ours`, `--theirs` or `--merge`. The prompt reads standard input, so a
script can answer it; binary files and a file replaced by a symlink (or the reverse) are not offered.

Differences from git: binary files are counted for the notice but never asked about; the text of regular-expression errors is
the `regex` crate's; the diff uses 3 lines of context unless `diff.context` and `diff.interHunkContext` say otherwise (a bad value is `fatal`; with `diff.context=0` git's own apply refuses the chosen hunks, pyn applies them) and ignores `--inter-hunk-context` and colour (`color.interactive`,
`interactive.diffFilter` and `interactive.singleKey` are not read). An index with unmerged paths prints `<path>: needs merge` on standard output when the prompt starts and after each file whose hunks were applied (not for `reset -p` and `restore --staged -p`), and the unmerged paths are skipped; with nothing else to ask about nothing more is printed. `restore -p -S -W`, and `checkout -p` with a tree-ish, do not offer an unmerged path's differences as git does, and `stash push -p` refuses while a merge is in progress. git 2.43 differs from 2.55 in the prompt (no `p`, `P` or
`(was: ...)`, `j`/`k` offered only when they apply, help wording, hunk printed again after every answer, first letter of a longer
answer taken, end of input moving on to the next file, messages on standard error); pyn follows 2.55, and the tests that compare
with the real git check the index, work tree, stash and exit status, on inputs both versions treat alike, and with git 2.55 or later the whole transcript on standard output. Covered by
`git_patch.rs`.

## Interactive add

`add -i [<path>...]` prints the status table (`staged` and `unstaged` as `+<added>/-<deleted>`, `binary`, `unchanged` or
`nothing`; no rename detection, an intent-to-add file counts as `+0/-0` staged) and the menu, and reads one line per prompt from
standard input, like git's built-in version. A command is chosen by number or by a unique prefix of its name (`s`, `u`, `r`,
`a`, `p`, `d`, `q`, `h`); a blank line shows the menu again, `?` the prompt help and anything else says `Huh (<text>)?` on
standard error. End of input leaves with `Bye.`. The commands that list files take numbers, ranges (`3-5`, `5-`), a comma or
space separated list, `-` to unselect, `*` for all, and a name or unique prefix of it (the prefix is shown in brackets, up to
four characters), as git does, with its quirks (`1x` selects from item 1 to the end). A blank line ends the choice.

- `status` lists the files; `update` stages the work tree state of the chosen files (a file that is gone is removed from the
  index) and says `updated <n> path(s)`; `revert` puts the chosen index entries back to `HEAD`, naming the files `HEAD` does not
  have (`note: <path> is untracked now.`), and says `reverted <n> path(s)`; `add untracked` stages chosen untracked files
  (`added <n> path(s)`, `No untracked files.`); `diff` shows `diff --cached` against `HEAD` for the chosen files; `help`
  describes the commands.
- `patch` asks about the chosen files' hunks with the prompt of [`add -p`](#choosing-hunks) (binary files are left out;
  `No changes.` or `Only binary files changed.` goes to standard error when none is left).
- Paths limit every list, are taken from where you stand, and the names in the lists are relative to the repository root.
  `-N`, `-u`, `-A`, `-f` and `-v` are accepted and ignored, `-p` wins over `-i`, and `-n` is `fatal` (`128`), as in git.

An unmerged path is listed as git lists it (`+0/-0` staged, the work tree against the `ours` stage as unstaged, `+0/-0` when `ours` is missing), `<path>: needs merge` is printed when the command starts and after a `revert` that leaves other unmerged paths (which then skips `reverted <n> path(s)`), `update` stages the work tree file and clears the conflict, `revert` puts the `HEAD` entry back, `diff` prints `* Unmerged path <path>` and `patch` says `ignoring unmerged: <path>` and leaves it out.

Differences: colour (`color.interactive`), `interactive.diffFilter` and `interactive.singleKey` are not read; `diff.context` and `diff.interHunkContext` apply to `patch`.
git 2.43 keeps a carriage return at the end of an input line, which later versions strip; pyn strips it. Covered by
`git_add_interactive.rs`, which gives the same input to git and pyn in SHA-1 and SHA-256 repositories.
