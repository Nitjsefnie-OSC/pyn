---
title: "Branches"
description: "Branch heads, commits on a branch, and how exclusive paths behave across branches."
audience: user
---

# Branches

A **branch** is a name that points at a [commit](commits.md). Commits are git commits, so a commit's id covers its parents,
and a branch moves only by committing on it. Decisions #233 and #245 set the model; this page is how a pyn server holds it.
[Merging](merging.md) branches is described on its own page. Remotes are separate work, see [Remotes](git/remotes.md).

## Branches and the default branch

- A repository has one **default branch**, created with the repository: `main` unless the creation names another
  (`default_branch` in `POST /v1/repos`, `pyn repo create --default-branch`). Its `.pyn/pyn.toml` is the repository's
  policy, and a request that names no branch uses it. The default branch cannot be deleted or renamed, and it can be
  [changed](#changing-the-default-branch).
- Any other branch is created from a commit (a branch's head, or any commit by id) and starts there. A repository with no
  commits has nothing to branch from, so only the default branch exists until the first commit. The first push to such a repository is an [import](commits.md#the-first-push-is-an-import): the history of the default branch arrives whole, merges and side branches included, and no other branch is made by it.
- A branch moves only by a commit made on it: there is no reset. Deleting a branch removes the name; its commits,
  revisions and trees stay and are still reachable by id.
- Without `force`, only a branch whose commits are all on the default branch can be deleted (`branch_not_merged`
  otherwise), so a delete never hides work by accident.
- Names follow git's ref rules in the subset pyn needs: 1 to 200 characters, no whitespace or control characters, none of
  `~ ^ : ? * [ \`, no `..`, `@{` or `//`, no leading `-` or `/`, no trailing `/` or `.`, no component starting with `.` or
  ending in `.lock`, and not `@` or `HEAD`. A name cannot also be a folder of another name (`a` and `a/b` do not coexist).
- Creating, renaming and deleting a branch need the `checkin` permission and are written to the repository's
  [audit log](access.md) as `branch_created`, `branch_renamed` and `branch_deleted`.

## Changing the default branch

An administrator of the repository (whoever may change its [settings](repositories.md)) makes another branch the default
with `PATCH /v1/repos/{owner}/{name}` `{default_branch}` or `pyn repo edit owner/name --default-branch <branch>`. The
change is written to the [audit log](access.md) as `repo_updated`, ending `default branch <old> -> <new>`.

Changing the default branch never changes policy: it changes no path's mode, releases no lock, converts nothing and moves
no branch. Policy changes only through a [commit to the file](pyn-toml.md#changing-policy). The server therefore refuses
the change with `409 default_branch_policy_differs`, and changes nothing, unless both hold:

- The new branch's head has the same `.pyn/pyn.toml` revision as the default branch's head, or neither has the file. A
  copy of the same text made as another revision is not enough. To get there, merge the default branch into the new
  one; if the new branch changed the file itself, merge it into the default branch too, which applies that change as
  policy.
- No other branch would read another [effective policy](#the-effective-policy-of-a-branch) afterwards. The error names the
  branch; merge the default branch into it or delete it.

The new branch must exist (`404 branch_not_found`). While the repository has no commit, any valid name is accepted and the
empty default branch takes it.

Only the name of the default branch moves. Commits that the old default has and the new one lacks stay on the old one,
which becomes an ordinary branch (it can be deleted without `force` only once merged). Open pull requests keep their
target. A write or merge being checked at the moment of the change is refused with `policy_changed`; send it again. So is
the change itself when a branch is created or committed to while it is being checked.

A workspace stays on the branch it was on. `pyn clone` records the repository's default branch.

Releases before this setting existed treat `main` as the default branch whatever the repository says. Before rolling a
server back to one, set every repository's default branch back to `main`.

## Commits on a branch

Every write names a branch, the default branch when it names none. A checkin, a restore or a changeset becomes one commit
whose parent is the branch's head; its tree is the parent's tree with the written files replaced, and the branch then
points at it. Writes to one repository are serialized, so the head a commit builds on is the head at the moment it is
written. Reading the history, a snapshot, a folder listing, the file list or a file's content likewise names a branch, and
the default branch when it does not.

## Revisions and the tree of a path

Only a write to an exclusive path (and to `.pyn/pyn.toml`) makes a revision (decision #2414); a shared path's versions
are its commits, and the revisions it got before v0.4.8 stay. Revisions are one table per repository: a path's revisions
are numbered `1, 2, 3, ...` in the order they were written, whichever branch wrote them, and each [revision hash](integrity.md) chains to the path's previous revision in that order.
The v2 encoding is unchanged: it already covers the commit id, and the commit id covers the parents.

- The revisions of an **exclusive** path form a tree (decision #299, which supersedes #28). Each records the revision it
  was based on (`base`, stored beside the revision and not covered by its hash; `null` when the branch had none), and
  numbers stay global and increasing. A commit appends under the path's lock, which is one per path across branches, and
  it must be based on the committing branch's own pointer for the path, so a commit on one branch never moves another
  branch's pointer and carries no unreleased content into it. A request whose base is not the branch's pointer is
  refused with `stale_base`; a workspace that lacks the branch's newest revision is told to update first (`pyn merge`
  brings another branch's), or `pyn get <path> --rev N` fetches a revision by number to lock with `--base N`.
  A single branch therefore sees one line, exactly as before. Revisions written before bases were recorded are based on
  the revision before them.
- A **shared** path may be written on several branches at once. A write names the commit its copy is based on, so each
  branch moves on with its own commits.

## The revision of a path at a commit

A path's revision at a commit is its highest-numbered revision made in that commit or in an ancestor of it (decision #245
item 9). The server keeps this as a cache per commit, `commit_pointers`: for each commit, the paths whose pointer differs
from its first parent. For an ordinary commit that is exactly the revisions it made; a [merge commit](merging.md) also has the
paths where the other parent's revision is higher, so a merge that takes the descendant pointer records it. Numbers are
read by walking the first-parent chain and taking, per path, the pointer nearest the commit. Writing a commit costs one row per revision it
made, not one per file in the repository, and the cache is never rewritten: it is part of what `pyn verify` can recompute
from the revisions and their commits. A second table, `commit_lines`, holds the
[line revisions](merging.md#exclusive-paths) that merges recorded; no row means the line revision is the one shown.
`pyn verify` checks that each row names a revision in the commit's history with the version the commit holds. Verify recomputes each exclusive revision's pointer at its commit's first parent, on every
branch, and reports `base_mismatch` where the stored base differs; it also checks each commit's cache against the revisions the
commit made and the merge adopted, and reports `pointer_mismatch`.

A snapshot, a folder listing and a file's content at a commit take the files, their content and their modes from the commit's
trees; the cache only adds the revision number, where the revision is what the tree holds. A file without one is listed
all the same. The base check of a shared commit reads through the cache.

## Policy and modes

The policy is the default branch's `.pyn/pyn.toml`, and a path's mode changes only by a commit to that file
on the default branch (decision #233, owner comments). A branch cannot change a path's mode; it takes a change when it gets
the commit that made it, by [merge or update](merging.md) from the default branch (decision #195: the change "takes effect
for a branch when that branch has the policy commit").

### The effective policy of a branch

- A **policy commit** is a commit carrying a revision of `.pyn/pyn.toml` that has reached the default branch: it is the
  default branch's head or one of its ancestors. A commit to the file on another branch is validated (it needs the
  `edit_policy` permission, the file must parse and, as for any exclusive path, changing it takes its lock) but
  is only a file there. It becomes a policy commit when a merge or fast-forward lands it on the default branch, and releases
  no lock and converts no path until then.
- The **effective policy of a commit** is the policy of the highest-numbered revision of `.pyn/pyn.toml` made in a policy
  commit that is that commit or one of its ancestors; the repository's initial policy when there is none.
  The **effective policy of a branch** is that of its head.
- On the default branch this is the latest policy commit, which is what the server enforces, so a policy commit applies to
  the default branch at once. Any other branch keeps the policy it last picked up, whatever the default branch has done
  since, until a merge or update brings it the later policy commit. A branch created at a commit starts with that commit's
  policy.

The effective policy is what the branch's own operations use, each by the branch it names:

- a checkin, changeset or restore on a branch records revisions under the mode the branch's policy gives the path, and a
  path that is exclusive there needs the caller's lock (`lock_required`) and a base on the branch's own revision of it,
  as a shared one has;
- a lock request names the branch it is for (`branch`, the default branch if omitted) and is refused with `not_exclusive`
  only when the path is shared under the branch's policy and under the default branch's, so a branch that is about to take
  a conversion can still take the lock that resolving it needs;
- a snapshot, a folder listing and the file list of a branch or of any commit show the modes of that commit's effective
  policy;
- a [merge](merging.md) is decided under the policy the result has: the later of the two sides' effective policies (the
  one whose policy commit the server stored later), so merging the default branch into a branch brings the policy commit and its
  conversions to that branch, and a merge into the default branch uses the policy in force there.

The per-commit tree records no mode (trees are plain git trees, decision #245 item 9), so a conversion landing on the
default branch changes no stored tree and nothing needs rewriting when a branch picks it up: the branch's next effective
policy simply reads the path under its new mode.

### What a stale branch does

Because a branch keeps its policy until it picks up a later one:

- **Shared to exclusive on the default branch.** The default branch records a conversion revision (the next revision of the
  path's line). All the paths one policy change converts share one commit, split every 10,000 paths. A branch that has not picked it up still treats the path as shared: it may keep committing the path without a
  lock, and each of those versions is a shared one outside the default branch's history, a **diverged version**. When
  the branch picks the policy commit up, the diverged version meets the conversion revision and the path is a conflict that
  is never merged automatically ([merging](merging.md#exclusive-paths)). A shared version that the default branch's history
  does not contain, of a path that is exclusive there, is a diverged version, whether it was made before the conversion or
  after it.
- **Exclusive to shared on the default branch.** Live locks on the path are released. A branch that has not picked it up still
  sees the path as exclusive: it can lock the path again (for that branch) and commit it under the lock, extending the
  single line. When the branch picks the policy up the path merges by content like any shared path.

A path can go back and forth any number of times. Each stretch of exclusive starts with exactly one conversion revision and
goes on with the numbers where the last one ended. When a server stops halfway through a change, another finishes it at the
latest before the next policy commit, in the name of the author of the change. If that adds a conversion, a push built
before it is refused as not a fast-forward.

A push takes effect at one moment, whatever the dates of its commits. A path that is exclusive before and after it keeps
its lock and its revision, also when a policy commit inside the push makes the path shared for a while. Only when the default
branch also gets another version of the file in that while does the path get a conversion revision, and a lock on it is
released and audited. A commit and a merge count alike, and so does a removal, whatever mode the merged branch had the path in.
A merge that leaves the file as the default branch had it keeps the lock and the revision. A lock on a path that is shared
before and after is released if a policy in between made it exclusive.

[Policy changes](pyn-toml.md#changing-policy) report the stranded versions of the first case.

## Tags

A **tag** is a name that points at a [commit](commits.md). Unlike a branch it does not advance with new commits; the branch
picker's Tags tab, a releases list and the file view at a tag read them.

- Names follow the same ref rules as branch names (`invalid_tag_name`, 400), and a name cannot also be a folder of another tag's
  name (`rel` and `rel/1` do not coexist; `tag_exists`, 409). Tags and branches are separate: `v1` can be both.
- A tag is made at a branch's head, another tag's commit, or a commit id or abbreviation of at least 4 digits, the default
  branch's head if none is named. It may carry a message.
- A taken name is refused with `tag_exists` unless the request sets `force`, which moves the tag. A move is written to the
  repository's [audit log](access.md) as `tag_deleted` with the commit the tag had and `tag_created` with the new one.
- Deleting removes the name and leaves the commit; it is audited as `tag_deleted`.
- Creating, moving and deleting a tag need the `checkin` permission, like a branch; listing and reading need `read` (a public
  repository answers without credentials). A frozen owner refuses both writes.
- A branch can be started at a tag (`POST .../branches` with the tag's name as `start`), and so can another tag.
- The browsing routes read at a tag with `ref=<tag>` (a branch of the same name comes first; see
  [browsing](browsing.md#reading-at-a-branch-tag-or-commit)); a tag is read-only there, with no locks shown.
- A tag goes with its repository when it is deleted.
- `pyn convert` carries tags [to a server](git/git-home.md#moving-to-a-pyn-server) and [back to git](git/git-home.md#leaving-a-pyn-server).

### Tags in the API

| Request | Returns |
| --- | --- |
| `GET /v1/repos/{owner}/{name}/tags` | every tag ordered by name; each has `name`, `commit`, `message` (null when none), `created_at`, `created_by` and `committed_at` (the committed time of the tagged commit) |
| `POST .../tags` `{name, target?, message?, force?}` | the new or moved tag; `target` is a branch or tag name, or a commit id or abbreviation, the default branch's head if omitted |
| `GET .../tags/{tag}` | one tag (`404 tag_not_found`); a slash in the name may be sent as is or as `%2F` |
| `DELETE .../tags/{tag}` | `204`; `404 tag_not_found` |

On the command line tags work as in git. In a workspace with the local store `pyn tag` makes, lists and deletes
[local tags](workspace.md), and they reach the server only when pushed:

| Command | Effect |
| --- | --- |
| `pyn push origin <tag>`, `pyn push --tags` | publishes the tag, or every local tag; a name already at that place is up to date |
| `pyn push --force origin <tag>` (or `+<tag>`) | moves a tag the server has elsewhere; without it the push is rejected as `already exists` |
| `pyn push --delete origin <tag>` (or `:<tag>`) | removes it from the server; local tags stay |
| `pyn push origin <source>:<name>` | writes the branch or tag the server has under `<name>` (both: refused); with neither, the source's kind. A tag sent to a branch must be lightweight |
| `pyn fetch`, `pyn pull`, `pyn clone` | makes the local tags that are missing, for commits the workspace has; an existing local tag is left alone |

A workspace without the local store has no local tags: there `pyn tag` creates, lists and deletes the server's own, and
`-f` moves one. Differences from git:

- A tag push carries no commits. A tag on a commit the server does not have is rejected: push a branch that holds it
  first (`pyn push origin <branch> <tag>` does both). The server takes commits only onto a branch, where locks and policy
  are checked.
- A server tag holds a commit and a message. The tagger, the time and any signature of an annotated tag are not kept: a
  fetched tag with a message is an annotated tag naming the account that last set it and when, so its object id differs from
  the publisher's. A tag on a tree or a file is rejected.
- A destination or delete that starts with `refs/` and is under neither `refs/heads/` nor `refs/tags/` is refused, where git
  would make or delete that ref. A short name such as `heads/x` or `tags/v1` can mean the branch or tag of that whole name,
  or `x` or `v1`: with both there it is refused as matching more than one, as in git.
- `--force` moves tags only; a branch push is never forced.
- `pyn fetch` takes no `--tags`, so a local tag is replaced by deleting it (`pyn tag -d`) and fetching again, and a tag on
  a commit no fetched branch holds is not brought down. `pyn push --follow-tags` is not available.

## Existing data

Existing history is one mainline. A one-time, idempotent startup step (`migrate_branches`, after `migrate_history`)
creates the default branch `main` of every repository that has none, pointing at the newest commit (a default branch
that exists is left as it is, empty or not), and fills the pointer
cache for commits migrated by an earlier version; `migrate_history` writes the pointers of the commits it creates itself. Repositories
created afterwards get their default branch with the repository, and a repository written to before it is registered
gets one on its first commit. The migration runs on the database the server is started against; tests run it in scratch
schemas only.

## API

| Request | Returns |
| --- | --- |
| `GET /v1/repos/{owner}/{name}/branches?filter=&after=&limit=` | `{branches, next_after}`: the branches, the default one first, then by name (bytewise); each has `name`, `commit`, `default`, `created_at`, `created_by`, `updated_at` (the committed time of its head commit, absent for a branch with no commits) and the [list metadata](#the-branch-list); `filter` is `yours`, `active` or `stale` (anything else is `400 invalid_request`) and applies before the page is cut; [paged](repositories.md#paged-lists) by branch name, 50 per page by default, at most 200 |
| `GET .../compare?base=&head=` | how far `head` is from `base` ([below](#comparing-branches)) |
| `GET .../diff?base=&head=` | the line hunks of those changes, with each path's mode and lock ([diffs](diff.md)) |
| `POST .../branches` `{name, start?}` | the new branch; `start` is a branch name, or a commit id or abbreviation, the default branch's head if omitted |
| `GET .../branches/{branch}` | one branch, with `updated_at` and the same list metadata (`404 branch_not_found`); a slash in the name may be sent as is or as `%2F` |
| `PATCH .../branches/{branch}` `{name}` | the renamed branch |
| `DELETE .../branches/{branch}?force=` | `204`; `409 branch_not_merged` without `force` for a branch that is not on the default branch |

`checkin`, `changesets`, `restore` and `checkout` (the lock request) take an optional `branch` in the body.
The lock request is refused with `not_exclusive` unless the path is exclusive under the branch's effective policy or the
default branch's. The response to checking in or restoring `.pyn/pyn.toml` on the default branch carries `stranded` (so does a [push](commits.md#pushed-commits) with a policy commit), and
`policy/preview` and the merge report carry it too ([stranded versions](pyn-toml.md#stranded-versions)). `commits`, `snapshot`, `tree`, `files`,
`history` and `content` take an optional `branch` query parameter; `snapshot` takes either `commit` or `branch`. Every one
of them uses the default branch when none is named. `summary` takes it too and then describes that branch's files (`branch_count` still counts all branches; locks and activity are repository-wide, because lock and audit events do not record a branch). An
unknown branch is `404 branch_not_found`.

### The branch list

Each branch in the list, and in `GET .../branches/{branch}`, `POST` and `PATCH`, carries what a branches page shows:

| Field | Meaning |
| --- | --- |
| `updated_by` | the author of the head commit (absent for a branch with no commits) |
| `ahead`, `behind` | commits the branch has that the default branch lacks, and the reverse; each at most 1000, with `counts_capped` set when either hit the limit. Both are 0 for the default branch |
| `yours` | the caller created the branch or wrote its head commit; always false without a sign-in |
| `stale` | the head commit is older than the stale period; never the default branch |
| `active` | not `stale`: the default branch and every branch committed to within the stale period |

The stale period is 90 days by default and `PYN_BRANCH_STALE_DAYS` sets it for the server ([configuration](../configuration.md)).
Age is the head commit's committed time, so a branch moved by a merge or a push counts as updated. This is not the
[stale branch](#what-a-stale-branch-does) of policy, a branch that has not picked up a newer policy. The `filter` query
keeps only the `yours`, `active` or `stale` branches.

### Comparing branches

`GET /v1/repos/{owner}/{name}/compare?base=<ref>&head=<ref>` needs `read` (a public repository is readable without credentials, like
the branch listing). `head` is required; `base` defaults to the default branch. Each is a branch name or a commit id or abbreviation
of at least 4 digits, as in a [merge](merging.md); one that is neither is `404 commit_not_found`, and a branch with no commits
yet is `400 invalid_request`. The answer:

- `base`, `base_commit`, `head`, `head_commit`: the two sides as resolved.
- `ahead` and `behind`: the commits reachable from the head and not from the base, and the reverse, as git counts them with
  `base...head`. `status` summarises them: `identical`, `ahead`, `behind` or `diverged`. A merged branch is `behind` or `identical`.
- `merge_base`: the first, by id, of the lowest common ancestors the [merge](merging.md) uses (null for unrelated histories).
- `changes`: the paths the head adds, modifies or deletes relative to the merge base, by path, as `{path, kind}` with `kind` one
  of `added`, `modified`, `deleted`. A path changed and changed back is not listed; a mode change counts as modified.

The work is bounded for long histories. `ahead` and `behind` stop at `max_commits` (1000) and then `counts_capped` is true, the
real counts being larger. `changes` compares the trees of the merge base and the head, as `git diff base...head` does, whatever
the number of commits between them; it lists at most `max_changes` (1000) paths, and past that `truncated` is true. A history
that makes the walk examine more than 1,000,000 commits is `400 invalid_request`. The request counts with the other expensive reads
([limits](limits.md)).

## Command line

A workspace is on one branch, recorded in `.pyn/local_only/state/branch`. A clone records the repository's default
branch; a workspace that records none and holds no files takes it the first time it reaches the server, and one that
already holds files is on `main`.
Everything the workspace does, listing, `update`, `diff`, `log`, `commit`, `restore`, `get`, `lock`, is scoped to that branch.
`pyn status` starts with `On branch <name>`, and `pyn log` prints it on standard error.

In a workspace with the [local store](workspace.md#the-local-store) (the default), `pyn branch` creates, renames and deletes
**local** branches only ([local branches](workspace.md#local-branches)); without it, and in the web app, the same actions
change the server's branches.

| Command | What it does |
| --- | --- |
| `pyn branch` | list the branches, `*` marks the workspace's; `-v` adds each branch's commit and subject; `--show-current` prints the name |
| `pyn branch <name> [<start>]` | create a branch at the workspace's branch (or at `<start>`: a branch, `HEAD~N`, a commit hash) |
| `pyn branch -d <name>...`, `-D` | delete merged branches (merged into the default branch on the server; with the local store, into the upstream or the current branch), or any with `-D`; the workspace's own branch is refused. With several names, one that is refused or missing does not stop the rest, and the command ends with 1, as in git. On a git repository `-d -r` removes remote-tracking branches |
| `pyn branch -m [<old>] <new>`, `-M` | rename (the workspace's branch by default); `-M` replaces an existing `<new>` that is not the workspace's branch (local store only) |
| `pyn switch <branch>`, `-c <new> [<start>]`, `-f` | bring the workspace to a branch's files |
| `pyn switch -` | back to the branch the workspace was on before this one |
| `pyn switch --detach [<commit>]`, `pyn checkout <commit>` | put HEAD on a commit with no branch (local store only, see below) |
| `pyn checkout <branch>`, `-b <new> [<start>]`, `-f`, `-` | the same, as in git; `-` is the branch before this one |
| (refusals) | a switch or checkout that would overwrite local changes or an untracked file or folder, a path that matches no file, and a branch that is missing or in use end with 1, as in git; a fatal error ends with 128 and a usage error with 129 |
| `pyn checkout -- <path>...` | put files back to what is staged, else to the last commit (also one that is not pushed yet); `.` is the folder you are in |
| `pyn checkout <branch\|commit> -- <path>...` | take the files as that branch or commit has them; they then show as modified. A file with edits, or one pyn does not track, asks for confirmation (or `--yes`) first, unless it already has that content |

On a disk that ignores case (macOS, Windows) two local branches cannot differ only in case. `pyn branch -m Main` on `main`
changes the spelling and keeps the commits. `switch` and `checkout` take any spelling there; renaming and deleting take a
branch only as `pyn branch` lists it, and a branch made in a folder that exists under another spelling (`feature/y` next to
`Feature/x`) is listed with that one. If a workspace already has a branch called `head` there, a detached HEAD is
refused until it is renamed.

A switch plans every path before touching one. A file the target branch has with other content, or does not have, and
that has local changes, and an untracked file in the way, stop the switch with a list of the paths and nothing changed;
files that are the same on both branches keep their local changes, as in git, and so do changes staged for them (they are
staged on the new branch's revision); `-f` discards what is in the way, staged changes included. After a
switch the workspace is clean.

### Detached HEAD

In a workspace with the [local store](workspace.md#the-local-store), `pyn switch --detach [<commit>]`, `pyn checkout --detach
[<commit>]` and `pyn checkout <commit>` (a hash, a tag, `origin/<branch>`, `HEAD~N`, `HEAD@{N}`) bring the files to that commit and leave HEAD on it
with no branch, as in git. `pyn status` says `HEAD detached at <id>` and `pyn branch` lists `* (HEAD detached at <id>)`;
`--show-current` prints nothing. `pyn commit`, `reset`, `merge`, `cherry-pick` and `rebase` move only HEAD. The commit is kept
in the store under the reserved name `HEAD`, so no local branch can be called that in any spelling (`head`, `Head/x`). `pyn push` without a branch, `pull` and `update`
refuse while detached. Leaving for a branch or another commit warns, with the id to keep, when no branch or tag holds the
detached commits; `pyn switch -c <name>` first keeps them, and the [reflog](workspace.md#the-reflog) still names them. A workspace without the local store has no detached HEAD:
`pyn checkout <commit>` is refused; use `pyn checkout -b <name> <commit>` or `pyn update --revision <commit>`.
