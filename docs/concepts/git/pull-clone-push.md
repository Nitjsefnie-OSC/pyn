---
title: "Pull, clone and push"
description: "Pull, clone from a git URL, bundles and push on a git home."
audience: user
---

# Pull, clone and push

Part of [Git compatibility](../git-compatibility.md). Pull, clone from a git URL, bundles and push on a git home.

## Pull on a git home

`pyn pull [<options>] [<repository> [<refspec>...]]` is `pyn fetch <repository> <refspec>...` (same remote choice, same output,
`FETCH_HEAD` written) followed by `pyn merge` of the fetched merge candidates into the current branch, as `git pull` with the
merge mode. Git's own prose is not copied everywhere: where a message names a command it names `pyn`.

1. `--rebase`, `-r`, `pull.rebase` or `branch.<name>.rebase` set to `true` rebases instead of merging, decided after the fetch.
   A dirty work tree or index is `error: cannot pull with rebase: You have unstaged changes.` (or `Your index contains
   uncommitted changes.`, `128`) before anything is fetched, unless `--autostash` or `rebase.autoStash` is set. A candidate the
   branch already contains prints `Current branch <b> is up to date.` and exits `0`; a branch that can fast-forward (or is
   unborn) fast-forwards exactly as without rebase; a branch with local commits the candidate lacks has them replayed onto the
   candidate as [`pyn rebase`](rebase.md#rebase) does, and a conflict or a stop is concluded with `pyn rebase --continue`, `--skip` or
   `--abort` (a git home has no `pull --continue`, as git has none). The value is `true` (also `yes`, `on`, `1`), `false` (also
   `no`, `off`, `0`, empty), `merges` or `m` (the replay recreates merge commits, as `pyn rebase --rebase-merges` does) or
   `interactive` or `i` (the editor opens on the instruction sheet, as `pyn rebase -i` does, whenever commits need replaying); the values are case sensitive, `-r<value>` is `--rebase=<value>`, and `preserve`
   or any other value is `error: invalid value for '--rebase': '<v>'` (`129`) or, from `pull.rebase` or `branch.<name>.rebase`,
   `fatal: invalid value for '<key>': '<v>'` (`128`, before the fetch). The reflog action is `pull` with the arguments as typed
   (`pull --rebase=merges (pick): ...`), and a fast-forward inside the replay is logged as `rebase: fast-forward`, as in git. The
   rebase reads `rebase.rebaseMerges`, `rebase.updateRefs`, `rebase.autoSquash` (with `interactive`) and `rebase.autoStash`
   as `pyn rebase` does. The commits to replay start at the fork point of the remote-tracking ref (as `merge-base --fork-point`
   finds it in the ref's reflog) when the pull names the branch's own remote and upstream, or the tracking ref of the first
   refspec argument; otherwise at the fetched tip. `--no-rebase`, `--rebase=false`, `pull.rebase=false` and
   `branch.<name>.rebase=false` merge. With unmerged index entries it is `fatal: Exiting because of an unresolved conflict.`
   and with `MERGE_HEAD` present `fatal: You have not concluded your merge (MERGE_HEAD exists).` (both `128`).
2. The fetch. A failed fetch exits `1` (git's `pull` does, not `fetch`'s `128`); `--dry-run` fetches only and ends there.
3. The merge candidates are the `FETCH_HEAD` lines that are not `not-for-merge`: the branch named by `branch.<name>.merge` when
   no refspec is given, else what the command line fetched. None: git's explanation and exit `1` (`There is no tracking
   information for the current branch.`, `You are not currently on a branch.`, `You asked to pull from the remote '<r>', but did
   not specify a branch...`, `Your configuration specifies to merge with the ref '<ref>' from the remote, but no such ref was
   fetched.`, or the wildcard note). More than one candidate (a pull of several refs) is an octopus merge, see
   [Octopus merges](merge.md#octopus-merges); with `--rebase` it is `fatal: Cannot rebase onto multiple branches.`, with `--ff-only`
   (or `pull.ff=only`) `fatal: Cannot fast-forward to multiple branches.` (both `128`, after the fetch), and without `--no-rebase`,
   `--ff`, `--no-ff` or `pull.ff` the divergent-branches refusal.
4. An unborn branch is pointed at the candidate and its tree is checked out, silently, as git does; several candidates are
   `fatal: Cannot merge multiple branches into empty head.`
5. Otherwise the candidate (peeled to a commit) is merged as in [Merging](merge.md#merging): `Already up to date.`, fast-forward
   (`Updating <old>..<new>`, `Fast-forward`), or a merge commit titled `Merge branch '<name>' of <url>` (`tag`, `remote-tracking
   branch` and `commit` for other refs, plain `Merge <url>` for a bare `HEAD`, and ` into <branch>` unless on `main` or
   `master`). A conflict leaves `MERGE_HEAD`, `MERGE_MSG` and unmerged index entries and exits `1`. Local changes the merge would
   overwrite stop it with `error: Your local changes to the following files would be overwritten by merge` (exit `1` for a
   fast-forward, `2` for a merge commit, as git).
6. Divergent branches (neither side contains the other) with no `--ff`, `--no-ff`, `--ff-only`, `--no-rebase`, `pull.ff` or
   `pull.rebase` to say how to reconcile them are `fatal: Need to specify how to reconcile divergent branches.` (`128`, after the
   fetch), with a hint.

Integration config: `--ff`/`--no-ff`/`--ff-only` beat `pull.ff` (`true`, `false`, `only`), which beats `merge.ff`; `--ff-only`
that cannot fast-forward is `fatal: Not possible to fast-forward, aborting.` (`128`).

| Flag | Meaning |
| --- | --- |
| `-q`, `-v`, `--progress`, `--no-progress` | Forwarded to the fetch; `-q` also silences the merge's `Updating`, `Fast-forward`, `Auto-merging` and summary lines. |
| `-p`, `--prune`, `--no-prune`, `-t`, `--tags`, `--no-tags`, `-f`, `--force`, `-a`, `--append`, `--dry-run` | As for `pyn fetch`. |
| `--ff`, `--no-ff`, `--ff-only`, `--commit`, `--no-commit`, `--stat`, `-n`, `--no-stat` | As for `pyn merge`; `--no-commit` stops before the commit with `MERGE_HEAD` set, and the diffstat follows `--stat`, `-n` and `merge.stat`. |
| `--edit`, `--no-edit` | Passed to the merge, see [Merge message editor](merge.md#merge-message-editor); there is no short `-e` (git has none for `pull`). Ignored when the pull rebases or fast-forwards. |
| `--no-rebase`, `--rebase`, `-r` | `--no-rebase` merges; `--rebase` fast-forwards or replays as above. |
| `--autostash`, `--no-autostash` | Stash before the merge or the rebase and apply after, as for `pyn merge` and `pyn rebase`; the last of the two wins over `merge.autoStash` and `rebase.autoStash`. |
| `--squash`, `--no-squash`, `--signoff`, `--no-signoff`, `--log[=<n>]`, `--no-log`, `--cleanup=<mode>`, `--no-cleanup`, `--verify-signatures`, `--no-verify-signatures`, `--verify`, `--no-verify`, `--allow-unrelated-histories`, `--no-allow-unrelated-histories` | Passed to the merge exactly as for `pyn merge`, with the `merge.*` settings it reads (`merge.log`, `merge.verifySignatures`, `merge.autoStash`), see [Merge options](merge.md#merge-options). The `--log` heading is `'<branch>' of <url>`, as git writes it. A bad `--cleanup` mode is `fatal` (`128`) before the fetch. A pull that rebases or fast-forwards ignores the message options, and `--squash` with `--rebase` behaves as in git. `-F` and `-m` are not pull options (usage error, `129`, as in git). |
| `-s`, `--strategy`, `-X`, `--strategy-option` | Passed to the merge as for `pyn merge`, see [Strategies and options](merge.md#strategies-and-options). A strategy name git does not define is `Could not find merge strategy '<name>'.` (`1`); `-X` options pyn cannot honor are usage errors (`129`). Several `-s` are tried in turn as for `pyn merge`. With a pull that rebases they go to the rebase as for `pyn rebase`, see [Strategies in a replay](merge.md#strategies-in-a-replay). |
| `-S[<keyid>]`, `--gpg-sign[=<keyid>]`, `--no-gpg-sign` | Passed on: the merge commit of a merge pull, or each commit a rebasing pull makes, is signed as for `pyn merge` and `pyn rebase`, see [Signing](tags-and-signing.md#signing). |
| `--recurse-submodules[=yes\|on-demand\|no]`, `--no-recurse-submodules` | Fetches in submodules as `fetch` does; with `yes` (or `submodule.recurse`) the checked-out submodules are then updated to the merged result. |
| `--no-strategy` | Accepted and changes nothing: git keeps the strategies named before it. |
| `--all` | Usage error (`129`): not built (use `pyn fetch --all`). |
| `--rerere-autoupdate`, `--no-rerere-autoupdate`, `--overwrite-ignore`, `--no-overwrite-ignore` | Usage error (`129`), as in git: they are options of `merge`, not of `pull`. |

Config read: `pull.ff`, `pull.rebase`, `branch.<name>.rebase`, `branch.<name>.merge`, `branch.<name>.remote`, `merge.ff`, plus what
`pyn fetch` reads, plus `merge.stat`, `pull.twohead` and `pull.octopus` (the default strategy of a merge of one head or of several, as for `pyn merge`). `branch.<name>.mergeOptions` of the current branch is applied to a merge pull as it is to `pyn merge`, before the options `pull` passes on, so those win; a pull that rebases ignores it. `--no-cleanup` is not passed to the merge, as in git, so it does not undo a `--cleanup` from `mergeOptions`. A merge pull also reads `merge.log`, `merge.verifySignatures`, `merge.autoStash` and the other settings of [Merge options](merge.md#merge-options). The message of an annotated tag is appended to a tag merge's message, as in git (several tags: each under a `# tag '<name>' of <url>` line). A pull of several refs titles the merge `Merge HEAD, branches 'a' and 'b', tag 'v1' of <url>` (a kind in the order `HEAD`, branches, remote-tracking branches, tags, commits; one origin's refs together, origins joined with `; `); refs that are ancestors of `HEAD` or of another fetched ref leave the title and the `--log` shortlog, while refs that name one commit all stay, each with its own shortlog block. A pull on a pyn server takes fewer options, see [Remotes on a pyn server](remotes.md#remotes-on-a-pyn-server).

## Clone from a git URL

`pyn clone [<options>] <url> [<dir>]` makes a new git repository from a git remote over the system `ssh` or smart HTTP, with no
`git` program (see [Transports and credentials](transports.md)). It prints `Cloning into '<dir>'...` (or
`Cloning into bare repository '<dir>'...`) on standard error, the server's progress only with `--progress` or on a terminal, and
nothing but errors with `-q`. A failure is `fatal: ...` with exit `128`; an unsupported flag is a usage error (`129`).

**Which sources are git.** `ssh://`, `git+ssh://`, `ssh+git://`, scp-like `[user@]host:path`, and any other URL scheme or local path
(served in process, see [Local paths](transports.md#local-paths-and-file-urls)) are always git; a relative name such as `repo` is a local path only when that folder is a git repository, else it is read as `owner/name`. A bare `owner/name` is a pyn server
repository on the configured server, and `<server>/owner/name` over `http(s)` is a pyn server when the server says so. For an
`http(s)` address whose last two path segments could be `owner/name`, pyn asks the part in front of them for
`/openapi.json`, without credentials, and calls it a pyn server only when the answer is a JSON document
that lists the `/v1/registration` route. A 404, another status, another document, or a URL with fewer than three path segments
(`https://host/repo.git`, which has no `owner/name`) means a git host and is cloned as git with no probe. Nothing is printed about
the probe on success.

The probe goes through git's `http.proxy` when it is set for that address (the `NO_PROXY` hosts excepted), and is repeated
without it when the proxy gives no answer. Calls to a pyn server do not read `http.proxy`: a server reachable only through a
proxy needs `HTTPS_PROXY` or `HTTP_PROXY`.

The probe can be inconclusive: a refused connection, a timeout (15 seconds to connect, 30 in all), a TLS failure or a `5xx`.
pyn then asks the address as a git remote, so a git host that only fails the probe still clones. When no git repository answers
either, the failure is `<server> did not answer as a pyn server (<why>), and no git repository answered there: <git's error>`
(`128`), with a `hint:` to check the address and that the server is running; this applies when the address cannot be connected
to or names no repository, and a refused credential is reported as git's error alone. git has no probe and reports only its own error.
There is no flag to force either side; use `owner/name` with `--server`, or an `ssh://` URL, to be exact.

**What it does.** The directory defaults as git names it: the last path part of the URL without a trailing slash, `/.git` or
`.git` (a scp-like `host:path` and a URL with only a host work too), plus `.git` for `--bare`. A target that exists and is not an
empty directory is `fatal: destination path '<dir>' already exists and is not an empty directory.` (`128`). pyn creates the
directory and `.git`, sets `remote.<name>.url` (as typed), the fetch refspec `+refs/heads/*:refs/remotes/<name>/*` and, for
`--no-tags`, `remote.<name>.tagOpt`, fetches the way [`pyn fetch`](remotes.md#fetch-on-a-git-home) does (the repository is created
with the remote's object format, so a SHA-256 remote gives a SHA-256 clone), then:

- creates `refs/remotes/<name>/HEAD` when the remote's `HEAD` is a branch that was fetched, without regard to
  `remote.<name>.followRemoteHEAD`;
- picks the branch: `-b <name>`, else the branch the remote's `HEAD` names, else (a server that sends no symref) the branch at the
  commit `HEAD` names, preferring `init.defaultBranch`; with `-b <tag>`, or a `HEAD` that no branch is at, `HEAD` is detached at that
  commit (an annotated tag is peeled) and `Note: switching to` is printed unless `-q`; a `-b` that is neither a branch nor a tag is
  `fatal: Remote branch <name> not found in upstream <origin>`;
- creates `refs/heads/<branch>` at the remote's tip, sets `branch.<branch>.remote` and `.merge`, and points `HEAD` at it; `HEAD` and
  the branch get the reflog line `clone: from <url>` (without credentials), as does `refs/remotes/<name>/HEAD`; the other
  remote-tracking refs have no reflog and there is no `FETCH_HEAD`, as with git;
- checks out the work tree and writes the index (file modes, executable bits and symlinks as in the commit); `-n` leaves both empty
  and writes no index;
- creates no `.pyn/`: the clone is an ordinary git repository, and the first pyn command that needs pyn state creates it.

Tags: a full clone fetches every tag and stores no `tagOpt`; `--single-branch` follows only the tags that point into the history it
fetched; `--no-tags` fetches none and stores `remote.<name>.tagOpt = --no-tags`. `--tags` is the default of a full clone.
`--single-branch` narrows the fetch refspec to the cloned branch (or to `+refs/tags/<tag>:refs/tags/<tag>` for `-b <tag>`) and
`--no-single-branch` undoes it. `--bare` creates `<dir>` as the git directory with `core.bare = true`, copies the heads to
`refs/heads` and the tags to `refs/tags` (no remote-tracking refs, no fetch refspec, no branch tracking), and points `HEAD` at the
branch. `--mirror` is `--bare` that mirrors every ref: it fetches `+refs/*:refs/*` (notes and any other namespace too) and writes
`remote.<name>.fetch = +refs/*:refs/*` and `remote.<name>.mirror = true`, so a later `pyn fetch` brings the remote's new refs and
`pyn push` sends all of them. With `--depth` (or another shallow flag) a mirror fetches only the cloned branch, as git does, and `--depth` composes with `--bare`, `--mirror` and `--separate-git-dir` (the `shallow` file lives in the git directory). `--separate-git-dir <gitdir>` puts the git directory there (absent or empty, its parent existing) and
leaves a `.git` file `gitdir: <absolute path>` in the work tree; with `--bare` or `--mirror` it is `fatal` (`128`). `-o <name>` names the remote. `-c <key>=<value>` is written to the new repository's config before the fetch, so transport
settings such as `http.extraHeader` or `url.<base>.insteadOf` apply to it. `-v` and `-j` are accepted and change nothing.

**Empty and unusual remotes.** An empty remote gives `warning: You appear to have cloned an empty repository.` (also with `-q`), an
unborn `HEAD` on the branch the remote's `HEAD` names (or, when the server cannot say, `init.defaultBranch`, else `master`) with
`branch.<name>.*` set, and no checkout. A remote whose `HEAD` names a branch it does not have, while other
branches exist, keeps that unborn `HEAD`, fetches the rest and warns `remote HEAD refers to nonexistent ref, unable to checkout`.

**Failure.** If the clone fails before the fetch is complete (an unreachable host, a failed sign-in, a bad `-b`), what it created is
removed: the new directory, or only `.git` (or the contents of a bare target) when the directory already existed and was empty. A
failure while checking out leaves the repository in place, as git does.

Differences from git, all deliberate or not yet done: no hooks, templates or `description` file are created; there is no "Updating files" progress; `--also-filter-submodules`,
`--reference`, `--reference-if-able`, `--dissociate`, `--template`, `--local`, `--no-local`,
`--no-hardlinks`, `--shared`, `--upload-pack`, `--server-option`, `--bundle-uri` and `--ref-format` are usage errors. `--sparse`
is supported; see [Sparse checkout](work-trees.md#sparse-checkout).

## Bundles

`pyn bundle` reads and writes git's bundle files, v2 and v3, with pyn's own pack writer and reader (no `git` program).

- `create [--version=2|3] [-q] <file> [<rev-list-args>...]` writes the commits and refs the arguments select; `<file>` of `-` writes to standard output.
  Arguments are ref names, `--all` (refs, then `HEAD`), `--branches`, `--tags`, `--remotes` (each with an optional `=<glob>`), `^<rev>`, `--not` and `<a>..<b>`. A positive
  argument that is a ref (`main`, `v1`, `HEAD`) is recorded under its full name; the excluded commits that are parents of included ones become
  prerequisites (`-<id> <subject>`). A bundle with no ref or no object is refused (`Refusing to create empty bundle.`, `128`). The default version is 2, and 3 for a SHA-256 repository, whose
  header carries `@object-format=sha256`; version 2 with SHA-256 or a version other than 2 and 3 is `fatal` (`128`). The pack holds whole objects, never deltas.
  `-<n>`, `--max-count`, date limits and `<a>...<b>` are not built (`1` for an option, `128` for a symmetric range).
- `verify <file>` checks the header, the prerequisites against this repository and the pack's checksum, then prints git's report on standard output
  and `<file> is okay` on standard error. A repository lacking prerequisites prints `error: Repository lacks these prerequisite commits:` and exits `1`; outside a repository it is `fatal: Need a repository to verify a bundle.` (`128`).
- `list-heads <file> [<ref>...]` prints `<id> <name>` per ref, in the bundle's order, and needs no repository.
- `unbundle <file> [<ref>...]` stores the bundle's objects (a thin pack is completed from this repository) and prints the refs; it changes no ref.

A bundle file is also a remote: `pyn clone <file>`, `pyn fetch <file> <refspec>...`, `pyn pull`, `pyn remote add` with a bundle path, and a `file://` URL to a `.bundle`.
pyn serves the bundle's refs and its pack through the same upload-pack exchange a local repository does. A bundle with prerequisites the repository lacks fails a
fetch with the same error and exit status `1` (a clone fails with `128` and leaves nothing behind). Clone and fetch from a SHA-256 bundle adopt its object format as for any remote.
A bundle carries no `HEAD` symref, so a clone guesses the branch as it does for a dumb remote. Not built: bundles with a `@filter=` capability, shallow requests against a bundle, pushing to one, and `--bundle-uri`.

## Push on a git home

`pyn push [<options>] [<repository> [<refspec>...]]` sends commits and refs to a git remote over the system `ssh` or smart HTTP,
with no `git` program (see [Transports and credentials](transports.md)). It prints git's table on standard error
and exits `0` when every ref was pushed, `1` when a ref was rejected or failed, `128` on a fatal error and `129` on a usage
error.

**Local state.** `pyn push` refuses, naming the commit, when a commit the remote lacks holds `.pyn/local_only` (in any spelling), which git would send: it is this machine's settings and credentials. Take it out of that commit and push again; commits the remote already has are not checked. This is a difference from git.

**Which remote.** `<repository>` is a remote name or a URL. Without one: `branch.<name>.pushRemote`, then `remote.pushDefault`,
then `branch.<name>.remote`, else `origin`; with none configured it is `fatal: No configured push destination.` (`128`). The
URLs are the remote's `pushurl`, else its `url`; every one is pushed to in turn. `url.<base>.pushInsteadOf` and `insteadOf` are
applied. A remote with `remote.<name>.mirror = true` is pushed as `--mirror` is.

**What is pushed.** Each `<refspec>` is `[+]<src>[:<dst>]`:

| Refspec | Meaning |
| --- | --- |
| `<name>` | The local ref to the ref of the same full name. |
| `<src>:<dst>` | `<src>` is matched like git does (`main`, `heads/main`, `refs/heads/main`, `HEAD`, a revision). A short `<dst>` is matched against the remote's refs; if it matches none, `refs/heads/` or `refs/tags/` is added according to what `<src>` is, otherwise it is `error: The destination you provided is not a full refname` and the push fails (`1`). More than one match is an error. |
| `+<src>:<dst>` | Allow a non-fast-forward update of that ref. |
| `:<dst>`, `--delete <name>` | Delete the remote ref. A name the remote lacks is `error: unable to delete '<name>': remote ref does not exist`. |
| `<src>*:<dst>*` | Every local ref that matches the pattern. |
| `tag <name>` | `refs/tags/<name>:refs/tags/<name>`. |
| `:` | Every local branch that the remote also has. |
| `HEAD` | The current branch; on a detached `HEAD` it is `fatal: HEAD cannot be resolved to branch` (`128`). |

With no refspec: `remote.<name>.push` if set, else `push.default`: `simple` (the default; the current branch to the upstream
branch of the same name, and `fatal` when the branch has no upstream or the upstream has another name, or when pushing to a remote
that is not the branch's own, in which case it acts as `current`), `current`, `upstream` (`tracking`), `matching` or `nothing`.
`push.followTags` is read. A detached `HEAD` with no refspec is `fatal: You are not currently on a branch.` The advice that
goes with these fatal errors names `pyn`. Refspecs that cannot be parsed are `fatal: invalid refspec` (`128`).

| Option | Does |
| --- | --- |
| `-f`, `--force` | Update refs whatever the refspec's `+` says. |
| `--force-with-lease[=<ref>[:<expect>]]`, `--no-force-with-lease` | Refuse (`[rejected] (stale info)`) unless the remote ref is where expected: the remote-tracking ref (none means the ref must not exist), or `<expect>`. With a ref it covers only that ref. A lease that holds forces the update. The options are not order-sensitive: `--no-force-with-lease` cancels all. |
| `-d`, `--delete` | Delete the named remote refs. |
| `--tags` | Push `refs/tags/*` (and only that when no other refspec is given). |
| `--follow-tags`, `--no-follow-tags` | Also push the annotated tags that point into the history being sent and are missing on the remote. |
| `--all`, `--branches` | Push every local branch. Not with refspecs or `--tags` (`fatal`). |
| `-u`, `--set-upstream` | For each branch pushed (or up to date) write `branch.<name>.remote` and `.merge`, and print `branch '<name>' set up to track '<remote>/<branch>'.` on standard output. `branch.<name>.pushRemote` is not touched. |
| `-n`, `--dry-run` | Contact the remote and print the table as if it succeeded; send nothing and change no ref, configuration or tracking ref. |
| `--atomic` | All refs or none: a ref that fails the checks here makes the others `[rejected] (atomic push failed)` and nothing is sent; a server without the capability is `fatal`. |
| `--porcelain` | `<flag> <tab> <from>:<to> <tab> <summary> (<reason>)` lines and a final `Done`, on standard output. |
| `-q`, `-v` | `-q` prints errors only; `-v` also prints `Pushing to <url>`, `= [up to date]` lines and the tracking refs it updates. |
| `--progress`, `--no-progress`, `--verify`, `--no-verify`, `--thin`, `--no-thin`, `-4`, `-6`, `--recurse-submodules=no` | `--no-verify` skips the `pre-push` hook on a git home (see [Client hooks](patches-and-hooks.md#client-hooks)); `--verify` is the default. The others are accepted and ignored. The server's own messages (`remote: ...`, including its hooks' output) are always shown. |
| `--mirror` | Sends every ref under `refs/` (branches, tags, notes, remote-tracking refs, anything else) as `+refs/*:refs/*` and deletes the remote refs this repository does not have. Not with refspecs, `--all`, `--tags` or `--delete` (`fatal`, `128`). A remote with `remote.<name>.mirror = true` (`remote add --mirror=push`) does this on a plain `pyn push <name>` and refuses refspecs. |
| `--prune` | Also deletes the remote refs that a glob refspec (`refs/heads/*:refs/heads/*`, or what `--all` and `--tags` stand for) maps from a local ref that does not exist; refs outside the refspecs' destinations stay. Plain refspecs have nothing to prune, and `--mirror` already prunes. It is evaluated before the push, so `-n` shows the deletions. |
| `--signed`, `-o`, `--push-option`, `--recurse-submodules` (other than `no`), `--receive-pack`, `--exec`, `--repo`, `--force-if-includes` | Usage error (`129`) naming the flag. `--force-if-includes` is refused because ignoring it would push less safely than asked. |

What a push does, in git's order:

1. Connects and reads the remote's advertised refs, then works out, for each ref, create, fast-forward, forced update, delete or
   nothing. An update is refused as `[rejected] (non-fast-forward)` when the old tip is not an ancestor of the new one,
   `(fetch first)` when the remote's old tip is not in this repository, `(already exists)` for a tag that exists with another
   value, `(needs force)` when either end is not a commit, and `(stale info)` for a failed lease. `+`, `--force` and a held lease
   turn these into `(forced update)`. A ref that is not named by a refspec is never touched; a refspec that matches nothing is
   `error: src refspec <name> does not match any` and fails the push (`1`) before anything is sent.
2. Sends one pack with the objects the new tips need and the remote lacks (none when only deleting), then the ref commands, and
   relays the server's messages as `remote: ...` lines. The server decides each ref: `[remote rejected] (<its reason>)`, for example a
   `pre-receive` hook, `receive.denyNonFastForwards` or deleting its current branch.
3. Prints `To <url>` (without user name or password) and then up to date lines (`-v`), the refs that were pushed, then the failures,
   each ` <flag> <summary> <from> -> <to> (<reason>)` in git's columns. The summary column is `2 * abbrev + 3` wide.
   On a git home, ids use `core.abbrev`'s minimum width, extended for uniqueness across local and alternate stores;
   unset or `auto` derives the default from the packed object count, and `no`, `off` and `false` show full ids.
   Then `-u`, then the tracking refs, then `error: failed to push some refs to '<url>'` and one
   `hint:` block (naming `pyn pull`) for the first kind of rejection, unless `advice.pushUpdateRejected` or the specific
   `advice.push...` setting is false; or `Everything up-to-date` when nothing needed sending.
4. For a push to a named remote it moves each remote-tracking ref the remote's fetch refspecs map the pushed ref to (and deletes
   it for a delete), for every ref that was pushed or already up to date, with the reflog line `update by push` (following
   `core.logAllRefUpdates`, as fetch does).

Differences from git, all deliberate or not yet done: no per-object "Enumerating objects" or "Writing objects" progress, only what the
server sends; `push.autoSetupRemote`, `push.negotiate`, `push.gpgSign`, `push.recurseSubmodules`,
`push.useForceIfIncludes` and `remote.<name>.receivepack` are not read; `--dry-run` with `-u` prints `Would set upstream of ...`
instead of setting anything.
A push to a pyn server publishes local commits and takes fewer options, see [Remotes on a pyn server](remotes.md#remotes-on-a-pyn-server).

## Text from a remote

Text a server sends to be shown (`remote:` lines, error packets, the reason a ref update was refused, a pyn server's error
message) is printed without control characters other than newline, carriage return and tab. Paths a commit or switch would write
are checked first, as in [the work tree rules](../workspace.md#paths-written-to-the-work-tree), and a refused path stops the command
with nothing changed.
