---
title: "Limits and usage"
description: "Optional per-owner caps on repositories, storage and more, and how usage is counted."
audience: operator
---

# Limits and usage

Limits are optional. A server enforces nothing until its operator sets a limit: with none configured, no owner is
limited, no default exists, and no extra configuration is needed. They are meant mainly for public and hosted servers that need to keep one owner from starving the rest. The
server holds no concept of plans or payment; an operator or an external service only sets generic numbers.

## What can be limited

An **owner** is a user or an organization: the namespace in `owner/name`.

| Limit | Counts | Applies to |
| --- | --- | --- |
| `repositories` | repositories the owner has | users and organizations |
| `members` | members of the organization (owners included) | organizations only; a user has no member limit |
| `owned_orgs` | organizations the user owns (has the owner role in) | users only; an organization has none |
| `storage_bytes` | the space the owner's repositories use | users and organizations; also [resource owners](#resource-owners) |

Unset means unlimited. `0` is a valid limit and blocks growth entirely. Bandwidth is not limited: nothing measures it yet.

Storage counts the **space a repository uses**: what is really kept, each piece of content once (decision #2531). It
counts whatever the path's mode ([exclusive is not large-file storage](shared-and-exclusive.md#exclusive-is-not-large-file-storage)):

- A file of up to 1 MiB counts its size once, however many versions, files, branches or tags use it.
- A larger file is kept in [pieces](storage.md#chunking), and each piece counts once. Ten small edits of a 1 GB file count
  as 1 GB and the pieces the edits changed, not as 11 GB.
- Only content a commit names counts. An upload that is not committed yet does not.
- LFS objects (see [Git LFS](lfs.md)) follow the same rule, apart from revision content: the limit applies to
  `stored_bytes` plus `lfs_bytes`, and the usage reports show the two apart.
- Each repository is counted on its own, so deleting a repository frees its space, and a fork is a full copy.

Sizes are counted before compression, so the same content counts the same on every kind of storage. Revisions made before
limits existed carry no recorded size and count as 0 bytes.

After an upgrade, large files stored before the pieces were recorded count at their full size until the running server
has read their lists from the store. Until then the usage reports carry `still_counting: true` and `pyn usage` says the
numbers are still being worked out. A repository with an unreadable manifest or a missing large file stays that way;
[`check-objects`](../deployment/backups.md#the-commands) names the file.

## Failed uploads

A failed upload (a blob or chunk upload or an LFS upload), and a lapsed or cancelled resumable one opened before uploads
had folders of their own, records the bytes it may have stored, per repository, at the database's time. These
`failed_bytes` are leftovers: **no storage limit counts them**, since nobody can use or remove them. They have a ceiling
of their own, per repository, set by `PYN_MAX_LEFTOVER_UPLOAD_BYTES` (a whole number of bytes, default 34359738368, 32
GiB; `0` refuses every upload). When a repository has that much, a new upload is refused with
`leftover_upload_limit_reached` naming the repository, until cleanup. A host administrator can clear the counts of an owner or a repository with
`pyn-server reclaim-failed-uploads (--owner NAME | --repo OWNER/NAME) --older-than AGE` (`30m`, `12h`, `7d`); the bytes
stay in the store for garbage collection, so run it only after cleanup (see
[operations](../deployment/operations.md#failed-uploads)). Only bytes an upload newly created in the store are recorded,
with one exception: an upload cut off before the store reports (a dropped connection) records what it read.

## What the usage reports show

`stored_bytes` (content commits name) and `lfs_bytes` add up to the space a repository uses, which `pyn repo usage`
names in plain words. `failed_bytes` is shown beside them and is not part of it. Server administrators and `manage_limits`
credentials also see what is on disk and no limit counts: `unnamed_bytes` (uploads no commit names yet) and
`open_upload_bytes` (parts of open resumable uploads).

The breakdown lists each top-level folder (`""` is the files at the repository root) by the path that **first** made the
repository keep each piece, so the folders add up to `stored_bytes`, and a file renamed or copied later adds nothing to
its new folder; a folder's file count is the files that first kept something there. It also lists the 20 paths that first
kept the most, with the number of versions they kept. LFS is a line of its own.

## Unreferenced uploads

A repository may hold a fixed number of bytes in uploads that no revision names yet. LFS objects are not counted: no
revision ever names one, and the storage caps limit them instead. The server setting
`PYN_MAX_UNREFERENCED_UPLOAD_BYTES` (a whole number of bytes, applied to every repository) sets it; unset, it is
32 GiB (34359738368). An upload that would pass it is refused with `storage_limit_reached` until some are checked in
(see [content storage](storage.md#per-repository-visibility)). A piece that the repository already keeps does not count
again. Like the other limits, `0` blocks growth entirely: every
non-empty upload is refused. A value that is not a whole number stops the server at start, and the effective value is
written to the startup log. It is read at start; there is no way to change it while the server runs.

The budget is reserved before an upload's body is read: the declared length is held against the repository's
unreferenced total, together with the uploads still in flight, in one atomic step shared by every server copy using the
database. Parallel uploads cannot pass the ceiling together. The hold is released when the upload ends; one left by a
server that stopped expires after six hours. An upload whose body does not match its declared length, or that cannot
be recorded, leaves no stored bytes behind, apart from bytes that were already stored.

## Concurrent uploads

`PYN_MAX_UPLOADS_PER_USER` (default 8) and `PYN_MAX_UPLOADS` (default 64) bound how many uploads run at once for one
user and for the server process. An upload past either is refused with `429 uploads_busy` and a `Retry-After` of 5
seconds before its body is read. Both must be at least 1, and an invalid value stops the server at start. The counts
are per process on purpose: they protect one copy's memory, so with several copies each enforces its own and the total
is the cap times the copies ([scale-out](scale-out.md)). A push, JSON or packed, counts as an upload from before its body is read until it is answered. Resumable (LFS) uploads are counted in the database instead: at most 32 open per user.

## Where a limit comes from

For each field the server uses the owner's own value if one is set, else the **server default**, else no limit. The
default is itself unset unless the operator provides it:

| Variable | Sets the default for |
| --- | --- |
| `PYN_DEFAULT_MAX_REPOSITORIES` | repositories |
| `PYN_DEFAULT_MAX_ORG_MEMBERS` | members of an organization |
| `PYN_DEFAULT_MAX_OWNED_ORGS` | organizations a user may own |
| `PYN_DEFAULT_MAX_STORAGE_BYTES` | stored bytes |

There is no way to exempt one owner from a default except a number large enough not to matter.

## Enforcement

The server checks at the moment something grows, in the same atomic step as the write, so concurrent requests cannot
overshoot. A check before an LFS upload, before the body is sent, refuses when a limit is already reached (counting the
parts of open resumable uploads) or cannot take the least the upload is taken to add ([LFS accounting](lfs.md#limits-and-accounting)),
since the declared size says little about how much of it is new. Each limit has its own error code and answers `409`:

| Code | When |
| --- | --- |
| `repo_limit_reached` | creating or forking a repository when the owner already has the limit |
| `member_limit_reached` | adding or inviting a member to an organization at its limit; pending invitations, [server invitations](access/joining.md#server-invitations-and-adding-an-account) with a role in it included, count when inviting |
| `owned_org_limit_reached` | creating an organization, or becoming an owner of one, when the user already owns the limit; the message names the user and the cap |
| `leftover_upload_limit_reached` | a new upload while failed uploads fill the repository's [leftover ceiling](#failed-uploads); an administrator frees it with `pyn-server reclaim-failed-uploads` |
| `repo_storage_limit_reached` | a check-in, restore, push or merge that would add content past the repository's own [storage cap](#per-repository-storage-cap) |
| `storage_limit_reached` | a check-in, changeset, restore, push or merge that would add content past the owner's limit or its [resource owner's](#resource-owners), or an upload past the repository's unreferenced-upload ceiling (LFS objects are exempt) or an LFS upload when a limit is already reached or cannot take the least it is taken to add ([LFS accounting](lfs.md#limits-and-accounting)), or a [fork](repositories.md#forks) whose copied bytes would take the forking owner past its limit |
| `fork_limit_reached` | a fork past the server's cap on forks of one repository or forks one owner owns ([forks](repositories.md#forks)) |

A frozen owner (below) is refused every write with `403 owner_frozen`, whatever its limits are.

`uploads_busy` is `429`, not `409`: it is not a limit on what is stored but on uploads at the same time.

## Organization members

An invitation is refused when members plus pending invitations already fill the limit, so cancel one to invite someone
else. Pending [server invitations](access/joining.md#server-invitations-and-adding-an-account) with a role in the organization count too, and creating one is
refused in the same way; only a server administrator can list and revoke them. An expired, revoked or used invitation holds no seat. Accepting or registering checks the members again, since the limit can be lowered after the
invitation was sent; a refused invitation stays pending.

## Owned organizations

`owned_orgs` bounds how many organizations one user owns, so a host can keep one account from collecting them
(`PYN_ORG_CREATION` only chooses between anyone and administrators). It is counted when an organization is created
and whenever a user becomes an owner of an existing one: an invitation accepted with the owner role, a member added
as an owner, a member promoted to owner, or an administrator creating an organization for the user. Past the cap the
request is refused with `409 owned_org_limit_reached`, and an invitation stays pending. Becoming an owner of an
organization the user already belongs to as owner changes nothing and is never refused.

The count and the write are one atomic step, so concurrent requests cannot pass the cap together. Organizations the
user already owns are never touched: lowering the cap, or setting it below the current count, deletes nothing and
only refuses new ownership. Being a member without the owner role does not count. When both the member limit and this one are exceeded, the member limit is reported. A [server invitation](access/joining.md) that grants the owner role is refused with the same error, before the account is created or the code is used, when the server default is 0.

Server administrators are exempt unless the host sets `PYN_OWNED_ORGS_CAP_ADMINS=true`. The limit is read for the user
who would gain ownership, not for whoever asked. `GET /v1/owners/{owner}/usage` shows the count as `usage.owned_orgs`
next to the limit in force.

## Request size bounds

Fixed bounds apply to what a request may carry, and a request over one is `400 invalid_request` (`invalid_path` for a path):

| Field | Bound |
| --- | --- |
| token name, SSH key title | 1 to 256 bytes, no control characters |
| team name, team description | 100 and 500 characters; control characters refused (a description may hold newline and tab) |
| commit message | no bound of its own, as in git: a pushed commit is bound by the 64 MiB body of its push; a message written through the API has no control characters except newline, tab and carriage return. |
| `.pyn/pyn.toml` | 1 MiB; a larger policy file is refused with `invalid_rules` without being read |
| message in an audit entry | 256 bytes; longer messages are cut with `...` |
| repositories listed in a token's audit entry | 8, then a count of the rest |
| paths in one changeset | 10000 |
| commits in one push | 10000 |
| file changes (added, changed or removed paths) in one pushed commit | 10000 |
| merge commits in one push | 50 |
| file changes across all the commits of one push | 50000 |
| commits, merge commits and file changes (in one commit and in all) in the [first push](commits.md#the-first-push-is-an-import) to a repository with no commits | 20000, 500, 250000 |
| paths of the files a first push changes, a path counted again for each change | 32 MiB in all |
| folders the commits of one push change, counted in each commit; a folder whose two versions hold many entries counts once more for every 64 of them the first time they are compared | 1000000, and 5000000 in a first push |
| entries in one tree a push brings or a check-in builds (one folder) | 100000; a push over it is refused with `push_invalid`, a check-in with `invalid_request` |
| folders the changes of one check-in, merge or policy conversion touch, and how deep a path may be (git's `core.maxTreeDepth`) | 1000000 folders (counted once each), 2048 folders deep; refused with `invalid_request` before any tree is built |
| invitation lifetime | 1 to 8760 hours |
| path | 4096 bytes, 255 per segment, see [the path rules](pyn-toml.md#path-rules-for-new-writes) |

A first push over one of its limits is refused before anything is written, with `push_too_large` (413) for merges, changes,
folders and paths and `invalid_request` for commits; the message names the limit. The body of a push stays at 64 MiB, so a first push
with very large trees is bound by that before it is bound by the counts.

Commit messages are not counted per file: the server holds each one once, in its commit, and a revision refers to its
commit instead of copying the message (decision #2413), so a message of 1 MB on a commit that changes 10000 files is
stored once, however many files the commit changes. A message is bound only by the body of the push. Paths are counted
for each change, because each revision keeps and indexes its own.

Answers that list revisions are bound whatever the messages' length: `GET /history` (at most 200 revisions a page) and
`GET /tree` (one entry per name in the folder) carry no message, author or time per revision (only revisions with a
version 1 to 3 hash, written while messages were bound to 64 KiB, keep their own), and list each commit the revisions
name once, with its subject only: the first paragraph of the message joined on single spaces, cut to 1 KiB on a character boundary with
`subject_truncated` set, as GitHub shortens long titles in lists. A page of history therefore holds at most 200 subjects of
1 KiB. The whole message comes from `GET /commits/{commit}`, or for many commits at once from
`GET /commits/messages?ids=<id>,<id>`, which takes at most 100 ids a request (more is refused with `invalid_request`),
leaves out ids the repository does not hold and reads nothing of a commit but its message. The stored message is never
shortened. `pyn ls`, `pyn restore`, `pyn log --json` and taking a lock use subjects only; the text output of `pyn log`
reads the whole messages of the rows it prints, one request per 100 commits.

The folder bound is there because a small push can name one folder in many places, so the folders to compare never end
while no file changes. Every push is held to it, and a path built while comparing stops at 4096 bytes (`invalid_path`). No
repository comes near it: a first push of 250000 files, each alone in a folder 18 deep, compares about 4 million, and
a push of 50000 files laid out the same way under 1 million. Each pair of folders is compared once per push, so going
back and forth between the same two costs nothing more. Over the bound the push is refused with `push_too_large`, and
nothing is stored. Listing what a fetch sends and checking whether a lock names a folder read each folder once, however
many places name it.

The import limits keep one import, measured whole, inside the memory the bundled Helm chart gives the server by default
(a 1 GiB limit): the server holds each commit's message and author once, takes one import at a time and answers it without
its revisions. These were measured on a release build (20 threads) in a 1 GB memory cgroup against Postgres on the local
network, from the first byte of the request to the last of the answer; the memory is the server process's peak:

| first push | time | memory |
| --- | --- | --- |
| 10000 commits, 2000 files, 20 changes each (202000 changes) | 10 s | 340 MB |
| 20000 commits, 400 files, 12 changes each, a 61 MB body | 12 s | 370 MB |
| two unrelated histories of the same 80000 files, 500 merge commits between them | 9 s | 260 MB |
| 240 commits that each change the same 1000 files, messages of 60 bytes | 9 s | 280 MB |
| 250000 files in one commit, paths of 126 bytes (32 MB of paths) | 35 s | 550 MB |
| 20000 commits, 229000 distinct files under 126-byte paths in the first, which has a 60000-byte message, 700000 folders that lead nowhere, a 64 MB body, all paths exclusive | 242 s | 705 MB |
| 25 commits that each change 10000 distinct files, messages of 64 KiB, all paths exclusive | 262 s | 325 MB |
| four of those at once: one runs, the other three wait 10 s and get `server_busy` | 262 s | 378 MB |

These timings were taken before a revision stopped copying its commit's message (the last three then stored about 15 GB
of messages each and took longer than the CLI's 120 seconds); they are not measured again here. A crafted push that the folder bound refuses, such as six levels of 160 folders each naming the next
(56 KB) or a folder of 100000 empty folders swapped by 20000 commits, is refused within about a second.

A push over either file-change bound, or over the merge-commit bound, is refused whole with `413 push_too_large`: the diff stops at the first change past
the bound, and nothing is stored. The client pushes the commits in smaller batches.

Lowering a limit below current use never deletes anything: existing repositories, members and content stay, and only
new growth is refused until use falls under the limit. The [lock limit](pyn-toml.md#lock-limit) is separate and
unchanged.

## Per-request bounds

Each request is bounded in the work it may do, so one request cannot hold the server for long or crowd out the others.

| Bound | Default | Setting |
| --- | --- | --- |
| time for a read route to answer (including fetch and the previews; a packed fetch until its streamed answer starts) | 60 s, `0` is no limit | `PYN_REQUEST_TIMEOUT_SECS` |
| time an upload body may send nothing (object, chunk, assemble, push, packed push, packed objects) | 30 s, `0` is no limit | `PYN_BODY_IDLE_TIMEOUT_SECS` |
| fetch (packed or not), history, verify, snapshot, summary, compare, diff, collision listing, pull-request diff, merge-preview and archive requests, and the database and merge work of pushes (packed or not), merges and pull-request merges, at once (an archive until its last byte is sent) | four per CPU | `PYN_MAX_CONCURRENT_EXPENSIVE` |
| lock-event long-polls waiting at once, and per client address (they share one database read every 500 ms while any wait) | 1,000 and 20 | `PYN_MAX_LOCK_WAITERS`, `PYN_MAX_LOCK_WAITERS_PER_CLIENT` |
| files and content bytes in one downloaded archive | 100,000 and 2 GiB | `PYN_ARCHIVE_MAX_FILES`, `PYN_ARCHIVE_MAX_BYTES` |
| archive downloads started per account, or per client address when signed out | 10 a minute | `PYN_RATE_ARCHIVE_CALLER` |
| issue searches per account, or per client address when signed out | 120 a minute | `PYN_RATE_SEARCH_CALLER` |
| commits one fetch request examines | 1,000,000 | fixed |
| commits each side of a branch comparison counts, and paths it lists | 1,000 each | fixed |
| revisions one history request examines | 20,000 | fixed |
| revisions of one path in a path history page | 50, at most 200 | `limit` |
| records one verify step examines (revisions, commits, audit events, tree entries) | 20,000 | fixed |
| files one folder listing reads | 1,000,000 | fixed |
| files a summary re-counts against the live rules (larger repositories report the stored count) | 100,000 | fixed |

A late answer is `503 request_timeout` and a request that cannot get a slot in time is `503 server_busy`, as is one with
a database statement past `PYN_DB_STATEMENT_TIMEOUT_SECS` ([configuration](../configuration.md)); all carry
`Retry-After`. Writes (a push, merge or pull-request merge takes its slot only after the caller is authenticated and the body is read, so an upload that is slow or stalled never holds one; it waits for a slot like a read but, once running, has no overall time limit), the streamed object routes and an archive once it starts sending have no overall time limit; a streamed archive keeps its slot until the last byte, and a client that takes nothing for the body idle time (`PYN_BODY_IDLE_TIMEOUT_SECS`) is cut off so it cannot hold the slot. A value that is not a whole number, or a
concurrency of 0, stops the server at start. They are read at start. The line comparison of a diff stops within a step once its request has ended (a timeout or a closed connection), so abandoned work does not keep a thread busy.

A fetch examines commits from the cursor onward and refuses a walk past its bound with `400 invalid_request`. A repository
history request that examines its bound without filling a page returns what it found with a `next_cursor`, which may arrive
with fewer revisions than `limit` (or none); the client continues with `before`. The whole-repository form of
`GET .../verify` needs a signed-in caller. A path's history is paged the same way (`limit`, `before`), and a verify
request does one bounded step and returns a `next_cursor` to continue with ([integrity](integrity.md)). The summary reads
counts the store keeps per commit, not the files ([browsing](browsing.md#summary)).

## Setting limits

Server administrators, and service credentials with the `manage_limits` scope, set an owner's own limits. A field left
out of a change stays as it is; a number sets it and `null` returns the field to the server default.
A service credential [cannot change](access/tokens.md#service-credentials) a server administrator's limits, repository
caps, freeze or resource owner.

| Route | Notes |
| --- | --- |
| `PATCH /v1/admin/owners/{owner}/limits` | `{repositories?, members?, owned_orgs?, storage_bytes?}`; `400 invalid_request` for a value out of range, a member limit on a user or an owned-organization limit on an organization; `404 user_not_found`; `403 server_admin_required` or `service_scope_required` |
| `GET /v1/admin/limits` | the server default and every owner with limits of its own |

Each change is recorded as `owner_limits_changed` in the server audit log, and in the organization's log for an
organization.

```bash
pyn admin limits set alice --repos 20 --storage 5G
pyn admin limits set acme --members 50 --repos default    # `default` drops the owner's own value
pyn admin limits set alice --owned-orgs 3
pyn admin limits show alice
pyn admin limits list
```

## Seeing limits and usage

The owner (for an organization, an owner of it), a server administrator and a service credential with `manage_limits`
may look at an owner's limits and usage, and the owner's freeze state, with a full-scope credential: a repository-scoped or otherwise
limited token gets `403 forbidden`, since these are account-level reads, not actions on a repository the token was granted.
Anyone who can read a repository may see its own usage.

The caller is checked before the owner is looked up: anyone else gets `403 not_namespace_owner` whether the name is
missing, a user or an organization, so the routes do not reveal which accounts exist. A member of the organization who is
not an owner gets `403 not_org_owner`. Only an administrator or a `manage_limits` credential gets `404 user_not_found`.

| Route | Returns |
| --- | --- |
| `GET /v1/owners/{owner}/limits` | `{owner_id, kind, effective, own, resource_owner}`: the limits in force, the owner's own and the [resource owner](#resource-owners) it shares a budget with (null if none); a null field is unlimited |
| `GET /v1/owners/{owner}/usage` | `{owner, owner_id, limits, usage: {repositories, members, owned_orgs, stored_bytes, lfs_bytes, failed_bytes, still_counting}, resource_owner_usage, repositories: [...]}` with each repository's usage, largest first, then by address |
| `GET /v1/repos/{owner}/{name}/usage` | `{repository, stored_bytes, lfs_bytes, failed_bytes, files, revisions, storage_cap, still_counting}`, with `unnamed_bytes` and `open_upload_bytes` for an operator |

```bash
pyn usage              # you
pyn usage acme         # an organization you own
pyn repo usage alice/game
```

## Per-repository storage cap

`storage_bytes` limits an owner across all its repositories. A repository may also have a cap of its own, so one
asset-heavy repository cannot consume the whole allowance. The cap counts what the owner limit counts: the space the
repository uses. No repository has a cap until the owner, a server administrator or a
service credential with `manage_limits` sets one; both caps apply, and whichever a write passes first refuses it (the
owner's with `storage_limit_reached`, the repository's with `repo_storage_limit_reached`, which names the repository,
the cap and the bytes in use).

At the cap only writes that add stored bytes are refused. Reading, cloning, locking, releasing, deleting paths and any
write whose content the repository already holds keep working. Setting a cap below current use deletes nothing; growth
stays refused until use falls under it. A refused write leaves no state behind, and the check is made in the same
atomic step as the write, so concurrent writes cannot pass the cap together.

| Route | Notes |
| --- | --- |
| `PUT /v1/repos/{owner}/{name}/storage-cap` | `{storage_bytes}`, a number or `null` to remove the cap; returns `{repository, repo_id, storage_bytes}`. `400 invalid_request`, `404 repo_not_found`, `403 not_namespace_owner` (also for a repository that does not exist, when the caller may not set it), `not_org_owner`, `server_admin_required` or `service_scope_required` |
| `GET /v1/repos/{owner}/{name}/usage` | `{repository, repo_id, stored_bytes, lfs_bytes, failed_bytes, files, revisions, storage_cap}`; readable by anyone who can read the repository |
| `GET /v1/repos/{owner}/{name}/usage/breakdown` | `{repository, repo_id, stored_bytes, lfs_bytes, storage_cap, folders, largest_paths}`; repository admins only (`403 forbidden` otherwise) |

See [what the usage reports show](#what-the-usage-reports-show) for the breakdown. `GET /v1/owners/{owner}/usage` lists
the owner's repositories largest first (then by address), each with its cap; a service credential with `manage_limits`
reads it for any owner.

A change of cap is recorded as `repo_storage_cap_changed` in the repository's audit log and raises the
[`repository.storage_cap_changed`](events/repositories.md#repositorystorage_cap_changed) event, which carries the owner's and the
repository's stable ids. The owner's own request is refused with `403 owner_frozen` while the owner is frozen; an
administrator's or a `manage_limits` credential's request is not a write under the owner and keeps working.

```bash
pyn repo storage-cap alice/game 200G     # or `default` to remove it
pyn repo usage alice/game --breakdown    # repository admins
pyn usage alice                          # each repository with its cap
```

## Resource owners

A limit on one owner does not help a host that runs several owners for the same person or company. A **resource owner**
is a named group of owners (users and organizations) that share one storage budget. Every owner belongs to exactly one:
by default a group of its own, which is why a server that creates none sees no change. The server holds no concept of
what a group means (a plan, a company or a team are all the same to it); a host or an external service decides.

Only `storage_bytes` can be set on a resource owner today. Bandwidth and download limits are not enforced anywhere yet,
so there is nothing to group; they will join when they exist.

**Usage** is the sum, over every member, of what the member's own usage is: the space each repository uses, LFS
objects included, counted exactly as in [what can be limited](#what-can-be-limited). Moving an owner into a group adds its bytes
to the group's total and moving it out takes them away; nothing is ever deleted, and a group already past its limit
simply refuses growth until use falls under it.

**Which limit applies.** An owner's own limit and its resource owner's limit both apply, so the stricter one refuses a
write. Both refusals are `409 storage_limit_reached` (a [fork](repositories.md#forks) past either is the same error
with the copied bytes) and the message names the limit that was hit: `alice may store at most N bytes ...` for the
owner's own, and `resource owner studio may store at most N bytes ...` for the group's. Only writes that add stored
bytes are refused; reading, cloning, locking, releasing, deleting and anything that frees space keep working. A
repository's own [storage cap](#per-repository-storage-cap) still applies on top.

**Atomic across copies.** A write that adds bytes to a grouped owner first holds the membership still, then reads the
owner's resource owner and its members inside its own transaction and takes a lock named for the group, before the lock
of its own owner. Concurrent writes by different members, on this server copy or another, queue behind it and cannot
pass the limit together. Moving an owner in or out, or deleting a resource owner, waits for those writes in flight and
holds new ones off while the membership changes, so a write always counts the membership it locked. One narrow case
remains: a write by an owner that was in no group and had no other limit when it started is not checked against a group
it is moved into while that write is running; the next write counts its bytes. An owner's LFS upload when the group's limit is
already reached is also refused up front (`lfs_admit`), counting the open resumable uploads of every member.

| Route | Notes |
| --- | --- |
| `POST /v1/admin/resource-owners` | `{name}` (2 to 64 letters, digits, `-` or `_`, stored lowercase); `201` with `{id, name, storage_bytes, created_at}`; `409 resource_owner_exists` |
| `GET /v1/admin/resource-owners` | `{resource_owners: [...]}` by name |
| `GET /v1/admin/resource-owners/{name}` | `{resource_owner, members: [{owner, kind}]}`; `404 resource_owner_not_found` |
| `PATCH /v1/admin/resource-owners/{name}/limits` | `{storage_bytes?}`: a number sets it, `null` removes it; `400 invalid_request` out of range |
| `PUT /v1/admin/resource-owners/{name}/members/{owner}` | moves a user or organization in, out of the group it was in; `404 user_not_found` |
| `DELETE /v1/admin/resource-owners/{name}/members/{owner}` | back to a group of its own; `204` also when it was not a member |
| `DELETE /v1/admin/resource-owners/{name}` | `204`; `409 resource_owner_not_empty` while it has members |
| `GET /v1/admin/resource-owners/{name}/usage` | `{resource_owner, usage, members: [{owner, kind, usage}]}` |

Server administrators and service credentials with `manage_limits` may call them (`403 server_admin_required` or
`service_scope_required` otherwise). Every change is recorded in the server audit log as `resource_owner_created`,
`resource_owner_deleted`, `resource_owner_limits_changed`, `resource_owner_member_set` or
`resource_owner_member_removed`, and a member organization's own log records its move too. These are operator
actions, so they work while an owner is [frozen](#freezing-an-owner).

`GET /v1/owners/{owner}/limits` returns `resource_owner` (`{id, name, storage_bytes, created_at}`, or null while the
owner is in none) next to `effective` and `own`, and `GET /v1/owners/{owner}/usage` adds `resource_owner_usage`, the
group's total use, so an owner can see the budget it shares.

**Renames and deletion.** An owner keeps its group when a user renames their account. Deleting an owner (an
organization, or a user's account when it is purged) takes it out of its group. Deleting a resource owner that still
has members is refused: move them out first.

## Freezing an owner

A server administrator, or a service credential with the `manage_freeze` scope, can freeze a user or an organization: a
read-only state that keeps every byte. It is generic, with no plan or payment concept in the server: a lapsed account, an
abuse report or a migration all use the same switch. A freeze has a reason and a time, both shown to the
owner's members.

While an owner is frozen, **every write under it** is refused with `403 owner_frozen`, whoever asks (the owner, a member,
a token, a session) and by whatever route:

- check-in, changesets, restore, push and merge, and the branches they create, rename or delete, which include a change to
  `.pyn/pyn.toml`;
- uploads (objects, chunks and assembly), and taking or renewing a lock;
- creating, renaming, changing the visibility or settings of, and deleting a repository under the owner;
- member and role changes: repository members, roles and their permissions, invitations (an invitation to a frozen
  owner's repository cannot be redeemed), organization members and their roles, teams, a team's repository access, and
  the organization's repository-creation policy and rules, and deleting the organization.

Everything else continues: reading, cloning, fetching, history, browsing, and **releasing or force-unlocking a lock**; a
lease still lapses on its own. Sign-in is unchanged, and a frozen user can still sign in and read. Account credentials
stay manageable (tokens, SSH keys, password), because a frozen owner must be able to revoke a leaked one. Writes under
other owners are unaffected: a frozen user can still work in an organization that is not frozen, and creating an
organization makes a new owner. Operator actions on a frozen owner (limits, disable, an administrator deleting an empty
organization) are not writes under the owner and keep working.

A freeze deletes nothing and a rejected write leaves no state behind. The check runs in the core service on every write
path, right before the write, so a freeze applies to requests already in flight at their next write; an upload that was
streaming when the freeze landed is refused and its bytes are removed.

| Route | Notes |
| --- | --- |
| `PUT /v1/admin/owners/{owner}/freeze` | `{reason}` (1 to 512 bytes); freezes, or replaces the reason and time of a freeze in force. `400 invalid_request`, `404 user_not_found`, `403 server_admin_required` or `service_scope_required` |
| `DELETE /v1/admin/owners/{owner}/freeze` | unfreezes; an owner that is not frozen is left as it is, with no audit entry or event |
| `GET /v1/owners/{owner}/freeze` | `{owner, owner_id, kind, frozen, frozen_at, reason}` (`frozen_at` and `reason` are null while not frozen); readable with a full-scope credential by the user themself, any member of the organization or an administrator, and by a `manage_freeze` credential (a repository-scoped or otherwise limited token gets `403 forbidden`). Anyone else gets `403 not_namespace_owner`, whether or not the name exists |

Freezing and unfreezing are recorded as `owner_frozen` and `owner_unfrozen` in the server audit log (and in the
organization's log for an organization) and raise the [`owner.frozen` and `owner.unfrozen`](events/owners.md#ownerfrozen)
events, which carry the owner's stable id. To restrict one repository instead of everything an owner has, see
[restricting a repository](access/roles.md#restricting-a-repository).

```bash
pyn admin freeze acme --reason "plan lapsed"
pyn admin frozen acme       # anyone who may look
pyn admin unfreeze acme
```

`pyn usage` and `pyn admin limits show` print a `frozen since ...` line under a frozen owner, and a refused push names
the freeze.
