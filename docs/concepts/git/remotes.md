---
title: "Remotes"
description: "Remotes on both homes: configuring and querying them, fetch, shallow repositories and partial clones."
audience: user
---

# Remotes

Part of [Git compatibility](../git-compatibility.md). Remotes on both homes: configuring and querying them, fetch, shallow repositories and partial clones.

| Git | pyn | Status | Notes |
| --- | --- | --- | --- |
| `git remote [-v]`, `add`, `remove`, `rename`, `set-url`, `get-url` | `pyn remote ...` | git home: supported | Configuration only, no network. Output, exit statuses and the resulting `.git/config`, refs and reflogs match git. See [Remotes on a git home](#remotes-on-a-git-home). On a pyn server: `remote`, `remote -v` and `get-url`, see [Remotes on a pyn server](#remotes-on-a-pyn-server). |
| `git ls-remote [--heads] [--tags] [--refs] [--symref] [--exit-code] [<repository> [<pattern>...]]` | `pyn ls-remote ...` | same | Works on a git home and anywhere with a URL. Output is git's: `<id>`, a tab and the name, with `<tag>^{}` for a peeled tag and `ref: <target>`, a tab and `HEAD` for `--symref`. `<repository>` is a remote name (default `origin`, which prints `From <url>` on standard error as git does) or a URL; see [Transports and credentials](transports.md). `--get-url`, `--sort`, `-o`, `-q` and `--upload-pack` are usage errors (`129`). |
| `git remote add -f` | `pyn remote add -f ...` | git home: supported | Adds the remote, then runs `pyn fetch <name>`. If the fetch fails the remote stays defined, as in git. |
| `git remote show [-n] [<name>...]`, `prune [-n] <name>...`, `update [-p] [<group>\|<remote>...]`, `set-head <name> (-a \| -d \| <branch>)`, `set-branches [--add] <name> <branch>...` | `pyn remote ...` | git home: supported | Ask the remote over ssh or smart HTTP, with git's output and exit statuses; see [Querying remotes on a git home](#querying-remotes-on-a-git-home). Other options are usage errors (`129`). |
| `git fetch [<options>] [<remote>\|<url>] [<refspec>...]` | `pyn fetch ...` | git home: supported | Git's behaviour, flags, output and exit statuses; see [Fetch on a git home](#fetch-on-a-git-home). |
| `git pull [<remote> <branch>]` | `pyn pull` | git home: supported | See [Pull on a git home](pull-clone-push.md#pull-on-a-git-home). Pyn server: fetches into the local store and merges, see [Remotes on a pyn server](#remotes-on-a-pyn-server). |
| `git push [<options>] [<repository> [<refspec>...]]` | `pyn push ...` | git home: supported | Git's behaviour, flags, output and exit statuses; see [Push on a git home](pull-clone-push.md#push-on-a-git-home). Pyn server: publishes the local commits, see [Remotes on a pyn server](#remotes-on-a-pyn-server). |
| `git clone` | `pyn clone` | same | See the daily set and [Clone from a git URL](pull-clone-push.md#clone-from-a-git-url). |
| `git bundle create [--version=<n>] <file> [<rev-list-args>]`, `verify`, `list-heads`, `unbundle` | `pyn bundle ...` | same | See [Bundles](pull-clone-push.md#bundles). Works on a git home; `list-heads` works anywhere. |

## Remotes on a pyn server

A pyn server home has exactly one remote, `origin`: the server and repository it is set to use.

| Command | Behaviour |
| --- | --- |
| `pyn remote -v` | `origin`, a tab and `<server>/<owner>/<name> (fetch)`, then the same with `(push)`. |
| `pyn remote get-url [--push] [--all] origin` | The same URL `remote -v` shows, one line, exit `0`. Another name is `error: No such remote '<name>'` (`2`). |
| `pyn remote add`, `remove`, `rename`, `set-url` | Refused with a message that a server home has exactly one home (one server, one repository), exit `1`; `add origin` is git's `error: remote origin already exists.` (`3`). |
| `pyn fetch`, `pyn pull` | Fetch into the local store and `pull` then fast-forwards, makes a merge commit when the histories diverged as git does, or with `--rebase` replays local commits ([commits](../commits.md#fetch-pull-and-push-with-a-local-store)). With any argument or option they are usage errors (`129`), except `pull --rebase`, `--no-rebase` and, to conclude a pull that stopped on conflicts, `--abort`, `--continue` and `--skip` ([conflicts in a pull](../commits.md#conflicts-in-a-pull)). Both also make the local tags that are missing ([server tags](../branches.md#tags)). A workspace cloned with `--no-local-store` runs `pyn update` instead and takes no arguments. |
| `pyn push` | Publishes the local commits, merge commits included, and exits `1` on a refusal. It takes `-u`, `origin <branch\|tag>...`, `--tags`, `--force` (moves [tags](../branches.md#tags) only), `--delete <name>` and `origin :<name>`; other options are usage errors. A workspace cloned with `--no-local-store` takes only the delete forms, and a plain `push` there prints that there is nothing to push, because commits go straight to the server, and exits `0`. |
| `pyn branch -r`, `-a` | `-r` lists the server's branches as `origin/<branch>`; `-a` lists the local ones, then `remotes/origin/<branch>`. `-v` works with both. Only listing is allowed with them. |

### A repository with no server

A [repository with no server](../workspace.md#working-with-no-server) has no remote: `pyn remote` lists nothing and
`get-url`, `remove`, `rename` and `set-url` are `error: No such remote` (`2`). `pyn remote add origin <url>/<owner>/<name>`
only records the server's address, as git records a URL, and contacts nothing; the repository stays local, and `status`,
`commit` and `log` keep working, until `pyn push -u origin <branch>` succeeds, which makes it a workspace of that repository.
Only a push that sends a branch connects it: one that fails, is refused, stops early or only deletes (`-d`, `:<branch>`)
writes nothing, so the repository stays local with the remote still recorded. Until then `pyn remote set-url origin <url>`
changes the address (with `<oldurl>` that it does not contain, `fatal: No such URL found` (`128`); `--push`, `--add` and
`--delete` are refused, `129`), `pyn remote rename origin` is refused (`129`: there is one remote, `origin`), and
`pyn remote remove origin` forgets it. A second `add origin` is `error: remote origin already exists.` (`3`).

- `--create-on-server` creates the repository on the server, empty, before recording it; `--no-create-on-server` never
  asks; with neither it asks on a terminal and does not create otherwise. Both are usage errors anywhere else.
- Refused as usage errors (`129`), because the one remote is the server: a name other than `origin`, `-f`, `--mirror`,
  `-t` and `-m`.

## Remotes on a git home

`pyn remote` reads and edits `remote.<name>.*` and `branch.<name>.*` in the repository's `.git/config` and the refs under
`refs/remotes/`. The subcommands in this table never contact a remote; those that do are under [Querying remotes on a git home](#querying-remotes-on-a-git-home).

| Command | Does |
| --- | --- |
| `pyn remote` | The remote names, sorted, one per line. |
| `pyn remote -v` | `<name>`, a tab and `<url> (fetch)` (the first URL), then one `<url> (push)` line for each push URL (`pushurl`, else each `url`). A remote with no URL prints `<name>` and a tab. |
| `pyn remote add <name> <url>` | Writes `url` and the default `fetch = +refs/heads/*:refs/remotes/<name>/*`. `--mirror=fetch` writes `fetch = +refs/*:refs/*` instead, `--mirror=push` writes `mirror = true` and no `fetch`, and a bare `--mirror` writes both and warns that it is deprecated, as git does; any other value is `error: unknown mirror argument` (`129`). An invalid name is `fatal: '<name>' is not a valid remote name` (`128`), an existing one `error: remote <name> already exists.` (`3`). `-t <branch>` (repeatable) writes one `fetch = +refs/heads/<branch>:refs/remotes/<name>/<branch>` per branch instead of the default, or `+refs/<branch>:refs/<branch>` with `--mirror=fetch`; with `--mirror=push` it is `fatal: specifying branches to track makes sense only with fetch mirrors` (`128`). `-m <master>` points `refs/remotes/<name>/HEAD` at `refs/remotes/<name>/<master>` (logged when that branch exists) and is `fatal: specifying a master branch makes no sense with --mirror` (`128`) with any `--mirror`. `-f` then fetches the remote (see [Fetch on a git home](#fetch-on-a-git-home)). |
| `pyn remote remove\|rm <name>` | Deletes the `[remote]` section, every ref and reflog under `refs/remotes/<name>/`, and the `branch.<b>.remote`, `merge` and `pushRemote` of branches that tracked it, and `remote.pushDefault` if it named it. A missing remote is `error: No such remote: '<name>'` (`2`). |
| `pyn remote rename <old> <new>` | Renames the section, moves `refs/remotes/<old>/*` (and its reflogs, with a `remote: renamed ...` line) to `<new>`, rewrites fetch refspecs whose destination is under `refs/remotes/<old>/`, and repoints `branch.<b>.remote`, `pushRemote` and `remote.pushDefault`. A refspec that does not fit is kept and reported as git does (`warning: Not updating non-default fetch refspec`). |
| `pyn remote set-url [--push] <name> <new> [<old>]` | Sets the URL, or replaces the URLs that contain `<old>`. `--add` appends one, `--delete` removes the URLs that contain `<url>` (refusing to remove every non-push URL). |
| `pyn remote get-url [--push] [--all] <name>` | The first (or every) URL; with `--push` the push URLs. |

Editing keeps every other line of `.git/config`, with its comments and order, and quotes values and subsection names as git does.
Differences from git: `<old>` and the `--delete` argument match as plain substrings, not regular expressions; `url.<base>.insteadOf` is not applied
to the URLs shown; legacy `.git/remotes/` and `.git/branches/` files are not read; `remove` deletes the refs under
`refs/remotes/<name>/` rather than those the fetch refspecs map.

## Querying remotes on a git home

These subcommands of `pyn remote` contact the remote (ssh or smart HTTP, see [Transports and credentials](transports.md)) and
change nothing except what is stated. A remote that cannot be reached is `fatal:` (`128`). A name that is not a configured remote is taken as a
URL by `show -n`, `show` and `prune`, as git does.

| Command | Does |
| --- | --- |
| `pyn remote show [-n] [<name>...]` | Per remote: `* remote <name>`, the `Fetch URL` and each `Push  URL` (the name when none is set), `HEAD branch` (`(unknown)` when the remote has none, a list when it is ambiguous, `(not queried)` with `-n`), `Remote branches` with `tracked`, `new (next fetch will store in remotes/<name>)` or `stale (use 'git remote prune' to remove)` (a stale ref keeps its full `refs/remotes/...` name, as in git), `Local branches configured for 'git pull'` (`merges with remote`, `rebases onto remote` and the interactive forms from `branch.<b>.rebase`) and `Local refs configured for 'git push'` with `up to date`, `fast-forwardable`, `local out of date`, `create` or `delete`, or `Local refs will be mirrored by 'git push'` with `remote.<name>.mirror`. Pushes come from `remote.<name>.push`, else every branch both sides have. `-n` lists the branches stored under the fetch refspecs and the push refspecs as written, with `(status not queried)`. With no name it lists the remotes. It stops at the first remote it cannot reach. |
| `pyn remote prune [-n\|--dry-run] <name>...` | Deletes the refs a fetch refspec's destination covers whose source the remote lost (and their reflogs), printing `Pruning <name>`, `URL: <url>` and ` * [pruned] <ref>` (` * [would prune] <ref>` with `-n`) for each. Nothing stale prints nothing. |
| `pyn remote [-v] update [-p\|--prune\|--no-prune] [<group>\|<remote>...]` | Fetches each, as `pyn fetch --multiple` does (`Fetching <name>` on standard output, `error: Could not fetch <name>` and exit `1` on a failure). A name is a `remotes.<group>` first, else a configured remote, else `fatal: no such remote or remote group: <name>` (`1`). With none, the `remotes.default` group, else every remote except those with `skipFetchAll` or `skipDefaultUpdate`; a lone remote picked that way is fetched with no heading, as git does. `-p` prunes as `fetch --prune`; otherwise `remote.<name>.prune` and `fetch.prune` decide. `-v` is `fetch -v`. |
| `pyn remote set-head <name> (-a\|--auto \| -d\|--delete \| <branch>)` | Points `refs/remotes/<name>/HEAD` at `refs/remotes/<name>/<branch>`, at the branch the remote's `HEAD` names (`-a`, printing `<name>/HEAD set to <branch>`; `error: Cannot determine remote HEAD` or `error: Multiple remote HEAD branches...`, `1`, when it cannot tell), or deletes it. A branch with no tracking ref is `error: Not a valid ref: refs/remotes/<name>/<branch>` (`1`). Any other combination is a usage error. The wording of the `-a` message is that of git 2.43. |
| `pyn remote set-branches [--add] <name> <branch>...` | Replaces (or with `--add`, extends) the `fetch` refspecs with `+refs/heads/<branch>:refs/remotes/<name>/<branch>`. A missing remote is `error: No such remote '<name>'` (`2`). At least one branch is required; git accepts none and leaves the remote with no refspec. |

Differences from git: `show` reads `branch.<b>.rebase` only (not `pull.rebase`) and ignores `push.default`, as git's `show` does; a remote branch no fetch
refspec maps is not listed and never shown as `skipped`; the push status of a tag or other non-commit is `local out of date` when the ids differ;
`remote.<name>.followRemoteHEAD` and the legacy `.git/remotes/` files are not consulted by `set-head`.

## Fetch on a git home

`pyn fetch [<remote>|<url>] [<refspec>...]` brings objects and refs from a git remote over the system `ssh` or smart HTTP, with
no `git` program (see [Transports and credentials](transports.md)). `<remote>` is a configured remote, a group
(`remotes.<name>`), or a URL. With no argument the remote is the current branch's `branch.<name>.remote`, else `origin`, else the
only remote there is; with none to pick it does nothing and exits `0`, as git does. A remote with no `url` is
`fatal: '<name>' does not appear to be a git repository` (`128`). Only the first URL is fetched from; `url.<base>.insteadOf` is
applied.

| Option | Does |
| --- | --- |
| `<refspec>...` | Replace the configured `remote.<name>.fetch`. A name that matches nothing is `fatal: couldn't find remote ref <name>` (`128`); two sources for one local ref is `fatal: Cannot fetch both ... and ... to ...`. `tag <name>` means `refs/tags/<name>:refs/tags/<name>`. A destination without `refs/` is under `refs/heads/` (`heads/`, `tags/` and `remotes/` are under `refs/`). With no destination the value goes to `FETCH_HEAD` only. |
| `--all` | Every remote in configuration order except those with `remote.<name>.skipFetchAll` or `skipDefaultUpdate`; prints `Fetching <name>` on standard output, reports a failure as `error: Could not fetch <name>` and goes on, and exits `1` if any failed. A repository argument or refspecs with it is `fatal` (`128`). `--multiple` takes every argument as a remote or group name. |
| `-a`, `--append` | Append to `FETCH_HEAD` instead of replacing it. |
| `-p`, `--prune`, `--no-prune` | Delete refs that a fetch refspec's destination covers whose source the remote lost, before fetching, printing `- [deleted]         (none)     -> <ref>`. Default: `remote.<name>.prune`, then `fetch.prune`. |
| `-P`, `--prune-tags`, `--no-prune-tags` | With pruning, also `refs/tags/*:refs/tags/*` (fetching every tag and deleting the ones the remote lost). Default: `remote.<name>.pruneTags`, then `fetch.pruneTags`. |
| `-t`, `--tags` | Also fetch every tag; `-n`, `--no-tags` fetches none, not even the ones that follow. `remote.<name>.tagOpt` (`--tags`, `--no-tags`) is the default. |
| `-f`, `--force` | Update refs whatever the refspec's `+` says. |
| `-u`, `--update-head-ok` | Allow fetching into the branch checked out in any work tree; without it that is `fatal: refusing to fetch into branch 'refs/heads/<b>' checked out at '<path>'` (`128`). |
| `--dry-run` | Print the lines, change no ref, reflog or `FETCH_HEAD`. As in git the objects are still downloaded. |
| `-v`, `-q` | `-v` also prints `= [up to date]` lines; `-q` prints nothing (the status is the same). |
| `--progress`, `--no-progress` | The server's progress text, as `remote: <text>` lines. By default it is shown only when standard error is a terminal. |
| `-j`, `--jobs` | Accepted; remotes are fetched one after the other. `fetch.parallel` is ignored. |
| `--auto-gc`, `--no-auto-gc` | After fetching, run `gc --auto` unless `--no-auto-gc` or `--dry-run` is given, as git does; see [Auto gc](storage.md#auto-gc). |
| `--write-commit-graph`, `--no-write-commit-graph` | Accepted and ignored. |
| `--recurse-submodules[=yes\|on-demand\|no]`, `--no-recurse-submodules` | After the fetch, fetches in the checked-out, active submodules; see [Submodules](work-trees.md#submodules). Without a flag `fetch.recurseSubmodules`, then `submodule.recurse`, then `on-demand`. |
| `--depth`, `--deepen`, `--shallow-since`, `--shallow-exclude`, `--unshallow` | Git's shallow fetch, see [Shallow repositories](#shallow-repositories). |
| `--update-shallow` | Git's meaning, see [Shallow repositories](#shallow-repositories). |
| `--filter=<spec>`, `--no-filter`, `--refetch` | Git's partial fetch, see [Partial clones](#partial-clones). |
| `--atomic`, `--set-upstream` | Usage error (`129`): not built. Any other unknown flag is a usage error as everywhere. |

What a fetch does, in git's order:

1. Asks the remote for its refs and maps them through the refspecs: the configured ones, or the command line's. Fetching named
   refs also updates the configured tracking ref of each (`git fetch origin main` updates `origin/main`), printed but not
   recorded in `FETCH_HEAD`. Unless `--no-tags`, a tag the remote has and the repository lacks is fetched when the object it
   names, or the commit it points at, is here or arrives with the fetch (a second round fetches tags whose target arrived but
   whose own object did not).
2. Prunes, then downloads one pack (thin, offset deltas) and checks that everything the new tips reach is present before any ref moves.
3. Writes `FETCH_HEAD`, then moves each local ref with a compare-and-swap through its lock file, so nothing is half updated. A
   ref that cannot be written is reported `! ... (unable to update local ref)`, the rest still update, and the exit status is `1`.

Each update line is ` <code> <summary>  <remote ref> -> <local ref>` on standard error after one `From <url>` line (the URL
without user name, `.git` or trailing slashes), with git's columns. The summary column is `2 * abbrev + 3` wide and the ref column at
least 10. On a git home, ids use `core.abbrev` as a minimum width and lengthen for uniqueness, including objects in alternates.
On a git home, unset or `auto` chooses the default from the packed object count; `no`, `off` and `false` show full ids.

| Line | Meaning |
| --- | --- |
| `* [new branch]`, `* [new tag]`, `* [new ref]` | A ref that did not exist (named by the remote ref: a branch fetched to `refs/tags/` is `[new branch]`). |
| `  abc1234..def5678` | Fast-forward. |
| `+ abc1234...def5678 ... (forced update)` | Not a fast-forward, allowed by `+` or `--force`. |
| `! [rejected] ... (non-fast-forward)` | Not a fast-forward and not forced. Exit `1`. |
| `! [rejected] ... (would clobber existing tag)` | A tag differs; `--force` gives `t [tag update]`. Exit `1`. |
| `- [deleted]         (none)     -> <ref>` | Pruned. |
| `* branch  main -> FETCH_HEAD` | A value that is only recorded in `FETCH_HEAD` (`tag`, `branch` or the ref's kind). |

`FETCH_HEAD` is in the per-work-tree git directory: `<id>`, a tab, `not-for-merge` or nothing, a tab, `branch '<name>' of <url>`
(`tag '<name>' of`, `remote-tracking branch`, or `<url>` alone for `HEAD`). Entries that are for merging come first: the ones
named on the command line, the first configured refspec when it is not a pattern and the branch has no `merge`, and the
`branch.<current>.merge` ref when the current branch's `branch.<name>.remote` is this remote. With only a URL, or a remote with no
`fetch` refspec, `HEAD` is fetched (`fatal: couldn't find remote ref HEAD` when the remote's `HEAD` is unborn). It is emptied at
the start of every fetch that is not `--append`, even when the fetch then fails.

Remote-tracking refs get a reflog by `core.logAllRefUpdates` (the default and `true` log `refs/remotes/*`; `always` also logs tags;
`false` logs nothing; an existing log is always appended to). The line is `fetch <arguments as typed>: <action>` with the action
`storing head`, `storing tag`, `storing ref`, `fast-forward`, `forced-update` or `updating tag` (`fetch --append --no-auto-gc
--no-write-commit-graph <name>` for each remote of `--all`). Updating the checked-out branch with `-u` logs `HEAD` too.

`remote.<name>.followRemoteHEAD`, as in git 2.48 and later: after a fetch of a named remote with its configured refspecs (no
refspec on the command line, not `--dry-run`), when the remote's `HEAD` is a symbolic ref to a branch that the refspecs map to an
existing `refs/remotes/<name>/<branch>`, `refs/remotes/<name>/HEAD` is made a symbolic ref to it. `create` (the default) only creates
it when missing; `warn` also creates it and prints a one-line warning, without changing it, when it points elsewhere;
`warn-if-not-<branch>` warns only when the remote's `HEAD` is not `<branch>`; `always` also moves it; `never` does nothing. A
detached or unborn remote `HEAD` changes nothing. The symbolic ref gets no reflog, and the warning wording is pyn's. `remote set-head`
sets the same ref by hand, see [Querying remotes on a git home](#querying-remotes-on-a-git-home).

Object format. The remote's `object-format` must be the repository's: otherwise `fatal: mismatched algorithms: client sha1;
server sha256` (`128`). A repository with no objects, refs or index takes the remote's format (it sets
`core.repositoryformatversion = 1` and `extensions.objectformat`), which git itself refuses to do outside `clone`.

Differences from git, all deliberate or not yet done: `--dry-run` downloads objects like git does, but git lists auto-followed tags twice on a dry run and pyn once;
there is no per-object "Receiving objects" progress,
only what the server sends;
`fetch.output`, `fetch.showForcedUpdates`, `fetch.writeCommitGraph`, `--refmap`, `--negotiation-tip`, `--server-option`, `--stdin` and `-4`/`-6` are not read or taken; `--all` runs
the remotes one at a time whatever `-j` or `fetch.parallel` say, so `FETCH_HEAD` lists them in configuration order; the stale-ref hint after a ref could
not be written names `pyn remote prune`.

## Shallow repositories

`pyn clone --depth <n>`, `--shallow-since <date>` and `--shallow-exclude <rev>` (repeatable), and `pyn fetch --depth <n>`,
`--deepen <n>`, `--shallow-since`, `--shallow-exclude` and `--unshallow`, take git's meaning and its `.git/shallow` file (one
boundary commit per line, removed when the history is complete). A shallow flag on a clone implies `--single-branch` unless
`--no-single-branch` is given; `--tags` does not widen a single-branch clone. A local-path source ignores the flags with git's
`warning: --depth is ignored in local clones; use file:// instead.`, and a `file://` URL honours them.

- `--depth <n>` keeps `n` commits from each tip; `--deepen <n>` moves the current boundary `n` commits further (it does nothing on
  a complete repository); `--unshallow` fetches the rest; `--shallow-since` keeps commits newer than the date (the same date forms
  as `log --since`); `--shallow-exclude` keeps commits not reachable from the revision. A bad or conflicting combination is
  `fatal:` (`128`) with git's wording.
- Every fetch from a shallow repository tells the server which commits are boundaries; the server answers with the boundary changes
  and pyn rewrites `.git/shallow` (a boundary commit that gained parents is dropped, new ones are added). A server that cannot do
  shallow requests is refused cleanly.
- A boundary commit has no parents for every command: `log`, `show`, `describe`, `blame`, `merge` (a merge whose base lies beyond
  the boundary is `refusing to merge unrelated histories`), `rebase`, `bisect`, fetch negotiation and the objects a push sends. A
  push from a shallow clone works when the remote holds the boundary's ancestry. `pyn rev-parse --is-shallow-repository` says which.
- Cloning from a shallow repository inherits its boundary (a fetch does with `--update-shallow`), over a path, `file://`, ssh and HTTP.
- Wire: protocol v2 `shallow`, `deepen`, `deepen-relative`, `deepen-since`, `deepen-not` and the `shallow-info` section, and the v0/v1
  `shallow` and `deepen*` lines. The in-process upload-pack for local remotes answers all of them, `--shallow-since` and
  `--shallow-exclude` together included (a depth does not combine with either, as in git).
- Fetching from a shallow repository: the roots it announces that this repository lacks the parents of are recorded only
  with `--update-shallow` (a clone always does); without it, a ref whose history reaches such a root is rejected with
  `warning: rejected <ref> because shallow roots are not allowed to be updated` (exit status `0`, not in `FETCH_HEAD`), as
  git does. A root whose history is complete here is ignored. `--shallow-submodules` is a `clone` option and is supported
  there.
- A failed connectivity check after a shallow fetch puts the previous `.git/shallow` back.

## Partial clones

`pyn clone --filter=<spec>` and `pyn fetch --filter=<spec>` take git's object filters and its promisor configuration, so a
repository either tool made is a partial clone for both. Supported specs: `blob:none`, `blob:limit=<n>[k|m|g]` (blobs of at
least `n` bytes are left out), `tree:<depth>` (trees and blobs at that depth from the root tree or deeper; `tree:0` leaves out
every tree and blob until asked for) and `combine:<a>+<b>` (also what several `--filter` options make). `sparse:<...>` and
`object:type=<...>` are refused with `... is not built`; any other spec is `fatal: invalid filter-spec '<spec>'` (`128`).

- A partial clone records `remote.<name>.promisor = true` and `remote.<name>.partialclonefilter = <spec>` and sets
  `core.repositoryformatversion = 1`. The spec is the default for later fetches from that remote (`--no-filter` fetches
  everything, `--filter` overrides it for one fetch and, like git, does not replace the stored default); `fetch --filter` on a
  complete clone turns it into a partial one. `--refetch` asks again for every object as a fresh clone would, applying the
  filter in effect, without negotiating. Packs received from a promisor remote get a `.promisor` file beside them.
- Objects the clone lacks are fetched from the promisor remote when a command reads them: `checkout`, `switch`,
  `merge`, `diff`, `show`, `log -p`, `blame`, `grep`, `cat-file` and `ls-tree -l` need no flag. Checkout and `switch` ask for all the
  blobs of the files they write in one request; other commands ask object by object (a missing tree brings its subtrees). The
  request is a protocol v2 `fetch` with `want <id>` and `filter blob:none`, so the server must allow filters
  (`uploadpack.allowFilter`), and an unreachable remote fails the command that needed the object. `fetch` and `merge` do
  not download trees or blobs only to check for LFS pointers, so no LFS warning is printed in a partial clone.
- `fsck`, `prune`, `repack` and `gc` treat an object a promisor pack names, or that an object in one names, as present rather
  than missing, and never download. `repack -a` keeps the objects of promisor packs in a pack with a `.promisor` file. A fetch's
  connectivity check follows commits and as many trees as the filter keeps.
- A server that does not advertise `filter` gets no filter: `warning: filtering not recognized by server, ignoring`, a full
  fetch, and the promisor settings are still recorded, as git does. A local-path source ignores `--filter` like `--depth`
  (`warning: --filter is ignored in local clones; use file:// instead.`) and also records the settings; `file://`, ssh and HTTP
  honour it. Combined with `--depth` and the other clone flags it behaves as in git.
- Wire: protocol v2 `fetch` `filter <spec>` (and the v0/v1 `filter` capability and line). The in-process upload-pack for local
  remotes advertises `filter` when `uploadpack.allowFilter` is true and answers `blob:none`, `blob:limit`, `tree:<depth>` and
  `combine:`; objects named in a `want` are always sent. Partial fetches ask for packs without thin deltas.

`crates/pyn-cli/tests/git_partial.rs` compares clones, fetches and the commands above with real git on twin clones (config, refs, the
objects held and the objects `git rev-list --objects --missing=print` reports missing, `.promisor` files, `git fsck`), over ssh,
`file://`, local paths and HTTP, and runs pyn against partial clones git made.

Not done: `sparse:<oid>` and `object:type=` filters, `rev-list --missing=...` (pyn has no `rev-list`), a filter of its own for a
second promisor remote (those are tried in name order), writing `extensions.partialClone` (it is read), `clone
--also-filter-submodules`, and bundles with a `@filter=` capability.
