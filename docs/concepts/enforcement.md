---
title: "Write rules"
description: "The rules every write that moves a branch passes, whichever route it takes: review, locks, paths and policy."
audience: user
---

# Write rules

Every write that moves a branch passes one check on the server before it is stored, whichever route it arrives by. The
routes are the **write paths**:

| Write path | Routes (`/v1/repos/{owner}/{name}/...`) |
| --- | --- |
| check-in | `POST checkin` |
| changeset | `POST changesets` |
| restore | `POST restore` |
| push | `POST push`, `POST push/packed`: new commits, merge commits, and moves onto commits another branch already has |
| merge | `POST merge`: a merge commit or a fast-forward |
| pull request merge | `POST pulls/{number}/merge` |
| conversion | none: the revisions a policy commit makes when it turns paths exclusive ([changing policy](pyn-toml.md#changing-policy)) |

Every other write route moves no branch: locks, uploads, reviews, settings, tags, and creating, renaming or deleting a
branch (the default branch is never renamed or deleted). The server's tests hold each rule against each write path, and
fail when a route that moves a branch is not one of them.

## The rules

**Review.** Once the repository's [review rule](pull-requests.md#the-review-rule) requires approvals, the default branch
takes changes only through an approved pull request. A direct write to it (any write path but a pull request merge) is
refused with `409 review_required` unless the caller is a repository administrator (`manage_roles`). Other branches are not
covered. A pull request merge takes exactly the head commit its approvals were judged at: when the head branch moves on
while the merge is written, the newer commits are not merged. The rule, and a pull request's reviews, are compared again in
the transaction that records the write: a rule that starts requiring approvals, or a review or dismissal that lands in
between, refuses the write with `409 policy_changed`, to be sent again. Provisional: the rule names no branches yet and has no bypass
list beyond administrators.

**Locks.** No write moves an [exclusive](shared-and-exclusive.md) path while another account holds a live lock on it. A
check-in, changeset, restore, merge resolution or pushed commit needs the writer's own lock for each exclusive file it
changes, deletes or adds back after a deletion, though not for one at a new path ([new files](#new-files-need-no-lock)); a
merge, a fast-forward, a pushed merge commit and a push that moves a branch onto existing commits are refused with
`409 lock_held` too, although they need no lock of their own when nobody else holds one (but see
[a file not edited from the one it replaces](#new-files-need-no-lock)). A pull request merge refuses the
same way, as `409 pull_locks_held` listing every holder, and as `409 lock_held` when a lock is taken while the merge is
written. No permission writes over a lock: an account with the `force_unlock` permission removes it first
(`pyn unlock --force`, which releases it and records it in the audit log), then writes. A rename
counts on both sides: renaming a file into an exclusive folder needs the lock on the new path, and renaming one out of it
needs the lock on the old path.

#### New files need no lock

Adding an exclusive file takes no lock and does not count towards the [lock limit](pyn-toml.md#lock-limit): nobody can be
waiting to edit a file that does not exist yet. A file is new when the branch being written has never had one at its
path: nothing in its history, followed through every parent, has had a file there, in any spelling, and no earlier
commit of the same push brought one in or merged one.

- Your lock on one spelling of a path covers the others, so a rename that changes only letter case needs one lock, and
  publishing it releases that lock.
- A spelling that differs only in letter case or Unicode form is the same path. Beside `Content/a.umap`,
  `Content/A.umap` is not a new file and needs a lock.
- A file the branch has deleted is not new, whichever commit of its history deleted it: a merge followed by a
  fast-forward forgets no deletion. Adding its path again needs your lock, also for an unrelated file that
  reuses the name, so that an old copy cannot bring the file back unnoticed: run `pyn lock <path>`, which works on a
  deleted path, then commit and push. A commit that takes the lock is refused while your copy is of the deleted file
  (`stale_base`). Merges, fast-forwards and restores are held to this too, on every branch: a file arriving where the
  target has deleted it needs your lock, unless it was written as exclusive by a commit whose first parent already has
  every addition and deletion of the path in the target's history. A version added while the path was shared needs it.
- A path only another branch has had is new. A branch the push creates starts with the files and deletions of the commit
  it starts from. The [first push](commits.md#the-first-push-is-an-import) into an empty repository needs no lock.
- Deleting a file and adding it again in one push, or renaming it, changes a file the branch has: the lock is needed.
- A push is judged commit by commit. A file that one of its commits adds from nothing stays new in its later commits. A file
  that arrives any other way, by a commit already on the server or by a merge, is a file from then on: a branch cut before
  the file existed that merges it in needs the lock to change or delete it.
- A file the push adds from nothing, on a branch that never had it, may be merged with a commit that deleted the same
  path without a lock. A file the
  branch had and a commit of the push changed still needs the lock when the merge keeps it over the deletion.
- On a server that has just been upgraded, the history of older commits is indexed in the background after it starts.
  Until then, adding a path that any branch of the repository has had may need the lock on a branch that never had it.
- A merge that takes a file as one of its parents has it needs no lock. One that writes other content, or drops a file its
  second parent has, needs it, as does a resolution in a server-side merge.
- Someone else's live lock on the path, in any spelling, still refuses the write.
- A file added without a lock does not replace one on the default branch without one. When a merge, fast-forward,
  pushed merge or pull request merge puts over the default branch's file of a path, in any spelling, a version that was
  not edited from it (added again after a deletion, or added apart from it on another branch, even if its conflict was
  settled there), it needs your lock on the file (`409 lock_required`), unless the content is the same. So does a version
  written, or a removal made, while the path was shared, by a branch that had not picked the policy up. Other branches
  are not covered. Where the default branch's version has no revision number, equal content is not enough to count
  as edited from it: the writer's history has to hold the commit that made it.

Two people can add the same path on two branches. The lock does not prevent it: the second merge finds the file added on
both sides and stops with a [conflict](merging.md).

**Spellings.** A write may not add a path that is another spelling of one the branch has: different only in the case of
the extension or in Unicode form (`409 path_collision`). A lock covers every case and Unicode spelling of its path. See
[paths that name one file](pyn-toml.md#paths-that-name-one-file).

**Paths.** A write may not bring a path onto a branch that a client could not write into a work tree on every platform:
nothing in `.pyn/local_only/` at any depth, in any spelling of that name; no `.pyn` recorded as a symbolic link, at any depth (a path already in history is left alone by a push and removing one is always accepted, by push or by changeset); `.pyn` itself only as a folder spelled exactly so (`.PYN/x` and its
Windows short name `pyn~N` at the root are refused); `.pyn/pyn.toml` and `.pyn/ignore` only as files spelled exactly so
(`.pyn/PYN.toml` is refused); no `.git` or `git~N` component, no Windows
device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0` to `COM9`, `LPT0` to `LPT9`, with any extension), no `:`, `<`, `>`, `"`,
`|`, `?` or `*`, no component ending in a dot or a space, and no drive prefix. Such a path is refused with
`400 invalid_path`, also when a merge or fast-forward would bring it from a branch an older server let it onto. Removing
one is always allowed, so a repository that has one can be cleaned up. The rules are the ones `pyn update`, `pull` and
`clone` apply before writing a file ([path rules for new writes](pyn-toml.md#path-rules-for-new-writes)).

**Policy.** A write is judged under the policy stored at the moment it is written, not the one a server process last read:
the server reads the policy file's revision on the default branch (and on the target branch) when it judges the write, and
the store compares it again in the same transaction that records the write. When a policy commit landed in between, on
this server or another one serving the same database, nothing is written and the answer is `409 policy_changed`; sending
the write again judges it under the new policy (a path that just became exclusive then needs its lock). A write that names
the branch head it builds on (a push, a merge, a fast-forward) is refused by that check first when the policy commit
moved the same branch (`not_fast_forward` or `merge_stale`). A conversion follows the policy commit that made it and is
not judged again. Each commit keeps the policy file's revision it holds, so the check reads a row rather than the history.

A refused write leaves nothing behind: no commit, revision or branch move, and no lock is released.
