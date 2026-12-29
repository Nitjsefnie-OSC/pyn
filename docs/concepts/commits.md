---
title: "Commits, snapshots and diff"
description: "The commit record, changesets, snapshots and comparing any two commits."
audience: user
---

# Commits, snapshots and diff

A **commit** is one atomic write to a repository: a single `pyn commit`, or a whole [changeset](README.md#exclusive-files-and-locks).
Commits are git commits: each has git's commit id, the SHA-256 hash of the commit object, and is named by
that hash or an abbreviation of it. A rejected write makes no commit. A commit is made on a [branch](branches.md) and has the
branch's head as its parent; a [merge commit](merging.md) has two, the target's head first.

## The commit record

A commit carries what a git commit carries:

- the **author** and **committer**: name, email, time and timezone offset. The server records the signed-in account's
  name and its [commit email](access/accounts.md#your-commit-email): the private commit address
  `<account id>+<name>@users.noreply.<host>` unless the account chose one of its verified addresses (a caller with no
  account at all gets `<name>@pyn.invalid`), the time of the write, and offset `+0000`;
  the author and committer are the same person. The author's time and offset and the committer's are separate in the
  record (`authored_at` with `author.offset_minutes`, and `created_at`, the committer time), so a pushed or imported commit
  whose author and committer times differ keeps both;
- the **parents**: none for the first commit of a repository, else the head of the branch it was made on;
- the **message**;
- room for a **signature** (a `gpgsig` header), which a signed commit fills (see [signing](git/tags-and-signing.md#signing)
  and [signed commits](#signed-commits));
- the **tree**: a git tree of every file in the repository as of this commit, with nested trees and per-entry git file
  modes (`100644`, `100755`, `120000`) and blob ids. The tree is a plain git tree, built with `pyn-object`.

The commit id is the git commit id of exactly those fields, so the encoding is git's and the id would be the same in a git
repository of the same object format (SHA-256 for a pyn server). The id covers the tree and the parent, so changing any
file, mode or earlier commit changes every later id, and a [revision's v2 hash](integrity.md) covers its commit id.

New commits and tags are always written canonically. Objects read from a git repository can be non-canonical (a `-0000`
timezone, headers in another order, uppercase hex ids); `pyn-object` reads those leniently and keeps the original bytes,
so the object keeps the id it was stored under.
The exact commit bytes are stored with each commit and the id is their hash; the fields above are what those bytes say.
A server-created commit's bytes are the encoding of its fields, so every id is unchanged, and the bytes are what lets a
commit built elsewhere keep its id (a pushed commit keeps its id). Commits that predate the stored
bytes were re-encoded from their fields by a migration.
Existing history was migrated once into a single mainline, now the default branch; see [integrity](integrity.md#existing-data).

## Commit hashes and revision numbers

Every write has two names: the **commit hash** of the commit it made, and for each path it changed, that path's
**revision number** (`r1`, `r2`, ...). The hash is the primary one: it names a point in the whole repository, works on
every path and in a git repository too, and is what history surfaces show first. Use it to look at or go back to a
point in history: `pyn show <hash>`, `pyn checkout --detach <hash>`, `pyn checkout <hash> -- <path>`, `pyn get <path> --commit <hash>`,
`pyn diff <hash> <hash>`. An abbreviation of at least 4 hex digits is enough while it is unique.

Revision numbers count one path's line of versions. They matter for [exclusive](shared-and-exclusive.md) paths, which
have a single line: a [restore](README.md#looking-at-and-restoring-older-versions) or a fetch of an older version of a locked file (`pyn get <path> --rev N`,
`pyn restore <path> rN`) names one. A shared path is worked on like a file in git, so name its versions by commit.
Revision numbers stay stored for every path and every revision in the API carries both (`id` and `commit`), but the
CLI's revision listing shows `rN` only for a path whose newest revision is exclusive, and `-` otherwise.

A number is never given to a second version, and numbers only go up, but they are not always consecutive: another branch's
version takes the next one, and after the server's database is restored, new versions are numbered from the current time
([restored servers](../deployment/backups.md#revision-numbers-after-a-restore)), such as `r1798000001`.

## Commit messages

A message is a subject, a blank line and a body, as in git. The **subject** is the first paragraph with its
lines joined by single spaces; the **body** is what follows the blank lines after it, and may be empty. The stored message and
the API are unchanged: the server keeps and returns the text as written, and each client derives the split. The CLI shows
the subject alone wherever a message sits on one line (the `MESSAGE` column of `pyn log`, `pyn ls`, `pyn restore`, `pyn branch`,
`pyn commit`'s summary line, `--oneline`), and `pyn log` prints a body indented below its row. Where the CLI shows a
server's listing without reading messages (`pyn ls`, `pyn restore`, `pyn log --json` past the local store), the subject is
the listing's, formed as git forms `%s`. Leading blank lines are not part of the subject, and the server drops them when it
stores a message.

A message has no length limit of its own, as in git (a pushed commit is bound only by the body of its push), and it is
kept once, in its commit. A revision does not copy it, nor the author or the time: it refers to its commit by id. An
answer that lists revisions (`GET /history`, `GET /tree`) leaves `message`, `author_identity` and `created_at` out of
them and lists the commits they name once each in `commits`, as a list on GitHub shows a commit's title: `id`, `subject`
(the first paragraph of the message with its lines joined by single spaces, trailing whitespace dropped, cut to 1 KiB on a
character boundary), `subject_truncated` (the subject is longer, or the paragraph runs past the first 8,192 characters the
server reads), `has_body` (the message goes on after its first paragraph), `author` and `created_at`. The whole
message comes from `GET /commits/{commit}`, or for up to 100 commits at once from `GET /commits/messages`; the stored message
is never shortened ([limits](limits.md#request-size-bounds)).
Only a revision made before this change, with a version 1 to 3 hash, still carries `message`, `author_identity` and
`created_at`, because that hash covers them ([integrity](integrity.md)). A client takes the rest from the entry of
`commits` whose `id` is the revision's `commit`. The CLI reads no messages in `ls`, `restore` or `log --json`; `pyn log`
as text reads the messages of the rows it prints through `GET /commits/messages`.

## Signed commits

A commit pushed with a signature shows whether that signature is **verified** (provisional, #1427). The server works it out
each time the commit is read, so registering or removing a key, or verifying or removing an address, changes the answer
for every commit at once; nothing is stored. A commit is verified when all of these hold:

- it is signed with SSH, as `gpg.format=ssh` makes it: an `SSH SIGNATURE` under the header git verifies for the
  repository's object format (`gpgsig` for SHA-1, `gpgsig-sha256` for SHA-256, so a pyn server's repositories use
  `gpgsig-sha256`), in the `git` namespace;
- the signature is good over the commit's exact bytes without any `gpgsig` header, the payload git signs and checks;
- the signing key is an SSH key an account registered (`POST /v1/keys`, see [access](access.md));
- the committer email is one of that account's verified addresses. The committer, not the author, is who signed, as on
  other git hosts; matching ignores case.

Otherwise a signed commit is **unverified**, with a reason: `unsupported_format` (OpenPGP, X.509, an SSH signature with an
algorithm or version the server does not know or support, or a signature under the other format's header; OpenPGP keys
cannot be registered yet), `bad_signature` (malformed, another namespace, or the bytes changed), `unknown_key` (no account registered the key) or `email_mismatch` (the key's account does not hold the committer
email as a verified address). A commit with no signature is **unsigned**. Commits the server writes itself (a web edit, a
checkin) are unsigned.

The commit responses (`GET .../commits` and `GET .../commits/{commit}`) carry it as `verification`:

```json
{"state": "verified", "key_fingerprint": "SHA256:x9kh...", "signer": "alice"}
{"state": "unverified", "reason": "unknown_key", "key_fingerprint": "SHA256:x9kh..."}
{"state": "unsigned"}
```

`key_fingerprint` is the signing key's, as `ssh-keygen -l` prints it, whenever the signature names a key; `signer` is the
account, only when verified. The same object is on each revision of those commits, on the revisions of a history page
(`GET .../history`, with or without `path`) and on each tree entry's `last_change` (`GET .../tree`), so a history row or a
file view can show a badge without asking for the commit. A page reads its commits in one query and looks each distinct
key and committer email up once. Other responses that hold a revision leave `verification` out, and a server that
predates it never sends it.

## The tree of a commit

The tree of a commit is stored with it, built from its parent's tree by replacing the entries the commit wrote, so only
the folders on the changed paths are rewritten. A repository's state as of a commit is read from the revisions:

- an exclusive path's **revision at a commit** is its highest-numbered revision whose commit is that commit or an ancestor of it
  (decision #245 item 9). The server caches it per commit and reads it by walking the commit's first-parent chain; see
  [branches](branches.md#the-revision-of-a-path-at-a-commit);
- a path's **mode** (`shared` or `exclusive`) is what `.pyn/pyn.toml` says at that commit: the policy file in the
  commit's own snapshot, or the repository's initial policy while it has none;
- an exclusive path is not special in the tree: its entry is the blob of the revision it has at that commit, like any
  file. The revision number is not stored in the tree, so trees stay plain git trees and rolling back or merging
  needs no pointer handling.

Each revision also records the git file mode of its content, so a snapshot shows a path as it was when it changed. Asking
for an old commit reads old revisions and never changes any file's history.

## Submodule entries

A tree may hold a submodule entry (mode `160000`), so a history that has or once had one can move to a PYN server. The
server keeps the entry and does not work with it. `submodules` in the capabilities says it takes one; an older server
refuses the push with `push_unsupported`.

- The entry names a commit of another repository, which the server does not hold. A SHA-256 id is stored as it is. A SHA-1
  id is stored as its 20 bytes followed by 12 zero bytes, and the API shows it as its 40 hex digits (decision #2926).
- It is not a file: no content, no storage, no revision, and it is not counted as a file. It cannot be checked out, and a
  commit of a file over it (or over a folder holding one) through the API is `invalid_request`. A push may replace it
  with a file, or a file with it; replacing an exclusive file needs the lock a deletion needs.
- Its name follows the same rules as a file's: one no client can write is refused with `invalid_path`.
- A live lock someone else holds on its path, taken before the entry was there, stops a push, merge or fast-forward that
  adds, moves or removes it (`lock_held`).
- A [folder listing](browsing.md#folder-listing), a [diff](diff.md), a [comparison](branches.md) and a merge report list it
  in `submodules`, apart from the files. History, the file list, snapshots and archives hold files only; a commit that only
  moves a submodule is in the commit list with no revisions.
- A [merge](merging.md#submodules) takes the side that changed it.

A server older than this (v0.4.8) does not list submodules, so moving back to one hides them without removing them. A
merge made on it also **drops a submodule change the merged branch made**, and records the branch as merged, so merging
again after the upgrade does not bring the change back. After such a rollback, set the submodule again with a new commit.

## API

| Request | Returns |
| --- | --- |
| `GET /v1/repos/{owner}/{name}/commits?branch=&before=&limit=&author=&since=&until=&grep=&path=&from=&to=` | the commits a branch contains (the default branch's if omitted), newest first ([order](#commit-order); default 50, max 200), each with its revisions; `next_before` pages back; the filters below narrow it |
| `GET /v1/repos/{owner}/{name}/commits/messages?ids=` | `[{id, message}]`: the whole message, without its final newline, of each commit the comma-separated full ids name, in the order first named; ids the repository does not hold are left out; `400 invalid_request` for a malformed id or more than 100 |
| `GET /v1/repos/{owner}/{name}/commits/{commit}` | one commit; `404 commit_not_found` for an id the repository does not have |
| `GET /v1/repos/{owner}/{name}/commits/{commit}/diff?context=` | the commit's changes against its first parent, as [diffs](diff.md#a-commits-changes) show them |
| `GET /v1/repos/{owner}/{name}/snapshot?commit=&branch=&after=&limit=` | the snapshot of a commit, or of a branch's head (the default branch's if neither is given), ordered by path, 200 per page (max 1000); `commit` is null for an empty repository |

A commit is given as its full id or as an abbreviation of at least 4 lowercase hex digits; an abbreviation that matches
more than one commit is `400 ambiguous_commit`. `HEAD~N` and `^` are resolved by clients, which walk `parents`.

### Commit order

The listing is newest first by git's corrected commit time: a commit's committer time, raised to one second above its
newest parent's where it is not already later. So a parent always follows its children, and a page never repeats a
commit. Commits with equal times come in the order their children name them.

This differs from `git log`, which goes by the committer time alone, only where clocks disagree or commits share a
second: there the server may list commits of different lines of work in another order. A `pyn log` answered from the
workspace's own commits keeps git's order.

`next_before` is opaque: pass it back as `before`, with the same filters, for the next page. `before` also takes a
commit (an id or an abbreviation), for what the listing gives after it. A page resumed from `next_before` reads about
its own size of commits, however long the history; `before=<commit>`, `path` and `to` also read the history above the
page. A history with so many lines of work waiting that the cursor would pass 4 KB gets the last commit listed as
`next_before` instead, and that page reads the history above it too.

### Filtering commits

The listing takes filters that the server evaluates before it pages, so a page is full whenever more matches exist.
They combine with each other (all must hold) and with `before` and `limit`.
`/history` is unchanged: it stays the per-path revision view.

| Parameter | Keeps the commits |
| --- | --- |
| `author` | whose author name or author email contains the text, ignoring case (the committer is not consulted) |
| `since`, `until` | authored at or after, or at or before, an RFC 3339 instant (`2026-10-08T09:00:00Z`, any offset); both bounds are inclusive and compare the author date |
| `grep` | whose message contains the text, ignoring case |
| `path` | that changed this path, or any path under it when it is a folder (`Source` matches `Source/a.cpp`, not `Sources/a.cpp`), as `git log -- <path>` shows it: a commit counts when it differs at the path from every parent (a deletion counts), and the walk follows only the first parent that equals the entry, so a merge that takes one side's version is left out together with the sides it did not follow. A commit that made an exclusive revision of the path counts as well, even when the content is unchanged (the conversion to exclusive), so every `rN` of the path is listed; this differs from git on purpose. With `to` set, the walk starts at `from` and leaves `to` and its history out as `git log to..from -- <path>` does, step for step: commits leave one queue newest committer time first, a commit is judged against the parents of `to`'s history the walk has marked by then (`to` itself always counts as a parent a commit can equal), and the walk from `to` stops a few commits after only its side is left, so the list can change with commit dates alone, as git's does. PostgreSQL reads the last-change index of the commit trees, a read of two statements a folder level that serves up to 512 commits having the path, so a path changed less than every 512 commits costs one read for each change shown (a page of N changes takes about 2 x depth x N statements, and the next page starts again from the tip) and no more than a constant otherwise; a listing with `to` reads the range in windows of up to 512 commits and their parents, 2 x depth statements for each window, so a range of N commits takes about 2 x depth x (N / 512 + 1) index statements for the first page, and each later page reads from the start of the range again (the commit metadata of the ancestors of `to` and `from` is loaded for each page and the walk runs in memory, so those parts follow the length of the history, not the range); until the index covers a repository it answers from the revisions, where a merge counts only for the revisions it wrote, and the answer changes once the index is filled |
| `from`, `to` | reachable from `from` and not from `to`, like git's `to..from`: both are commits (an id or an abbreviation of at least 4 hex digits), `to` itself is left out, and every parent of a merge counts as reachable. `from` replaces the branch's tip and is refused together with `branch`; `to` alone ranges from the branch's tip |

A bad timestamp or path, an unknown or ambiguous `from` or `to`, or `from` with `branch` is `400` (`invalid_request`, or
`invalid_path` for a malformed `path`). `before` keeps its `404 commit_not_found`. The memory and Postgres stores answer the
same filters through `MetadataStore::commits_matching`.

File content at any revision is fetched with `GET .../content?path=&revision=`, so a snapshot entry's `revision` and `content` are
enough to fetch every file. Every revision in the API carries the `commit` it belongs to and its `file_mode`; a revision with a
version 2 or 3 hash also carries the structured `author_identity` the hash covers, and later ones take the author from
the commit. A checkin or changeset entry takes an
optional `file_mode` (`100644` by default, `100755` or `120000`; a symbolic link's content is its target path). Reading is allowed to whoever may read the repository.

A checkin, a changeset entry and a deletion say what they were made from with `base_commit` (any commit id or unique
prefix) or `base_revision`; `base_commit` wins ([when a base is stale](shared-and-exclusive.md#what-the-server-enforces)).
`GET .../files` lists each file's `content`, the blob id at the commit it names in `ref`. A field that carries a revision
number may be null: a version of a shared path is named by its commit.

A changeset can also carry `deletions` (`path` and `base_revision` or `base_commit`, what is being removed; see [deleting a path](README.md#deleting-a-path)). A deletion is a revision with `deleted: true`
and `hash_version` 5 (3 before decision #2413) in the commit that removes the path from the commit's tree (a folder left empty goes with it, git having no empty folders), and its `content` and `file_mode` are those of the version removed. Snapshots,
files and trees leave deleted paths out; history and the commit's `revisions` list them. The response lists the entries' revisions in request order, then the deletions'.

## Pushed commits

Decision #300 lets a client build commits itself and publish them. The core accepts them through `RepoService::push_commits` and
one atomic store step, `MetadataStore::push_commits_on`, and the server offers them as `POST /v1/repos/{owner}/{name}/push`
(below). The matching read side is `POST .../fetch` ([fetching](#the-fetch-route)). `pyn push`, `pyn fetch` and `pyn pull` use
them in a workspace with local commits, the default ([from the command line](#fetch-pull-and-push-with-a-local-store)).

### The push route

`POST /v1/repos/{owner}/{name}/push` needs the `checkin` permission. The body is JSON:
`{branch?, commits: [{id, data}], trees: [{id, data}]}`. `data` is the base64 of an object's body, the bytes after git's
`<kind> <length>` header, and `id` is the SHA-256 git id it must hash to. Commits go oldest first; `trees` holds the trees the
commits need that the server may not have. Blobs are not in the body: they are uploaded first through the chunked
[object routes](storage.md), which is why a missing blob is `object_missing`. The caller is authenticated and authorized before the body is read, so a request without the permission is refused without its body being consumed. The body is at most 64 MiB (`object_too_large`, 413, beyond it); malformed JSON is `invalid_request`. The answer is
`{branch, head, created?, revisions, stranded?, released_locks?}`: the branch's head after the push, `created: true` (omitted otherwise) when the push made the branch, the revisions the commits made, in commit order, and, when a policy commit in the push stranded shared versions, the same `stranded` list a direct policy commit reports; `released_locks` lists the live locks (path, owner, expiry) such a policy commit released because their paths became shared.

A `branch` the server does not have is created by the push, atomically with the commits: a refused push leaves no branch behind. It needs the same `checkin` permission as `POST .../branches`, a valid name (`invalid_branch_name`, 400) that does not clash with an existing branch (`branch_exists`, 409), and the first commit's parent must be a commit the repository has (`push_invalid` otherwise; `commit_not_found` for a parent that is not stored). On an empty repository the first commit may be a root commit. The new branch's policy is the one in force at that parent. Deleting a branch is the existing `DELETE .../branches/{branch}` route; `pyn push --delete <branch>` and `pyn push origin :<branch>` call it.

The route is additive: `changesets` and `checkin` remain the direct route, and no existing field changed.

`GET /v1/capabilities` needs no credentials and answers `{local_commits: true, version, revision, packed_transfer, push_restores, push_side_commits, push_import, push_edited_from, push_empty_commits, passkeys, agent_tokens}` on a server with these routes (`packed_transfer` is true on a server with the [packed routes](#packed-transfer)). `version` is the server's release version and `revision` the commit it was built from (null when the build did not record one: `PYN_REVISION` at compile time, set by the Docker `REVISION` build arg and the release binaries). A response without `version` comes from an older server, and the CLI still reads `local_commits` from it. A client checks it before it keeps commits locally (`pyn clone`, `pyn migrate`); a server without the route (404) or with `local_commits` false is too old, and the client refuses with a message to upgrade or opt out. The direct routes stay for the web app and for use without a workspace.

Errors, as `{code, message}`: `not_fast_forward` (409, also for a [first push](#the-first-push-is-an-import) when a commit was made while it was being checked), `lock_required` and `lock_held` (409), `stale_base` (409),
`storage_limit_reached` (409), `push_invalid` (400, an id that does not hash, bytes that are not a git object, a missing tree, a merge of a commit the
repository lacks, or a commit already stored), `merge_conflict` (409, a merge commit that leaves a diverged exclusive path unresolved), `object_missing` (400), `invalid_request` (400, an empty push or bad base64), `invalid_rules` (400, a policy file on the default branch that does not validate), `push_unsupported` (422), `push_too_large` (413, a commit changing more than 10000 files, a push more than 50000 or one with more than 50 merge commits; an [import](#the-first-push-is-an-import) has higher bounds; see [limits](limits.md#request-size-bounds)),
`branch_exists` (409), `invalid_branch_name` (400), `commit_not_found` (404), `forbidden` (403, also for a policy change without the `edit_policy` permission), and the [write rules](enforcement.md)' `review_required` and `policy_changed` (409) and `invalid_path` (400). No offline lock guarantee exists: a lock is judged when the
push arrives, and `pyn add` and `pyn commit` take no lock, so exclusive work done offline is published only once the
author holds the lock.

A push is audited like the checkins it makes: one `checkin` entry per revision, with the authenticated pusher as the actor and
`(push)` in the detail. The commit's author is recorded on the revision as its person, not as the actor.

### The fetch route

`POST /v1/repos/{owner}/{name}/fetch` lists what a client lacks, so it can keep commits and trees locally.
It follows the repository's read access like `objects/{id}`: a public repository needs no credentials, and a private one is
`404` to anyone without a role. The body is JSON, every field optional:
`{branches?, haves?, cursor?, limit?}`.

- `branches` are the branches wanted; all of them when empty. An unknown one is `branch_not_found` (404).
- `haves` are commits the client already has, normally its branch heads. A commit is missing when it is reachable from a wanted
  branch and from no have. A have the repository does not know is ignored, as in git; a malformed id is `invalid_request`.
  At most 1000 haves.
- `limit` is the number of commits per page: 100 by default, at most 500.
- `cursor` is the opaque `next` of the previous page.

The answer is `{refs, commits, next?}`. `refs` lists each wanted branch with its head (null for a branch with no commit).
`commits` holds the page, parents before children, in the order the server stored them: each is
`{id, data, pointers, trees}`. `data` is the base64 of the commit's body and `trees` are `{id, data}` objects, both encoded as in
a push, so a client stores them under the ids it is given. `pointers` are the revisions the commit's pointer cache records
([branches](branches.md#the-revision-of-a-path-at-a-commit)): the revisions the commit wrote and, for a merge commit, the ones it adopted from the other parent. Each carries its `mode`, so a client
keeps the exclusive pointers it needs for a later push. A file with no revision has no pointer. The trees of a commit are those under its root that its first parent's
tree does not hold at the same place; a commit without a parent sends its whole tree. A client that has the first parent's trees
therefore has every tree it needs, and a tree may be sent again by a later commit that restores it. Blobs are not sent: they are
read on demand with `objects/{id}`.

A cursor pins the branch heads the first page saw, so a branch that moves between pages changes neither the walk nor the `refs`
of later pages; the client sends the same `haves` again, and a cursor with other haves or branches is `invalid_request`. A page continues after the last
commit the previous one sent, so its work follows the commits still to send rather than the pages already served. One request examines
at most 1,000,000 commits; a larger walk is `invalid_request`.

The route is additive and nothing existing changed.

### Packed transfer

Decision #1545 (provisional): the same push and fetch as one streamed, compressed body each, so a repository with many
small files costs a handful of requests instead of one per file. A server that has the routes says so with
`packed_transfer: true` in `GET /v1/capabilities`; the JSON routes above are unchanged and stay for clients that do not
speak it.

A **pack** (`application/x-pyn-pack`, crate `pyn-pack`) is the bytes `PYNPACK` and a version byte (1), then one zstd stream
of frames: a kind byte, a 32-byte id, a little-endian `u32` length and the body; a zero kind byte ends it. The kinds are
`commit`, `tree` and `blob` (git bodies under their SHA-256 git id), `chunk` (a piece of a large file under the raw SHA-256
of its bytes), `assemble` (a large file's blob id, its body the ordered chunk digests) and `meta` (JSON, under the SHA-256
of its body). Every frame is checked against its id as it is read, as the JSON routes check theirs; a pack cut short,
without its end marker or with anything after it, is refused. Readers hold one frame at a time.

`POST /v1/repos/{owner}/{name}/push/packed?branch=&revisions=` takes a pack of blobs (the CLI sends those at or under 1 MiB,
as many as keep the pack within its `upload_part_size` setting, 32 MiB by default, up to 2,000, and sends the rest first
in packs of their own, below, so that each request is answered within the client's wait), chunks, assemblies, trees and
commits, and answers as `POST .../push` does. With `revisions=paths` the
answer lists, instead of every revision in full, each path the push changed once, at its last revision, as
`paths: [{path, revision, mode, deleted}]`, with `counts: {commits, revisions}`; `revisions` is then empty and the full
revisions stay readable through the history routes. `revisions=all`, the default, answers as before. The CLI asks for
`paths`, so the answer to a push of 20,000 files stays small, and streams the pack as it builds it, never holding it whole. It needs the `checkin` permission, checked
before the body is read, and counts as an upload like `PUT .../objects` (the same upload slots, unreferenced-upload and
storage limits). Blobs and chunks are stored as they arrive and an assembly is made when its frame arrives, its blob id
compared with the frame's (`push_invalid` when they differ); then the commits and trees are applied as one push with
every check of the push route: the whole push is accepted or refused, and a refusal leaves no commit, revision or branch
move behind (content already stored stays unreferenced, as after a refused JSON push). Errors are the push route's, plus
`invalid_request` (400) for a body that is not a pack, is cut short or malformed, or has a `meta` frame that is not
[`edited_from`](#what-an-exclusive-edit-was-made-from), `push_invalid`
(400) for a frame that does not hash to its id, and `object_too_large` (413) for a frame over 16 MiB or commits and trees
over 64 MiB in all.

`POST /v1/repos/{owner}/{name}/objects/packed` stores the blob, chunk and assemble frames of a pack as `PUT .../objects`
stores each (the same permission, upload slots and limits, frames checked against their ids) and answers `204`; any other
frame is `invalid_request`. It holds the small files of a push that do not fit the push's own pack, and those of `pyn convert --home pyn` and of
a `pyn commit` in a workspace without a local store, at most 2,000 to a pack from the CLI, which sends a pack again when
the request fails without an answer or with a server or busy status. The server stores the
blobs and chunks of either route several at a time (at most 16 and 64 MiB of them), so the writes of a pack of many small
files overlap, and stores a frame repeated in a pack once; an assembly names at most as many chunks as the largest object
holds. When either route refuses a pack part way, it reads and discards the rest of the body (up to 256 MiB) before it
answers, so a client still sending gets the error rather than a broken connection. A server that
predates the route answers `404` or `405`, and the CLI then uploads those files one request each.

`POST /v1/repos/{owner}/{name}/fetch/packed` follows the fetch route's read access and takes JSON
`{branches?, haves?, blobs_at?, blobs_since?, files?}`. `branches` and `haves` work as in a fetch. The answer is one pack: a
`meta` frame first, `{refs, blobs_at, files?}`, with each wanted branch's head; with `files: true` and a `blobs_at` commit,
`files` is true and further `meta` frames follow, `{files: [...], more}`, up to 1000 entries each, by path, the last with
`more: false`, read from the store as they are sent: every path of that commit as `GET .../files` lists it (revision, mode, file mode and live lock; the modes of a commit that is not
a branch head are the commit's own, and a lock is listed only for a path the commit has). Then every missing commit,
parents first, each after the trees it adds; then, when `blobs_at` names a wanted branch or a commit, the blobs of its
files at or under 1 MiB that the commit `blobs_since` (one the client has checked out; ignored when unknown) does not hold
at the same path. `blobs_at` as `refs/heads/<name>` names only a branch, never a commit: `branch_not_found` (404) when it
is not a wanted one. Larger files
are left to `GET .../objects/{id}` and `.../content`. Pointers are not in the pack. The whole walk is one response,
pinned to the heads of the first page, and streamed; an error after the answer has started cuts the body short, so the
client sees a truncated pack rather than a complete one. Errors before it starts are the fetch route's, and
`commit_not_found` (404) for a `blobs_at` that is neither a wanted branch nor a commit.

### Reading a blob by id

`GET /v1/repos/{owner}/{name}/objects/{id}` returns a blob's bytes when a revision of that repository has it (`object_not_found`,
404, otherwise, including for a blob only another repository holds). It honours a single `Range: bytes=` header (`206`, or `416`
with `Content-Range: bytes */<length>`), sends the id in `x-pyn-content`, and follows the repository's read access (a public
repository is readable without credentials). A client that keeps commits and trees locally uses it to fetch blobs on demand.

### What a push must satisfy

- A push is a chain of commits, oldest first, plus the trees they need. Commits keep their ids: each is checked to hash to the id
  it is sent under, to be a SHA-256 git commit, and to be a child of the one before it.
- It must fast-forward: the first commit's parent is the branch's head or one of its ancestors (a first commit with no parent is
  for an empty branch), and the pushed history must contain the head, which only a [merge commit](#merge-commits-in-a-push)
  can arrange when the first parent is not the head; otherwise `not_fast_forward`. A commit already in the repository is
  `push_invalid`. A branch that does not exist is created by the push.
- Each commit's tree is compared with its parent's: every added or changed file becomes one revision, with the commit's author as its
  person, the pusher as its account, the commit's time and message, and the path's mode under the branch's policy (an unlisted path
  is exclusive by default). The blob of each must already be in the object store (`object_missing`), and a tree the commit needs must
  be in the push or already stored (`push_invalid`).
- Changing or deleting an exclusive file needs the pusher's live lock at the moment of the push (`lock_required`, or
  `lock_held` when someone else has it); a lapsed lease is refused. The file counts when the branch has it, or an earlier
  commit of the push or a merged side brought it in, and when anything in its history has had a file there. Adding a file at a new path needs no lock, though someone else's lock on its path
  still refuses it ([new files](enforcement.md#new-files-need-no-lock)). The lock is used up with the path's last revision in the push, so a push may carry several
  commits that edit it. Each revision is based on the branch's pointer for the path as the commits before it leave it
  ([branches](branches.md)), not on the newest revision of another branch.
- The whole push is accepted or refused as one: a refusal at any commit leaves no commit, revision, tree, lock change or branch
  move behind. Concurrent pushes to a branch are serialized, so one wins and the others get `not_fast_forward`.
- A commit whose tree lacks a path its parent had **deletes** it, a whole folder included, and a file turned into a folder or back
  deletes the old and adds the new. Each deletion is recorded as the changeset API records it ([deleting a path](README.md#deleting-a-path)):
  a revision with `deleted: true`, based on the branch's pointer for the path, with the content and mode of the version removed.
  Deleting an exclusive path needs the pusher's live lock, consumed like a write's (`lock_required`, `lock_held`); the audit log has a
  `delete` entry per deletion.
- A commit that changes `.pyn/pyn.toml` on the **default branch** is a policy commit, validated like a direct one
  ([policy](pyn-toml.md)): the pusher needs the `edit_policy` permission, and the file must parse and validate, or the whole push is
  refused with `invalid_rules` and nothing is recorded. Once the push is recorded the rules apply and conversions, lock releases and
  the stranded-version report run as for a direct policy commit, with the `stranded` list in the answer. The first policy file of a
  repository is the owner's bootstrap and needs no lock; later ones need the pusher's lock, since the file is
  [always exclusive](pyn-toml.md#pyntoml-is-a-tracked-file) on a server. The rules a policy commit
  brings apply to the commits after it in the same push, not to its own other files. Deleting the policy file from the default branch
  is `push_unsupported`. On any other branch the policy file is an ordinary file, not parsed, until a merge brings it to the
  default branch. Several policy commits in one push are applied one after the other against the
  final head.
- Refused with `push_unsupported`, for now: a commit with more than two parents or the same parent twice; the policy file's removal from the default branch; and a message without its
  final newline.
  A commit that changes no file is accepted (`push_empty_commits` in the capabilities): it makes no revision, needs no lock
  and is listed like any other commit.
  A name or message that is not UTF-8 is accepted: the exact bytes are stored and the commit keeps its id, and the name,
  email and message fields in the API are those bytes decoded lossily (invalid bytes and NUL become U+FFFD).
- The pusher needs the `checkin` permission. A commit's author need not match the pusher, as in git; the authenticated pusher is
  the account on the revisions and the actor in the audit log. A pushed commit keeps the author and committer the client
  wrote, email included: the [commit email](access/accounts.md#your-commit-email) setting applies only to commits the server writes,
  and the CLI's [local commits](workspace.md#local-commits) take it as their default. Readers of the repository see whatever
  email the commits carry.

### The first push is an import

Decision #2274. A push to the default branch of a repository that has **no commits** is accepted whole, as an import, so a
history built with no server (or any history with merges and side branches) can be published with its commit ids unchanged.
A server that does this says `push_import: true` in `GET /v1/capabilities`; an older one refuses a first push that holds a
merge with a root, a second root, a policy change on a merged branch or an exclusive file edited without a lock.

In an import:

- Merge commits are accepted, side commits included, and a side commit may be a root: unrelated histories come in through the
  merge that joins them. The branch moves along the first-parent line of the last commit and every other commit must still be
  reached by a merge on it (`push_invalid`).
- No lock is asked for. An exclusive file edited by several commits gets its revisions in the order the commits are listed, one
  each, as if they had been made one by one, so `pyn log <path>` shows every edit and a lock taken later is judged against the
  newest. A merge that settles a path both sides changed needs no lock either (`merge_conflict` is not raised).
- The revisions are the ones pushing each commit on its own would record. A merge that takes each file from the side that
  changed it records none; it records one for a file whose merged content is neither side's, or that both sides changed while
  it was exclusive.
- A lock someone else holds on a path the import writes still refuses it (`lock_held`, 409): nothing is broken to make room, and
  the lock stays. The importer's own lock on such a path is used up with the path's last revision, as in any push. A lock on a
  path the policy at the tip makes shared is released as by any policy commit: it is listed in `released_locks`, audited as a
  forced unlock and reported as an event.
- The policy file in the tip commit's tree is the policy once the push is in. It is validated like any policy commit (the
  pusher needs `edit_policy`; a file that does not validate is `invalid_rules`) and every revision of the import is recorded under
  it, so no path needs converting and the server adds no commit of its own. A policy file changed on a side branch, or in an
  earlier commit, is an ordinary file in the history and is not parsed.
- The commits keep their ids and bytes, authors, author dates and offsets as written, as in any push. They say nothing about who
  pushed: the revisions and the audit log name the authenticated pusher.
- It is all or nothing for whoever reads the repository. A refused import leaves the repository with no commits, so the next
  first push is an import again. Content a client uploaded ahead (`PUT .../objects`, `POST .../objects/packed`, or the blobs of a
  packed push) is not referenced by anything until the push lands, so an import sent in parts shows nothing before its last
  request.
- The server decides this inside the transaction that writes the push, which holds the repository. Of two first pushes at once one
  wins and the other gets `not_fast_forward`, and a commit made after the check turns the rule off the same way.
- Bounds are higher: 20000 commits, 500 merge commits and 250000 file changes in all and in one commit ([limits](limits.md#request-size-bounds)).
  A tree still holds at most 100000 entries.
- The answer has the shape of any push answer but lists no revisions: `revisions` is empty, so a commit's message is not
  repeated for each file it changes. The client reads the branch afterwards (history, snapshot or fetch). With
  `revisions=paths` it lists each path at its newest revision on the branch, and `counts.revisions` counts every revision
  the branch got.
- The server takes one import at a time, until its answer is ready. Another one waits up to 10 seconds, then gets
  `server_busy` (503) with `Retry-After`; nothing of it is stored and the client sends it again. Other pushes are not held
  up.

Every other check stays: permissions and agent tokens, paths, file modes, content and sizes, the storage limits, the rate and
upload limits, review and path rules, and a lock someone else holds. The audit log has one `checkin` entry per revision, one `branch_merged` entry per merge commit, one
`force_unlock` entry per lock the policy released and one `policy_changed` entry for the policy. They are written in the transaction of the push (with PostgreSQL), so an import is
never in the repository without them. A subscriber gets one branch-moved event for the push, not one for each commit. Any push
after the first, to this or another branch, is judged as before.

A policy file an import added and removed again is no policy: the repository's initial policy applies on every branch until a
policy file is committed.

### Restores in a push

A commit that brings a path back to an older revision says so in a git extra header, one per path:
`pyn-restored-from <revision> <path>`, with every byte of the path outside `A-Z a-z 0-9 - . _ ~ /` percent-encoded. A server
with `push_restores` in its capabilities needs the `restore` permission for such a push (`forbidden`), sets `restored_from`
on the new revision and writes a restore audit entry beside the checkin. A header that names a path the commit does not
write, a revision the path does not have (or its deletion), or content other than that revision's refuses the push with
`push_invalid`. On a shared path, and on a commit the repository already holds, the header changes nothing. A server without
the capability ignores it.

In a [first push](#the-first-push-is-an-import) the number is looked up among the revisions the push itself makes, counted
from the path's first one, or from the [restored server](../deployment/backups.md#revision-numbers-after-a-restore)'s
starting number for a number above it. A history carried from another server may name numbers that find nothing or another
version here, so the header is also accepted when an earlier revision of the path in the push has the restored content.
`restored_from` keeps the header's number, as the commit cannot change, so it can differ from the number that revision is
given here.

The header records what the client did; it does not stop anyone with `checkin` from committing old bytes as an ordinary change.

### What an exclusive edit was made from

A server with `push_edited_from` in its capabilities takes `edited_from` with a push: by path, the blob id of the content an
edit was made from, or null for no file. In `POST .../push` it is a field of the body; in a packed push it is a `meta`
frame holding `{"edited_from": {...}}` (several frames add up, and a path named twice is `invalid_request`). `meta` frames
count towards the 64 MiB of commits and trees. An older server ignores the field and refuses the frame, so a client checks
the capability first.

There is one claim per path per push, and it is about the target branch: it names the target's content that the push's first
change of the path on that line replaced (for a new branch, what its first commit's parent has). For a
[merge](#merge-commits-in-a-push) resolution that is the target side's version, not the source of the last edit. It is
checked for each exclusive path named whose content after the push differs from that; the push's merges and
[side commits](#side-commits) count through what they leave on the branch. The claim passes when it names the content being
replaced, or a stored version of the path that has in its history every time the branch added or removed the file, and every
version of the replaced content that the branch has, as a lock on a newer branch gives. Otherwise, and where the server has
not yet indexed the branch's history, the whole push is `stale_base` and nothing is written.

The check is by content and ancestry, never by revision number, so it holds even where a number was given out twice. It can only refuse: the lock and base rules below apply as well. Claims for shared or unchanged paths are
ignored, as are all claims of a [first push](#the-first-push-is-an-import), which replaces nothing. A path left out claims
nothing, and a push without `edited_from` is judged as before. The claim is not stored.

### Merge commits in a push

A commit with two parents is accepted (decision #300, issue #338) and judged as the server's own [merge](merging.md) judges it,
so a rejected push is resolved by pulling, merging and pushing the merge. The first parent is the previous commit of the push
(or, for the first one, an existing commit that is the branch's head or an ancestor of it); the second parent must be in the
repository or in the push as a [side commit](#side-commits), otherwise `push_invalid`. The push as a whole must contain the
branch's head, or `not_fast_forward`.

The content of a merge is what its tree records. For each path the two parents' pointers differ on (or the merge tree changes),
the pointer is worked out from the pointers at the first parent (as the commits before it in the push leave them) and at the
second parent:

- **Shared** paths: the later of the two pointers wins when the tree has its content, and is adopted without a new revision. Any
  other content in the tree (a text merge, a resolution, a removal) is a new revision based on the first parent's pointer,
  appended like a checkin; the server does not recompute the text merge, it takes the pushed tree, as it takes a resolution.
- **Exclusive** paths: judged by content against the merge base ([merging](merging.md#exclusive-paths)). The side that
  alone changed the path is adopted by a tree that holds its content, with no new revision; it needs the pusher's lock
  only where its line revision does not descend from the first parent's. Equal content on both sides keeps the first
  parent's pointer. A path both sides changed differently has **diverged** and needs a new revision under the pusher's
  live lease: the tree's content for the path becomes a revision based on the first parent's pointer, and the usual lock
  rules apply (`lock_required`, `lock_held`, a lapsed lease refused). That holds for
  the content of the branch's own head too: a push of a local change and the merge that drops it for the head's version
  makes two revisions, the change and then the head's content again. A diverged path whose
  tree keeps the first parent's content is accepted as an explicit choice only if the pusher holds the path's lock; otherwise the
  push is refused whole with `merge_conflict`, naming the paths. A shared version that met a conversion is diverged in the same
  way. A version the branch already held before the push is not diverged, even when a policy commit earlier in the same
  push made its path exclusive: the edit came first, so a merge that takes it needs no lock. A file the push adds from
  nothing is not diverged from a deletion of the same path on the other side either: the merge records a new revision that
  follows both. It needs no lock on a branch that never had the path; one that has deleted it needs the pusher's lock
  ([new files](enforcement.md#new-files-need-no-lock)).
- A content the tree gives a path that is neither pointer's is a new revision, so an exclusive file the branch has needs the
  lock then too. A path the tree removes is a deletion revision.
- A policy file the merge adopts on the default branch is checked and applied like an arriving policy (`edit_policy` permission,
  `invalid_rules`), after the push is recorded.

The push is still all or nothing, and the commits keep their ids. A merge is audited as `branch_merged` (detail `(push)`), and
each new revision as a checkin. The wire is unchanged: the route accepts what it refused before, and the request and answer
have no new field.

#### Side commits

A server with `push_side_commits` in its capabilities takes, in the same push, the commits a merge brings in that the
repository lacks (a branch merged before it was ever pushed). They go in `commits` (or as commit frames), each after its
parents and before the merge that needs it. The branch moves along the first-parent line of the **last** commit; every other
commit must be reachable from the second parent of a merge on that line (`push_invalid`), and one the repository already holds
is ignored. A commit listed twice is `push_invalid`.

A side commit is judged as a push of its own branch would be: its revisions are the pusher's, exclusive files need the
pusher's lock (`lock_required`, `lock_held`), the rules are those of the policy in its history, and it counts to every push
limit. It is stored with the push, atomically, and no branch is made for it. A side commit that changes `.pyn/pyn.toml` is
refused (`push_unsupported`): push that branch first (not in a [first push](#the-first-push-is-an-import)). Content a side commit added again after a deletion replaces a file of
the default branch only under the pusher's lock, as [any merge into it](enforcement.md) does. The answer lists the side
revisions the branch ends up pointing at, and leaves out the ones the merge dropped. An older server needs the merged
branch pushed first, and `pyn` says so.

### Fetch, pull and push with a local store

In a workspace with local commits, the default ([workspace](workspace.md#the-local-store)), the three commands use these routes; in a workspace [opted out](workspace.md#the-local-store) with `--no-local-store` they are unchanged (`fetch` and `pull` run `pyn update`, `push`
says there is nothing to push).

- On a server that offers [packed transfer](#packed-transfer) the commands below use the packed routes, and the JSON routes
  otherwise; what they store and print is the same. `pyn clone` with a local store then takes one packed fetch of every
  commit and tree with the blobs of the files at or under 1 MiB at the commit it checks out and the listing of its files,
  so it needs no `GET .../files` pages, writes those files from the store, and downloads the larger ones four at a time.
  `pyn pull` asks its packed fetch for the blobs and the listing of the upstream head (`refs/heads/<upstream>`) that the
  previous remote-tracking tip lacks, and writes the files it updates from the store, downloading only the larger ones; when
  the upstream branch is gone from the server it fetches without them.
- `pyn fetch` sends the remote-tracking tips as the haves and stores the commits and trees of each page, for every branch of the server. Every commit and
  tree body is hashed and must equal the id it came with, and a commit's tree and parents must already be stored: on any
  mismatch the whole answer is refused (`... does not match its content`) and the remote-tracking ref does not move. It then
  moves `refs/remotes/origin/<branch>` of each branch; the local branches and the files are left alone. Output is git's:
  `From <server>/<repo>` and `   <old>..<new>  main -> origin/main`, nothing when there is nothing new. Pointers are not kept
  yet. A blob the store lacks is read on demand by id (`GET .../objects/{id}`), checked against the id and stored.
- `pyn pull` is `fetch` and then: nothing when the local branch already holds the fetched tip (`Already up to date.`); a
  fast-forward when the fetched tip descends from the local one, followed by the usual `update` of the files; otherwise a
  **merge commit** with the local tip and the fetched tip as parents (`Merge branch 'main' of <server>/<repo>`, ` into <branch>`
  unless the branch is `main` or `master`; `Merge made by the 'ort' strategy.`), as git does. The merge base is the lowest common
  ancestor (several of them are refused), and each path is merged like the server merges: a side that alone changed it wins, a
  shared file both sides changed is merged line by line, and a file both sides changed that cannot be merged that way, a mode
  change on both sides, or a deletion against an edit is a conflict. An exclusive path both sides changed has no automatic pick:
  the pull stops unless the person holds its lock and made their version on the newest revision, in which case it is kept
  (`Kept your version of <path>`) and the server accepts it at push as the new revision. The lock alone does not make a
  version win that was made on an older one ([local commits](workspace.md#local-commits)). Any other conflict stops the pull **in progress**, as `pyn merge` does on a
  server ([conflicts in a pull](#conflicts-in-a-pull)). The files the merge changes are written, and `update` brings the rest.
  `pyn pull --rebase` replays the local commits one by one onto the fetched tip with the same per-file rules, stopping at
  the first commit that conflicts; a local merge commit cannot be replayed and is refused. A pull also refuses to
  run over uncommitted changes to a file the incoming commits change, over an untracked file where one of theirs goes, and with
  staged changes; it checks all files before it writes the first, and moves the branch after the last. `--rebase=false` and
  `--no-rebase` mean merge; `--abort`, `--continue` and `--skip` conclude a pull in progress; other options are usage errors.
- `pyn push` first uploads every blob the unpublished commits added or changed through the chunked object routes (not the ones
  a merge took from the fetched side), then sends the commits and the trees they need in one `POST .../push`, merge commits
  included. With packed transfer the blobs at or under 1 MiB, the trees and the commits go in one `POST .../push/packed`,
  streamed as it is built; a larger file's missing chunks are uploaded first, four at a time, and the pack carries its
  assembly, and small files beyond `upload_part_size` or 2,000 go first in `POST .../objects/packed` packs.
  The local history must contain the fetched tip, else `non-fast-forward`; a merge of commits the server lacks takes
  them along as [side commits](#side-commits). It is accepted or refused whole. A push of exactly a fast-forward `pyn merge` or `pyn rebase` made is
  sent as the server's own fast-forward instead
  ([merging](merging.md#merges-in-a-workspace-with-local-commits)). On success the
  remote-tracking ref moves to the new head, so the commits are no longer unpublished; the files take the revisions the server
  made, and exclusive files go read-only again (a deleted path leaves the workspace's state). A commit that deletes a path or
  changes `.pyn/pyn.toml` is sent like any other ([deletions and policy commits](#pushed-commits)); when the
  server adds conversion commits after a policy commit, the next `fetch` brings them in, and the stranded versions it reports
  are printed after the push as for a direct policy commit, followed by a line per lock the policy released (`released bob's lock on <path>`). Output: `To <server>/<repo>` and `   <old>..<new>  main -> main`, or
  `Everything up-to-date`.
- A refused push prints a git-style `! [rejected]` line, the server's message, a hint and exits `1`:
  `not_fast_forward` and `stale_base` (also detected locally when the local branch does not build on the fetched tip) tell the
  person to run `pyn pull` and push again; `lock_required` (including a lapsed lease) says to lock the path; `lock_held`
  names that someone else holds it (the client makes the same check before sending, [workspace](workspace.md#local-commits),
  and an exclusive path needs the pusher's lock even when nobody holds it and the push would fast-forward, decision #1062); `invalid_rules` (an invalid policy file, nothing pushed) and `forbidden` (also a policy
  change without the `edit_policy` permission) are named; so are `object_missing`, `push_invalid`, `push_unsupported`,
  `storage_limit_reached` and `merge_conflict` (a merge commit leaves a diverged exclusive path unresolved: lock it and
  push again). A lock the client finds missing before it sends anything exits `128` instead.

### Conflicts in a pull

The server is not involved: the client makes the merge, so a conflicted pull is recorded in the workspace, in the same
`.pyn/local_only/state/merge.toml` as a `pyn merge` ([the workspace](workspace.md#merging)), with the commits it joins and the
tree the clean paths gave. Only unpublished local commits are ever replayed; published history is never rewritten.

- **Merge.** A shared file both sides changed with overlapping lines gets diff3 markers (`<<<<<<< HEAD`, `||||||| base`,
  `=======`, `>>>>>>> origin/<branch>`). A binary file or one whose mode both sides changed keeps the local version, and a path
  removed on one side and changed on the other keeps the side that exists. An exclusive path both sides changed keeps the local
  version. Every clean change is in the working tree and the branch has not moved. `pyn status` says `You have unmerged paths`
  and `unmerged (...)` in its `STATE` column (`UU`, or `AA` for both added, in `--short`).
- **Resolving.** Edit the file, or take a side with `pyn checkout --ours|--theirs -- <path>`, then `pyn add <path>`; a file
  deleted in the working tree and staged with `pyn add` resolves a path by removing it. `pyn commit` (or `pyn pull --continue`)
  makes the merge commit, with the local tip and the fetched tip as parents, once every conflicted path is staged; a path that is
  not part of the merge cannot be staged meanwhile. A resolved exclusive path needs the person's live lock to be concluded
  (`pyn lock <path>`; the message names it); nothing is committed without it, except for taking the file as the server's tip has
  it when a local commit changed it, which needs none to conclude. The push of that local commit does, or can leave the
  change out (see [push](workspace.md#local-commits)). A file the server shares has no lock and
  [needs none](merging.md#merges-in-a-workspace-with-local-commits). `pyn fetch`, `pull`, `push`, `reset`, `switch` and
  `update` are refused while it is in progress.
- **Rebase.** The same record holds the replay: the commits done, the one being applied and those still to come. A conflict
  stops it at that commit, with its clean changes and the markers in the working tree, `--ours` being the fetched side and
  `--theirs` the commit being applied. `pyn commit` or `pyn pull --continue` records the resolved commit (with its author and
  message, unless `-m` is given) and replays the next ones, stopping again at the next conflict; a commit that becomes empty is
  dropped, and one that was made empty is kept. `pyn pull --skip` drops the commit being applied. The local branch moves only when the whole replay is done.
- **Abort.** `pyn pull --abort` (or `pyn merge --abort`) puts the files the pull touched back to the local tip, forgets the
  record and leaves the branch, the local commits and the store as they were; a change in the working tree to any other file is
  never touched. A file that was [newer than the branch](workspace.md#working-in-a-workspace) goes back to that revision, and
  one that `pyn lock` brought in since then stays. A new file at a path the stopped operation removed makes `--abort` refuse and change nothing.
  An edit made after the merge to a file it brought in cleanly or added, staged or not, also makes `--abort` of a merge refuse,
  name the files and change nothing (git refuses an unstaged edit and drops a staged one; PYN refuses both, as nothing is
  recoverable afterwards). A file that holds what the merge wrote, or what it had before, is no edit, staged or not. Conclude the
  merge with `pyn commit`, which leaves an unstaged edit in the working tree as git does, or put the files back, and abort
  again; a conflicted file is reset as in git.

### Cherry-pick

`pyn cherry-pick <commit>...` applies the change each named commit made as a new local commit on the workspace's branch, with
the commit's author and message and the person as committer. A commit is a hash or abbreviation, `HEAD~N`, or a branch name of
the local store, and `<a>..<b>` and `<a>...<b>` name ranges, applied oldest first; the commits may be on another branch or
already published. Nothing is sent: the result is an unpublished commit like any other, concluded by `pyn push`.

- **The merge.** Each path is decided like a rebase step ([conflicts in a pull](#conflicts-in-a-pull)) with the commit's
  parent as the base, the branch as `HEAD` and the picked commit as the other side: a side that alone changed a path
  wins, a shared file both changed is merged line by line, and a binary file, a mode change on both sides or a deletion
  against an edit is a conflict. A file that the server's tip of the branch does not have takes the mode the server lists
  for it at the newest server commit of either side, by the later policy where the two differ. One that the tip lists as
  shared is exclusive if a later policy at either side made it so; one that the tip lists as exclusive stays so. Only a
  file in none of them takes its mode from a policy file, [as in a merge](merging.md#merges-in-a-workspace-with-local-commits); the
  policy file that decides is that of the branch with the commits applied so far. An exclusive path only the picked commit
  changed is taken (the server asks for the lock at push, as for any local commit). An exclusive path both sides changed
  is always a conflict, even when the person holds its lock: they choose a side with `pyn checkout --ours|--theirs`, stage
  it and conclude. Concluding needs the lock for the person's own version or new content, and none for the file as the
  server's tip has it; an earlier local commit that changed the file still needs it at push. A commit that changes nothing
  here is dropped and said so.
- **Stopping.** A conflict stops the run with the clean changes and the markers in the working tree, recorded in the same
  `.pyn/local_only/state/merge.toml` as a conflicted pull; the branch moves only when the whole run is done. `pyn cherry-pick
  --continue` (or `pyn commit`) records the resolved commit and goes on, `--skip` drops it and goes on, and `--abort` (or
  `pyn merge --abort`) puts the files back and leaves the branch as it was. `pyn status` says `You are cherry-picking`, and
  `pull`, `reset`, `switch`, `update` and a second `cherry-pick` are refused while it is in progress.
- **-x.** Adds the line `(cherry picked from commit <id>)` to each message, as git does.
- **Refused.** `-n`, `-s`, `-m` and `--quit` need a git repository (`--abort` is the way out); a merge commit cannot be picked,
  only the commits it merged; staged changes, uncommitted edits to a file the commits change, and a workspace without a
  fetched branch stop the command before anything changes.

### Tags

`pyn tag` in a workspace with the local store creates, lists and deletes lightweight and annotated tags as refs in the store, the
forms and output being those of a [git home](git/tags-and-signing.md#tags). `pyn push` publishes them and `pyn fetch` brings the server's down
([tags](branches.md#tags)). `pyn show <tag>` prints an annotated tag's message before the commit, and `pyn diff`
takes a tag wherever it takes a commit. `pyn log` takes tags as revisions and in ranges (`v1..v2`, `v1..`, `^v1 HEAD`, with `~N`/`^`); a tag of an unpublished local commit stops with a message to push first, as the listing is the server's history, and a path named like a tag is a path unless `--` follows the revisions.

### Revert

`pyn revert <commit>...` undoes the change each named commit made with a new local commit on the workspace's branch. The
message is `Revert "<subject>"` (`Reapply "<inner>"` when the subject is itself a revert) with `This reverts commit <id>.`, the
person is author and committer, and nothing is sent: the result is an unpublished commit, concluded by `pyn push`. Commits and
ranges are named as for [cherry-pick](#cherry-pick); a range is reverted newest first.

- **The merge.** The same rules as cherry-pick with the roles turned round: the commit is the base, the branch is `HEAD`, and
  the commit's parent is the other side. A shared file the branch changed since is merged line by line, a binary file, a mode
  change on both sides or a deletion against an edit is a conflict. An exclusive path only the reverted commit changed goes
  back to its earlier revision; one both the commit and the branch changed is always a conflict, even when the person holds its
  lock, resolved with `pyn checkout --ours|--theirs`, `pyn add` and `pyn revert --continue`, and `pyn lock <path>` unless the
  side taken is the file as the server's tip has it. A commit
  already undone is dropped and said so.
- **Stopping.** As cherry-pick: `pyn revert --continue` (or `pyn commit`), `--skip` and `--abort` (or `pyn merge --abort`),
  `pyn status` says `You are reverting`, and `pull`, `reset`, `switch`, `update`, `cherry-pick` and a second `revert` are refused
  while it is in progress.
- **Refused.** `-n`, `-s`, `-m` and `--quit` need a git repository; a merge commit cannot be reverted, only the commits it
  merged; staged changes, uncommitted edits to a file the commits change, and a workspace without a fetched branch stop the
  command before anything changes.

### Rebase

`pyn rebase [-i] [--autosquash] [-x <cmd>] [--no-ff] [--autostash] [--onto <newbase>] [<upstream> [<branch>]]` rewrites the
**unpublished** local commits of the workspace's branch: with `-i` they are reordered, reworded, edited, squashed, fixed up or
dropped before `pyn push`. `<upstream>` defaults to the
fetched tip, so the commits replayed are exactly the unpublished ones; a hash, `HEAD~N` or a branch name of the local store may
name a later commit to rewrite only the newest ones. Published history is never rewritten.

- **The sheet.** `-i` opens the editor (`GIT_SEQUENCE_EDITOR`, then [the usual editor lookup](workspace.md#the-editor)) on git's instruction
  sheet and reads `pick`, `reword`, `edit`, `squash`, `fixup`, `drop`, `exec`, `break` (and `noop`) lines, in any order; a line left out loses that
  commit. `reword` and the end of a `squash` chain open the editor on the message (`GIT_EDITOR`); a chain of only `fixup` keeps
  the first message. `--autosquash` moves `fixup!` and `squash!` commits under the commit they name, with or without `-i` (`amend!`
  commits stay where they are, and `fixup -C` and `-c` are refused). A
  commit that is not changed and still follows the same parent is reused as it is. Without `-i` and `--autosquash` the command
  says `Current branch <b> is up to date.`, since the replay would change nothing.
- **Nothing to replay.** When the new base is ahead of the branch and there is no commit to replay (`pyn rebase origin/<other>`
  on a branch the other one already contains), the branch moves there, as git's does, and `pyn push` publishes it like
  [a `pyn merge` fast-forward](merging.md#merges-in-a-workspace-with-local-commits).
- **Another branch.** With `<branch>` the workspace switches to it, once nothing is left that could refuse the rebase: a refused
  one stays where it was, as in git. A branch that only the server has gets a local one that follows it, which git does not do.
- **Published commits.** A range that includes a published commit (an `<upstream>` older than the fetched tip, or a sheet line
  naming one) is refused, naming the commit, before anything changes. So is a new base that does not contain the fetched tip,
  and a merge commit. `--rebase-merges`, `--root`, `--fork-point`, `--update-refs` and the sheet commands `label`, `reset`, `merge`
  and `update-ref` are refused as `not available in a workspace`.
- **Stopping on purpose.** `edit` replays the commit and stops with it made; `break` stops where it stands; `exec <cmd>` (and
  `-x`/`--exec`, which adds the line after every commit) runs `<cmd>` with `sh -c` in the workspace root, and a command that fails,
  or leaves uncommitted changes, stops the rebase. At such a stop the working tree holds the files of the commit reached and the
  branch points at it, so `pyn status` says `You are rebasing (stopped at edit)`, and `pyn add` and `pyn commit` add commits to
  the branch as usual (`--amend` is refused until the rebase is concluded). `pyn rebase --continue` replays what is left after the commits made since; it
  refuses staged or uncommitted changes. `--skip` puts uncommitted changes back and goes on, `--abort` returns the branch and
  the files to where they were before the rebase, and `--quit` forgets the rebase and leaves the branch where the replay had
  got it. `--edit-todo` opens the editor on the commands still to do, at any stop, and applies the same checks as the first
  sheet. An `edit` whose commit conflicts stops for the conflict first, then again once it is resolved.
- **A clean start.** As in git, a rebase does not start over uncommitted changes of tracked files: unstaged edits, deletions
  or staged changes are refused with exit `1` before anything moves, also when the branch is already up to date. Untracked
  files do not matter, unless an incoming file would take their place. `pyn pull --rebase` follows the same rule before it
  fetches (exit `128`). Commit or [stash](stash.md) the changes, or pass `--autostash`.
- **Autostash.** `--autostash` (or `rebase.autoStash = true` in the git configuration; `--no-autostash` overrides it) puts
  those changes aside as a [stash](stash.md#autostash) and applies them over the result when the rebase ends or is aborted.
  Edits come back unstaged, as in git, and new files staged. Changes that do not apply stay on the list of stashes, and so do
  all of them after `--quit`.
- **Edits made while it is stopped.** `--continue` refuses while tracked files have edits that are not staged, and `--abort`
  discards them, as in git.
- **`--no-ff` and `<branch>`.** `--no-ff` replays commits even when they already follow their parent, which makes new commits
  with a new committer time. `<branch>` is `pyn switch <branch>` first, so it is refused while the current branch has unpublished
  commits.
- **The merge.** Each commit is applied like a [cherry-pick](#cherry-pick) over the commits made so far, with the same per-file
  rules: an exclusive path only the replayed commit changed is taken, and one both sides changed (the commit and the commits
  before it in the new order) is always a conflict, even when the person holds its lock; it is resolved with `pyn checkout
  --ours|--theirs`, `pyn add` and `pyn rebase --continue`, and `pyn lock <path>` unless the side taken is the file as
  the server's tip has it. A commit that becomes empty in the new order is
  dropped and said so; one that was made empty is kept.
- **Stopping.** A conflict stops the run in the same `.pyn/local_only/state/merge.toml` as a conflicted pull; the branch moves
  only when the whole run is done. `pyn rebase --continue` (or `pyn commit`) records the resolved commit (a squashed one with
  the combined message) and goes on, `--skip` drops it, and `--abort` (or `pyn merge --abort`) puts the files back and leaves the
  branch as it was. `pyn status` says `You are rebasing`, and `pull`, `reset`, `switch`, `update`, `cherry-pick`, `revert` and a
  second `rebase` are refused while it is in progress.
- **Not built.** A workspace without a fetched branch stops the command before anything changes. `pyn pull --rebase` ([above](#fetch-pull-and-push-with-a-local-store)) is the replay onto newly fetched commits.

## Command line

The CLI follows git where it has an equivalent; the differences are listed below.

- `pyn log --commits [--limit n]` lists commits (`COMMIT`, `AUTHOR`, `WHEN`, `FILES`, `MESSAGE`); `COMMIT` is the abbreviated hash, followed by `(verified)` or `(unverified)` for a [signed commit](#signed-commits), and `MESSAGE` the subject. `pyn log` keeps listing revisions.
- A commit is written as its hash or an abbreviation of at least 4 hex digits (`pyn log --commits` shows 10), `HEAD` (the
  head of the workspace's [branch](branches.md)), or either followed by `~N` (N commits back along the first parent), `^` (the
  parent; `^^` is two back) or `^N` (the Nth parent of a merge; `^0` is the commit itself). `pyn show` on a merge prints the diff against each parent in turn, headed `diff against parent N`. An argument that is also the name of something in the current
  directory is read as a path by `pyn diff`.
- `pyn clone --revision <commit> <source> [dir]` creates a workspace with every file as of that commit.
- `pyn status --revision <commit>` compares the workspace with that commit instead of the newest: `behind (<commit> has rM)` for a
  file whose revision there is newer, `ahead (<commit> has rM)` or `ahead (not in <commit>)` for one that is newer than, or missing from, it.
  A shared file has no `rM`: it is `ahead (<commit>)` when the history of the file shows its copy was made on top of the
  commit's version, and `behind (<commit>)` otherwise.
- `pyn update --revision <commit>` brings the workspace to that commit, older or newer: files are fetched at the commit's
  revision and files it does not have are removed. Local changes are treated as by a plain `pyn update` ([workspace](workspace.md#working-in-a-workspace)).
- `pyn commit` takes `-m`, `-F`, `-a`, `-u` (stage untracked files too) and, so scripts written for `git commit` run unchanged, `-q`/`--quiet` (no summary; errors and
  warnings still print), `-n`/`--no-verify`, `--verify`, `-v`/`--verbose`, `--status`, `--no-status` and `--no-edit`, the last six
  accepted and ignored because pyn runs no hooks and shows no diff or status template. Without `-m` or `-F` it opens the editor ([workspace](workspace.md#staging)). `--author=<Name <email>>` and `--date=<date>` (git's formats) are
  taken on a local-store commit of staged changes: the client builds the commit, so they set the author and the author date,
  while the committer stays the signed-in account and the audit actor is the pusher. They survive `pyn push` and show in
  `pyn log --commits`, `log --format=%an` and `show`. A workspace without the local store, a path commit and a merge
  conclusion refuse them. `--amend` (with `-m`, `-F` or `--no-edit`) replaces an unpublished local tip ([local
  commits](workspace.md#local-commits)). `--allow-empty` records a commit that changes no file and needs the local store. The rest of git's flags (`-s`,
  `--allow-empty-message`, `--cleanup`, `--reset-author`, `--trailer`, `-C`, ...) are a usage error (`129`) naming the flag;
  [the full list](git/commits-and-branches.md#commit-flags-on-a-git-home) says which a git repository takes.
- `pyn show [<commit>]` prints `commit <full hash>`, `Author: <name> <<email>>`, `Date:` and the message, then what the commit changed against its parent (the newest if none is named).
  With `--show-signature` a signed commit gets a `Signature:` line after its first line: `verified, signed by <account> with key <fingerprint>`, or `unverified (<why>)` with the key when there is one ([signed commits](#signed-commits)).
- `pyn diff` prints a [unified diff](#diff-output).

### `pyn diff`

| Form | Compares |
| --- | --- |
| `pyn diff [-- <path>...]` | the workspace with the revisions it was last updated to (tracked files only) |
| `pyn diff <commit> [-- <path>...]` | the workspace with that commit |
| `pyn diff <commit> <commit>` or `<commit>..<commit>` | two commits; works outside a workspace |

Arguments before `--` that are commits (`HEAD`, `HEAD~N`, `HEAD^`, a hash) are taken as such, anything after is a path, relative to the
current directory inside a workspace. Options: `-U<n>` / `--unified=<n>` lines of context (default 3), `--stat`, `--name-only`,
`--name-status` (`A`, `M`, `D` and a tab), `--exit-code` (exit 1 when there are differences, 0 when none) and `--quiet` /
`-q` (no output, exit 1 when there are differences). Without `--exit-code` a diff exits 0, as in git.

#### Diff output

Output is the unified format git prints: `diff --git a/<path> b/<path>`, `new file mode <mode>`, `deleted file mode <mode>` or `old mode`/`new mode`, an `index
<old>..<new>` line with seven characters of each blob id, `--- a/<path>` and `+++ b/<path>` (`/dev/null` for a created or
deleted file), then `@@ -a,b +c,d @@` hunks (followed, as in git, by the nearest earlier line that starts with a letter, `_` or `$`), with `\ No newline at end of file` where it applies. A file with a NUL byte in its
first 8000 bytes is binary and prints `Binary files a/<path> and b/<path> differ` (`Bin <old> -> <new> bytes` in `--stat`); only that first block of it is fetched for a patch.
The diff is Myers' algorithm, built in with no dependency on git, computed in the CLI. For inputs with more than
2000 changed lines the changed region is shown as one replacement instead of a minimal diff, to bound memory.

#### Differences from git

- `pyn diff` compares the work tree with the staged content, as git does (the last update where nothing is staged), and `--cached` or
  `--staged` compares the staged content with the last update; see [staging](workspace.md#staging).
- File modes are tracked: created and deleted files print their git mode, and a changed mode prints `old mode` and `new mode`.
- `status --revision`, `update --revision` and `log --commits` have no git equivalent; they are pyn's way to reach a past commit of the
  workspace's branch. Another line of work is a [branch](branches.md): `pyn switch`.

