---
title: "Browsing a repository"
description: "The folder listing and repository summary behind a repository's landing page."
audience: user
---

# Browsing a repository

Two read-only routes feed a repository landing page: a folder listing and a summary. Both need `read`. Like the file list,
file content and history, both read at the default branch unless the request names a branch, a tag or a commit (see
[Reading at a branch, tag or commit](#reading-at-a-branch-tag-or-commit)).

## Reading at a branch, tag or commit

`tree`, `files`, `collisions`, `content`, `archive`, `summary`, `history` and `history/authors` take either of two query parameters:

- `branch=<name>`: a branch only; `404 branch_not_found` for anything else, the tag of the same name included.
- `ref=<name>`: a branch, a tag or a commit, tried in that order: a branch of that name, else a tag of that name, else a full
  commit id or an abbreviation of at least 4 hex digits. So a branch hides a tag of the same name, and a tag hides a commit
  abbreviation it spells. `404 ref_not_found` when nothing matches, `400 ambiguous_commit` for an abbreviation of several commits.

Giving both is `400 invalid_request`; giving neither reads the default branch. Every JSON response says what was read in `ref`:
`kind` (`branch`, `tag` or `commit`), `name` (the branch or tag name, or the full commit id) and `commit` (the full id of the commit
read, null only for a default branch with no commits), so a client can show "viewing tag v1.0" and build a link that stays put
by passing `commit` back as `ref`. `content` and `archive` return bytes, so they report the same in the `X-Pyn-Ref-Kind` and
`X-Pyn-Ref-Commit` headers.

A tag or a commit is read-only: the listings show no locks there (a lock belongs to a path on the branches, not to a past commit),
and locking, checking in and restoring stay branch-only. The [summary](#summary)'s `locks` and `activity` are repository-wide at
any `ref`. A read at a tag or commit applies the policy (`.pyn/pyn.toml`) of that commit, as a branch other than the default
does.

## Folder listing

`GET /v1/repos/{owner}/{name}/tree?path=<folder>` lists the children of one folder; the root when `path` is omitted or
empty (a trailing `/` is accepted). Folders come first, then files, each ordered by name. An unknown folder is
`404 path_not_found`; a file path is `400 invalid_request`.

Folders are derived: pyn stores files, so a folder exists while some path under it has a revision or a live lock. The
listing is not paginated. The server reads the files under the folder a page at a time and folds them into the children, so its
memory follows the number of children rather than of files; one listing reads at most 1,000,000 files, and a folder with more
is `400 invalid_request` (list a folder below it, or page through the file list or the snapshot).

| Field | Meaning |
| --- | --- |
| `name`, `path` | the last segment, and the repo-relative path to pass back as `path` for a folder |
| `kind` | `file` or `folder` |
| `mode` | `shared` or `exclusive` from the [rules](pyn-toml.md); a folder is `mixed` unless every file under it has the same mode |
| `file_mode` | on files only: git's mode in the commit read, `100644`, `100755` (executable) or `120000` (symbolic link). Null on folders and for a locked file the commit does not hold |
| `last_change` | the newest revision at or under the entry (its `path` names the file); absent for a file with no revision, and for a folder holding none |
| `last_commit` | the id of the commit that last changed the entry, as `git log -1 -- <path>` names it (a folder's is the last one that changed anything under it, a removal included); its subject, author and time are in `commits`. Null for a locked file the commit does not hold, and on an upgraded server until the commit is indexed |
| `lock` | the live lock and its holder, on files only |
| `locked_count` | on folders only: how many live locks are held at any depth under the folder, so a client can badge it without reading the lock list; `0` when read at a tag or commit, where no locks are shown. Absent (null) on files, which carry `lock` |

The folder's [submodules](commits.md#submodule-entries) are in `submodules`, not in `entries`, each with `name`, `path`,
`commit` (the id it links to) and `last_commit`. A folder holding only submodules is listed like any other.

`last_commit` answers for every file, shared ones included, and is what a client shows as an entry's last change. It is read
from the commit index, so a listing costs the same however long the history is.

"Last change" is a revision: numbered per path, with the account that wrote it and the id of its [commit](commits.md),
whose subject, author and time the listing's `commits` gives once per commit ([commits](commits.md#commit-messages)). A folder's mode is computed from the files that exist, not from the rules alone, so an exclusive glob that matches
nothing yet does not make a folder `mixed`.

## Summary

`GET /v1/repos/{owner}/{name}/summary?activity=<n>&branch=<name>` returns what a landing page's side panel needs. `branch` (the default
branch when omitted; `404 branch_not_found` for an unknown one), or `ref` for a branch, tag or commit, picks what `files`,
`exclusive_files`, `shared_files` and `updated_at` describe; `default_branch`, `branch_count`, `locks` and `activity` are repository-wide:

- `default_branch` and `branch_count`: the [default branch](branches.md#branches-and-the-default-branch)'s name and how many [branches](branches.md) the repository has.
  Tags are not counted.
- `files`, `exclusive_files`, `shared_files`: paths that exist in the commit read (the default branch's head unless `branch`
  or `ref` names another), split by the policy in force now. The
  store keeps a count with each commit, taken from the mode each revision was recorded under, so the summary is a read of
  one row however large the repository is. A policy change from exclusive to shared writes no revision, so a recorded
  count can be higher than the policy's answer. When the recorded exclusive count is not zero, the summary therefore
  counts that commit's paths against the current rules (a paged read of its snapshot, kept per commit until the policy
  changes).
  A repository with more than 100,000 files reports the recorded count instead, which is stale only for paths whose
  policy went from exclusive to shared and that have not been changed since.
- `updated_at`: the time of the newest revision made on the default branch's line, a deletion included.
- `locks`: every live lock with its holder, ordered by path.
- `activity`: the newest `n` (default 10, at most 100) file and lock events from the [audit log](access.md): `checkout`,
  `release`, `checkin`, `delete`, `restore`, `force_unlock`. Administrative events (members, roles, tokens, repository changes) and
  the free-text detail stay behind `view_audit`.
  A push that only adds commits which change no file is one `checkin` entry with no `path`.
- For someone with no role in a public repository, each lock is only its `path` and each activity entry has no actor
  ([visibility](repositories.md#visibility)); the counts and entries are the same.

The summary does not report watchers, forks or tags; see [watching](repositories.md#watching), [forks](repositories.md#forks)
and [tags](branches.md#tags).

## History

`GET /v1/repos/{owner}/{name}/history` needs `read` and always answers `{ revisions, next_cursor }`. It has two modes.

- **One path** (`path=<file>`): that path's versions, **newest first**, paged like the other mode with `limit` and `before`.
  `order=newest` may be given and is the only order. Shared versions are those `git log -- <path>` would show: a change a
  merge dropped is left out. Numbered (exclusive) revisions the branch contains are all listed. Each numbered revision on a
  page is checked against its hash, the revision before it and its base, so a corrupt page is refused rather than served.
- **Repository-wide** (no `path`): the versions of every path, **newest first**, as the same `Revision` objects (`path`,
  `author`, `commit`, ...), paged. Both list the commits the page's revisions name once each in `commits`, with
  their subject, author and time.

The history is read from the commits. A version of a shared path has null `id`, `hash` and `hash_version`: `commit` and
`path` name it, and `author` is who pushed the commit. A commit's `revisions` (here and in `GET /commits`) are the files it
changed against its first parent, so a merge lists what it brought in, as on GitHub; an exclusive file a merge took at the
other side's revision stays listed under the commit that made that revision. A page is cut when it has examined a few
thousand commits, so it may be short, or empty, with a `next_cursor`: follow it until it is absent.

| Parameter | Meaning |
| --- | --- |
| `filter` | a glob over paths; only matching revisions are returned. A bad pattern is `400 invalid_request` |
| `author` | an account name as written in the revision's `author`; repeatable, a revision by any of the given names matches. A renamed account's older revisions keep the name they were written under |
| `since`, `until` | RFC 3339 instants; keep revisions made at or after `since` and at or before `until`. A bad value is `400 invalid_request` |
| `limit` | page size, default 50, at most 200 (a larger value is capped, 0 is 1) |
| `before` | the previous page's `next_cursor`; omit for the first page. It is opaque. One that does not parse or names no commit is `400 invalid_request` |

`author`, `since` and `until` apply to the repository-wide mode and combine with `filter` (all must hold); with `path` they are
`400 invalid_request`. `GET /v1/repos/{owner}/{name}/history/authors?branch=` (or `?ref=`) needs `read` and answers `{ authors, ref }`,
the sorted distinct users who pushed a commit the branch, tag or commit contains, history from before a branch forked included, for a filter control to offer. On a pyn server, `pyn log --author`,
`--since` and `--until` select commits instead (see [commits](commits.md#filtering-commits)); the revision filters are an API
feature for clients that list revisions.

A request examines a bounded number of commits. When a selective `filter` uses that up before the page is full, the response holds
what matched so far and a `next_cursor`: keep following it until `next_cursor` is absent.

**Filter matching** uses the `pyn.toml` [glob rules](pyn-toml.md#entries): `*` stays within one segment, `**` crosses
segments, `?` and `[abc]` work as there. A pattern **without a `/`** is matched against the path at any depth, as in
the [ignore file](workspace.md#the-ignore-file), so `*.ts` finds `a.ts` and `src/deep/a.ts`. A pattern **with a `/`** is
anchored at the repository root: `Content/*.uasset` matches only directly inside `Content/`, `Source/**` everything under
`Source/`. A trailing `/` (`Source/`) means everything under that folder. Matching is on the revision's path.

**Paging.** The order is newest commit first, in the order the server stored them, which is also the order of the commit
list; the files of one commit follow by path, bytewise descending. A commit's versions never come before those of a commit
built on it, even when their `created_at` times say otherwise (a pushed commit keeps the time it was made, in whole
seconds), so a client must not sort by `created_at`. `next_cursor` is opaque: it holds where the walk goes on, inside a
commit if need be, so a page boundary neither repeats nor skips a version. It is absent on the last page. Versions
committed after the first page are newer than the cursor and never shift later pages.

## File content

`GET /v1/repos/{owner}/{name}/content?path=<file>` returns a file's bytes at the branch head, or at one `revision` (`branch` or `ref` as
above; a single `Range: bytes=` header is honoured, see [storage](storage.md)). The `Content-Type` is guessed from the file
name against a fixed allowlist, never from the bytes:

| File | Type |
| --- | --- |
| text, source, configuration and markup by extension (`.md`, `.json`, `.rs`, `.cpp`, `.html`, `.svg`, `.xml`, ...), and common names without one (`README`, `LICENSE`, `Makefile`, `Dockerfile`, ...) | `text/plain; charset=utf-8` |
| `.png`, `.jpg`/`.jpeg`, `.gif`, `.webp`, `.avif`, `.bmp`, `.ico` | the image type |
| `.mp3`, `.wav`, `.ogg`/`.oga`, `.opus`, `.flac`, `.m4a` | the audio type |
| `.mp4`/`.m4v`, `.webm`, `.ogv`, `.mov` | the video type |
| `.pdf` | `application/pdf` |
| anything else | `application/octet-stream` |

Repository content is never served with an active type: HTML, SVG and XML are plain text, so a browser shows their source
and runs nothing from them. Every response also carries `X-Content-Type-Options: nosniff` and
`Content-Security-Policy: default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; sandbox`, so a
browser that opens the URL directly renders text, images, audio, video and PDF but never loads or runs anything else with them.
With `download` in the query (any value, `download=1` by convention) the response adds `Content-Disposition: attachment` with the
file's name, so a browser saves it instead of showing it. The blob routes (`GET .../objects/{id}` and the [LFS](lfs.md)
download) have no file name and stay `application/octet-stream`, with the same two headers.

## Downloading an archive

`GET /v1/repos/{owner}/{name}/archive` returns a ZIP of every file at the default branch, or at the `branch` or `ref` named as
[above](#reading-at-a-branch-tag-or-commit), with the same errors. It needs `read`, so a public repository's archive downloads
signed out wherever its content does, and a private one is `404` to anyone without a role. Only the files the ref holds are
included: a path deleted there is not, and locks play no part.

The response is `application/zip` with `Content-Disposition: attachment; filename="<owner>-<repo>-<ref>.zip"`, where `<ref>` is
the branch or tag name, or the full commit id for a commit (an abbreviation is expanded). Every character of the name other than
ASCII letters, digits, `.`, `_` and `-` becomes `-`, so `rel/1.0` gives `acme-game-rel-1.0.zip`. Inside, every file sits under one
folder named like the file without `.zip`, at its repository path; there are no folder entries.

- **Entries.** A repository path never has an empty, `.` or `..` segment, a leading `/` or a backslash, and the archive writer
  refuses one that would anyway, so no entry can be written outside the folder when it is extracted.
- **Modes.** An executable file keeps mode `755`; other files are `644`. A symbolic link is written as a plain file holding its
  target path, never as a link, so extracting an archive does not follow or create one. Each entry's time is its revision's.
- **Compression.** Text (what [file content](#file-content) serves as `text/plain`) is deflated; everything else is stored, since
  images, audio, video and most binary formats are compressed already. Entries from 2 GiB carry ZIP64 sizes, and an archive past
  4 GiB uses ZIP64 offsets.
- **Streaming.** The archive is written while it is sent: file content is read from the object store a chunk at a time and the
  server never holds a whole file or the whole archive. Its size is therefore not known in advance, so there is no
  `Content-Length` and no `Range` support. A failure after the first byte ends the response early, so a client sees a broken
  download rather than an archive missing files.

Two limits apply before the first byte is sent ([configuration](../configuration.md)):

- **Size.** The server counts the files at the ref and their content bytes first. More than `PYN_ARCHIVE_MAX_FILES` files
  (default 100,000) or `PYN_ARCHIVE_MAX_BYTES` bytes (default 2147483648, 2 GiB, before compression) is
  `413 archive_too_large`; clone the repository instead, or read files one at a time with `content`. The counting
  runs under the [request bounds](limits.md#per-request-bounds) of the other costly reads; the stream after it does not.
- **Rate.** Each account, or each client address when signed out, may start `PYN_RATE_ARCHIVE_CALLER` downloads a minute
  (default 10, `0` for no limit); past it the answer is `429 too_many_attempts` with `Retry-After`. A refused request counts too.

## Command line

`pyn log <path>` (alias `pyn history`) lists one path's revisions, newest first (`COMMIT`, `REV`, `AUTHOR`, `WHEN`, `MESSAGE`), following the cursor in pages of 200. `COMMIT` is the abbreviated hash of the commit that made the revision; `REV` is the revision number (`r3`) for a path whose newest revision is exclusive and `-` otherwise (see [commit hashes and revision numbers](commits.md#commit-hashes-and-revision-numbers)). `pyn log` without a
path lists the repository's, newest first, with a `PATH` column after `MESSAGE`; `--filter <glob>` narrows it and
`--limit <n>` (default 50) sets how many to show, following the cursor as needed. `pyn log --commits` lists [commits](commits.md) instead.
The `MESSAGE` column holds the message's subject (its first paragraph on one line); when a message has a body, the body follows its row, indented by four spaces, as the `commit` views of git do (see [commit messages](commits.md#commit-messages)). `pyn log --oneline` lists commits, one line each: the abbreviated hash and the subject. In a workspace with a [local store](workspace.md#the-local-store), `pyn log` lists the unpublished local commits first, with their abbreviated hash and `local` as the `REV`.

`pyn ls [path]` prints the listing and `pyn summary` the summary, as tables in the format described in [workspace](workspace.md#listing-output).

On a pyn server, `--ref <ref>` reads at a branch, tag or commit as the `ref` parameter does: `pyn ls [path] --ref v1.0` lists a
folder at a tag, and `pyn log [path] --ref v1.0` lists the revisions it contains (with `--commits` or a format, the commits it
contains; it does not combine with a revision range, and leaves out the unpublished local commits). With the local store,
`pyn log --ref` reads a name the server does not know as it does [when no server answers](workspace.md#local-commits): a branch
never pushed with its unpublished commits, a local tag, or a name with `~N` and `^` steps (`main~1` counts from the local `main`).
`pyn show <branch or tag>` shows the commit the name points at, and `pyn show <rev>:<path>` (or `pyn get <path> --commit <rev>`)
prints a file's bytes at a branch, tag or commit (`HEAD` is the workspace's branch, and `HEAD~N` and other commit forms resolve
first). With the local store, `HEAD` over unpublished commits and the hash of an unpublished commit are read from the store first
([local commits](workspace.md#local-commits)), and `origin/<branch>` is the server's branch as last fetched, also for `pyn log` and
`pyn diff`. A git home reads at a revision with git's own syntax, so `pyn log --ref` is refused there.
