---
title: "Merging"
description: "Merge base, merge commits, conflicts and resolution, for shared and exclusive paths."
audience: user
---

# Merging

Merging brings the commits of one [branch](branches.md) (or any commit) into another. It follows git's model, extended only
where exclusive files need it: shared paths are merged by content, exclusive paths take the side that changed the file since the merge base and conflict when both did, and a mode conversion that met parallel work is a conflict the person decides.
A [pull request](pull-requests.md) proposes a merge and carries the discussion. Remotes are separate work, see [Remotes](git/remotes.md). In a git repository `pyn merge` follows git instead, see [Merging on a git home](git/merge.md#merging).

## The operation

`merge(source, target)` takes a **source** (a branch name, or a commit id or abbreviation) and a **target** branch (the
default branch when none is named). The target moves; the source does not. The server works out one of four outcomes and
reports it, and a **preview** reports the same without changing anything:

| Outcome | When | What changes |
| --- | --- | --- |
| `up_to_date` | the source is the target's head or one of its ancestors | nothing |
| `fast_forward` | the target's head is an ancestor of the source | the target moves to the source's commit, no new commit |
| `merge` | the histories diverged, or a merge commit was asked for | one new commit with two parents, the target's head first, and the target moves to it |
| `conflicted` | some paths cannot be merged without a decision | nothing (preview only; a merge that is asked for is refused with `merge_conflict`) |

A fast-forward gives the branch the source commit's revision numbers, also for an exclusive file with equal content. Such
a file needs no lock, and a live lock on it, anyone's, stays and does not refuse the fast-forward (`.pyn/pyn.toml` is not
skipped this way).

A fast-forward can be refused (`not_fast_forward`) or a merge commit insisted on (a no-fast-forward merge) with the
request's `fast_forward` setting: `allow` (the default), `never` or `only`. A merge into a branch with no commits yet (only
the default branch can be empty) is a fast-forward.

The server is stateless between a preview and the write. The write names the commit the caller saw as the target's head
(`expect_target`); if the target moved since, nothing is written and the answer is `409 merge_stale`. Writes to one
repository are serialized, so the merge is computed against exactly the head it commits on.

## The merge base

The **merge base** of two commits is their lowest common ancestor, taken over every parent: a common ancestor that no
other common ancestor descends from.

- **One base**: the usual case. The three-way merge compares each path in the base, in the target ("ours") and in the
  source ("theirs").
- **No base**: the histories share nothing. The base is empty, so a path both sides added with different content is a
  conflict, and a path one side added is taken. (pyn does not refuse unrelated histories; two branches of one repository are
  always related unless the history was imported.)
- **Several bases** (a criss-cross merge, where two branches merged each other in both directions): the same strategy as
  git's recursive merge. The bases are merged with one another into a **virtual base**, which is never committed: they are
  taken in order of commit id, the first is merged with the second against the bases of those two (recursively), the result
  with the third, and so on. A conflict inside the virtual base is resolved the way git does, with the conflict-marker
  text (or the first base's version for a whole-file conflict), so the real merge sees the disagreement and does not
  silently pick a side. Recursion is capped at 4 levels; deeper than that the virtual base of a pair is empty, which can
  only make the real merge report more conflicts, never fewer. When a conflict is reported against a virtual base, the
  report carries the base's content inline, since no revision holds it.

## Per path

The merge looks at every path whose revision differs between the two heads. A path's mode is the one the policy the merge result has gives it: the later of the two sides'
[effective policies](branches.md#the-effective-policy-of-a-branch) (the higher-numbered policy commit), so merging the
default branch into a branch brings its policy commits, and a merge into the default branch is decided under the policy in
force there. A branch cannot change a path's mode.

### Shared paths

Three-way by content, on the base, ours and theirs versions of the path:

- same content on both sides, or changed on one side only: that side's content;
- changed on both sides, as text: a line-based three-way merge ([`pyn-merge`](https://github.com/avalon-initiative/pyn/blob/main/crates/pyn-merge/src/lib.rs), diff3
  over Myers diffs). Changes whose ranges overlap or touch are merged only when identical, otherwise the region is a
  conflict, as in git;
- changed on both sides and binary (a NUL in the first part of either, a symbolic link, or larger than 8 MiB), or text
  whose merge would cost too much (the lines of the three versions times 2000 above a billion, about 500000 lines in
  all): a **whole-file conflict**; a binary file is never merged. Text merges run off the request threads, at most
  `PYN_MAX_CONCURRENT_MERGES` at a time (see [configuration](../configuration.md));
- one side removed the path and the other never changed it: the path is removed;
- one side removed the path and the other edited it: a whole-file conflict. Resolving it by removing the file is not
  supported yet in a server merge;
- a path that is a file on one side and a folder on the other cannot merge (`invalid_request`);
- the git file mode (regular, executable, symbolic link) merges the same way, independently of the content; both sides
  changing it differently is a conflict.

### Exclusive paths

An exclusive path has no content merge. Its revisions form a tree: each records the revision it was based on, and a
branch's pointer is its revision at the branch head (decision #299, #245 item 9). The merge compares what the two sides
hold (content, file mode, removal) with what the [merge base](#the-merge-base) holds, as git does (decision #2784):

- **equal on both sides**: the target keeps its revision, and nothing is asked of any lock;
- **changed on the source alone**: the source's revision is taken. It writes no revision, but is refused with `lock_held`
  while another account holds a live lock on the path ([write rules](enforcement.md#the-rules)). A removal is a change,
  so removing a file on one branch merges into a branch that left it alone;
- **changed on the target alone**: the target's stays. A change that a side made and then put back is no change;
- **changed on both, differently**: no automatic pick. The path is a conflict that is never merged (reported as
  `binary`, the whole-file conflict kind, or `delete_modify` when one side removed the file, with mode `exclusive`; the
  base and the revisions present are given) and blocks only itself. A person chooses a side, or new content, and takes
  the lock; the choice, also of what the target already holds, is recorded as a new revision based on the target's
  pointer.

A resolution for a path with no conflict that replaces what the merge would have kept needs the lock too
(`lock_required`), unless it takes the source's version along its recorded line.

Where the two sides have several merge bases, those are merged first. A path the bases themselves changed differently
conflicts unless both sides hold the same.

The revision a branch **shows** for a path need not be the one its version came from: merging an equal file keeps the
target's number. The server records that second revision, the **line revision**, where it differs. A take of a version
whose line revision does not descend from the target's (through the recorded bases, or because the commit that made it
has the other's commit in its history) needs the merger's lock (`lock_required`). This happens where two branches added a
file apart, one then edited it, and the target holds the higher number. The other lock rules, the one for
[adding a file back](enforcement.md#the-rules) included, judge the line revision too.

A version written while the path was shared may have no revision number: the files of the two commits say what each side
holds, and it counts as a shared version below. A side that removed the path that way has no removal revision: a path the
merge base holds and that side lacks is a shared removal. Resolving a conversion conflict over such a version writes a new
revision of an exclusive path, under the merger's lock.

The one exception is a path that was **converted** from shared to exclusive while another branch kept changing it as a
shared path (decision #195 item 4). A version of it that was made under the shared mode and that the other side's history
does not contain is a **diverged version**, whether it was made before the conversion or after it (a branch that had not
picked the policy up kept committing the path without a lock). A side that did not change the path since the two split
takes the other side's result, a removal included, whatever happened to its mode in between. When one side holds a diverged version and the other
a different one that it changed too, the path is a conflict that is never merged automatically, and it blocks only itself: the rest of the
merge is computed as usual. On the default branch it is a conflict even when the default branch left the path alone: a shared
version made outside its history never replaces or removes a file of an exclusive path by itself. A merge into another branch
takes it. A file that the default branch does not have is added, as any new file is. Two sides with the same content never
conflict. A merge made locally and pushed is judged by the same rules. It is reported as `exclusive_conversion`, with
both versions and the base, and with **what happened and when** (`conversion`): the conversion revision, the policy
revision in force and who made the change and when, and the diverged version that was stranded with its author and time.
`pyn merge` prints it as one sentence per path. The person chooses the content that becomes the next revision of the path, which may be either version or something new, and takes the lock as for any exclusive edit (`lock_required`
otherwise; the lock request may name the branch being merged into even though that branch has not picked the policy up yet);
the new revision is based on the target's pointer for the path, which the lock is requested against (`--base`). In this conversion conflict, choosing the content the taken revision already
has needs no lock and writes nothing.

The same report was given when the conversion happened: see [stranded versions](pyn-toml.md#stranded-versions).

Exclusive-to-shared (decision #195 item 3) never conflicts: the old line is ordinary ancestry, and the path merges as a
shared path from then on.

## Submodules

A [submodule entry](commits.md#submodule-entries) is merged by its commit id alone, since the server does not hold the
other repository. The side that changed it from the merge base wins, adding and removing included. A merged result with a
file or folder where it holds a submodule is refused as `invalid_request`, like a file that is a folder on the other side.

Where both sides changed it differently, or a criss-cross history's bases disagree about it, both the preview and the
merge are refused with `merge_conflict` naming the paths; there is no report with these, and they take no resolution:
merge such branches in a clone and push the merge commit. A pull request lists them in its `conflicts`
(`delete_modify` where one side has no submodule there, otherwise `binary`). Git would instead fast-forward the submodule
when one commit descends from the other, which needs the other repository.

## What a merge commit holds

- **Parents**: the target's head, then the source's commit.
- **Tree**: the target's tree with every path whose merged content differs from the target's replaced. Trees are plain git
  trees (decision #245 item 9).
- **Revisions**: a path whose merged content equals the taken revision's (the usual case: only one side changed it)
  writes no revision; the commit records a **pointer** to that revision, as every commit does ([branches](branches.md#the-revision-of-a-path-at-a-commit)).
  A path whose merged content is new (a text merge, or a resolution) or is not the content of the taken revision gets a
  new **merge revision**, appended to the path's line like any checkin and covered by the commit's id and its own hash. A
  new revision is based on the target's revision of the path, if it has one. A merged shared path makes no revision.
- **Message**: `Merge branch '<source>' into <target>` unless one is given. The author and committer are the person who
  merged.
- **Policy**: a merge into the default branch that brings a different `.pyn/pyn.toml` is a policy commit: the file must
  parse and not [share itself](pyn-toml.md#pyntoml-is-a-tracked-file), the merger needs the `edit_policy` permission, and the new policy applies and converts paths exactly as a direct
  policy commit does (decision #38, [policy](pyn-toml.md)), and the report of the merge lists the
  [stranded versions](pyn-toml.md#stranded-versions) it caused (`stranded`). On any other branch the file is just a file.

## Conflicts and resolution

This is the flow of the server's merge, which a workspace without local commits uses. The conflict state lives in the **client**; the server is stateless and stays the authority.

1. The client asks for a preview: the outcome, the paths the merge changes (each with the content it ends up with, and
   when that is new text the three inputs to merge it), the paths it removes (`removed`), and the conflicts. A conflict names the path, its mode, why it is a
   conflict (`content`, `both_added`, `binary`, `delete_modify`, `file_mode`, `exclusive_conversion`) and the **base**,
   **ours** and **theirs** versions: revision, blob id, file mode.
2. The client writes the working tree: clean changes and removals applied, text conflicts as diff3 markers, binary and other
   whole-file conflicts left as ours. The merge is recorded locally so that `status`, `add`, `commit` and `merge --abort`
   know about it.
3. The person resolves each conflicted path in the working tree and stages it with `pyn add`. Until then the path is
   **unmerged**.
4. `pyn commit` completes the merge: the staged content of each conflicted path is uploaded and sent as the merge's
   **resolutions** together with the commit the merge started from. The server recomputes the merge on those commits,
   requires a resolution for every conflict (`merge_conflict` otherwise, naming the paths), refuses one for a path the
   merge does not touch, applies the lock rules above, and writes the merge commit. The client never supplies the clean
   results, so it cannot smuggle content past the merge; a resolution may also replace a cleanly merged path's result, as a
   checkin could.
5. `pyn merge --abort` puts the files the merge touched back to the target's revisions and forgets the merge. Nothing was
   written to the server, so there is nothing to undo there.
   It refuses, naming the files, when a file the merge brought in cleanly was edited after the merge (staged or not), since
   the edit would be lost; conflicted files are reset as in git. Concluding the merge instead leaves an unstaged edit in the
   working tree.
6. A merge that is broken off while it writes, because a file changed under it or the server went away, is not in progress. It
   lists what it did and how to take it back, after which it can be run again.

## API

| Request | Returns |
| --- | --- |
| `POST /v1/repos/{owner}/{name}/merge/preview` `{source, target?, fast_forward?}` | the merge report, changes nothing; needs read access |
| `POST /v1/repos/{owner}/{name}/merge` `{source, target?, fast_forward?, message?, expect_target?, resolutions?}` | the merge report with the resulting `commit`; needs the `checkin` permission |

Errors: `merge_conflict` (409, unresolved conflicts, paths named), `merge_stale` (409, the target moved),
`not_fast_forward` (409, a fast-forward only merge that cannot fast-forward), `branch_not_found`, `commit_not_found`,
`lock_required` and `stale_base` for a resolution on an exclusive path, `lock_held` for an exclusive path someone else
holds, `forbidden` and `invalid_rules` for a policy file, and the [write rules](enforcement.md)' `review_required`,
`policy_changed` and `invalid_path`.
A merge is audited as `branch_merged`, and each new revision as a checkin.

## Merges in a workspace with local commits

In a workspace with local commits, the default ([workspace](workspace.md#the-local-store)), `pyn merge` and `pyn pull` make
the merge in the local store, as git does, and nothing reaches the server until `pyn push`.

`pyn merge <what>` takes, in this order: a local branch, `origin/<branch>` as last fetched, a tag, a branch of the server
(fetched first), or a commit. A local branch wins over the server branch of the same name, as in git: `pyn fetch` and merge
`origin/<branch>` for the server's. `-m`, `--no-ff`, `--ff-only`, `--no-commit`, `--continue`, `--abort` and `--preview`
work as below, and the default message is git's (`Merge branch 'topic'`, ` into <branch>` unless the branch is `main` or
`master`).

- Staged changes, and edits to a file the merge changes, stop it; `--autostash` (or `merge.autoStash` in the git
  configuration) puts them aside and back, see [Stash](stash.md#autostash).
- A **fast-forward** moves the local branch and writes the files.
- Otherwise the files are merged per path by the rules above and a **merge commit** is made. Several merge bases are merged
  into a virtual one. Unrelated histories are not refused, and a deletion against an edit can be resolved either way.
- A permission change on one side and an edit on the other both count, as in git, also in a rebase, a cherry-pick and a pull.
- An **exclusive** file both sides changed is a conflict, also while you hold its lock; take a side
  (`pyn checkout --ours|--theirs -- <path>`), stage it and conclude with `pyn commit`. The person's own version, or
  new content, needs the lock to conclude. Taking the file as the server's tip has it needs none when the other version is
  from a local commit; push then asks for the lock, because that commit and the merge each make a revision, and names
  [the way to leave the change out](workspace.md#local-commits). When both versions are the server's, as in a merge of
  another server branch, either choice needs the lock to conclude.
- A file that conflicts as exclusive but that the server shares, on the branch the local one follows and on the default
  branch, is concluded without a lock, also in a pull, a cherry-pick, a revert or a rebase. `pyn commit` asks the
  server; unless it says that it shares the file, the lock stays required.
- Concluding a merge or pull of such a file is refused while the server lacks what decides about the lock: the local branch
  follows no server branch or one that the server has deleted, or it follows the default branch and has unpublished changes
  to `.pyn/pyn.toml`. Concluding a cherry-pick, a revert or a rebase on a branch the server lacks is refused too when the file is
  exclusive at the server's commit the branch starts from, since the push will need the lock, also when the file is taken as that
  commit has it but another commit of the push changes it. Give the operation up, publish the
  branch and start again: the refusal names the commands, which publish a branch the server lacks
  [at the commit it starts from](workspace.md#local-branches).
- A file the server has takes the mode it lists at the newest server commits of both sides, also those that an earlier
  merge brought in, by the later policy where they differ.
- A file the server does not have yet takes its mode from the local branch's policy file; when only the other side has
  one, it is exclusive. When neither side has a policy file, the repository's
  [initial or import policy](repositories.md#the-policy) decides, or the file is exclusive if the server's default
  branch already has a valid policy file. With no server it is shared.
- Uncommitted changes to files the merge leaves alone are kept; a merge that would overwrite others is refused.

The server judges the merge when it is pushed, with the rules above:

- A merge commit is pushed like any commit ([merge commits in a push](commits.md#merge-commits-in-a-push)): the side of an
  exclusive path that [alone changed it](#exclusive-paths) is adopted, a path both changed needs a new revision under the
  pusher's live lease,
  also when the merge takes the version the branch's head has. An exclusive change in another commit of the push needs the
  lock and makes its revision too, also when the merge drops it.
- A fast-forward `pyn merge` (or a `pyn rebase` with nothing to replay) made onto commits the server already has is published by the server's own fast-forward
  (`POST .../merge` with `fast_forward: only` and `expect_target`), so it needs no lock beyond what that merge needs. This
  is so only for a push of exactly what one or more such fast-forwards in a row made: to the branch the local one followed
  (the server branch of its name when it followed none), from a commit the server's head holds (the local branch may have
  been behind), with the local branch not moved since (a commit, a reset to another commit, a rename or a recreation ends
  it, even if the branch is later back on the same commit; `pyn reset` to the current commit does not). Every other push is
  an ordinary one, which needs your lock on each existing exclusive file the commits change, also for commits the server
  already has. So push a fast-forward before committing on top of it, or lock those files. When a push is refused for a
  missing lock and the server already has every commit in it, the refusal also names the commands that merge them again.
- When the server's branch moved before the merge was pushed, the push is refused (`non-fast-forward`). `pyn pull` merges
  the server's commits, after which publishing needs your lock on the exclusive files the fast-forward changed. To avoid
  the locks, with nothing else committed on the branch, run `pyn reset --hard origin/<branch>` (this discards uncommitted
  changes) and merge again.
- Merging a local branch that was never pushed (not a fast-forward) needs no separate push: `pyn push` sends its commits with
  the merge ([side commits](commits.md#side-commits)). An older server needs that branch pushed first, and `pyn push` says so.

A conflict inside a pull is the same flow, see [conflicts in a pull](commits.md#conflicts-in-a-pull). The errors a push of a
merge can give are `merge_conflict`, `lock_required`, `lock_held` and `not_fast_forward`.

## Command line

`pyn merge <branch>` merges the branch into the workspace's branch, with git's flags: `-m <message>`,
`--no-ff`, `--ff-only`, `--no-commit` (stop before committing, leaving the merge in progress) and `--abort`. `--preview` is
pyn's own: it prints what would merge and what would conflict and changes nothing. See [the workspace](workspace.md#merging)
for what the workspace shows.
