---
title: "Git LFS"
description: "Git LFS on a git home: pointers, the endpoint, locks and the pyn lfs commands."
audience: user
---

# Git LFS

Part of [Git compatibility](../git-compatibility.md). Git LFS on a git home: pointers, the endpoint, locks and the `pyn lfs` commands.

`filter=lfs` is pyn's own implementation: no `git-lfs` program and no LFS library is used, and
`filter.lfs.clean`, `smudge` and `process` are ignored whether or not they are configured (`filter.lfs.required` is honoured).
`clean` turns work tree content into a pointer file and stores the content in `.git/lfs/objects/<aa>/<bb>/<oid>` (the
common directory of a linked work tree; `<aa>` and `<bb>` are the first two pairs of the SHA-256 hex id), written through
`.git/lfs/tmp`:

```text
version https://git-lfs.github.com/spec/v1
oid sha256:<64 lowercase hex digits>
size <bytes>
```

Content that already is a pointer file (at most 1024 bytes, `version`, `oid sha256:` and `size` lines, optional
`ext-<n>-<name> sha256:<oid>` lines, a trailing newline) and empty content are passed through unchanged, so `status` sees
pointers as unmodified. A stored object with the wrong size or hash is an error. `GIT_LFS_SKIP_SMUDGE=1` (or `true`) leaves
pointers as they are.

**Download on smudge.** `smudge` turns a pointer file into the object. When the object is not in the store, pyn downloads it
first with the Batch API (`download` operation, `basic` transfer, `application/vnd.git-lfs+json`), a hundred objects to a
request, the objects of a request moving in parallel (see Settings). The download is written to `<storage>/tmp/<oid>.part`; an interrupted one continues with a `Range` request, and the
finished file must match the pointer's size and sha256 before it enters the store (a mismatch is discarded and retried once).
If the object cannot be had (no endpoint, no credentials, the server refuses, a transfer fails, the path is excluded by
`lfs.fetchinclude` or `lfs.fetchexclude`), the pointer file stays in the work tree and one warning goes to standard error per
invocation, naming the cause when there is one. `fetch` and `pull` also warn once when the `.gitattributes` in the tip of a ref
that moved applies `filter=lfs` to a path whose pointer names an object that is not stored (`clone` in the commit it checks out,
none for `--bare` or `-n`); only `.gitattributes` files in the tree are read for that check, and nothing is downloaded until a
file is written to the work tree. The warning wording is not part of the contract.

**Upload before push.** `push` (unless `--no-verify`, as for git's `pre-push` hook) looks at the files the commits being sent
change, finds the ones that are pointer files, and offers them to the server (`upload` operation) before the refs move. For
each object the server lacks it sends the stored file (in parallel, see Settings), in parts over `tus` when the server picks that
adapter and else in one `PUT` with its `Content-Length`, then calls the `verify` action when
the server names one. Objects the server already has are not sent. A repository with no local LFS store skips this step. A
failed upload fails the push before any ref is updated; an object that the server wants but the local store lacks is an error
that names it. A `413` to a request that carries the file's bytes names the file, its size and whether the server or a proxy in
front of it refused the request.

**The endpoint.** For a download, the remote is `origin`, else the only remote; for a push, the remote being pushed to. The URL is
the first of these that is set:

1. for a push, `remote.<name>.lfspushurl`, then `lfs.pushurl`;
2. `remote.<name>.lfsurl`;
3. `lfs.url`;
4. the remote's URL (after `url.<base>.insteadOf`): an `http` or `https` remote is made an LFS URL as git-lfs does, `.git`
   appended when missing, then `/info/lfs`; an `ssh` remote (`ssh://` or scp-like `user@host:path`) is asked, see below. Any other
   remote needs one of the settings above.

An ssh remote with none of the settings above runs `git-lfs-authenticate '<path>' download` (`upload` for a push, and for taking
or releasing a lock) over the same ssh client as the git transport (`GIT_SSH_COMMAND`, `core.sshCommand`, `GIT_SSH`, `ssh`), the
path without its leading slash. The JSON answer gives the endpoint (`href`, http or https) and the `header` map sent with every Batch and
Locks request to that endpoint, not to object-storage action URLs on another host; `expires_in` (seconds) or `expires_at`
(RFC 3339) makes pyn ask again shortly before the headers lapse. When the command fails or its answer is unusable, pyn falls
back to `https://<host>/<path>.git/info/lfs`, as git-lfs does (the port and user of the ssh URL are dropped). The server side
of the command is the remote's business: pyn's own server does not serve ssh.

A pyn server accepts `https://pyn.example/v1/repos/acme/game` as a remote and serves the derived
`.../acme/game.git/info/lfs` (see [Git LFS](../lfs.md)). Settings are read from `.git/config`, then the user's global
configuration, then the `.lfsconfig` file at the root of the work tree, lowest priority. `.lfsconfig` is committed content, so only its
`lfs.*` keys and `remote.<name>.lfsurl` and `lfspushurl` are honoured; anything else in it (a credential helper, for one) is ignored.
Only an `.lfsconfig` in the work tree is read; a bare repository has none.

**Credentials** go through git's own flow: credentials in the URL, then `credential.helper` (`get`, then `store` on success and
`erase` on a refusal), `credential.username`, `credential.useHttpPath`, askpass and the terminal, scoped by URL like every other
`credential.*` key. `http.proxy` (the `NO_PROXY` hosts excepted), `http.sslVerify`, `http.sslCAInfo` and `http.extraHeader` apply
too. Credentials go only to the endpoint's host; an action URL on another host (object storage) is called without them, unless the
server's response names an `Authorization` header for it. The `basic` HTTP scheme is the only one used, and an action URL that
downgrades `https` to `http` is refused.

**Settings.** `lfs.concurrenttransfers` is how many objects of a batch move at once (default 8, as in git-lfs); it must be a
positive integer, and 0, a negative number or text is an error that names the setting. Each batch request is made first, so
credentials are resolved once and shared by the transfers; objects are installed as they finish, and every
failed object is reported (the first in object order is named, with a count of the rest), so the outcome and the exit status do
not depend on the setting. There is no environment variable for it. The pyn setting `upload_part_size` (32 MiB by default, from the
repository's `.pyn`, then the user file: [settings](../workspace.md#settings)) is the most one `tus` request carries. `lfs.storage` moves the local store (the default is `lfs` in the common directory; a relative value is relative to
that directory). `lfs.fetchinclude` and `lfs.fetchexclude` take comma-separated path patterns that decide which paths a smudge
downloads for: a pattern without a slash matches at any depth, a leading slash anchors it at the root, a trailing slash matches
everything below the folder, and `*`, `?` and `**` work as in `.gitignore`. A pointer whose path is not allowed stays a pointer.
`ext-*` lines are kept byte for byte when a pointer is read and written; pyn does not run `lfs.extension.<name>.*` programs, so a
pointer that has any is never smudged (it stays as it is, with a warning) and its object is not downloaded.

## Git LFS commands

The `git lfs` commands that manage objects are one group, `pyn lfs <subcommand>`, rather than top-level verbs: `pyn fetch`, `pull`,
`push` and `prune` already mean the git commands, so the group keeps the two apart and leaves room for the locking commands
without more top-level names. It runs on a git home only; elsewhere it says this is not a git repository.

Plain git behaviour already does the transfers a normal workflow needs, so these commands are for the cases it does not cover.
`clone`, `switch`, `checkout`, `restore` and `pull` download an object when they write a pointer's file (the smudge above), and
`push` uploads the objects of the commits it sends before the refs move. Use the commands to download without checking out, to
upload without a git push, to recover after `push --no-verify` or `GIT_LFS_SKIP_SMUDGE`, and to manage the store and
`.gitattributes`.

| Command | Does |
| --- | --- |
| `pyn lfs track [<pattern>...]` | Appends `<pattern> filter=lfs diff=lfs merge=lfs -text` to the `.gitattributes` at the root of the work tree (spaces in a pattern are written as `[[:space:]]`), printing `Tracking "<pattern>"`, or `"<pattern>" already supported`. Without a pattern it lists the root file's `filter=lfs` patterns. Files already in the index are not converted; `pyn add` them again. |
| `pyn lfs untrack <pattern>...` | Removes the `filter=lfs` lines for those patterns from the root `.gitattributes`, printing `Untracking "<pattern>"`. |
| `pyn lfs ls-files [-l] [-n]` | Lists the index entries that are pointer files as `<oid> <state> <path>`, state `*` when the local store has the object and `-` when it does not. `-l` shows the whole object id (10 characters otherwise); `-n` shows only paths. Only paths that `filter=lfs` applies to are read. |
| `pyn lfs status` | Prints `On branch <name>`, then `Objects to be committed:` (index entries that differ from `HEAD`) and `Objects not staged for commit:` (work tree files that differ from the index), each limited to paths `filter=lfs` applies to. An entry reads `<path> (LFS: <7-character oid>)`; a staged blob that is not a pointer reads `(Git: <7-character hash>)`. Deletions and renames are not listed. |
| `pyn lfs fetch [<remote> [<rev>...]]` | Downloads the objects the pointers in the trees of the revisions (default `HEAD`) name and the store lacks, through the Batch client. `lfs.fetchinclude` and `lfs.fetchexclude` apply. The remote is `origin`, else the only remote; it must be configured. |
| `pyn lfs pull [<remote>]` | `fetch` for `HEAD`, then replaces each indexed pointer file in the work tree that still holds exactly its pointer with the object. Modified and missing files are left alone. |
| `pyn lfs push [<remote> [<rev>...]]` | Offers every object the pointers in the commits reachable from the revisions (default `HEAD`) name, and uploads the ones the server lacks. Unlike the upload in `push`, it does not skip what the remote-tracking refs already have, so it also repairs a push made with `--no-verify`. |
| `pyn lfs prune [-n] [-v] [--days <n>]` | Deletes stored objects that nothing needs: kept are the pointers in the index, in the tree of `HEAD`, in commits from the last `--days` days (default 7), and in commits no remote-tracking ref reaches. With no remote-tracking refs every commit counts as unpushed, so nothing is deleted. `-n` lists what would go and deletes nothing; `-v` lists each object and its size. |

Not built: `migrate`, `env`, `install` (there are no hooks or filters to install), `fsck`, `--all` and `--recent`
on `fetch` and `push`, and per-path arguments on `ls-files`.

**Locking.** `lock`, `unlock` and `locks` call the endpoint's Locks API (`POST /locks`, `GET /locks`, `POST /locks/verify`,
`POST /locks/{id}/unlock`) with the same endpoint and credentials as the Batch client, sending the current branch as `ref`. Paths
are repository-root relative whatever the working directory.

**A pyn repository named for the run.** With `--repo` or `PYN_REPO`, `lock`, `unlock` and `locks` act on that repository
on a pyn server (`--server`, `PYN_SERVER` or the user config) and never on the remote's LFS locks. Paths are then
repository paths as written, as outside a workspace, and the work tree is left as it is. A server named with `--server` or
`PYN_SERVER` without a repository fails (`128`) and takes no lock; `locks --mine`, `locks --all` and `unlock --all` need
only the server. An empty variable names nothing.

| Command | On a git home |
| --- | --- |
| `pyn lock <path>` | Creates the lock and prints `locked <path>`. A path already locked fails and names the holder. A path with `*`, `?` or `[` that is no file's name is refused, and a path that is neither tracked nor in the work tree is locked with a warning that names a file differing only in case. `--base` is refused: a git repository has no revisions. |
| `pyn unlock <path> [--force]` | Looks the lock up by path and removes it (`unlocked <path>`). `--force` removes another user's lock and prints `removed <owner>'s lock on <path>`; the server needs `force_unlock` for it. `--reason` is a pyn server option and is refused (`129`): LFS has no reason field. |
| `pyn locks [--mine]` | `--watch` is refused (it needs a pyn server). A table of `OWNER`, `LOCKED` and `PATH` for every lock; `--mine` lists the caller's own through `verify` (`LOCKED`, `PATH`) in this repository. |
| `pyn edit <path>...` | Makes `lockable` files writable with no server and no lock, and says the lock is needed to publish; any other path is already writable. `add` and `commit` never checked locks on a git home, and the push check stays the LFS one: it refuses only files someone else holds (`lfs.locksverify`), it does not require your own lock. |

A path with the `lockable` attribute (`*.psd lockable` in `.gitattributes`) is read-only in the work tree until its lock is taken.
After `clone`, `switch`, `checkout` and `merge` (where git runs `post-checkout` and `post-merge`) pyn clears the write bits of every
tracked `lockable` file, then restores the owner write bit on those the caller holds a lock for, asked of `verify` without prompting
(stored credentials only). A server that cannot be reached leaves them read-only. `lock` makes the file writable and `unlock`
makes it read-only again. Only the owner write bit is set back; the exec bit is untouched.

**Lint.** `pyn policy lint [--policy <file>]` lists the tracked paths where `lockable` and the policy disagree, as a table of
`MISMATCH` (`lockable, shared` or `exclusive, not lockable`) and `PATH`, or `lockable and exclusive agree`. The policy is the work
tree's `.pyn/pyn.toml` unless `--policy` names another file; `.pyn/pyn.toml` itself is never listed. It reads only local files, changes
nothing and exits 0 whatever it finds. `pyn.toml` stays the authority: see [locks and mapping](../lfs.md#locks-mapping-to-pyn-locks).

**Pre-push check.** In a repository that has `lockable` files, `push` (unless `--no-verify`) asks `verify` for each ref and refuses the
whole push, before any LFS object is uploaded, when a commit it sends changes (or deletes) a path another user has locked:

```text
error: Unable to push locked files:
error: * art/hero.psd - bob
error: Cannot update locked files.
```

A server that answers `verify` with `404` or `501` is not checked; `lfs.locksverify=false` turns the check off. A repository without
`lockable` files, or whose remote has no derivable LFS endpoint, makes no request.

Covered by `crates/pyn-gittransport/tests/lfs.rs` (the client against a local Batch server: endpoints, verified and resumed
downloads, uploads, tus uploads and their resume, credentials, and `git-lfs-authenticate` through a stand-in ssh client), `crates/pyn-cli/tests/git_lfs_tus.rs` (the client's tus upload against a pyn server, including one cut off midway, and a push in parts through a front with a body limit), `crates/pyn-cli/tests/git_lfs_remote.rs` (smudge, push, settings, `.lfsconfig`), `crates/pyn-cli/tests/git_lfs_commands.rs` (the `pyn lfs` commands),
`crates/pyn-cli/tests/git_lfs_client.rs` (the pointer bytes are also compared with `git lfs pointer` when `git-lfs` is installed
and skipped otherwise) `crates/pyn-gittransport/tests/lfs_locks.rs` (the Locks client against a local Locks server), `crates/pyn-cli/tests/git_lfs_locks.rs`
(`lockable`, `lock`, `unlock`, `locks`, the pre-push check; #786) and `crates/pyn-cli/tests/git_lfs.rs`.

Uploads use the `tus` transfer adapter when the server picks it from `transfers: ["tus", "basic"]`, send each object in parts of
at most `upload_part_size`, and continue from the server's offset
after an interruption; `lfs.tustransfers = false` offers `basic` only. A pyn server serves it (see [Git LFS API](../lfs.md#the-tus-transfer-adapter)).
Downloads always use `basic`.

Not built on the git home: custom transfer adapters,
`lfs.transfer.*` tuning, `lfs.extension.*` programs, and the `git lfs` commands not listed under
[Git LFS commands](#git-lfs-commands) or the locking commands above (`migrate`, `env`, `install`, `fsck`).
