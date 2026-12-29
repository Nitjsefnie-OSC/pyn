---
title: "CLI JSON output"
description: "The versioned JSON shapes `pyn --json` prints for editor and engine integrations."
audience: user
---

# CLI JSON output

`--json` turns the commands an editor or engine integration calls into one JSON document on standard output. It is a global
flag (`pyn locks --json`, `pyn --json locks`) and works against a pyn server; on a git repository it is refused. Sign-in,
server and repository selection are unchanged (`--server`, `--token`, `--repo`, `PYN_SERVER`, `PYN_TOKEN`, `PYN_REPO`, the
workspace and user config), so an integration inherits the user's sign-in.

Supported: `whoami`, `doctor` (on a git repository too), `version --check`, `status`, `branch` (the list form), `log`, `locks` (and `--mine`, `--all`, and `--watch`, which prints one document per line: see below), `lock` (and `--renew`), `unlock` (and `--force`, and `--force --all`), `files`, `ls`, `summary`, `activity`, `issue`, `label` and `milestone` (every subcommand), `audit --collisions` and `admin access-session end|list`. Any other
command with `--json` is a usage error (exit 129). `status --json` cannot be combined with `--short`, `--porcelain` or `-b`.

Every command's arguments and options are in the [CLI reference](cli/README.md).

## Versioning

Every document is one line holding an object with `"version": 1`. Within a version, fields are only ever added, so ignore
fields you do not know. A change that removes or renames a field, or changes its meaning, raises `version`. Timestamps are
RFC 3339 in UTC, and paths are repository-relative. The wire types come from the API (`docs/generated/openapi.json`), so a
field here means what it means there.

## Success

| Command | Document |
| --- | --- |
| `whoami` in a repository | `{"version", "user", "user_id", "repo", "permissions": [string], "agent": Agent or null}` |
| `whoami` elsewhere | `{"version", "user", "user_id", "display_name": string or null, "admin": bool, "agent": Agent or null}` |
| `doctor` | `{"version", "ok": bool, "pyn_version", "platform", "server": {url, source, version} or null, "account": {user, source, expires_at} or null, "repo": {name, source} or null, "checks": [{id, status, message, fix?}]}` (see [below](#doctor)) |
| `version --check` | `{"version", "update": UpdateStatus}` (see [below](#version---check)) |
| `locks` | `{"version", "locks": [Lock]}` |
| `locks --mine` | `{"version", "locks": [MyLock]}` |
| `locks --all` | `{"version", "locks": [OwnerLock]}` (every page) |
| `lock <path>` | `{"version", "lock": Lock}` (one path: `lock` and `unlock` with several paths refuse `--json` with exit 129), plus the fields of [a copy edited on an older revision](#lock-on-a-copy-edited-on-an-older-revision) |
| `lock --renew [<path>...]` | `{"version", "renewed": [Lock], "at_limit": [Lock]}` (`at_limit`: locks left as they were because they already end at the policy's [lease cap](concepts/pyn-toml.md#lease-cap); only when no path is named) |
| `unlock <path>` | `{"version", "unlocked": path}` |
| `unlock --force <path> --reason ...` | `{"version", "removed": Lock}` (the lock that was removed) |
| `unlock --force --all --reason ...` | `{"version", "result": {released: [OwnerLock], refused: [{owner, name, path, code, message}]}}` (exit 1 when any is refused) |
| `files` | `{"version", "files": [FileEntry]}` |
| `ls [path] [--ref <ref>]` | `{"version", "path", "entries": [TreeEntry], "ref": ReadRef}` |
| `summary` | `{"version", "summary": RepoSummary}` |
| `branch` | `{"version", "current": string or null, "branches": [{name, head, ahead?}]}` (see [below](#branch)) |
| `log [path]` | `{"version", "entries": [LogEntry]}` (see [below](#log)) |
| `admin access-session end <id>` | `{"version", "session": AccessSessionInfo}` |
| `admin access-session list` | `{"version", "sessions": [AccessSessionInfo]}` |
| `activity` | `{"version", "entries": [RecentActivity], "next_before": id or null}` |
| `issue list` | `{"version", "issues": [IssueSummary], "total": number}` (`total` counts every match, past `--limit` too) |
| `issue view <n>` | `{"version", "issue": Issue, "comments": [IssueComment], "events": [IssueEvent]}` |
| `issue create`, `edit`, `close`, `reopen` | `{"version", "issue": Issue}` |
| `issue comment <n>` | `{"version", "comment": IssueComment}` |
| `label list` | `{"version", "labels": [IssueLabel]}` |
| `label create`, `edit` | `{"version", "label": IssueLabel}` |
| `label delete <name> --yes` | `{"version", "deleted": name}` |
| `milestone list` | `{"version", "milestones": [Milestone], "total": number}` |
| `milestone view`, `create`, `edit`, `close`, `reopen` | `{"version", "milestone": Milestone}` |
| `milestone delete <milestone> --yes` | `{"version", "deleted": title}` |
| `audit --collisions` | `{"version", "collisions": [CollisionGroup]}`; `CollisionGroup` is `{key, names}`, each entry of `names` being one path with its spellings |

`Agent` is `{id, name, repository_access, permissions, full_access, expires_at, access}`, present when the credential is an
[agent token](concepts/access/tokens.md#agent-tokens); `access` is `read only`, `read and write`, `full access` or the grants.
`Lock` and `MyLock` carry `yours` (the caller's credential holds it: use it, not `owner`, which is the account for an agent's
lock too) and, to the account an agent belongs to, `agent: {id, name}`; both are left out by an older server. An agent token
that is read only gets the error code `agent_read_only` from `lock`, `unlock` and `push` before anything is sent, a
`--full-access` agent without a terminal and without `--yes` gets `confirmation_required`, and `agent_tokens_unsupported`
means the server cannot make agent tokens. The server's `agent_tokens_blocked` (the organization does not allow them) and
`agent_not_allowed` (the person has to do it) pass through. `Lock` is `{path, owner, acquired_at, expires_at}`, only `{path}` in a public repository where the caller has no role
(the server leaves the rest out; text output shows the holder as `someone`). Where the server lists locks (`locks`,
`files`, `ls`, `summary`, `OwnerLock` and a `lock_held` error) it also carries `identity`, the holder's public
`{user, display_name, avatar_url}`. `MyLock` adds `name` (the repository) next to `owner`. `OwnerLock` is `{owner, name, lock: Lock}`, `owner` and `name` naming the repository. `FileEntry` is
`{path, mode, revision, file_mode, lock}` with `mode` `shared` or `exclusive`, `revision` null when the path has none yet
and `lock` null when unlocked. With no server, `files` lists the last commit's files: `mode` comes from that commit's policy file, `lock` and `revision` are null. `TreeEntry` is `{name, path, kind, mode, file_mode, last_change, last_commit, lock, locked_count}` (`locked_count` on folders only). `AccessSessionInfo` is `{id, admin, user, reason, notes, started_at, expires_at, ended_at, state, reached: [{method, route, target, refused, count, first_at, last_at}]}`. `RepoSummary` is
`{default_branch, branch_count, files, exclusive_files, shared_files, updated_at, locks, activity, ref}`. `RecentActivity` is
`{id, at, owner, name, kind, action, actor?, actor_current?, actor_public?, acting_admin?, path, pull?, detail, times?}`, passed on as the server sent it (see
[Recent activity](concepts/repositories.md#recent-activity)).

### `status`

```json
{
  "version": 1,
  "branch": "main",
  "head": "3f9c...",
  "detached": false,
  "exclusive_read_only": true,
  "files": [
    {
      "path": "Content/m.umap",
      "mode": "exclusive",
      "revision": 3,
      "base_commit": "5c1a...",
      "staged": "-",
      "states": ["modified", "behind"],
      "lock": {"owner": "alice", "mine": true, "acquired_at": "...", "expires_at": "..."}
    }
  ],
  "counts": {"staged": 0, "modified": 1, "behind": 1, "ahead": 0, "unmerged": 0, "new": 0, "untracked": 0,
             "locked_by_you": 1, "locked_by_others": 0, "needs_lock": 0, "blocked_by_lock": 0, "needs_resolve": 0},
  "upstream_gone": false,
  "unpublished_commits": 0,
  "collisions": [{"key": "art/arena.png", "names": [["Art/Arena.png"], ["Art/arena.png"]]}]
}
```

`branch` is the workspace's current branch, null when its HEAD is detached. `head` is the full id of the commit HEAD is at (null
without a [local store](concepts/workspace.md#the-local-store) or before the first commit) and `detached` is true when HEAD is on a commit rather than a branch. `exclusive_read_only` says whether exclusive files are kept
read-only until locked ([read-only default](concepts/pyn-toml.md#read-only-default)). Like the table, `files` lists only paths that differ, are staged or are locked. `mode` is `-` for an untracked file, and `revision` is null for a shared file the server gives no number, and for a file the workspace has not synced.
`base_commit` is the full id of a commit holding the version the copy builds on, null when none is known.
A shared file is compared by content and file mode: other content or mode is `behind` (with `--revision`, `ahead` where both versions have numbers and the copy's is higher). `staged` is `-`, `added`, `modified` or `deleted`. `states` holds stable tokens: `modified`,
`behind`, `ahead`, `deleted_locally`, `untracked`, `new`, `locked_unpublished`, `local_commit`, `unmerged`, `merged`,
`needs_lock`, `blocked_by_lock` and `needs_resolve`. `needs_lock` and `blocked_by_lock` are for an exclusive file that is modified, deleted, staged or in a local
commit while the signed-in user holds no lock on it: `needs_lock` when nobody holds it, `blocked_by_lock` when someone else
does (`lock.owner` names them). `pyn push` refuses both; `counts.needs_lock` and `counts.blocked_by_lock` total them.
`needs_resolve` is for an exclusive file with changes on an older revision than the head its lock was taken at
([below](#lock-on-a-copy-edited-on-an-older-revision)); `counts.needs_resolve` totals them, and commit and push refuse them.
`upstream_gone` is true when the branch follows a server branch that no longer exists; the listing's modes and locks are
then those of the default branch.
`collisions` lists the [paths that name one file](concepts/pyn-toml.md#paths-that-name-one-file) among the files read, as
`CollisionGroup` (see `audit --collisions`), and is empty when there are none.
`lock.mine` is true when the signed-in user holds it. `pyn edit` has no `--json` document.
In a repository [with no server](concepts/workspace.md#working-with-no-server) `lock` is always null, `revision` null,
`exclusive_read_only` false and `unpublished_commits` 0, and `mode` is what `.pyn/pyn.toml` in the folder declares.

### `version --check`

```json
{"version": 1, "update": {"enabled": true, "current": "0.3.1", "latest": "0.4.0", "prerelease": false, "url": "...", "checked_at": "2030-01-01T12:00:00Z"}}
```

`UpdateStatus` is the server's answer to `GET /v1/admin/update`. `current` is the server's version and `enabled` whether
the server runs the update check (`PYN_UPDATE_CHECK`); with it off, every other field is absent. `latest` is the newest
release on the server's channel, absent when the server is up to date or has not learned it yet, with `prerelease` and
`url` (its release notes) beside it. `checked_at` is when the last lookup finished, absent while none has. Only server
administrators may ask: anyone else, or a server without the check, gets an [error document](#errors). `pyn version`
without `--check` has no `--json` document.

### `lock` on a copy edited on an older revision

When the workspace copy has changes and the server has a newer revision, or other content under the copy's own number
(a server restored from a backup gives numbers out again), `lock` takes the lock at the head and never asks with `--json`.
Without `--keep-mine` or `--take-theirs` it leaves the changes in place and adds `needs_resolve`, exit `0`:

```json
{"version": 1, "lock": {"path": "Content/m.umap", "owner": "alice", "acquired_at": "...", "expires_at": "..."}, "needs_resolve": {"base": 3, "head": 4}}
```

`base` is the revision the changes build on, `0` for none of the server's, and `head` the one the lock was taken at.
`lock --keep-mine <path>` adds `"kept": "mine"` (the copy is recorded at the head and stays modified);
`lock --take-theirs <path>` adds `"kept": "theirs"` and `"set_aside"`, the repository path the changes were moved to
(`<path>.mine`). An unchanged copy that is behind is brought up to date and gets none of these fields.

### `branch`

```json
{"version": 1, "current": "main", "head": "3f9c...", "detached": false, "branches": [{"name": "main", "head": "3f9c...", "ahead": 1}, {"name": "topic", "head": "3f9c..."}]}
```

`branches` lists the workspace's branches by name: the local store's branches in a workspace with a
[local store](concepts/workspace.md#the-local-store), else the server's. `head` is the full id of the commit the branch
points at (null for the default branch of a repository with no commits). `ahead` counts the local commits the server does
not have yet; it is there only for a local-store branch that follows a server branch, and absent otherwise. No `behind` is
given. `current` is the workspace's branch, null when its HEAD is detached or outside a workspace. `head` is the full id of the
commit HEAD is at (null without a local store, outside a workspace or before the first commit) and `detached` is true when HEAD is on a
commit rather than a branch; the detached HEAD is not listed in `branches`. Only the list form takes
`--json` (plain or `--list`); any other flag or a branch name with `--json` is a usage error (exit 129).

### `log`

`pyn log --json [<path>] [-n <n>] [--ref <ref>]`, newest first in both forms. `-n` (also `--max-count`, `--limit`)
defaults to 50 without a path and to all revisions with one. `--ref` reads the history a branch, tag or commit contains
and then lists no unpublished commits, unless only the local store knows the name (a branch never pushed). Any other
option with `--json` (`--filter`, formats, diff output, revisions, `--author` and the other commit filters) is a usage
error (exit 129). While HEAD is detached, the entries are the whole history reachable from the detached commit, with
`published` true for the commits the server has, and no server pages follow.

Without a path the entries are the branch's commits, not the per-path revisions of the table (like `log --commits`):

```json
{"version": 1, "entries": [{"commit": "9a1e...", "author": "alice", "at": "2030-01-01T12:00:00Z", "summary": "Fix the door", "body": "", "published": false, "in_head": true}]}
```

With a path they are its revisions, newest first like the table:

```json
{"version": 1, "entries": [{"revision": 2, "commit": "3f9c...", "author": "alice", "at": "2030-01-01T12:00:00Z",
 "summary": "Fix the door", "body": "", "published": true, "in_head": true, "deleted": false, "restored_from": null, "mode": "exclusive"}]}
```

`commit` is the full commit id. `published` is false for an unpublished local commit (a workspace with a local store),
listed where [git's order](concepts/workspace.md#local-commits) puts it; such a path entry has `revision` null, as its revision number is given on push,
as does a version of a shared path. `in_head` is false for a published commit the upstream has and HEAD lacks (so `published`
true and `in_head` false is a commit to pull); it is absent with `--ref` and without a local store. `author` is the
author's account name now (after a rename, not the name as written). `at` is the commit's time. `summary` is the
message's subject, its first paragraph on one line, and `body` the rest of the message in full (as git's `%b`, ending in a newline), paragraphs and line
breaks kept, an empty string when there is none. `deleted` marks a revision that removes the path, and
`restored_from` the revision a restore brought back, else null. `mode` is the path's mode (`shared` or `exclusive`)
when the revision was made, null for an unpublished commit, without the server, and for revisions that predate recording it; the table
shows `revision` only for a path whose newest revision is exclusive ([hashes and revision
numbers](concepts/commits.md#commit-hashes-and-revision-numbers)).

When the server cannot be reached, both forms list what the local store has, with a warning on standard error: `published`
is then as of the last fetch, `author` is the name as written, and `revision`, `restored_from` and `mode` are null.

Like `status --json`, they need a pyn repository, with or without a server: a git repository refuses them (exit 129). With
no server `log --json` lists the whole history and `published` is false throughout.

## `doctor`

`checks` always lists what was looked at, by `id`: `settings`, `workspace`, `approvals`, `server`, `version`, `sign_in`,
`repository`, `policy` and `locks`; an `id` can appear more than once, with one entry per finding. `status` is `ok`,
`warning`, `problem` or `skipped`, and `fix` is present where there is something to do. Scripts should read `id`, `status` and
`ok`; the messages are for people. A finding is not a failure of the command: the document above is printed, not the error
document, `ok` is false and the exit code is `1` when any check is a `problem`, else `0`. `account.expires_at` is null when
the sign-in does not expire or the server does not tell (a fine-grained token that is not an agent token).

## `locks --watch`

`pyn locks --watch` keeps running and follows the repository's lock changes live. Without `--json` it prints one line per
change (time, event, holder, detail, path last). With `--json` it prints one document per line, flushed as it happens, and
never an enclosing array:

```json
{"version": 1, "cursor": "812", "type": "lock.acquired", "at": "2030-01-01T12:00:00Z", "path": "Content/m.umap",
 "holder": "alice", "expires_at": "2030-01-01T20:00:00Z", "renewable_until": null, "actor": "alice", "reason": null}
```

`type` is `lock.acquired`, `lock.released`, `lock.expiring`, `lock.expired` or `lock.forced`, the event types of
[lock events](concepts/events/locks.md#lock-events); a type a later version adds is skipped by this version. `expires_at` is when
the lease ends (`lock.acquired`, and `lock.expiring`, the warning that it ends soon unless renewed) or ended (`lock.expired`),
and null otherwise. `renewable_until` is set only on `lock.expiring`: the latest a renewal can move the lease to under the
policy's [lease cap](concepts/pyn-toml.md#lease-cap), equal to `expires_at` when renewing can no longer help; it is null when
the policy sets no cap, and null on every other type. `actor` is who did it: the holder for `lock.acquired` and
`lock.released`, the one who removed it for `lock.forced`, null for `lock.expiring` and `lock.expired`. `holder` and `actor` are null in a public repository where the
caller has no role. `reason` is `checkin`
for a release by a check-in or push, the unlock reason for `lock.forced`, else null. Only changes after the watch started
are printed.

`cursor` identifies the change; `--after <cursor>` starts a new watch just after it, so an integration that restarts
resumes without a gap (changes older than the server keeps events, 30 days, are gone). The watch reconnects by itself,
resuming from the last cursor, when the connection drops or the server answers a 5xx, 408 or 429, waiting 1 second and then
longer up to 30 seconds, with a note on standard error. A refusal (no read access, no such repository, a bad token) ends it
with the error the other commands give, exit code included.

A server that has no change stream (an older one) is polled instead, every `--interval` seconds (default 2). Polling
compares successive lock lists, so its documents have `cursor` null and a `lock.released` cannot tell a release from a
check-in or a forced unlock (`actor` and `reason` are null); a lock that disappears after its expiry is `lock.expired`, and
there is no `lock.expiring`.
A lock taken and released between two polls is never seen.

The watch needs a pyn server (a git repository refuses it) and cannot combine with `--mine`. It ends when its output closes
or it is interrupted.

## Errors

A failure prints one document to standard output instead of text on standard error, and the exit code is the one the
command has without `--json`:

```json
{"version": 1, "error": {"code": "lock_held", "status": 409, "message": "...", "lock": {"path": "...", "owner": "bob", "acquired_at": "...", "expires_at": "..."}}}
```

`code` and `status` are the server's (`lock_held`, `forbidden`, `not_repo_member`, and the rest of the API's stable codes).
`request_id` is the server's id of the refused request, to find it in the [server's log](configuration.md#request-and-operation-ids);
it is absent for a failure that did not come from the server and against a server that sends none.
`operation_id` is the [operation id](configuration.md#request-and-operation-ids) the server logged the request under,
present on the same terms.
`lock` appears on a `lock_held` refusal from `lock` and names the holder and expiry. `issue` (an `Issue`, as it now is)
appears when `issue create`, `edit`, `close` or `reopen` failed after changing it: the issue was opened, edited, closed
or reopened and a label, assignee, milestone or comment was refused, so do not run the whole command again. Failures that did not come from the
server (no server reachable, no repository named) have `code` `error` and no `status`, except a command that needs a pyn
server run in a repository with no server or in a git repository (`whoami`, `lock`, `locks` and the rest), whose `code` is
`no_server`, and a refused
[plain `http://` server](configuration.md#plain-http-from-the-cli), whose `code` is `plaintext_refused`. `issue` and `label` against a server without issues have `code`
`issues_unsupported`; `milestone` and `--milestone` against a server without milestones have `milestones_unsupported`. Treat `message` as text for people.
