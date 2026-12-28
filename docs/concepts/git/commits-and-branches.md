---
title: "Commits, branches and reset"
description: "Staging and committing, removing and moving files, branches and switching, and reset on a git home."
audience: user
---

# Commits, branches and reset

Part of [Git compatibility](../git-compatibility.md). Staging and committing, removing and moving, branches and switching, and reset on a git home.

## Staging and committing

`add`, `restore --staged`, `commit` and `diff --cached` work on git's own index, so git sees the same state and the two tools
can be mixed freely.

**Index.** `.git/index` of the work tree (a linked worktree has its own) is read and written through `pyn-git`. Versions 2, 3
and 4 are read and the version found is the version written (a new index is version 2); the entry stat data, the stage
bits, assume-valid, skip-worktree and intent-to-add flags are kept. The optional cache extensions (`TREE`, `UNTR`, `REUC`,
`FSMN` and the like) are not kept: git rebuilds them, at the cost of one slower first command. A split or sparse index (`index.sparse`) is
refused; the skip-worktree flag on ordinary entries is kept and used (see [Sparse checkout](work-trees.md#sparse-checkout)). The file is written through `index.lock` and a rename, as git does, and pyn first checks that nobody changed the index
while it was working; an existing `index.lock` stops the command.

**`add`.** Writes the blob of each file as a loose object and a stage 0 entry with the file's stat data, mode (`100644`,
`100755`, or `120000` for a symlink, whose target is the blob) and id. A tracked file that was deleted is staged as a removal.
`core.filemode=false` keeps the index's mode. Ignore rules are `.gitignore` in every folder, `.git/info/exclude` and the global
excludes file; a file or folder named on the command line that they hide is refused with git's message and exit status `1`
(the other paths are still staged) unless `-f` is given, and a hidden file met while walking a folder is skipped silently. A
nested git repository is skipped with a warning. An existing submodule is staged as a gitlink (`160000`) pointing to its
current `HEAD`; its files are not staged in the superproject. `.pyn/local_only` is never added. An unmerged
path is staged as the file is, which resolves it.

**`commit`.** A linear commit on the current branch:

1. It refuses, changing nothing, a cherry-pick, revert or sequencer in progress and unmerged index entries. A merge in
   progress is concluded (see below), and `commit` works during a rebase and on a detached `HEAD`.
2. The author and committer are `GIT_AUTHOR_*` and `GIT_COMMITTER_*` (name, email, date) when set, else `author.*` and
   `committer.*`, else `user.name` and `user.email`; without a name and email it stops. The time zone is the system's.
3. With `-a`, every changed tracked file is staged first, in memory; the index is written only once the commit is built.
4. The index becomes trees (written as loose objects), and the commit has `HEAD` as its only parent. A tree equal to the parent's
   is `nothing to commit` (exit `1`). The message gets git's whitespace cleanup: no trailing blanks, no leading or trailing blank
   lines, a final newline.
5. The index is written (only with `-a`), then the branch ref is moved through its `.lock` file after checking `HEAD` did not move,
   and the reflog lines are appended (see [Reflogs](inspection.md#reflogs)).

Client hooks run as in [Client hooks](patches-and-hooks.md#client-hooks); `COMMIT_EDITMSG` is written only when a message hook runs. A commit made this way has the object id
git would give the same tree, parent, identity, dates and message. `commit <path>` is refused; `add` the paths and run
`commit`.

### Commit flags on a git home

`-m` and `-F` are exclusive, as in git (exit `128`).

- `-F <file>` and `--file=<file>` read the message from a file, `-` from standard input, with the same whitespace cleanup as `-m`.
  A message that is empty after cleanup exits `1` with `Aborting commit due to empty commit message.`; an unreadable file exits `128`.
- `--allow-empty` commits a tree equal to the parent's. Without it that is `nothing to commit` (exit `1`).
- `--author=<Name <email>>` replaces the author name and email, `--date=<date>` the author date; the committer is unchanged.
  Dates are `<seconds> [<+hhmm>]`, `@<seconds>`, ISO 8601, RFC 2822, `YYYY-MM-DD HH:MM:SS` (local zone) and a bare day
  (`YYYY-MM-DD` or `YYYY/MM/DD`, taking the current time of day, as git). Relative words (`yesterday`) and month names are
  `invalid date format` (exit `128`). A bare `--author` pattern is not looked up among existing authors: it fails with exit `128`.
  A pyn server workspace with the local store parses both the same way; only the author changes.
- `-s` and `--signoff` append `Signed-off-by: <committer name> <email>` after git's trailer rules: no blank line when the last
  paragraph is a trailer block, and nothing when the last line already is that line.
- `--amend` replaces the tip with a commit that has the tip's parents, author (name, email and date) and message, and the
  index as its tree; `-m` or `-F` replace the message, `--author` and `--date` replace the author fields. Without `-m`, `-F`
  or `--no-edit` the editor opens on the old message ([below](#the-commit-editor-on-a-git-home)). `GIT_AUTHOR_*` is ignored, as in git. The committer and its date are new, a `gpgsig`
  header is dropped and other headers are kept. It exits `128` with no commit to amend or during a merge; an amend that
  would leave the commit equal to its parent's tree exits `1` unless `--allow-empty` is given; amending a merge commit is allowed.
  The branch and `HEAD` logs get `commit (amend): <subject>`, and `ORIG_HEAD` is not written.
- `-S`, `--gpg-sign[=<keyid>]` (the key id attached or after `=`) and `--no-gpg-sign` (the last of the two wins) sign the commit;
  `commit.gpgsign=true` signs by default. See [Signing](tags-and-signing.md#signing).
- `--allow-empty-message` accepts a message that is empty after cleanup, and stores it as zero bytes. `--cleanup=<mode>` is
  `strip` (also drops `#` lines), `whitespace` (the default without the editor, as are `default` and `scissors`) or `verbatim` (the
  message exactly as given, `-m` paragraphs joined by a blank line); it applies to `-m`, `-F`, `-C` and the editor (see
  [below](#the-commit-editor-on-a-git-home)), and an unknown mode is an error (`128`). `core.commentChar` is not read. A comment-only message is not empty under `whitespace`.
- `--reset-author` takes the author from now (and `GIT_AUTHOR_*`) instead of the commit's, and needs `--amend` or `-C` (exit `128`);
  it cannot be combined with `--author`.
- `--trailer <Token: value>` (or `Token=value`) adds a trailer after any `-s` line, joining the last paragraph when it is a trailer
  block, and is skipped when the last line is the same trailer. Only that default `interpret-trailers` behaviour is built: `trailer.*`
  configuration is not read, and an argument without a valid token is added as `<text>:`.
- `-C <commit>`, `--reuse-message=<commit>` takes the message and the author (name, email and date) from that commit; the committer
  is new. It combines with `-s`, `--trailer`, `--cleanup`, `--author`, `--date`, `--reset-author` and `--amend`, not with `-m` or `-F` (exit `128`),
  and an unknown commit exits `128`.
- `-q` prints nothing on success; `-n`/`--no-verify` skips the `pre-commit` and `commit-msg` hooks; `--verify`, `-v`,
  `--status` and `--no-status` are accepted and ignored.
- The output is `[<branch> <id>] <subject>`, an ` Author:` line when the author differs from the committer, and pyn's
  changed-file count; it has no `Date:` line.

A pyn server refuses all of these except `-q`, `-n`, `--no-verify`, `--verify`, `-v`, `--status`, `--no-status`, `--no-edit` and `-F` with a
usage error (`129`), because its commits are immutable and `--file` there is the content file. A workspace with the local
store also takes `--amend` (while the tip is unpublished), `--author` and `--date`, see [local commits](../workspace.md#local-commits).

### The commit editor on a git home

The editor opens when no `-m`, `-F` or `-C` gave a message, and also with `-e`/`--edit`; `--no-edit` (the last of the two wins)
keeps it closed. Its file is `COMMIT_EDITMSG` and starts with the message so far, then git's help lines and the `#` status lines:

| Message so far | Source |
| --- | --- |
| `-m`, `-F`, `-C` (only with `-e`) | The message, tidied unless `--cleanup=verbatim`. |
| `--amend` | The tip's message; the status lines add `Date:` (the author date) and, when the author is not the committer, `Author:`. |
| A merge in progress | `MERGE_MSG` with its `# Conflicts:` list, then git's "It looks like you may be committing a merge" note. |
| A pending `SQUASH_MSG` | The squashed log, no note. |
| None | Empty. |

`-s` and `--trailer` are added to that message before the editor opens (above a trailing `# Conflicts:` block), and a message left
with only `Signed-off-by:` lines is empty. The status lines list the staged, unstaged (`modified`, `deleted`, `typechange`) and
untracked paths (a folder holding nothing tracked is one `dir/`), and `Initial commit` or the merge note where git has them.
`--no-edit` with no message source is `Aborting commit due to empty commit message.` (exit `1`).

`--cleanup` decides what the editor leaves, and the help lines:

| Mode | Result |
| --- | --- |
| `default`, unset | `strip`. |
| `strip` | Drops `#` lines and tidies blanks. |
| `whitespace` | Tidies blanks only; the `#` lines stay, and the help says so. |
| `verbatim` | Keeps every byte. |
| `scissors` | Cuts from the scissors line down, then tidies; the template has the scissors line in place of the help. |

Without the editor `default` and `scissors` are `whitespace`. What stays different: the status paths are relative to the work
tree root, not the current folder; `status.showUntrackedFiles`, `status.displayCommentPrefix` and `core.commentChar` are not read;
`commit-msg` sees the message after cleanup, where git shows it the raw editor file; and a comment-only `-m` with no `--cleanup` is
still refused (`Aborting commit due to empty commit message.`), deliberately, where git commits it under some modes.

Not built, on either home: `-c`/`--reedit-message`, `-t`/`--template`, `--fixup`, `--squash`, `--dry-run`, `--short`,
`--branch`, `--long`, `--porcelain`, `-z`, `--ahead-behind`, `--untracked-files` (`-u` is pyn's `--untracked`), `-i`/`--include`, `-o`/`--only`, `-p`/`--patch`,
`--interactive`, `-U`/`--unified`, `--inter-hunk-context`, `--pathspec-from-file`, `--pathspec-file-nul`, `--no-post-rewrite` and
`--post-rewrite`.

**Finishing a merge.** While `MERGE_HEAD` exists `commit` makes a merge commit: the merged-in commits are further parents, and
without `-m` the message is `MERGE_MSG` with its `#` comment lines removed (what git's editor flow leaves; `git commit
--no-edit` keeps them, so the `# Conflicts:` list stays in the commit and the id matches git's; git 2.43 and 2.55 agree on this, and `merge --continue` strips them). An empty merge is allowed, and unmerged entries are refused. `commit -a` stages a resolved file first.
`add` of an unmerged path stages the file as it is (or its removal) and clears the conflict stages. `commit` removes `MERGE_HEAD`,
`MERGE_MSG` and `MERGE_MODE`. A cherry-pick or revert in progress still stops it.

**`restore --staged`.** Replaces the index entries under the paths with `HEAD`'s (or `--source`'s), removing entries `HEAD`
lacks. The replaced entries carry no stat data, so git re-reads those files on its next status.

**`diff --cached`.** `HEAD` (or the named commit) against the index, in the same output as `diff`.

## Removing and moving

`rm` and `mv` change the index and the work tree together, as git does, and check everything before writing anything: a
refused run leaves both untouched. Paths are git pathspecs (see [Pathspecs](files.md#pathspecs)); `mv` takes literal files and folders relative to where you stand.

**`rm`.** Takes every index entry under the paths, unmerged ones included. A path that matches nothing is `pathspec '<path>' did
not match any files` (`128`) unless `--ignore-unmatch` is given, which makes the command succeed when nothing matched at all; a
folder without `-r` is `not removing '<path>' recursively without -r` (`128`). Unless `-f` is given, a path is refused with
exit `1` when its entry differs from `HEAD` and from the file (`staged content different from both`), when only the entry
differs from `HEAD`, or when only the file differs from the entry (`local modifications`; a changed mode counts); `--cached`
only refuses the first case, an unmerged path is never refused, and a file already gone from the work tree is never refused.
An entry added with `intent-to-add` counts as staged. Without `--cached` the file and the folders it leaves empty are
removed, except the folder you stand in; a path that is now a folder is `Is a directory` (`128`) and a submodule is refused
unless `--cached`. `-n` prints `rm '<path>'` for each path and changes nothing, `-q` prints nothing.

**`mv`.** `mv <source> <destination>` renames; with several sources, or a destination that is an existing folder, each source
goes into the folder under its own name. A folder is renamed whole, untracked files in it included, and its tracked files
keep their index entries (ids, modes and stage 0) under the new names; the content in the index is not re-read, so staged and
unstaged changes stay as they were. Refused with `<reason>, source=<source>, destination=<destination>` (`128`): `bad source`,
`not under version control`, `conflicted` (an unmerged path), `destination exists` (also for a source moved onto itself, and
for a tracked destination missing from the work tree, unless `-f`, which still cannot replace a folder), `cannot move directory
over file`, `can not move directory into itself`, `source directory is empty` (no tracked file in it), `destination directory
does not exist` and `multiple sources for the same target`. `-k` skips such a source and carries on; `-n` and `-v` print `Renaming
<source> to <destination>` (`-n` renames nothing). A folder emptied by the move is left in place, as git leaves it.

**On a pyn server.** There is no index of committed content to rewrite, so `rm` stages the deletion of the file (or forgets a
file that was only staged) and `mv` renames the file and stages a deletion at the old path plus the file's current content at
the new one; moving a file back to its old name leaves nothing staged. The checks above run against the staged content and the
last synced revision. A path with a merge conflict is refused (`rm`) or `conflicted` (`mv`). An exclusive path, at the old path
and at a destination it replaces, needs its lock first and is refused before anything changes, with the wording and exit status
of `add` (`<path> is exclusive and you do not hold its lock`, `128`); a new exclusive destination is checked at `commit`, as for
`add`. `commit -a` keeps a deletion staged with `rm --cached`. Covered against the real git by
`crates/pyn-cli/tests/git_rm_mv.rs` and on a pyn server by `crates/pyn-cli/tests/rm_mv_server.rs`.

## Branches, switching and the work tree

`branch`, `switch`, `checkout` and `restore` write refs, the index and the work tree as git does, through the same lock files and
with the same reflog lines. `switch` and `checkout` take `--recurse-submodules` for the checked-out submodules, see [Submodules](work-trees.md#submodules).

**`branch`.** Lists (`*` marks the current branch, `+` a branch checked out in another work tree, `(HEAD detached at <id>)` first),
`-v` adds the abbreviated commit and subject, `--list <pattern>` filters with shell patterns, `--show-current` prints the name.
`branch <name> [<start>]` creates a branch at `HEAD` or the start point (any revision) with the reflog line `branch: Created from
<start>`, and refuses an existing name or one that clashes with a folder of refs. `-d` deletes a branch merged into `HEAD`, `-D` any
branch; both refuse a branch checked out in a work tree, and delete its reflog and its `[branch "<name>"]` configuration section
(the section is rewritten as plain text, nothing else in `config` changes). `-m [<old>] <new>` renames the ref and its reflog,
moves the configuration section and, for the current branch, points `HEAD` at the new name (a branch checked out in another work tree
is refused; git renames it and updates that work tree). `-M` (or `-m -f`) also replaces an existing branch, except one checked out in a work tree
(`cannot force update the branch '<name>' used by worktree at '<path>'`, `128`); the replaced branch's reflog is replaced and its
`[branch]` section is left as it was, as in git. `-c` and `-C` copy the ref, its reflog and its `[branch "<name>"]` section (the copy sits right
after the original), log `Branch: copied <old> to <new>`, and `-C` replaces an existing branch like `-M`. `-f` on a create resets an
existing branch (`branch: Reset to <start>`, nothing when it is already there); `-f -d` is `-D`.

`-r` and `-a` list the remote-tracking branches under `refs/remotes/` (`-r` as `origin/main`, `-a` as the local branches then `remotes/origin/main`,
and the detached `HEAD` line only with `-a`); a symbolic ref prints as `origin/HEAD -> origin/main`, and with `-v` the arrow is aligned
with the other names. Patterns (`--list <pattern>`) match the name without `remotes/`; a bare name with `-a` or `-r` is `fatal: the -a, and
-r, options to 'git branch' do not take a branch name.` (`128`). `-r -d` and `--contains` are not built.

`-v` adds `[ahead 1, behind 2]` (or `[gone]`) for a branch with an upstream, and `-vv` the upstream's name before it (`[origin/main: ahead 1]`, `[origin/main]` when level) and, for a branch checked out in another work tree, that tree's path in parentheses.

`-u <upstream> [<branch>]` (`--set-upstream-to`) writes `branch.<name>.remote` and `merge` and prints `branch '<name>' set up to track '<upstream>'.`
on standard output. A local branch as upstream is remote `.` with `merge = refs/heads/<name>`; a remote-tracking branch needs a
`remote.<name>.fetch` refspec that maps it, else `cannot set up tracking information; starting point '<ref>' is not a branch`. Naming the
branch itself only warns (`not setting branch '<name>' as its own upstream`), an unknown upstream is `fatal: the requested upstream branch
'<name>' does not exist` with git's hint (off with `advice.setUpstreamFailure`), and an unknown branch `branch '<name>' does not exist`
(all `128`). `--unset-upstream [<branch>]` removes both settings, or is `fatal: branch '<name>' has no upstream information` (`128`).
Covered against the real git (2.43 and 2.56) by `crates/pyn-cli/tests/git_branch_flags.rs`.

**Tracking a created branch.** `branch <name> [<start>]`, `checkout -b`/`-B`, `switch -c`/`-C` and the guessed branch above set up the
upstream as git does, writing `branch.<name>.remote` and `merge` (and `rebase`) and printing `branch '<name>' set up to track '<upstream>'.`
on standard output. The start point must resolve to a branch: a local one (remote `.`, `merge = refs/heads/<name>`) or a remote-tracking
one that a `remote.<name>.fetch` refspec maps (the first matching refspec of each remote; two remotes mapping the same ref is `fatal`,
`128`, `not tracking: ambiguous information`). `HEAD` and symbolic refs such as `origin/HEAD` count as the branch they point at; a
detached `HEAD`, a tag, a commit or a name that is not a ref set up nothing.

- `-t`, `--track` and `--track=direct` track the start point whatever `branch.autoSetupMerge` says, and a start that is not a branch,
  or a remote-tracking ref no refspec maps, is `fatal` (`128`, `starting point '<x>' is not a branch`). `--track=inherit` copies the
  start branch's `remote` and `merge` values instead (a warning and no tracking when it has none). `--no-track` sets nothing. The
  last of these on the command line wins. `checkout` and `switch` accept them with `-b`/`-c`/`-B`/`-C`; without one,
  `checkout -t origin/topic` and `switch -t origin/topic` create `topic` (the part after the remote's name) from it, and
  `--no-track origin/topic` does the same without tracking. A name with no `/` (`-t topic`), `--detach`, paths and more than one
  argument are `fatal` (`128`), as in git.
- `branch.autoSetupMerge`: `true` (the default) tracks a remote-tracking start only; `false` tracks only when asked; `always` also
  tracks a local branch (a tag or detached `HEAD` stay untracked); `inherit` copies the start branch's upstream; `simple` tracks a
  remote-tracking start only when the new branch is named as the remote branch. Any other value is `fatal` (`128`) before anything
  is created, as is a value of `branch.autoSetupRebase` other than `never` (the default), `local`, `remote` or `always`.
- `branch.autoSetupRebase` adds `branch.<name>.rebase = true` for a tracked local branch (`local`), a remote one (`remote`) or any (`always`),
  and prints `by rebasing`. A setting already in the section is replaced in place; an existing `rebase` stays unless set.
- A start point written `@{upstream}`, `@{u}`, `@{push}` or `@{-N}` (after a branch name for the first two) is the ref it names, so
  `branch n @{u}` tracks that remote-tracking branch as `branch n origin/main` does, and `@{-1}` (a local branch) tracks only with
  `--track`; one with no target is `fatal` (`128`). `-t`/`--no-track` with `-d`, `-D`, `-m`, `-c`, `-u`, `--unset-upstream`, `--show-current` or a listing is ignored, as in git, while
  `checkout -t -- <path>` is `fatal` (`128`). `-q`/`--quiet` on `branch`, `checkout` and `switch` drops the progress lines (`Switched to ...`, `Deleted branch`, `branch '<x>' set up to track ...`, `Updated N paths from ...`, the list of local changes, the detached `HEAD` advice) and keeps errors.
- Not built: on the pyn server and the local
  store the tracking flags are usage errors, and `checkout` and `switch` on a pyn server refuse `-q`; other `@{...}` forms (`@{yesterday}`) are refused. Differences: git has already created the branch when it stops on an ambiguous mapping, and when a
  `checkout -b` or `switch -c` fails after creating the branch (local changes in the way) or a `post-checkout` hook fails, git leaves the
  `branch.<name>.*` settings written; pyn writes them after the switch, so neither leaves them behind.
Covered against the real git by `crates/pyn-cli/tests/git_branch_track.rs`.
 
**`switch` and `checkout`.** Move `HEAD`, the index and the work tree from `HEAD`'s tree to the target's with git's two-way merge rules:

- A file that is the same in both trees keeps whatever local change it has; a file that differs is written only if the work tree
  file and the index entry still match `HEAD`. Otherwise nothing is changed and the command prints `error: Your local changes to
  the following files would be overwritten by checkout:` with the paths, and exits `1`.
- A file the target adds, where an untracked file exists, stops the command the same way (`The following untracked working tree
  files would be overwritten`). An untracked file that an ignore rule hides is overwritten, as in git. A folder holding untracked
  files is never replaced by a file, even with `-f`.
- `-f` makes the index and the work tree the target, local changes included; untracked files elsewhere stay.
- Files are written with the executable bit of the tree entry; symlinks become links (files holding the target when
  `core.symlinks=false`); `core.filemode=false` is honored when deciding what is a local change. Folders emptied by a removal are
  removed.
- Unmerged index entries, and a merge, cherry-pick, revert or rebase in progress, refuse the command.
- `switch -C <branch> [<start>]` (`--force-create`) creates the branch or resets an existing one to the start point (default `HEAD`), logs
  `branch: Reset to <start>` (on `HEAD` alone when the branch is already there and current), and prints `Switched to and reset branch`,
  `Reset branch` (already on it) or `Switched to a new branch`. `switch --orphan <new>` points `HEAD` at an unborn branch and empties the index and the
  tracked files of the work tree (untracked files stay; local changes stop it unless `-f`), logs nothing in the `HEAD` reflog and prints
  `Switched to a new branch '<new>'`; it refuses a start point, an existing name, and being combined with `-c`, `-C` or `--detach`.
  `checkout -B <new> [<start>]` does what `switch -C` does, with checkout's wording for a bad start point (`'<x>' is not a commit and a branch '<new>' cannot be created from it`) and `Cannot update paths and switch to branch` for extra arguments; `-b` with `-B` is `fatal` (`128`). `checkout --orphan` is not built. On a pyn server `-C`, `-B` and `--orphan` are refused.
- `checkout <name>` and `switch <name>` guess a branch (`--guess`, `--no-guess`, `checkout.guess`, default on): when `<name>` is no local branch and
  names no revision, and exactly one remote maps `refs/heads/<name>` onto an existing remote-tracking ref, the branch is created at it with
  `branch.<name>.remote` and `merge` set and `branch '<name>' set up to track '<remote>/<name>'.` printed. Several remotes matching is refused
  (`128`, nothing changed) unless `checkout.defaultRemote` names one of them. `checkout` does not guess with `--detach`, with more than one argument or
  when a file of that name exists without `--` (that is `fatal`, `128`, as git). The guessed branch follows `branch.autoSetupMerge` and
  `branch.autoSetupRebase` as any created branch does (see below); the hint text for several matching remotes is not built.
- `switch -c <new> [<start>]` and `checkout -b` create the branch first (an unborn branch just points `HEAD` at the name),
  `switch -` and `checkout -` (also `@{-N}`) return to the previous branch (read from the `HEAD` reflog), `--detach` and `checkout <commit>` (or a
  tag) detach `HEAD`; `checkout --detach` alone detaches at the current commit. Entering from a branch prints git's advice
  (`advice.detachedHead=false` turns it off), except with `--detach`, and `HEAD is now at <id> <subject>`. `checkout -` returns to
  a detached position (the reflog holds its full id), but `switch -` and `switch <commit>` onto one are refused as in git
  (`a branch is expected, got commit`), as is `switch @{-N}`. Leaving a detached `HEAD` prints `Previous HEAD position was <id>
  <subject>`, or, when commits would be reachable from no ref any more, git's `Warning: you are leaving N commit(s) behind` with
  the newest four listed (` ... and M more.`) and the `git branch <new-branch-name> <id>` hint (off with the advice setting).
  `status` shows `HEAD detached at <id>`, `log` follows `HEAD`, and `commit` (and `--amend`) works on a detached `HEAD`,
  logging `commit: <subject>` in `HEAD`'s reflog only. Staying on the same commit while detached writes no reflog line. A branch checked out in another work tree is refused.
- After a switch that carried local changes the paths are listed as `M\t<path>`, `A\t<path>` and so on, as git does, and
  `Switched to branch '<name>'`, `Switched to a new branch '<name>'` or `Already on '<name>'` goes to standard error.
- The `HEAD` reflog gets `checkout: moving from <old> to <new>`; a created branch gets `branch: Created from <start>`.

`checkout [<tree-ish>] -- <path>...` takes the paths from the index or the commit into the work tree (and, from a commit, into the
index); `checkout <path>` without `--` works when nothing else has that name; `--ours` and `--theirs` write a side of an unmerged
path and leave it unmerged. A path no tree or index entry has is `error: pathspec '<path>' did not match any file(s) known to
git` (`1`); an unmerged path is `error: path '<path>' is unmerged`.

**`restore`.** `restore <path>...` writes the index entries into the work tree; `--source <rev>` writes that commit's files instead
and, as in git, removes tracked files the commit lacks; `--staged --worktree` does both for index and work tree, from `HEAD` unless
`--source` is given; `--staged` alone is described under [staging](#staging-and-committing). The paths are git pathspecs, see [Pathspecs](files.md#pathspecs).

`restore --ours` and `--theirs` write that stage of each unmerged path under the paths into the work tree (the later of the two
wins), and `restore --merge` merges stages 2 and 3 over stage 1 again and writes the result with `ours`, `base` and `theirs` as the
marker labels, in the style `merge.conflictStyle` names. Neither touches the index, so the paths stay unmerged. A side the path lacks removes the work
tree file, as `restore` does for any path the source lacks (`checkout --ours|--theirs` reports `error: path '<path>' does not have
our version` or `their version` and exits `1` instead). A path that is not unmerged is restored from the index, local edits
included. `--merge` on an unmerged path without both sides prints `error: path '<path>' does not have all necessary versions`
(`1`, nothing written); a binary conflict writes our version with `warning: Cannot merge binary files: <path> (ours vs. theirs)`.
The result takes our file mode, and a link is written as git does (a link whose target is the merged text). The usual pathspec
errors apply (`error: pathspec '<path>' did not match any file(s) known to git`, `1`, nothing written). The flag checks are git's,
in this order, each `128`: `--merge` with `--ours` or `--theirs` (`git checkout: --ours/--theirs, --force and --merge are
incompatible when checking out of the index.`), then any of them with `--staged` (also with `--worktree`), then with `--source`
(`'--merge', '--ours', or '--theirs' cannot be used when checking out of a tree`).

Limits: git recreates the conflict of a path already resolved with `add` from its resolve-undo record; pyn does not keep that
extension, so `restore --merge` of a resolved path restores the staged content instead. `restore` with no path is a usage error
(`129`), not git's `128`.

## Reset

`reset` moves the current branch (or a detached `HEAD`) and resets the index and work tree by mode, through the same lock files,
`ORIG_HEAD` and reflog lines as git. The default is `--mixed HEAD`; the last mode flag given wins.

| Mode | Branch | Index | Work tree |
| --- | --- | --- | --- |
| `--soft` | moves | kept | kept; refused while a merge is in progress (`Cannot do a soft reset in the middle of a merge.`, `128`) |
| `--mixed` | moves | becomes the target's tree | kept |
| `--hard` | moves | becomes the target's tree | becomes the target's tree, local changes and untracked files in the way included; other untracked files stay |
| `--keep` | moves | becomes the target's tree | files that differ between `HEAD` and the target are rewritten; stops when one of them has staged or unstaged changes, or an untracked file is in the way, or the index has unmerged paths |
| `--merge` | moves | becomes the target's tree | files that differ between the index and the target are rewritten; stops when one of them has unstaged changes or an untracked file is in the way; unmerged paths are put back to the target |

A refused `--keep` or `--merge` (and any failure before the index is written) prints `error: Entry '<path>' ...` and `fatal: Could
not reset index file to revision '<rev>'.`, exits `128` and changes nothing, `ORIG_HEAD` included. A successful reset without
paths writes `ORIG_HEAD` (the old `HEAD`), appends `reset: moving to <rev>` (the revision as typed) to the branch's log, when the
branch moved, and to `HEAD`'s, and removes the merge state (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `AUTO_MERGE`, `MERGE_RR`,
`SQUASH_MSG`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`), so a merge in progress ends with `--mixed`, `--hard` and `--merge`. A detached
`HEAD` that does not move gets no line. `--mixed` lists what is left unstaged (`Unstaged changes after reset:` then `M\t<path>`), `--hard`
prints `HEAD is now at <abbreviation> <subject>`, and `-q` silences both.

`reset [<rev>] -- <path>...` replaces only the index entries under the paths with the revision's (default `HEAD`) and touches no
ref, no work tree file and no merge state; it is the same as `restore --staged --source <rev>`, but a path that matches nothing is
not an error. `reset <path>` works without `--` when the name is not a revision; a name that is both is `ambiguous argument`
(`128`). Paths are git pathspecs (see [Pathspecs](files.md#pathspecs)). Any mode but `--mixed` with paths is `Cannot do <mode>
reset with paths.` (`128`). On an unborn branch `HEAD` is the empty tree: `reset`, `--mixed`, `--hard` and `--merge` empty the index
(and `--hard` and `--merge` remove the files), `--soft` does nothing, no ref or `ORIG_HEAD` is written, and `--keep` fails.

`ORIG_HEAD`, `MERGE_HEAD` and `CHERRY_PICK_HEAD` are accepted wherever a revision is, and so are the reflog revisions
(`HEAD@{1}`, `@{-1}`; see [Reflogs](inspection.md#reflogs)). `--soft`, `--mixed`, `--hard`, `--keep` and `--merge` keep the skip-worktree flags (see [Sparse checkout](work-trees.md#sparse-checkout)). A running rebase or cherry-pick's own
state folder (`rebase-merge/`, `sequencer/`) is not removed. `--hard --recurse-submodules` also moves the checked-out submodules, see [Submodules](work-trees.md#submodules). Covered against the real git by `crates/pyn-cli/tests/git_reset.rs`.
