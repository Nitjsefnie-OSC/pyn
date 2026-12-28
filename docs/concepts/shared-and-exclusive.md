---
title: "Shared and exclusive paths"
description: "The idea behind PYN on one page: merge freely, lock deliberately."
audience: user
---

# Shared and exclusive paths

The idea behind pyn on one page. The rest of the [concepts](README.md) fill in the detail.

Version control assumes two people can change the same file and the system can combine the results. That holds for source code. It
fails for a `.uasset`, a texture, a 3D model, a scene saved as a binary, a design file: there is no merge, so the second person
to save either loses work or has to redo it by hand.

pyn gives each path one of two modes, set in the repository's [`.pyn/pyn.toml`](pyn-toml.md):

| Mode | Meaning | Who may change it |
| --- | --- | --- |
| `shared` | Edited concurrently and merged, as in git. | Anyone with write access, any time. |
| `exclusive` | One editor at a time, enforced by the server. | Only the holder of the lock. |

The mode is a policy choice, not a file-type rule: a text scene can be exclusive, and a binary can be shared if the team accepts
whole-file conflicts. The file is versioned, so the rules change through a reviewed commit like code.

![A repository in the web app: a banner says one exclusive file is locked by qa-erin, folders are marked shared or exclusive, the locked folder shows a count of one lock, and the side panel counts 2 exclusive and 3 shared files.](../images/repository-overview.png)

*A repository in the web app: which paths are exclusive or shared, and who holds a lock right now.*

## A worked example

A team keeps a game level (`Content/Maps/Arena.umap`, exclusive) and its gameplay code (`Source/Arena.cpp`, shared) in one
repository.

1. Ana runs `pyn lock Content/Maps/Arena.umap`. The server grants a lease (8 hours by default) and the file becomes writable in her
   workspace. Everyone else's copy stays read-only.
2. Ben runs the same command. The server refuses with `lock_held`, naming Ana and when the lease ends. Two things stay true
   for Ben while Ana holds the lock:
   - **He still has the level.** His workspace keeps the latest published version of `Content/Maps/Arena.umap`, read-only:
     `pyn update` and `pyn pull` bring it up to date whether or not anyone holds the lock. He can open it, play it or
     build against it. What he does not see is Ana's work in progress until she publishes it.
   - **He can edit it, but cannot publish it.** The read-only bit is a convenience, not the guarantee: `pyn edit` makes
     the file writable (it names Ana as the holder first and asks, `--yes` skips the question), and Ben can change it and even commit locally. The server, which is the source of truth, refuses
     his `pyn push` of that file until he holds its lock. If Ana publishes first, his edit is based on an older version
     and a level cannot be merged, so he keeps one side, his or hers
     ([a copy edited on an older revision](workspace.md#working-in-a-workspace)). Working around the lock is allowed,
     but that is the work the lock exists to save.

   Most of the time Ben waits, or works on `Source/Arena.cpp` instead.
3. Ben and Ana both edit `Source/Arena.cpp`. Each commits; the second `pyn pull` merges the two, like git. A true conflict is resolved
   in the usual way.
4. Ana runs `pyn commit` and `pyn push`. The new level version is uploaded and her lock is released. Ben can now lock the level, and
   starts from her version, not an older one: a lock is only granted when the caller's copy is based on a commit whose revision
   of the file is the current one.
5. A long session can outlast the lease. `pyn locks --watch` shows a warning when the lease is about to end (`lock.expiring`), and
   `pyn lock --renew` extends it ([leases and renewal](README.md#leases-and-renewal)).
6. If Ana had left for a holiday without unlocking, the lease would run out by itself. An administrator can also remove a lock at
   once with `pyn unlock --force --reason "..."`; the reason is recorded in the audit log.

![A locked exclusive file in the web app: the file header shows the Exclusive badge, the holder qa-erin with the time left on the lease, and the rule that made it exclusive, matches rule "locked/".](../images/locked-file.png)

*An exclusive file while someone holds its lock: the holder, the time left on the lease, and the policy rule behind the mode.*

## What the server enforces

The server is the only enforcer. A change to an exclusive file is rejected unless the caller holds a live lock and the change is
based on the current head, whichever client sent it. Adding a file the branch never had needs no lock
([new files](enforcement.md#new-files-need-no-lock)). The base is checked when the lock is taken: the lock request names
the commit the client's copy is based on (`base_commit`), and the server works out the path's revision at that commit from its
own history. The commit may be on any branch, since a path has one lock across branches. The lock is refused with
`stale_base` unless that revision is the locking branch's current revision of the path (or an older one holding the same,
as below); a path no file has on either side
(never added, or deleted) counts as the same. The comparison and the grant are one step: a commit that moves the branch's
revision of the path in between, such as a pushed merge that takes the other side's revision without a lock, gets the
lock refused with `stale_base` instead of granted on a stale base. For a local commit the CLI names the newest server commit the
local work has taken in, so a local version of an older revision is refused. A workspace copy that is only behind (unchanged
since its revision) is not refused: the CLI takes the lock on the head revision and then brings the copy up to date
([workspace](workspace.md)). A copy with changes on an older revision is not refused either: editing an exclusive file
without the lock is allowed, and the lock is what keeps others from publishing while the person catches up. The CLI takes
the lock on the head revision and keeps the changes, and refuses to commit or push the file until the person keeps one
side, theirs (the head, with the changes set aside as `<file>.mine`) or mine (the changes as the next revision after
the head) ([a copy edited on an older revision](workspace.md#working-in-a-workspace)). The server does not track that
state: the base the CLI sends is its statement of what the published change will build on, and publishing still needs
the lock and a base equal to the head. In a pushed merge, an exclusive path both sides
changed is accepted only under the pusher's lock, as the person's resolution
([merges pushed from a local store](merging.md#merges-in-a-workspace-with-local-commits)); pushed merges are not checked again.
A merge, pushed or not, and a fast-forward that would move an exclusive path someone else holds a live lock on are refused
with `lock_held` ([write rules](enforcement.md#the-rules)). One that puts over the
default branch's file a version not edited from it needs your own lock ([new files](enforcement.md#new-files-need-no-lock)). The
read-only bit on disk is a convenience that stops an editor saving the file in the first place; deleting it does not skip the
lock, it only means the rejection comes at commit time instead of save time. A rejected change leaves nothing behind.

A check-in, and each entry and deletion of a changeset, may name its base the same way, with `base_commit` (it wins over
`base_revision`). What counts as stale depends on the path's mode:

- A shared path is `stale_base` when its content, file mode or presence at that commit differs from the branch's. A change
  that was made and then undone does not count, as in git's three-way merge.
- An exclusive path is `stale_base` unless its revision at that commit is the branch's current one, or an older one from
  the branch's history where the branch has shown only that content, file mode and presence since (decision #2784): no
  commit under its head, stored after the older revision was made, records another version of the path or is a merge
  that holds one. Equal files can sit under two numbers, after a fast-forward for example. A change that was made and
  then undone does count here, and so does a restore. With more than 2000 such commits the older revision stays stale.
  A lock request's base is judged the same way.

The comparison is made in the step that writes, so of two writes from the same base only one is taken.

A lock does not wait for a change on another branch. Publishing releases the lock, so a change to the path can sit on
a branch no one has merged while the path is free to lock again. The grant then carries a warning, `unmerged_changes`: each
other branch whose current version of the path is not in the locking branch's history of it, with its revision number (none for
a version written while the path was shared and given none), who made it and when. `pyn lock` prints one `warning:` line per branch and `--json` has the list under `lock`. The warning never
refuses the lock; the two changes still need one side kept at merge time.

The base is compared by revision and by the file the branch has, so a version with no number cannot be replaced from an
older copy. Equal content alone is not enough. So the rollback cases go as follows:

| Case | Lock from | Result |
| --- | --- | --- |
| `pyn restore` of an older version | The commit the restore made | Granted: a restore is a new revision based on the current one. |
| | A commit before the restore, even one whose content the restore brought back | `stale_base`: that copy has not seen the newer revisions or the restore. |
| A merge that keeps a branch's older version | The merge commit | Granted: keeping the older content is a new revision, made under the merger's lock. |
| | The first parent, or the other branch's tip (now in the branch's history) | `stale_base`: their revision is not the one the merge made. |
| | The other branch's tip, locking on that branch | Granted: that branch's current revision is still the older one. |
| A reset to an older commit | A commit at or after the path's current revision | Granted: the path did not change since. |
| | A commit before the path's current revision | `stale_base`: update (or pull) first. |
| A commit the server does not know (never pushed) | | `commit_not_found` (404): the server cannot tell which revision it holds. |
| A commit on another branch | One whose revision of the path is the locking branch's current one | Granted. |
| | One whose revision of the path is older, or any other | `stale_base`. |
| A deleted or not yet added path | A commit without the file, the branch without it either | Granted. |
| | A commit without the file, the branch with it (or the reverse) | `stale_base`. |

A request without `base_commit` may still name the revision itself (`base_revision`); that form is deprecated and kept
only for older clients. For an exclusive path the number must be the branch's current one, and the file it holds the one the branch has; a
version with no number is named by `base_commit` only. For a shared path it stands
for the file that revision holds, compared like `base_commit`; no number means no file.

The base check sees only what the client states. A commit recorded in a local store names its parent, and a push is
accepted when that parent is the head. If the content was edited from an older revision and committed on top of the head,
the server sees a change based on the head and cannot tell. The CLI therefore refuses such a commit, records for every
exclusive path a local commit changes the revision it was edited from, and refuses to push one that is older than the
server's head, or has no record because an older CLI made it, until the person keeps one side
([local commits](workspace.md#local-commits)).

## Exclusive is not large-file storage

People coming from git often read "exclusive" as "the LFS files". The two are independent:

- **The mode is a collaboration rule.** It comes only from the repository's `.pyn/pyn.toml`: whether a path is edited by
  anyone and merged (`shared`) or by one person at a time under a lock (`exclusive`). Nothing else sets it, not a file's
  size, its type, or a `.gitattributes` entry.
- **Large-file handling is storage and transfer.** On a PYN server every file is stored the same way whatever its mode:
  content over 1 MiB is split into chunks and deduplicated ([storage](storage.md)), and changing a path's mode moves no
  data. Git LFS is how large content is stored and moved for git homes and stock git clients; the server takes LFS
  content like any other file ([Git LFS API](lfs.md)), and stays the authority on modes and locks.

So any file can be either mode. A small text file can be exclusive, for example a production configuration only one
person should change at a time, or a text scene format the team does not want merged. A large file can be shared, for
example a dataset that is only ever replaced whole, where the team accepts that the last push wins. Storage counts all
content the same way whatever its mode, with LFS objects counted next to revision content ([limits](limits.md#what-can-be-limited)).

On a git home the two map to separate git concepts:

| PYN | Git | Where |
| --- | --- | --- |
| `exclusive` in `.pyn/pyn.toml` | the `lockable` attribute in `.gitattributes`, locks through the Git LFS Locks API | [Git LFS on a git home](git/lfs.md) |
| Large content | `filter=lfs` in `.gitattributes`, transfers through the Git LFS Batch API | [Git LFS API](lfs.md#large-files-the-batch-api) |
| Where the two disagree | `pyn policy lint` in a git work tree lists `lockable` paths that are shared and exclusive paths that are not `lockable` | [lint](git/lfs.md) |

Because `pyn.toml` is the authority, an LFS-tracked file is not exclusive by being tracked: a lock taken with
`git lfs lock` on a path the policy makes `shared` is only advisory, and a check-in of that path never consults it
([locks and mapping](lfs.md#locks-mapping-to-pyn-locks)). The files a team would track with LFS, binary assets that
cannot be merged, are usually the ones to make exclusive. The [starter policy](pyn-toml.md#the-starter-policy) already
does this for about 35 common kinds, and `pyn policy lint` points out where `lockable` and the policy disagree.

## Choosing a mode

- Mergeable text (source, configuration, documents, text scenes): `shared`.
- Binary or generated files that two people cannot combine: `exclusive`.
- Unsure: a repository whose policy file is missing or empty treats everything as exclusive, the safe side. A repository made with
  `pyn repo create` starts with a [starter policy](pyn-toml.md#the-starter-policy) that is `shared` and locks about 35 well-known
  binary kinds.

For game projects see [Using pyn for a game project](../engines.md). For a team that already uses git, see
[Coming from git, Perforce or Unity Version Control](../coming-from.md), which also covers keeping git and adding locks.
