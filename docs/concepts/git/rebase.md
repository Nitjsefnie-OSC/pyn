---
title: "Cherry-pick, revert and rebase"
description: "Commands that replay commits on a git home: cherry-pick, revert and rebase."
audience: user
---

# Cherry-pick, revert and rebase

Part of [Git compatibility](../git-compatibility.md). Commands that replay commits on a git home: `cherry-pick`, `revert` and `rebase`.

## Cherry-pick

`cherry-pick <commit>...` merges each commit's change onto the index and makes a commit with that commit's author and message,
the committer from the identity rules of `commit`, and a tree and id that match git's (the tests compare ids). The result is
the same as `merge` of the commit onto `HEAD` with the commit's parent as the merge base (`(empty tree)` for a root commit), so
the merge rules above apply, renames and files meeting folders included, with `ort`-style results, conflict markers (as `merge` writes them) labelled `HEAD` and
`<abbreviation> (<subject>)` with the base `parent of <abbreviation> (<subject>)`. A commit is anything `resolve` takes, `A..B`
and `A...B` name ranges (applied oldest first, parents before children), and several arguments are applied in the order given.

1. Before anything changes it refuses, with git's wording and exit `128` (`fatal: cherry-pick failed` after `error:` lines): a
   sequence while a cherry-pick or revert is already in progress, unmerged entries, an unknown revision, an empty range (`empty commit set passed`),
   a merge commit without `-m <n>` (or `-m` past its parents), and a staged change (`your local changes would be overwritten by
   cherry-pick`; `-n` allows it). A merge in progress, a rebase and several commits onto an unborn branch are
   refused by pyn. `-m 1` on a commit that is not a merge is accepted, and `-m 0` is a usage error (`129`).
2. A path the commit changes whose file has unstaged changes, or has an untracked file in the way, stops the command with git's
   `Your local changes to the following files would be overwritten by merge` and nothing written; edits to other files stay.
3. A clean result is committed with the reflog line `cherry-pick: <subject>` on the branch (or a detached `HEAD`) and `HEAD`,
   and printed as `[<branch> <abbreviation>] <subject>` with `Author:` when it differs from the committer and the number of
   files changed (git's `Date:` line and insertion counts are not printed). On an unborn branch the commit is a root commit.
   `commit.gpgsign` or `-S[<keyid>]` signs it, `--no-gpg-sign` does not. Hooks run as in [Client hooks](patches-and-hooks.md#client-hooks).
4. `-x` adds `(cherry picked from commit <id>)` (inside the trailer block the message ends with, else after a blank line) and
   `-s` a `Signed-off-by:` for the committer, in that order. `-n` leaves the merged result staged and in the files, writes the
   message to `MERGE_MSG` and commits nothing; with several commits each one merges onto the index the previous left.
5. A conflict prints `Auto-merging <path>` and `CONFLICT (...)` lines, `error: could not apply <abbreviation> (<subject>)` and the
   `--continue`, `--skip` and `--abort` hints, exits `1`, and leaves the unmerged index entries, the markers, `CHERRY_PICK_HEAD`,
   and `MERGE_MSG` with git's `# Conflicts:` list. With `-n` there is no `CHERRY_PICK_HEAD` and the hint names `add` and `rm`.
   For several commits, or a range, `.git/sequencer/` holds `head` (where `HEAD` was), `abort-safety` (where the sequence has
   got to), `todo` (one `pick <id> <subject>` line per commit still to do, the stopped one first) and `opts` (`record-origin`,
   `signoff`, `mainline`, `no-commit`, only when set). A single commit leaves no `sequencer/`. git reads and continues what pyn
   stopped and the reverse; the tests do both.
6. A commit whose change is already in `HEAD` (or is empty) stops as git does, with `CHERRY_PICK_HEAD` set, and prints `The
   previous cherry-pick is now empty`; pyn does not build `--allow-empty`, `--keep-redundant-commits` or `--empty`, so the way
   on is `--skip`.

`--continue` needs every unmerged entry staged, commits the index with `MERGE_MSG` (comment lines dropped) and the stopped
commit's author, logs `commit (cherry-pick): <subject>`, then goes on with the rest of the todo; with no `CHERRY_PICK_HEAD` (the
stopped commit was committed by hand) it checks the index equals `HEAD` and goes on. `--skip` is `reset --merge` to `HEAD`
(`ORIG_HEAD` and the reflog line of `reset`), then the rest. `--abort` is `reset --merge` to the commit `HEAD` was at when a
sequence started (to `HEAD` for a single commit) and removes `sequencer/`; when `HEAD` is no longer where the sequence left
it, it prints `You seem to have moved HEAD. Not rewinding, check your HEAD!` and only removes the state. `--quit` removes the
state and leaves the index and files. With nothing in progress `--continue`, `--skip` and `--abort` fail (`128`) and `--quit` succeeds.
`commit` and `merge` still refuse while a cherry-pick is in progress.

Differences from git: a range or list with a merge commit and no `-m` is refused before any commit is made (git applies the
ones before it); `-e`, `--edit`, `--ff`, `--cleanup`, `--rerere-autoupdate`, `--allow-empty` and
`--keep-redundant-commits` are usage errors; `--no-edit` is accepted; `-X` and `--strategy` are described in [Strategies in a replay](merge.md#strategies-in-a-replay). Covered against the real git by
`crates/pyn-cli/tests/git_cherry_pick.rs`.

## Revert

`revert <commit>...` is the inverse of [cherry-pick](#cherry-pick): each commit's change is undone by a merge with the commit
as the base and its parent as the incoming side (`(empty tree)` for a root commit), so the merge rules and the checks before
anything changes are the ones of cherry-pick. The new commit has the committer as its author, the message
`Revert "<subject>"` (`Reapply "<inner>"` when the subject is itself `Revert "<inner>"`), a blank line and `This reverts commit
<id>.`; for a merge commit with `-m <n>` the line is `This reverts commit <id>, reversing` and `changes made to <parent>.`.
Diff3 markers are labelled `HEAD` and `parent of <abbreviation> (<subject>)`, with the base `<abbreviation> (<subject>)`. A range
`A..B` or `A...B` is reverted newest first, and several arguments in the order given. The tests compare ids, refs, the index,
the files, the state files and the reflogs with the real git (`crates/pyn-cli/tests/git_revert.rs`).

1. `-n` leaves the result staged and in the files and writes `MERGE_MSG` and `REVERT_HEAD`; `-s` adds `Signed-off-by:`;
   `--no-edit` is accepted. `-X` and `--strategy` are described in [Strategies in a replay](merge.md#strategies-in-a-replay). `-x`, `-e`, `--edit`, `--cleanup`, `--rerere-autoupdate`,
   `--allow-empty` and `--keep-redundant-commits` are usage errors.
2. The reflog line is `revert: <subject>`, and `commit: <subject>` for a commit made by `--continue`.
3. A conflict exits `1` with `error: could not revert <abbreviation> (<subject>)`, the hints, the unmerged entries, markers,
   `REVERT_HEAD` and `MERGE_MSG`; several commits keep `.git/sequencer/` with `revert <id> <subject>` lines in `todo`. A revert
   that changes nothing (already undone) exits `1` with `MERGE_MSG` but, as in git, without `REVERT_HEAD`, so a single
   commit leaves nothing in progress.
4. `--continue`, `--skip`, `--abort` and `--quit` are shared with cherry-pick and work on either kind of stop, so a sequence of
   both (as git can hold) is continued by one command; git and pyn continue each other's stops.
5. Only a sequence of several commits (or a range) refuses while an operation is in progress, as in git; a single commit is
   checked by its own rules (unmerged entries, staged changes, files the revert touches).

## Rebase

`rebase [--onto <newbase>] [<upstream> [<branch>]]` (or `rebase --root [<branch>]`) replays the commits that are in `<branch>` (default the current branch) and
not in `<upstream>` onto `<newbase>` (default `<upstream>`), then moves the branch there. With no upstream, `branch.<name>.remote`
and `branch.<name>.merge` give it (the remote-tracking ref the remote's fetch refspec maps the merge ref to; `.` as remote means
the local branch). Each commit is applied exactly as [cherry-pick](#cherry-pick) applies it, with the author and message kept, a
new committer, and ids that match git's (the tests compare ids): conflict markers (as `merge` writes them) labelled `HEAD` and `<abbreviation> (<subject>)`,
renames followed as in [Renames in a merge](merge.md#renames-in-a-merge). The replay runs on a detached `HEAD`; the branch moves when the last commit is made.

1. The list is the commits after the upstream, merge commits left out unless `--rebase-merges` is given (their changes arrive
   through the commits they merged, flattened, see [Rebasing merges](#rebasing-merges)), in git's `--topo-order` reversed. A commit whose change the upstream already has (the same
   changes, ignoring line numbers and whitespace, as git's patch id) is dropped, and one that becomes empty when replayed is
   dropped with `dropping <id> <subject> -- patch contents already upstream`; one that was empty already is kept. A commit
   whose parent is the commit `HEAD` is on is not recreated (git's fast-forward), so unchanged leading commits keep their ids,
   unless `--no-ff` (`-f`, `--force-rebase`) is given.
2. A branch that already contains `<newbase>` in a straight line, with the upstream's merge base being that base, prints `Current
   branch <b> is up to date.` and changes nothing (`Current branch <b> is up to date, rebase forced.` and a replay with
   `--no-ff`). A branch behind the upstream moves to it (`Successfully rebased and updated refs/heads/<b>.` on standard error).
   `<branch>` is switched to first, and a detached `HEAD` is rebased and stays detached.
3. Before anything changes it refuses with `error: cannot rebase: You have unstaged changes.` or `Your index contains uncommitted
   changes.` (exit `1`, untracked files do not count), an invalid upstream, `--onto` or branch (`fatal:`, `128`), a rebase,
   merge, cherry-pick or revert already in progress, and an unborn branch. `--autostash` (or
   `rebase.autoStash`; `--no-autostash` overrides it) stashes the changes first (`Created autostash: <id>`, the commit id in
   `rebase-merge/autostash`) and applies them at the end (`Applied autostash.`); changes that do not apply cleanly are put on
   `refs/stash` with `Applying autostash resulted in conflicts.`.
4. A conflict prints the same lines as a cherry-pick conflict with `could not apply <abbreviation>... <subject>` and the hints
   naming `pyn rebase --continue`, `--skip` and `--abort`, exits `1`, and leaves the unmerged entries and markers, `REBASE_HEAD`,
   `MERGE_MSG` with git's `# Conflicts:` list, and `.git/rebase-merge/` as git's merge backend writes it: `head-name`, `onto`,
   `orig-head`, `git-rebase-todo` (the commits still to do as `pick <id> <subject>`), `done`, `msgnum`, `end`, `stopped-sha`,
   `message`, `author-script`, `interactive`, `autostash` when there is one. (git 2.55 also lists the subjects as `# <subject>` and ends `message` with the `# Conflicts:` lines; pyn reads either and drops comment lines from the message). `ORIG_HEAD` is where the branch was. git reads and
   continues what pyn stopped and the reverse; the tests do both.
5. `--continue` needs every unmerged entry staged (otherwise it prints that the conflicts must be resolved and exits `1`),
   commits the index with the `message` file and the `author-script` author (reflog `rebase (continue)`), and goes on; an index
   equal to `HEAD` (the commit was made by hand, or the resolution is empty) commits nothing and goes on. `--skip` is `reset
   --hard` to `HEAD`, then the rest. `--abort` is `reset --hard` to `orig-head`, putting the branch and `HEAD` back
   and applying the autostash. `--quit` removes `rebase-merge/` and leaves `HEAD`, the files, `REBASE_HEAD` and `MERGE_MSG`; an
   autostash is put on `refs/stash`. With nothing in progress they are `fatal: No rebase in progress?` (`128`). `merge` and
   the other writing commands refuse while `rebase-merge/` exists; `commit` works during a rebase (on the detached `HEAD` too) so an
   `edit` stop can be amended.
6. A step that cannot run for local reasons (an untracked file in the way) leaves that commit first in `git-rebase-todo`, so
   `--continue` tries it again.

Reflog lines are `rebase (start): checkout <newbase>`, `rebase (pick): <subject>`, `rebase (continue): <subject>`, `rebase
(finish): returning to refs/heads/<b>` and `rebase (finish): refs/heads/<b> onto <id>` (`pull <arguments>` instead of `rebase`
for a pull, and `rebase: fast-forward` for a fast-forward in either).

7. `-i` (`--interactive`) writes the commits as an instruction sheet and opens it in the editor: `GIT_SEQUENCE_EDITOR`, then
   `sequence.editor`, then the message editor ([lookup order](../workspace.md#the-editor); an error naming `pyn config set editor`
   without one on a dumb terminal or when stdin is not a terminal; an editor of `:` keeps the file). The sheet is git's: `pick`, `reword`, `edit`,
   `squash`, `fixup`, `drop`, `exec`, `break` and `noop` (or `p`, `r`, `e`, `s`, `f`, `d`, `x`, `b`), ids abbreviated by the
   git home's unique-prefix policy, comment lines and blank lines ignored, lines in any order.
   A bad line prints `error: invalid command '<word>'` and
   `error: invalid line <n>: <line>` (also `missing arguments`, `could not parse '<rev>'` and `cannot 'squash' without a previous
   commit`) and stops with `HEAD` on the new base, the sheet as written, and `--edit-todo` (the editor on the remaining sheet) or
   `--abort` to go on; `--continue` repeats the errors. A sheet with no command left prints `error: nothing to do` and changes
   nothing. Unlike `rebase` without `-i`, a commit that becomes empty when replayed stops the rebase (`The previous cherry-pick is
   now empty`; `commit --allow-empty` keeps it, `--skip` or `--continue` drops it), and the up-to-date shortcut is not taken.
   - `reword` makes the commit, then opens its message (the commit's own, then a `#` comment that says where the rebase is) and
     replaces the commit with the edited message (comments dropped, whitespace cleaned); an empty message stops with the commit
     made. After a conflict, `--continue` opens the message of the resolved commit.
   - `edit` makes the commit and stops with exit `0` (`Stopped at <id>...  <subject>`, `amend`, `stopped-sha`, `author-script`,
     `message`, `REBASE_HEAD`): `commit --amend`, `commit` and other changes are allowed here (`commit` works on the detached `HEAD`
     during a rebase), and `--continue` goes on. Changes staged but not committed are committed into the commit, opening its message
     in the editor. `--skip` keeps the commit as it is and goes on.
   - `squash` and `fixup` merge the commit's change into the commit `HEAD` is on, collecting the messages in
     `rebase-merge/message-squash` as git does (`# This is a combination of <n> commits.`, `# This is the commit message #<n>:`,
     `# The commit message #<n> will be skipped:` and the skipped message commented out; a `squash!` or `fixup!` subject line is
     left out of a squashed message). Until the last of the chain the commit is replaced with the collected text as its message;
     the last one opens the collected text in the editor, or, when only `fixup` followed the first commit, keeps its message
     as it was (`message-fixup`). A conflict stops with `amend`, `current-fixups`, `message-squash`, `SQUASH_MSG` (not for a chain of
     `fixup`) and `MERGE_MSG`; `--continue` commits the resolution into the chain, `--skip` takes the commit out of it.
   - `exec <command>` runs the line with `sh -c` in the work tree root after printing `Executing: <command>`; a failure prints
     `warning: execution failed: <command>` and stops (`1`), as does a command that leaves the index or tracked files changed
     (`execution succeeded: ... but left changes`); `--continue` goes on without running it again. `break` stops with exit `0`.
     `-x <cmd>` / `--exec <cmd>` (repeatable) adds an `exec` line after every commit and its `squash`/`fixup` lines; alone it
     opens no editor.
   - `--autosquash` moves each `fixup! <subject>` or `squash! <subject>` commit under the earlier commit whose subject it names
     (the subject, the start of it, or an abbreviated id; `fixup! fixup! ...` is stripped to the target), making it `fixup` or
     `squash`, in git's order. `rebase.autoSquash` turns it on for `-i`, and `--no-autosquash` turns it off. Like current git, a
     bare `--autosquash` reorders without opening an editor (git 2.43 ignores it without `-i`). An `amend! <subject>` commit
     becomes `fixup -C`.
   - `fixup -C <commit>` keeps only that commit's message (an `amend!` commit's without its `amend!` line) and `fixup -c`
     does the same but opens the editor on the collected text at the end of the chain. The earlier messages are written as
     skipped (`# The 1st commit message will be skipped:`); after a `squash` in the chain, `-C` and `-c` behave like `squash`.
     A `squash!` or `fixup!` subject line is commented out of a message that is squashed in, an `amend!` line always.
     `--continue` after a conflict opens the editor on the collected text (the last command of a chain) or on the message of
     the resolved commit, as git does.
   - `rebase.missingCommitsCheck` (`ignore`, `warn`, `error`; anything else warns and is ignored) compares the sheet with
     `git-rebase-todo.backup` once the editor is closed, on `--edit-todo` and on a `--continue` before the first command:
     a commit with no line is listed under `Warning: some commits may have been dropped accidentally.`; `error` then stops
     with the edited sheet kept (`--edit-todo`, `--continue` or `--abort` go on from there), `warn` goes on. Use `drop` to
     remove a commit.
   - `rebase.instructionFormat` is the text after the id on each sheet line (a `--format` template). An empty commit gets
     `# empty` after it. A line keeps the text it was written with, so `pick <id>` stays without a subject. The sheet ends with
     git's whole comment block, which also lists `label`, `reset`, `merge` and `update-ref`. What the editor leaves is cleaned as
     `git stripspace --strip-comments` does (comment lines and doubled blank lines go), as in git; the blank and `#` lines the
     sheet was generated with stay in `git-rebase-todo` and `done` when no editor runs.
   - `Rebasing (n/m)` goes to standard error, followed by `\r`, before each command (not with `-q`). A stop writes `patch`
     (the commit's change against its first parent as `diff-tree -p` prints it: no renames, `Binary files ... differ`).
   - `rewritten-pending` and `rewritten-list` hold `<old> <new>` lines as in git: written after each `pick`, `reword`,
     `squash` and `fixup` once the commands that melt into it are done, and after `edit`, a conflict or `--skip` when the
     rebase goes on; leading picks that already sit on the new base are not recorded. When the rebase ends the list is used
     to copy notes (`notes.rewrite.rebase`, default on) in one commit per notes ref, `Notes added by 'git notes copy'`.
     `notes.rewriteRef` names the refs, globs allowed; a value outside `refs/notes/` is warned about and skipped.
     `GIT_NOTES_REWRITE_REF`, a list separated by colons, takes its place when set, even when empty (nothing is copied); it
     may name any ref, and a glob gets the `refs/` it lacks. `notes.rewriteMode`, or `GIT_NOTES_REWRITE_MODE` in its place
     when set, says what becomes of a note the new commit already has: `concatenate` (the default), `overwrite`, `ignore` or
     `cat_sort_uniq`, in any case; any other value prints an `error:` line and means `ignore`. A name that is no
     ref and a ref whose file is empty or holds junk are warned about and skipped; a ref whose notes tree cannot be read
     ends the copying with an `error:` line, and the rebase still succeeds. A notes tree gets 0, 1 or 2 levels of two-digit
     directories by size. The `post-rewrite` hook gets the same list (see
     [Client hooks](patches-and-hooks.md#client-hooks)).
   - `rebase-merge/` is git's: `git-rebase-todo`, `git-rebase-todo.backup`, `done`, `msgnum`, `end`, `stopped-sha`, `amend`,
     `message`, `author-script`, `interactive`, `patch`, `rewritten-pending`, `rewritten-list`, `refs-to-delete`, `update-refs`,
     `squash-onto`; git continues what pyn stopped and the reverse (the tests do both).
   - A fast-forward of `HEAD` onto a replayed commit is logged `rebase: fast-forward` and, when `HEAD` is already there, not at
     all. Leading picks that already sit on the new base are not run: the start checks the last of them out, as git does.

### Rebasing merges

`--rebase-merges[=rebase-cousins|no-rebase-cousins]` (`-r`; `rebase.rebaseMerges` is `true`, `false` or a mode;
`--no-rebase-merges` turns it off; any other mode is `fatal: unknown mode: <mode>`, `128`) recreates the merge commits. The
sheet is git's: it starts with `label onto` (the first merge base of the upstream and the branch), then for each branch tip
(merged branches first, the rebased branch last) a `# Branch <label>` comment, a `reset` to where the branch started (`onto` for
the merge base, `[new root]` for a root, in `no-rebase-cousins` mode the abbreviated id of a fork point that is not the merge
base, followed by `# <subject>`; `rebase-cousins` resets those to `onto`), its `pick` lines, a `label` where a later `merge`
or branch needs one (`branch-point`, or the name of the merged branch), and `merge -C <merge> <label> # <subject>`. A label is
the quoted name in `Merge branch '<x>'`, the branch of `Merge pull request ... from <x>` or the whole subject, with every run of
other characters turned into `-` and a `-2`, `-3` suffix to keep it unique; **like git 2.55, a local branch that points at the
tip of a merged branch names it instead** (the last such branch in ref order; git 2.43 uses the subject). Every command counts
in `Rebasing (n/m)`, `msgnum` and `end`; blank and `#` lines do not.

- `label <name>` writes `refs/rewritten/<name>` at `HEAD` and lists it in `refs-to-delete`; the refs are deleted when the rebase
  ends, is aborted or quit. A name `refs/rewritten/<name>` cannot be is `error: '<name>' is not a valid label` when the sheet is
  read.
- `reset <label>` moves `HEAD` and the work tree, local changes included, to the label (or any revision, or `[new root]`: an
  empty commit, written to `squash-onto`), logged `rebase (reset): '<label>'`. Nothing is logged when `HEAD` does not move.
- `merge [-C <commit> | -c <commit>] <label> [# <oneline>]` merges the label into `HEAD` with the original merge's message and
  author (the author is the current identity without `-C`/`-c`; the message is the oneline or `Merge branch '<label>'`), and the
  committer is the current identity. When the original merge's parents are `HEAD` and the labels unchanged, and `--no-ff` is not
  given, it is a fast-forward to the original (`rebase: fast-forward`). A label that is already merged does nothing. `-c`, and
  a merge without a commit, make the commit with the original message and then open the editor on it; the commit is amended only
  when the message changes. The merge commit's reflog line is `rebase (merge): <subject>` as in git 2.55 (git 2.43 names the
  command before it). A conflict stops with the merge in progress (`MERGE_HEAD`, `MERGE_MODE` `no-ff`, `AUTO_MERGE`, `MERGE_MSG`
  with git's `# Conflicts:` list), `stopped-sha`, `message`, `author-script`, an empty `patch` and `REBASE_HEAD`; conflict
  markers are labelled `HEAD` and `refs/rewritten/<label>`. `--continue` commits it with both parents (and drops it, as git
  does, when nothing is staged), `--skip` and `--abort` undo it. A merge is recorded in `rewritten-list` when it ran or stopped.
  A label that does not name a commit, a merge with nothing to merge, or a merge that cannot run leaves the command first in
  `git-rebase-todo` with `REBASE_HEAD` set, exits `1`, and prints git's `Could not execute the todo command` hint.
- `update-ref <ref>` records `HEAD` for a branch. `--update-refs` (or `rebase.updateRefs`; `--no-update-refs`) puts an
  `update-ref` line after the last command of every commit a local branch points at (the rebased branch left out), in reverse ref
  order, and writes `update-refs` (`<ref>`, the id it had, the id `update-ref` found, zeros before that, sorted by name). When the
  rebase ends each branch that still has its old value moves to the recorded one (reflog `rewritten during rebase`) and
  `Updated the following refs with --update-refs:` lists them; one that moved meanwhile is listed under `Failed to update ...`.
  It also works without `--rebase-merges`.

`--root` replays every commit down to the root (the first argument is then the branch). Without `--onto` the new base is an empty
commit (`rebase (start): checkout <its id>`, `onto` and `squash-onto` hold its id) and the root commit is fast-forwarded onto it,
so a plain `--root` keeps every id. With `--onto <newbase>` the commits after `<newbase>` are replayed on it (the root commit
too, if `<newbase>` does not contain it). The sheet's header names only the branch tip. `--root` with `--fork-point` is
`fatal: options '--root' and '--fork-point' cannot be used together` (`128`).

The **fork point** is used with no `<upstream>` argument and with `--fork-point` (`--no-fork-point` turns it off): the branch's
commits are counted from the best common ancestor of the branch and every commit the upstream's reflog names, if that is one of
them, so commits of a rewritten upstream are not replayed again. A name that is not a ref is `fatal: No such ref: '<name>'`.
The upstream stays the new base (`--onto` aside), the comment line still says `<upstream>..<branch>`, and a branch whose fork
point is not the new base is not fast-forwarded. In `no-rebase-cousins` mode the sheet then keeps the fork point as the base of
the branch, as git does.

Differences from git: `--signoff`, `--keep-base`, `--reapply-cherry-picks`, `--apply` and `--empty` other than `drop`
are usage errors (`129`); `-s` and `-X` are described in [Strategies in a replay](merge.md#strategies-in-a-replay). A `merge` line of several labels (an octopus merge) is merged as `merge` does (git runs `git merge -s octopus --no-ff`): labels already contained in `HEAD` or in another label are left out, `ORIG_HEAD` is set to `HEAD`, a conflict in the last label stops the rebase with the merge in progress (`MERGE_HEAD` naming every label), and a failure in an earlier one is `Could not merge <line>` with the command done (`1`). Differences: a merge reduced to one label is merged by the ordinary strategy; the `HEAD` reflog says `rebase (merge)` where git's merge writes `merge <id> <id>`; a merge whose branches have more than one merge base is merged into a virtual base as `merge` does. pyn writes `AUTO_MERGE` only for a merge that stopped on conflicts; git writes it for every pick. A workspace's own
rebase refuses `fixup -C`/`-c` and `--rebase-merges`, `--root`, `--fork-point` and `--update-refs` (and the sheet commands `label`,
`reset`, `merge` and `update-ref`), and leaves `amend!` commits where they are. `-m`, `-v`, `-n`, `--keep-empty` and the `--no-` forms of the refused flags are accepted and ignored. Commits whose timestamps tie are ordered by the walk of the graph, as git's, not by
date. After an interactive rebase git leaves `REBASE_HEAD` behind in some cases; pyn removes it. Covered against the real git
(2.43 and 2.56) by `crates/pyn-cli/tests/git_rebase.rs` and, for pull, `crates/pyn-cli/tests/git_pull.rs`.
