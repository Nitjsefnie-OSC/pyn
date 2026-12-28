---
title: "Concepts"
description: "The pyn model: file history, collaboration policy and branch state, locks, deletions, restores and the audit log."
audience: user
---

# Concepts

New here? [Shared and exclusive paths](shared-and-exclusive.md) is the model on one page.

pyn separates three things that most version control systems fuse together. Each exists per [repository](repositories.md): a
server hosts many, addressed as `owner/name`.

1. **File content history.** The history is the commits, named by hash; nothing is ever rewritten, and a restore adds a
   new version with old content. An exclusive path also has immutable, numbered revisions (1, 2, 3, ...); a shared path
   has none and is identified by its content (see [commit hashes and revision
   numbers](commits.md#commit-hashes-and-revision-numbers)).
2. **Collaboration policy.** Each path is `shared` (git-style: concurrent edits are allowed; merged by [`pyn merge`](merging.md), see [git compatibility](git-compatibility.md)) or
   `exclusive` (one editor at a time, enforced by the server). Policy is decided by [`pyn.toml`](pyn-toml.md) and is
   not a file-type classification: a text file can be exclusive and a binary can be shared.
3. **Branch state.** A [branch](branches.md) is a name pointing at a commit, and a commit's state gives the revision of each
   path it references. An exclusive file is still part of branch history; the lock only controls who may modify it *right now*.

## Exclusive files and locks

Exclusive files are materialized **read-only** on disk (a repository or organization can
[turn that off](pyn-toml.md#read-only-default)). To edit one, a user runs `pyn lock <path>...`; the server
grants a **leased lock** (8 hours by default) if nobody else holds it and the user's copy is at the current head. Given
several paths, `pyn lock` and `pyn unlock` treat each on its own: a refused path is reported and the others still go
through, and the command then exits `128` naming how many were not done.
Publishing the change (`pyn commit` and then `pyn push`; see [local commits](workspace.md#local-commits)) uploads the new content, creates the next revision and releases the lock;
`pyn unlock <path>...` gives the lock up without committing.

`pyn lock` takes file names. A path with `*`, `?` or `[` is refused unless a file has that very name. A path with no file on the
branch or in the workspace is still locked, so a new file can be locked before it exists, but a warning on standard error says
so, or names the file that differs from it only in case. A token that cannot read the branch's files gets no such warning, and
can lock a name with those characters only when the file is in the workspace.

![The Locks tab of a repository: one lock on locked/castle.blend, held by qa-erin, mode Exclusive, taken 3 hours ago, with the time left on its lease, and filters for all, mine, expiring soon and stale locks.](../images/locks.png)

*Every live lock in a repository, with its holder and how long the lease has left.*

`pyn commit a b c -m "message"` records [the named paths](workspace.md#committing-named-paths), and `pyn commit -m "message"`
what `pyn add` staged (see [staging](workspace.md#staging)), as one commit that `pyn push` publishes whole as a **changeset**: one message, and every stale-base and lock
check must pass or nothing is applied (no revision is written and no lock is released). The revisions of a changeset share
a changeset id, shown by the API, and each path still has its own per-path revision number. The multi-path changeset route
(`POST /v1/repos/{owner}/{name}/changesets`) refuses `.pyn/pyn.toml`; a policy change is a commit that the server validates
before recording it ([changing policy](pyn-toml.md#changing-policy)), and `pyn push` publishes a changed `.pyn/pyn.toml` like
any other commit ([workspace](workspace.md#the-policy-file)). Each revision of a changeset is hashed like any other and
covers the commit it was made in, which covers the whole tree.

## Deleting a path

A changeset can also remove paths: `pyn add` stages a tracked file that was deleted from the workspace, `pyn add -u` and
`pyn commit -a` do it for every such file, and `pyn commit` records the removals with the rest as one commit (the changeset API takes them
as `deletions`, each with the revision the caller saw). A deletion is a normal revision of the path, marked `deleted`, with its
author, time, message and `restored_from` empty, and it gets an audit event, `delete`. Nothing is erased: the path's earlier
revisions stay in history and `pyn log <path>` shows the deletion, and `pyn get <path> --rev N` still reads an older revision. The
path leaves the branch's files, trees and snapshots, and its content cannot be read at the head.

- Deleting an exclusive path needs the caller's live lock, which the deletion consumes like a checkin; without it the changeset is refused
  (`lock_required`, or `lock_held`) and nothing is written. A shared path follows the shared rules: the base must be the branch's
  revision (`stale_base` otherwise).
- A path the branch does not have, or has already deleted, cannot be deleted: `404 path_not_found`, and nothing is written.
- A deletion is judged and recorded on one branch; other branches keep the path until a merge brings the deletion (a merge that
  meets a deletion on one side and an edit on the other is a conflict, as before).
- The path can be written again. A caller that sees no file may send no base; the server takes the deletion revision as the
  base, so the new revision continues the path's numbering. A deleted exclusive path comes back the same way, by checking in
  new content or by restoring an earlier revision. The branch no longer has the file, so neither needs a lock
  ([new files](enforcement.md#new-files-need-no-lock)). A restore cannot use a deletion revision as its source.
- `.pyn/pyn.toml` cannot be deleted in a changeset, like it cannot be written in one. Resolving a conflict of a server merge
  (`pyn merge` without local commits) by deleting the file is not supported yet; a conflict in `pyn pull`, or in
  `pyn merge` with local commits, can be resolved that way
  ([conflicts in a pull](commits.md#conflicts-in-a-pull)).
- The default branch keeps `.pyn/pyn.toml`: a push, a merge, a fast-forward or a pull request merge that would remove it there is
  refused and nothing is written. Add the file again on the source branch, then merge.
- A deletion revision is hashed with its own [encoding, v3](integrity.md), over the content and mode of the version it removed.

Every revision and every audit event is hashed and chained to the one before it, so history is tamper-evident and `pyn verify`
can check it; see [integrity](integrity.md).

Every write is one **commit**, a git commit named by its hash, and the repository as of any commit can be listed, cloned,
compared and diffed; see [commits](commits.md).

The server is the only enforcer. A change to an exclusive file is rejected unless the caller holds a live lock *and*
the base revision equals the current head, so bypassing the CLI (uploading directly) cannot skip the lock. Adding a file
the branch never had needs no lock ([new files](enforcement.md#new-files-need-no-lock)). The
read-only bit on disk is a convenience that stops editors from silently making unshippable edits.

Locks expire so abandoned work cannot block a file forever. One user, [agents](#agents-and-locks) included, may hold only a limited number of locks in a repository (5
by default); see [the lock limit](pyn-toml.md#lock-limit).

## Leases and renewal

A lock is a lease: it lasts the repository's `lease_hours` (8 by default) and then lapses by itself. The holder extends it
with `pyn lock --renew [<path>...]` (`POST /v1/repos/{owner}/{name}/renew`), which moves the lease of the named locks, or of
every lock the caller holds in the repository when none are named, to now plus the lease. Renewing only extends locks the
caller already holds: it never takes a lock, never counts against the lock limit, and a named path the caller does not hold
(someone else's, a free one, or a lease that already lapsed) is refused with `not_lock_holder` and renews nothing. Locking
the path again as the holder renews it the same way. A frozen owner's repositories refuse renewal like any other write.

Before a lease ends the server raises `lock.expiring` ([lock events](events/locks.md#lock-events)), so `pyn locks --watch`, webhooks
and editor integrations can warn the holder in time to renew or commit. The warning comes the server's
`PYN_LOCK_EXPIRING_MINUTES` before the end (30 by default) and once per lease: a renewal starts a new lease, which is warned
again when it nears its end.

The policy can cap how long one lock may be held in all, renewals included, with `meta.max_lease_hours`
([lease cap](pyn-toml.md#lease-cap)); past it a renewal is refused with `lease_limit_reached`, and the holder commits or
unlocks. An administrator can always remove a lock with a forced unlock.

## Agents and locks

A lock is held by an account or, when it was taken with an [agent token](access/tokens.md#agent-tokens), by that one agent of the
account. This holds wherever a lock counts: locking, renewing, check-in, push, deletion, rename, restore, merge, pull request merge
and the [Git LFS locks](lfs.md#locks-mapping-to-pyn-locks).

| Lock held by | The person | That agent | Another agent of the account | Anyone else |
| --- | --- | --- | --- | --- |
| The person | holds it | refused | refused | refused |
| An agent | refused until released or taken over | holds it | refused | refused |

- **The person is in charge of their agents.** They release an agent's lock like their own, without `force_unlock`, or take it over:
  `POST /v1/repos/{owner}/{name}/checkout` with `take_over: true` replaces the agent's lock with theirs in one step, as a new lease,
  so nobody can get the path in between. Anyone else's lock still refuses with `lock_held`. An agent can do neither, to the person
  or to another agent; with `locks:admin` or full access, and a person who holds `force_unlock`, it can force unlock like anyone.
- **One limit.** The [lock limit](pyn-toml.md#lock-limit) counts the person and all their agents together.
- **The lease ends with the token.** A lock an agent holds never lasts past its token's expiry, renewals included
  (`lease_limit_reached`), and goes at once when the token is revoked.
- **What you see.** A lock in a response has `yours`, whether the calling credential holds it, and for the account alone `agent`
  (`id` and `name`). Use `yours` instead of comparing `owner`, which names the account for its agents' locks too. A refusal names the agent to the
  account ("locked by your agent agent-1"), and in `lock` of the error body the `path`, `owner`, `expires_at` and, for the account, the
  `agent`. Everyone else sees the account and nothing that tells an agent is involved: in lists, refusals, events, webhooks, the
  activity and the audit log. `yours` is left out for a caller with no role in a public repository and in an [access session](access/tokens.md#administrator-access-sessions), where the account is the holder and its agents are ignored: both its own and its agents' locks are held, listed and renewed as one.
- **Your lists.** `GET /v1/me/locks` and `GET .../locks?filter=mine` list your locks and those of your agents; called by an agent, only its own.
- **An older client** shows the account as the holder. With an agent token it may take another lock of the account for its own; the
  push is then refused and nothing is lost.

Two agents in one folder still overwrite each other's files on disk: give each its own work tree (`pyn worktree add`), or a clone when it runs on another machine.

## Force unlock and the audit log

Locks expire, but sometimes one has to be removed at once. `pyn unlock --force --reason "..." <path>` removes someone else's live
lock. It needs the `force_unlock` permission, and the reason is mandatory because it is recorded.

### Across an owner's repositories

Abandoned locks (the holder is away, or left) are found across every repository of a user or organization at once
(provisional):

- `GET /v1/owners/{owner}/locks` lists the live locks in the owner's repositories the caller can read and the credential
  covers, each `{owner, name, lock}`, ordered by `owner/name` then path and [paged](repositories.md#paged-lists)
  (`?limit=`, default 50, maximum 200; `?after=owner/name/path`, answering `{locks, next_after}`, with `next_after` null on
  the last page and a malformed cursor `400 invalid_request`). Filters, all optional and combined: `holder`,
  `repo` (a repository name of the owner), `older_than_minutes` (held at least that long), `expiring_within_minutes` (the
  lease ends within that long) or `expiring=true` (within the `lock.expiring` lead, `PYN_LOCK_EXPIRING_MINUTES`, 30
  minutes when that is 0). In a public repository where the caller has no role a lock carries only its path, as
  everywhere ([visibility](repositories.md#visibility)); a holder or time filter leaves such repositories out, since
  filtering on hidden fields would reveal them. An unknown owner lists nothing.
- `POST /v1/owners/{owner}/force-unlock` with `{reason, holder?, repo?, older_than_minutes?, expiring_within_minutes?,
  expiring?}` removes what the same filters select, in the repositories where the caller holds a role. A reason and at
  least one filter are required (`400 invalid_request`). **Each lock is removed on its own**: it is recorded in its own
  repository's audit log with the reason, exactly as a single forced unlock, and raises `lock.forced`. A lock is refused,
  and reported in `refused` with `{owner, name, path, code, message}`, when the caller lacks `force_unlock` in its
  repository (or a token lacks `locks` admin there): `forbidden`; or when it was released or lapsed before it was reached:
  `not_locked`. A refusal never stops or undoes the others, so the answer `{released, refused}` lists every lock removed
  and every one left. Like a single forced unlock, it stays open while the owner is frozen.

On the command line, `pyn locks --all [--owner OWNER] [--holder USER] [--expiring [4h]] [--older-than 2d] [--repo NAME]`
prints `REPOSITORY`, `HOLDER`, `ACQUIRED`, `EXPIRES` and `PATH` across every page (durations take `m`, `h`, `d` or `w`;
`--expiring` alone uses the server's lead; the owner defaults to the current repository's, then the signed-in account).
`pyn unlock --force --all --reason "..." [same filters]` shows the locks it would remove and asks first on a terminal
(`--yes` skips the question and is required otherwise), then prints each removal and each refusal, failing when any lock
was not removed.

The audit log is an append-only record of lock, revision and access events: checkout, release, checkin, delete, restore, force unlock,
member added, role changed, role permissions changed, token created, token revoked, repository created, updated and deleted, and a [version stranded](pyn-toml.md#stranded-versions) by a policy change, each with who, when, the path and a short detail (for a force unlock, whose lock was removed and why). `pyn audit` shows it
newest first and can filter by path, user and action; it needs the `view_audit` permission. A commit message in a detail shows as its subject. Events are never changed or
removed.

Access events have no path: the detail names the target and what changed (a user and their old and new role, the
permissions a role gained or lost, a token's id, name, owner, permissions and expiry). Token secrets are never recorded.
Sign-in sessions are not logged. The log is kept per repository, and a token's events appear in the log of each repository it is limited to. See [access](access.md).

## Looking at and restoring older versions

Any revision of a file can be fetched read-only, without a lock: `pyn get <path> --rev N`.

`pyn restore <path>...` puts files back to what is staged, else to the last commit, as in git.
Making an older revision the working version again is a **restore** too: `pyn restore <path> <revision>` (or
`pyn restore --source <revision> <path>`). The revision is written as listings print it (`r2`) or as the bare number (`2`), as
for `pyn get --rev` and `--base` (`pyn commit --base` also takes a commit id). Only an exclusive file has revisions to
restore; one of its versions that has no number is restored by commit (`--source <commit>`). For a shared one in a workspace,
`pyn restore --source <commit> <path>` puts that commit's version in the working copy (with `--staged` in the index, with
`--staged --worktree` in both) to be committed like any edit, as `git restore --source` does. It takes one file.

A tracked file the commit does not have is removed, as git removes it: from the working copy, with `--staged` from the
index (the file stays, untracked), with both from both. A path that neither the commit nor the workspace has is an error,
an untracked file included, and nothing is removed through a symbolic link. Unlike git, edits that would be lost need a
confirmation (or `--yes`). This applies to exclusive files too: in a workspace with local commits the deletion is yours to
commit, and pushing it needs the lock. Elsewhere it is committed on the server at once, after you type the path, with the
lock; because it is an ordinary deletion, as `pyn rm` makes, the server does not ask for the `restore` permission and
records no restore.

Over the API, `POST .../restore` names the version with `revision` or with `commit` (any commit id or unique prefix, which
wins): the file that commit holds becomes the new head, whether or not it has a revision number. `base_revision` and
`confirm` are the same either way.

In a workspace with local commits, the default, it follows `git restore --source` and publishes nothing: the working copy
takes that revision's content, to be staged, committed and pushed like any edit. `--staged` stages it and leaves the file,
`--staged --worktree` does both. No lock is needed to restore; publishing needs it, as for any change to an exclusive file.
Local edits of the file, or an untracked file in its place, are overwritten only after a confirmation (or `--yes`), and `-m` is refused (the message belongs to
`pyn commit`). While the committed content is still the restored one, the local commit also carries the restore (a
`pyn-restored-from` header), so pushing it needs the `restore` permission too, records `restored_from` and writes a restore
audit entry ([restores in a push](commits.md#restores-in-a-push)). Edited further, it is an ordinary revision. A server too
old for the header records an ordinary revision, and `pyn push` says so.

Outside a workspace, in a workspace without local commits, and through the API and the web app, a restore is made on the
server at once, and it is guarded because it changes the head for everyone. It needs the live lock on the path, the `restore` permission, and a
confirmation of the head being replaced. The server enforces all three. The API takes the confirmation as `<path>@r<head>`;
the CLI shows the head and asks you to type the path (`--yes` skips the question), so nothing restores by accident. A restore
releases the lock, as a checkin does. Run in a workspace, such a restore also brings the workspace's copy of the path to the new head, as `pyn update <path>` does.

A server restore appends a new revision on the same line. If the history is `a, b, c` and `b` is restored, the new head `d` has
`b`'s content (the same stored object, not a copy) and records `restored_from = b`. Nothing is removed: `c` stays in
history, a mistaken restore can itself be undone by restoring `c`, and further edits build on `d`. `pyn log` shows
restores.

## Exclusive files and branches

A lock covers a path across every branch, so writers are serialized. The revisions of an exclusive path form a tree: each records the revision it was based on, and a commit must be based on the committing branch's own
revision of the path, so a branch's value is never moved by another branch's commit. Each commit has a revision of every
path (for an exclusive path, derived from the commit's ancestry and cached per commit; see [branches](branches.md)), which
is how a past state of the whole project is shown. Rolling a branch back moves its pointers only.
Merging takes the side that changed the file since the merge base; when both did, a person chooses a side and takes the
lock ([merging](merging.md#exclusive-paths)).

## Shared files

Shared files follow git's workflow, built in house with no dependency on git: [branches](branches.md) and [merging](merging.md)
(a three-way text merge, a whole-file conflict for binaries). A shared commit must be based on the revision the branch has, so
a stale edit is rejected rather than silently overwriting someone else's work.

## Terminology

- **Path**: repo-relative, `/`-separated, no `.`/`..` segments.
- **Revision**: one immutable, numbered version of one exclusive path. A shared path's versions are its commits.
- **Lease**: how long a lock lasts before it expires on its own.
- **Base revision**: the revision a client's copy was taken from; sent with lock and commit.
