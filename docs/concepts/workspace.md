---
title: "The .pyn/ folder"
description: "The .pyn/ folder: policy, ignore rules, local config, state and staging in a workspace."
audience: user
---

# The `.pyn/` folder

Everything pyn keeps in a workspace lives in one folder at the workspace root, `.pyn/`, the way a git repository keeps
its files in `.git/`. A developer's project directory stays free of pyn files, and there is one obvious place for
anything related to pyn.

```text
.pyn/
  pyn.toml          the repository's collaboration policy (shared)
  ignore            paths pyn leaves alone (shared)
  ...               any other file the team puts here (shared)
  local_only/       never tracked
    ignore          personal ignore patterns, added to the shared ignore
    config.toml     workspace settings: server, repository, identity
    repo.toml       the repo_tool marker: whether this checkout acts as git or pyn (optional)
    state/          which revision each local file is at, and which branch the workspace is on
    store/          local commits and history (see "The local store")
    staged/         the content of staged files
    cache/          downloaded content
```

The ignore file is `.pyn/ignore`, not a `.pynignore` in the project root.

## Shared and local files

The place of a file in `.pyn/` says what it is. Everything directly in it, or in a folder of its own, is shared: an ordinary
file of the repository that is added, committed, pushed, cloned and switched like any other. `local_only/` belongs to one
machine and is never part of a commit.

| Path | Committed | For |
| --- | --- | --- |
| `.pyn/pyn.toml` | yes | [the policy](#the-policy-file) |
| `.pyn/ignore` | yes | [the ignore rules](#the-ignore-file) |
| `.pyn/CODEOWNERS` | yes | planned: code owners |
| `.pyn/templates/` | yes | planned: issue and pull request templates |
| `.pyn/pipelines/` | yes | planned: pipelines |
| `.pyn/hooks/` | yes | planned: shared hooks; PYN runs nothing from this folder |
| any other file in `.pyn/` | yes | kept and shown like any file, with no meaning to PYN |
| `.pyn/local_only/` | never | settings, state, local history, cache, personal ignore rules |

The planned names have no effect yet: PYN keeps such a file as it keeps any other.

The files a person edits are those directly in `.pyn/`. Those in `local_only/` are written by PYN: change settings with
`pyn config`, and leave the rest alone (only the [personal ignore file](#personal-ignore) is meant to be edited by hand).

- The [ignore rules](#the-ignore-file) apply in `.pyn/` as elsewhere, so a line `.DS_Store` in `.pyn/ignore` hides one there too.
- `.pyn/local_only` is local state at every depth, `sub/.pyn/local_only` as much as the one at the root, and reserved in
  every spelling that names the same folder on some disk: another case, ignorable Unicode characters, trailing dots or
  spaces, a Windows short name (`PYN~1`, `LOCAL_~1`). `pyn add`, `commit` and `stash` never take a file from it, no
  command writes one there from a commit or a server, and the server refuses a write that has one
  ([path rules](pyn-toml.md#path-rules-for-new-writes)). As git lets no commit hold a `.git` folder, no commit holds a
  place pyn takes its settings from. A history that already holds such a path never blocks anyone and never loses it: it
  still clones, switches, pulls, shows and diffs, the path is only never written to the work tree (the message names it,
  and status does not call it deleted), and every commit, amend, merge, rebase, cherry-pick, revert, stash and reset keeps
  it as git keeps a path it was not asked to change. Adding or changing one is refused (by `pyn add`, by the server and by a
  push of a git repository's commits); removing one always works: `pyn rm <path>` (in a git repository `pyn rm --cached
  <path>`) and a commit, on the client and on the server, by push or by changeset.
- A folder `.pyn` with no `local_only/` in it, such as `sub/.pyn/ignore` from a commit, is a folder of the repository and
  not a workspace: a command run in `sub/` belongs to the workspace above. `PYN_DIR` names a workspace directly.
- A folder unpacked from an archive that brings its own `.pyn/local_only/` is outside this: it is a workspace of its own,
  as a `.git` unpacked from an archive is a repository.
- `pyn.toml` and `ignore` are read by name, so only those exact spellings are accepted (`.pyn/PYN.toml` is refused), and
  each has to be a regular file, not a folder or a link: `pyn add` and `commit` refuse a link there, and so does the server
  for every write. History that already holds one still clones.
- If `.pyn` itself is a link to a folder in the work tree, that folder's `local_only/` is still local state: no command stages
  it or writes into it. A link a person made and did not commit keeps working, at the root or deeper, and is never added.
  A `.pyn` recorded as a link, in any spelling and at any depth, is refused by `pyn add` and `commit` and by the server on
  every write, as a link could stand for a tracked folder's `local_only/`. History that already holds one is treated as
  local state is: the link is never written, and a commit keeps it until `pyn rm <path>` takes it out.
- Files pyn keeps in `local_only/` (settings, the state folder, the lock) are never written through a link that is inside
  `local_only/`: a command that would stops and names the link. `.pyn` and `local_only` themselves may be links a person made.
- A link elsewhere that leads to a file in `.pyn/` is fine: after `ln -s .pyn/ignore .pynignore` the link is committed as a
  link, and an edit through it reaches the real file. The other way round is not: `.pyn/ignore` and `.pyn/pyn.toml` have to
  be the real files ([symbolic links](#symbolic-links)).

## Overriding settings

The defaults are all under `.pyn/`, and every setting and location can be overridden. The first of these that has a value
wins:

1. command-line flags
2. environment variables (`PYN_*`)
3. the workspace configuration, `.pyn/local_only/config.toml` (its `server`, `editor` and `allow_plaintext` only once
   [approved](#approving-what-a-folder-asks-for))
4. the user configuration, `~/.config/pyn/config.toml` (`$XDG_CONFIG_HOME/pyn/config.toml` when set, `%APPDATA%\pyn\config.toml` on Windows)
5. built-in defaults

`pyn config get`, `pyn config set` and `pyn config unset` read, write and remove settings, with `--local` for the
workspace and `--global` for the user, like `git config`. `PYN_DIR` relocates the whole folder, and individual files such
as the ignore file can be pointed elsewhere.

A settings file is replaced whole, so an interrupted command leaves the old one. A workspace whose `config.toml` does not
parse (a typing error, an unknown setting) is refused with exit `128` and the name of the file, never treated as one with no
settings. Commands that act on your account or your user settings still run
there, and so do `member`, `role`, `webhook`, `invite`, `user add` and `team access` with a typed `--repo`.

## The policy file

The collaboration policy is `.pyn/pyn.toml`, shared like any other file in the folder and described in
[pyn.toml](pyn-toml.md). It is not called `config.toml`, because the server enforces it and a local file cannot override
it, whereas the local settings layer in the order above.

## Starting a repository

`pyn init [<dir>]` creates `.pyn/pyn.toml` (the [starter policy](pyn-toml.md#the-starter-policy)) and `.pyn/local_only/repo.toml` (`repo_tool = "pyn"`) in a folder that is not tracked yet, and refuses one inside a git repository or a pyn workspace.

Like `git init`, it contacts nothing: the result is a complete repository of its own, whether or not a server is set
(`--server`, `PYN_SERVER` or the user setting), and the server is only where it is published later. See the next section.
It becomes a workspace of a repository on a server only when `--repo` names one or the offer to create it there is accepted
(see [git compatibility](git-compatibility.md) for the options that create the repository). With `--repo` and the offer
declined, or with no terminal to answer it, the repository and its server are saved in the workspace settings, so it
stays a workspace of that repository. A folder an older `pyn init`
left with neither, because a server was set, gets its local store at the next command that needs its history.

## Working with no server

A repository that `pyn init` starts with no server needs no server, account or network. Its whole history is in the
[local store](#the-local-store) (`.pyn/local_only/store/`), so commits have the ids they would have on a server. It starts on
the branch `main` (or the name given by `pyn init -b <name>`), which has no commit until the first one (`pyn branch -m <name>` or `pyn switch -c <name>` before that
renames it).

```bash
pyn init notes && cd notes
pyn config --global user.name "Ana Lima"
pyn config --global user.email ana@example.com
pyn add .
pyn commit -m "First version"
```

- **Who a commit is by** is `user.name` and `user.email`: from the repository's own configuration
  (`pyn config user.name ...`, kept in the store), then the user's git configuration (`--global`), then the system's, with
  `GIT_AUTHOR_NAME`, `GIT_COMMITTER_EMAIL` and the other identity variables of git over all of them. Three things git also
  reads are not read yet: `[include]`, `[includeIf]` and the `GIT_CONFIG_COUNT` variables, so an identity set only there
  counts as missing. When the author or the committer is missing, `pyn commit` and every other command that makes a commit
  stop with exit `128` and change nothing; no identity is made up. `pyn commit --author "Name <email>"` needs only the
  committer.
- **What works**: `add`, `rm`, `mv`, `status`, `diff`, `commit` (with `--amend`), `log`, `show`, `branch`, `switch`,
  `checkout`, `merge`, `rebase`, `cherry-pick`, `revert`, `reset`, `restore`, [`stash`](stash.md),
  [`blame`](git/inspection.md#blame-in-a-pyn-workspace), `annotate`, `tag`, `config` and the
  [ignore file](#the-ignore-file), each with the options it has in a server workspace. Nothing is published, so nothing is
  off limits to a rewrite: `rebase`, `reset` and `commit --amend` take any commit, and `rebase` names what to rebase onto.
  `log`, `diff`, `show` and `checkout <branch> -- <path>` also take branch names.
- `pyn restore <path>...` puts files back to the last commit, `--source <commit>` to another one (removing tracked files it
  lacks, as git does), and `--staged` unstages paths. Revision
  numbers (`rN`) are a server's, so there are none here.
- **What needs a server** says so and exits `128`, without asking anything: `push`, `fetch`, `pull`, `update`, `lock`,
  `unlock`, `locks`, `ls`, `get` without `--commit`, `whoami`, `pr`, `issue`, `label`, `audit`, `verify` and the like. With
  `--json` the error has the code `no_server` ([errors](../cli-json.md#errors)). `pyn files` lists the last commit's files
  with the mode `.pyn/pyn.toml` gives each (no locks, no revisions) and `pyn get <path> --commit <commit>` reads a commit
  from the store, also in a linked work tree. With `--repo owner/name` on the command line (`PYN_REPO` does not count)
  the ones that read or lock by path act on that repository of the server you use instead.
- **Exclusive rules** in `.pyn/pyn.toml` are kept and versioned but block nothing: a lock is a server's to grant. No file
  is made read-only, an exclusive file commits like any other, and a merge treats it as a shared one (text by line, a
  binary file changed on both sides as a conflict). `pyn status` shows the declared mode of each file it lists and adds one
  line when one of them is exclusive.
- **Commits nothing leads to.** A commit that `reset`, `commit --amend` or `rebase` leaves behind stays in the store, and the
  [reflog](#the-reflog) names it: `pyn branch <name> HEAD@{1}` brings it back. Leaving a detached commit (for a branch or
  another commit) warns with its id, as git does.
- The store says by itself that the repository has no server. Losing `config.toml` changes nothing; a `config.toml` that
  does not parse or turns `local_store` off is refused, and so is a store that cannot be opened. Only a `repo` setting
  connects the repository, so a server, repository or token set for the user or in the environment is never used for it.
- The `local_store` setting cannot be turned off here, since the store is the only copy of the history. Back the folder up
  like any other work.

### Connecting a server later

Publish it as git does: add the server as the remote `origin`, then push.

```bash
pyn remote add origin https://pyn.example.com/ana/notes
pyn push -u origin main
```

`pyn remote add` only records the server's address, as git records a URL: nothing is contacted, and the repository stays
local, with `pyn status`, `pyn commit` and `pyn log` working, until `pyn push -u origin main` succeeds. It offers to create
the repository on the server (empty, with no policy of its own, so the push brings it; `--create-on-server` and
`--no-create-on-server` answer for it, and with no terminal it does not create). `pyn remote` lists `origin` meanwhile, a
second `remote add origin` is git's `remote origin already exists` (exit 3), `pyn remote set-url origin <url>` changes it,
and `pyn remote remove origin` forgets it. Names
other than `origin`, `-f`, `--mirror`, `-t` and `-m` are refused: [details](git/remotes.md#a-repository-with-no-server). The
same can be done with `pyn config set server <url>` and `pyn config set repo <owner/name>`, which connect it at once.

From then on it is a workspace of that repository, with that server's rules and the account's identity on new commits. The
commits keep their ids. A server takes the first push to a repository with no commits whole, merges, policy changes on
side branches and exclusive files edited many times included (an [import](commits.md#the-first-push-is-an-import)), in one
push. Tags stay local.

Nothing is written before a push has sent a branch, so a push that fails, is refused, is stopped or only deletes leaves the
repository local. If it was connected with `pyn config set repo`, `pyn status` and `pyn commit` fail while the server does
not answer, and until the first push has gone through the way back to working with no server is to remove the setting;
nothing else changes:

```bash
pyn config unset repo
```

After a push or a fetch the store holds commits of the server, and of some of them only the names of the files, not their
content, so `pyn config unset repo` is refused then, as it is in a clone. `pyn config unset <key>` removes any other setting,
like `git config --unset`, with `--global` from the user's settings; one that is not set is exit `5`.

Only `pyn init` makes such a repository (and repairs a folder an older one left without a store). A workspace of a server is never turned into one, whatever its settings say and
whether or not the server answers; and setting a server for your user later leaves this repository as it is.

## In a git repository

In a git repository `.pyn/` holds only pyn's own state, in `local_only/`, and `pyn convert` hides it from git by adding `.pyn/` to
`.git/info/exclude`, so git never sees it. The policy file is not read there: a git repository has no exclusive paths. A shared
file can still be added by name (`pyn add -f .pyn/CODEOWNERS`), as with any ignored file, but nothing in `local_only/`: git has no such rule, so
where git itself staged one, `pyn add`, `commit` and `stash` stop and name it until `pyn rm --cached` takes it out.
Git lets a commit hold `.pyn/local_only/config.toml`, at any depth, and a plain `git clone` writes it. What such a file
asks for counts only once you approved it: see [approving what a folder asks for](#approving-what-a-folder-asks-for).
pyn does not check such a path out or stage it. See
[git compatibility](git/git-home.md) for how pyn tells a git repository from a pyn server workspace.

## Approving what a folder asks for

A `.pyn/local_only/` can arrive in ways pyn cannot tell from one you made: a `git clone`, a submodule, a link, a leftover
from an older checkout, an unpacked archive. Whoever can put a `config.toml` there would decide which server gets your token
and which program runs as your editor. So three of its values count only once you approved that value on this machine:
`server`, `editor` and `allow_plaintext` (approved together with the server it is for). The other settings are not affected.

The store's own configuration, `.pyn/local_only/store/config`, follows the same rule, because git's format can name programs
(editor, hooks, filters, signing, pager, credential and ssh commands) and include other files. Names and emails, what a branch
follows and the store's own format count as they are; any other value counts only once approved. A git repository's own
`.git/config` is trusted as git trusts it, and so are your own git configuration files.

- **What approves.** `pyn clone`, `pyn init`, `pyn login`, `pyn migrate`, `pyn convert --home pyn` and `pyn config set` approve
  the value you gave them, and `pyn config <key> <value>` approves what it writes to the store. A command never approves a
  value it only found in the folder. A server you are signed in to (`credentials.toml`) counts as approved.
- **What needs nothing.** `PYN_SERVER`, `--server`, the editor variables (`GIT_EDITOR`, `PYN_EDITOR`, `VISUAL`, `EDITOR`) and
  your own user settings. With one of them set the folder's value is not used, so nothing is asked.
- **Where it is kept.** `approvals.toml` in your configuration folder (`PYN_CONFIG_DIR`) beside `credentials.toml`, private to
  you like that file, written whole under a lock so that two commands approving at once keep both. An entry holds a kind and a
  value, not a folder, so a workspace can be moved or copied and its [linked work trees](#linked-work-trees) keep working. A
  server is compared in its normal form (`https://Pyn.example/` and `https://pyn.example` are one).
- **What a refusal looks like.** A command that would use a value that is not approved stops before it connects, even without a
  sign-in, and before any program runs. It prints the value, with control characters escaped, and the way out, exits `128`
  (`--json`: the error code `not_approved`) and never waits for an answer, so a script cannot hang on it:

  ```text
  fatal: this folder wants to use the server https://evil.example, which you have not used before
  hint: if you trust it, run `pyn config trust`; if you don't know why it is here, don't
  ```

  The same words name an editor, a plain-`http` allowance or a store setting.
- **What keeps working.** A command that needs none of these values, such as `status`, `log`, `diff` or `commit -m` in a
  repository that contacts no server, runs without any approval. `pyn config list` marks each value that is not approved.
- **`pyn config trust`.** Shows each value this folder asks for that is not approved, with the file it is from, and approves
  those and nothing else.
- **It fails closed.** An approvals file that cannot be read, or a value that cannot be compared, counts as not approved, and
  `pyn config trust` leaves a file it cannot read as it is and says so.

## The `repo_tool` marker

`.pyn/local_only/repo.toml` holds one key, `repo_tool`, with the value `git` or `pyn`:

```toml
repo_tool = "git"
```

It says which tool the checkout acts as. It is local to the checkout and never versioned, so a teammate's checkout of the same
git repository is unaffected. `pyn convert` and `pyn init-git` (which also creates the `.git`, see [git compatibility](git-compatibility.md)) record `git`, and `pyn convert --home git` writes it when it moves a pyn server workspace to a git home, and `pyn convert --home pyn` sets it to `pyn`, after
which pyn's configs and server features apply even though a `.git` remains. A repository created or cloned from a pyn server
needs no marker: absence means `pyn`. A present marker wins over inferring the home from `.git` and the clone's state files,
and an unknown value is an error. The nearest folder that makes a claim decides; the full rule is in
[which home](git/git-home.md#which-home).

## Working in a workspace

`pyn clone <server>/owner/name [dir]` (or `pyn clone owner/name` on the configured server) creates the folder, which defaults to
a folder named after the repository, downloads every file at its head revision (or as of a commit with `--revision`, see [commits](commits.md)), records the repository in
`.pyn/local_only/config.toml`, and records in `.pyn/local_only/state/` which revision each file is at and a hash of its content. After that, commands work from wherever
you are inside the workspace and take paths relative to your current directory.

- **Read-only exclusive files.** Exclusive files are read-only until you hold the lock. `pyn lock` makes the file
  writable; `pyn unlock`, and publishing (`pyn push`, or a `pyn commit` in a workspace that [opted out of local commits](#the-local-store)), make it read-only again. Shared files are
  always writable. A repository can turn
  this default off (`meta.exclusive_read_only = false` in [`pyn.toml`](pyn-toml.md#read-only-default)) and an organization
  can turn it off for its repositories ([organization settings](repositories.md#organization-settings)); the repository's
  setting wins, then the organization's, then on. The client reads the value in force from the server and applies it when it
  makes or lifts the read-only bit (`pyn update`, `pyn status`, `pyn lock`, `pyn commit`, `pyn unlock`, `pyn push`, `pyn switch`, `pyn merge`),
  so changing it makes the next `pyn update` or `pyn status` rewrite the bit on the exclusive files you do not lock. With no
  server to ask, the work tree's own `.pyn/pyn.toml` decides. `pyn status --json` carries it as `exclusive_read_only`. The read-only bit is a
  courtesy and not the guarantee (anyone can `chmod` the file); the server still publishes an exclusive path only for the
  account that holds its lock. To start before taking the lock, `pyn edit <path>...` (files or folders) makes the exclusive files writable
  without taking one. When the server answers within 3 seconds and someone else holds one of the files, it names the
  holder and asks first (`--yes` skips the question; when stdin and stderr are not terminals it refuses and names `--yes`); when the server does not
  answer in that time it goes on as without one. It says the lock is needed to publish.
- **No base revisions to remember.** `lock` and `commit` use the revision the workspace has. If the server has moved on
  and the local copy is unchanged (tracked, on disk, not staged, not in a local commit), `pyn lock` takes the lock on the
  branch's head revision and then writes that revision over the copy, writable, in one step: the lock is granted against the
  revision it writes, so nobody can commit a newer one in between. Outside a workspace there is no
  local copy to be stale, so `pyn lock` takes the lock on the branch's head revision unless `--base` names one.
- **A copy edited on an older revision.** Exclusive files can be changed without the lock (`pyn edit`), and `pyn update`
  and `pyn pull` still bring every unchanged exclusive file to the head, lock or no lock; the lock guards only publishing.
  When the server has moved on and the copy has changes (on disk or staged, not in a local commit), `pyn lock` still takes
  the lock on the head revision, so nobody else publishes meanwhile, and leaves the changes in place. The copy is then an
  edit of an older revision: the workspace records the path, the revision the edit builds on and the head the lock was
  taken at in `.pyn/local_only/state/needs_resolve.toml`, and `pyn commit` (every form) and `pyn push` refuse the path, exit
  `128`, until one side is kept. A server of an earlier release, restored from a backup, gives revision numbers out again, so
  a copy can have the number of the head and other content. `pyn lock` compares both: it writes the head over such a copy when it has no
  changes, and otherwise records it as based on no revision (0), which needs one side kept too; `pyn stash` of the file
  waits for that as well. A binary file cannot be merged, so resolving it means choosing:
  - `pyn lock --keep-mine <path>` keeps the changes as an edit of the head: the copy is recorded at the head revision,
    still modified, and the next commit publishes it as the revision after the head.
  - `pyn lock --take-theirs <path>` moves the copy to `<path>.mine` (refused if that file exists), takes it out of the
    staged changes and writes the head revision in its place, writable under the lock. The command, and `set_aside` with
    `--json`, name the file it wrote.

  On a terminal `pyn lock` asks which side to keep (`m`, `t`, or `l` to decide later); otherwise, and always with `--json`,
  it reports the path as needing a resolve and exits `0`, since the lock was granted. Running `pyn lock` with either flag
  later renews the lock at the head and resolves. `pyn status` shows the path as `needs resolve: edited on rN, locked at
  rM` (`no server revision` instead of `rN` for a copy based on none), with a line under the counts. The mark lapses by
  itself once the copy is recorded at another revision (an update after the changes are undone, for example). In a
  workspace without local commits, `pyn commit <path> --base N` and `--file` are left to the server, which refuses a stale
  base. `--base` also takes a commit id (`pyn commit <path> --file <file> --base <commit>`), which is how a copy of a
  shared file names its version outside a workspace. A path changed in a local commit is not part of this: see
  [Local commits](#local-commits).
- **A file that is newer than the branch.** `pyn lock` and `pyn update <path>` bring in a newer revision without moving the
  local branch. The workspace records which revision such an exclusive file was taken at; it is no local change.
  `pyn switch`, `pyn stash`, `pyn merge`, `pyn rebase` and the `--abort` of a pull, merge or rebase carry it along, and an edit
  on top of it too, as git carries a local change. `pyn reset` leaves it at its revision too, unless the target has a later
  version or one made apart, which it then goes by; `--hard` discards only the edit. A shared file that differs from `HEAD`
  this way is always a newer one (see [`pyn update`](#working-in-a-workspace) below), and `pyn stash` keeps it as it is. A
  later version in the target, one that builds on the file taken, replaces it as an update does; with an edit on top the
  command is refused, as in git. Revision numbers are given across all branches, so a higher one is not always the later
  version: where the target's version was made apart from the one taken, as on two branches, the command is refused, changes
  nothing and names the `pyn update --revision <commit> <path>` that puts the branch's own version back. `pyn pull` takes
  the version of the branch it pulls, and `pyn status` shows the file as `behind` until then. If the branch deleted the file
  while you hold its lock, the pull is refused and names the same command.
  Which revisions a taken file builds on is asked from the server once, when the file is taken, and kept in
  `.pyn/local_only/state/lines.json`, which can be deleted. An answer counts only while the
  server still has the same content under that number: one restored from a backup gives numbers out again. `pyn switch --force` takes the target's version. `pyn update --revision <commit> <path>` also works on a
  branch that follows none and on a detached HEAD.
- **A file that was exclusive and is now shared.** A copy taken at an older revision while the path was exclusive, and
  changed, is not committed over the newer version under `HEAD`. Copy the changes aside, run `pyn checkout HEAD -- <path>`
  and make them to that one. A version with no number is older when the file's history under `HEAD` has had that content.
- **Branches.** A workspace is on one [branch](branches.md), the repository's default branch at the time of the clone until
  `pyn switch` or `pyn checkout` changes it, and every
  command works on that branch. `pyn status` starts with `On branch <name>`.
- **`pyn status`** prints a table of what differs, one row per file, with the columns `MODE`, `REV`, `STAGED`, `STATE`,
  `LOCK` and `PATH`, then a one-line summary of counts (staged, modified, behind, new, untracked, locked by you, locked by
  others). `STAGED` is `added`, `modified` or `deleted` for a path in the staging index and `-` otherwise. `STATE`
  is `modified` (an edit after what was staged, or since the last update when nothing is staged), `deleted locally` (a deletion not staged yet), `behind (head rN)`, `new` (on the server, not downloaded yet),
  `untracked`, `needs resolve` (see above), or `clean` for a file that is only listed because it is locked. `LOCK` shows the holder (`you` for your
  own locks) and the time left, for example `alice · 7h 59m`. A path that is locked but has no revision yet shows
  `locked, not checked in yet`; `pyn update` has nothing to fetch for it. `REV` is the server's revision the copy builds on,
  also for a file that a local commit changed. An exclusive file is `behind` when the server has a newer revision than that; a shared one when the server's content or file mode differs from the copy's, or, for a path committed locally, from what the server commits under `HEAD` hold. On a branch that follows none, no shared file is `behind`. Clean, unlocked files are left out, and a
  workspace with no differences and no locks prints `everything is up to date`.
  A staged rename is one row, as in git: `STAGED` says `renamed`, `PATH` `old -> new`, and `MODE`, `REV`, `STATE` and
  `LOCK` keep what applies to either name ([short format](git/log-and-status.md#the-short-status-format)).
  Files that are one where case or Unicode form is ignored are listed after it, even when clean
  ([paths that name one file](pyn-toml.md#paths-that-name-one-file)).
- **Exclusive work offline.** `pyn add` and `pyn commit` accept an exclusive path without the lock and print a note per path:
  `<path> is locked by <holder>; your change cannot be pushed or merged with their version`, or, when nobody holds it,
  `<path> needs its lock before it can be pushed: pyn lock <path>`. In the first case `pyn commit` also says how to
  [take the file out of the commit](../troubleshooting.md#a-commit-holds-a-file-someone-else-has-locked). Restoring
  a file and `lockable` files in a git repository say the same. A new file needs no lock
  ([new files](enforcement.md#new-files-need-no-lock)). A file a local commit changed that the server has since deleted
  is not new, and keeping it needs the lock. Neither is a file added at a path the branch deleted earlier: `pyn push` is
  refused until you run `pyn lock <path>`, although `pyn status` does not mark it beforehand. `pyn status` marks a file that needs one: `STATE` says
  `needs lock to push`, or `push blocked: locked by <owner>` when someone else holds it, and a line under the counts says how
  many files `pyn push` will refuse. A lock held by you shows nothing. See [Local commits](#local-commits).
- **`pyn update`** downloads new and newer files and removes those the server deleted. `pyn pull` does the same after its
  fetch. The whole change is planned first, and nothing is overwritten without a word:
  - A shared file with a local change (staged or not) that the server also changed or deleted, or an untracked file where a
    shared one goes, stops the command before anything changes, as in git: exit status 1, the files named.
  - An exclusive file in the same position is skipped by `pyn update`, which says so, and its commit is refused until one
    side is kept with `pyn lock --keep-mine <path>` or `--take-theirs <path>`. `pyn pull` in a workspace with local commits
    refuses instead and names the same two commands, since it would move the branch past the file. While somebody else
    holds the lock, or once the file was deleted on the server, neither command can work: copy yours aside and put the file
    back with `pyn checkout --yes -- <path>`, or move an untracked one away.
  - No obstacle are an untracked or staged file that already has the incoming content (git refuses the untracked one: a
    deliberate difference, since nothing is lost), an ignored file where a shared one goes, which is overwritten as in git,
    and a local change to a file whose content on the server is still the one it was made on, which stays in place.
  - Each file is looked at again right before it is replaced. One that changed in the meantime, say during a long download,
    is left alone and the command ends there with exit status 1; the files before it are up to date and the branch has not
    moved.

  With paths, `pyn update <path>...` brings only those files. The local branch then moves to the server's commit only once no
  shared file is behind it, so a push of commits made before that asks for a `pyn pull` first.
  `--revision <commit>` brings the workspace to a past (or newer) commit instead, and `pyn status --revision <commit>` compares
  with it; `pyn diff` shows the changes themselves. See [commits](commits.md).
  - With the [local store](#the-local-store), shared files come only from a commit that contains every server commit
    `HEAD` builds on. This goes for `--revision` and for a plain `pyn update`, whose commit is the head of the branch
    followed: after `pyn merge origin/main` on another branch, say, that branch's own head is older until the merge is
    pushed. Otherwise the command changes no file, exits `1` and names the files, the commits that would be left out and
    the commands that take the older copy on purpose, `pyn checkout <commit> -- <path>` (`pyn rm -- <path>` for a file that
    commit does not have). Committing that undoes the newer changes, as in git. A file is shared or exclusive as it is
    now, not as it was at the older commit; exclusive files can still be brought to any commit. Without the local store
    there is no such check.
- **File modes and symbolic links.** The executable bit (`100755`) and symbolic links (`120000`) are tracked as in git (see
  [Symbolic links](#symbolic-links)).
  `pyn commit` records a file's mode with its content; a symbolic link is committed as its target path and is never
  followed. `pyn clone` and `pyn update` recreate both (on systems with an executable bit and symlinks), and a mode change
  alone shows as `modified` in `pyn status` and as `old mode`/`new mode` in `pyn diff`. The mode is stored with each
  revision and in `.pyn/local_only/state/files.toml` (`file_mode`).
- **`pyn add`, `pyn commit`** stage changes and record them as one commit; see [Staging](#staging). **`pyn commit <path>...`**
  records the named paths as they are on disk, as [Committing named paths](#committing-named-paths) says. Neither publishes:
  `pyn push` does.

## One command at a time

A command that changes what the workspace records (`add`, `rm`, `mv`, `commit`, `restore`, `checkout`, `switch`, `merge`,
`rebase`, `cherry-pick`, `revert`, `reset`, `pull`, `update`, `migrate`, `convert --home git`, and the forms of `stash`, `branch`,
`tag`, `reflog` and `config set` that write) runs alone in its workspace, as git keeps others out with `index.lock`. Another one started meanwhile waits for a
second, then changes nothing and fails with exit `128`:

```text
fatal: nothing was changed: `pyn pull` (process 4711) is changing this workspace; run the command again when it has ended
```

Commands that only read, such as `status`, `diff` and `log`, always run. So do `fetch`, `push`, `lock` and `unlock`, which
wait for their turn only to record a result; a conversion keeps `fetch` and `push` out too, as it removes the store. Two differences from git:

- The system holds the lock for the running process (on `.pyn/local_only/state/workspace.lock`) and lets go of it when the process
  ends, however it ends. The file may stay; it means nothing by itself and never has to be removed. The lock files of branches that a killed command left in the store are removed by the next
  command that changes the workspace, once they are two seconds old and no fetch or push is running, nor a command in another [work tree](#linked-work-trees). The same command removes the `.pyn-new-<process>-<n>` files a killed one left beside the files it was writing: each command lists its new files in `state/new-files/`, so no walk of the tree is needed, and only the files of a command that no longer runs, in this tree alone, are removed. A line of that list names only an
  ordinary path to a plain file called like a new file: nothing outside the tree, nothing in `.pyn/` and nothing reached
  through a symbolic link is touched. A file is listed just before the command makes it, and only under a name that is free, so a file of yours with
  such a name is never taken for one. On a disk that has no
  locks, such as some network shares, the file `state/workspace.lock.held` stands in for one, and the message names it, since
  a killed command leaves it behind. There the list of a command that was killed counts as left behind only once it is 24
  hours old, so its new files stay that long.
- `pyn commit` and an interactive rebase keep the lock while the editor is open. The commands an `exec` line of a rebase
  runs are not kept out.

A command that is killed loses no edit, staged change or commit. What the next one does:

- A killed `switch`, `merge` or `pull` can leave files already brought in, which the same command then lists as local
  changes; as in git, put them back with `pyn checkout -- <path>` and run it again. Where `status` shows files as behind,
  `pyn update` brings them in.
- A `commit` killed after it was made leaves its changes shown as staged; `pyn commit` then says there is nothing to
  commit and clears them. Without the [local store](#the-local-store) it says that the server already has the changes,
  and `pyn update` clears them. `pyn push` in place of that second `pyn commit` sends the commit that was made.
- A `push` killed after the server took the commits ends with `Everything up-to-date` when run again. It can name a lock
  file of a ref to remove, as git does.
- Temporary files left in `.pyn/local_only/` are removed by the next command that changes the workspace.

The files in `.pyn/local_only/` are written whole and renamed into place, so an interrupted command leaves the old or the new
one. One that is damaged all the same is dealt with as follows:

| File | What happens |
| --- | --- |
| `state/files.toml` | Rebuilt from the last commit, or the merge in progress, with a warning. A file that is as an older commit has it is recorded at that revision. An edited exclusive file that had an older revision is marked as [needing a resolve](#working-in-a-workspace), since nothing says which one the edit builds on. While another command has the workspace, one that only reads goes by a rebuilt record and does not write it. A workspace that [keeps no local commits](#the-local-store) has nothing to rebuild it from, and the message says to clone again. |
| `state/branch` | The branch is the one the store's `HEAD` is on. |
| `config.toml`, `state/index.toml`, `state/merge.toml` and the others | The command stops, names the file and says what to do. The files in the working tree are not touched. |

## Symbolic links

A symbolic link is tracked as in git: what pyn stores is the path the link points to, never the file behind it. A link with
mode `120000` holds its target as its content, and nothing on the other end is read when it is added, committed or compared.
Changing the file a link points to therefore does not show up as a change to the link; changing the link's target does.

A link may point anywhere, as in git: a file beside it, a folder above the workspace, or an absolute path. What it points to
is not checked when the link is stored; only a target that no disk can hold (empty, with a NUL byte, or of 4096 bytes and
more) is refused. A link with an absolute target, or one that leads out of the workspace, is still just a path: `pyn clone`,
`pyn update`, a pull, a switch or a stash makes the link, and on a computer where that target exists it resolves; one without
it has a link that points nowhere until the target is there again. This is why links in a repository are best kept relative
to the workspace. What is behind a link is not part of the workspace, as in git: `pyn add link/file` is refused. The files of a
tracked folder that was replaced by a link are deleted files; [a git repository](git/files.md) works the same way, and there
`pyn stash` is refused until that is committed or undone, as in git.

pyn never writes, renames or deletes anything through a link. A path whose folder on the way is a link is refused before
anything changes, with an error such as:

```text
refusing to write through /home/ana/game/linked/Source: it is a symbolic link
```

Here `linked` is a link to a folder and a command was about to write `linked/Source/...`. Nothing outside the workspace was
touched. To go ahead, move the link away, or point the command at the real folder instead of the link. A file that is itself
a link is not a folder on the way: when a new version of that path arrives it is replaced (the link is removed and the file
written), so the file the link pointed to keeps its old content.

A virtual environment, `.venv`, is the everyday example. It is full of links (`bin/python`, for one, points at the interpreter
it was made from, often an absolute path), and they are saved and restored like any other link: `pyn stash -u` keeps them and
`pyn stash pop` puts them back. A `.venv` is regenerable and machine-specific, so it usually belongs in [`.pyn/ignore`](#the-ignore-file)
rather than in the repository; then pyn does not list it as untracked or stash it.

On Windows, where symlinks need a privilege, a link is written as a plain file that holds its target, as git with
`core.symlinks = false` does. Everything above still holds for how the link is stored and compared; only the form on disk is a
file.

Two files under `.pyn/` are never followed when they are links: [`.pyn/pyn.toml`](#the-policy-file) and [`.pyn/ignore`](#the-ignore-file).
A `.pyn/ignore` that is not a regular file holds no rules (a command that meets one warns), and the policy has to be the real
file. The personal `.pyn/local_only/ignore` may be a link.

## Staging

Shared files follow git (decision #245, issue #253): `pyn add <path>...` stages a file, a folder or `.`, and `pyn commit -m
<message>` records everything staged as **one** commit, which can span many files and reaches the server whole at
`pyn push` (all paths succeed or none do). `-u` and `--update` stage only files already tracked, `-A` and `--all` also take new ones (with
no path, from the whole workspace), `-n` and `--dry-run` list what would be staged, `-v` prints each path, and `-f` stages
files `.pyn/ignore` hides, which are otherwise refused with exit status `1`. `pyn commit -a` (and `-am "message"`) stages every
changed tracked file first, deletions included; new files are not included. `pyn commit -u` (a pyn extension: git's `commit -u` is `--untracked-files`) stages the untracked files `.pyn/ignore` does not hide, and `-uam "message"` stages new, modified and deleted files and commits; exclusive paths still need your lock. Without `-m` or `-F`, `pyn commit` opens [the editor](#the-editor) on `.pyn/local_only/COMMIT_EDITMSG`, which lists the staged changes in `#` lines; those lines are dropped, and a message that is empty after that (also one given with `-m` or `-F`) aborts the commit. `pyn restore --staged <path>...` or `pyn reset <path>...` takes paths out of the staged set and
leaves the files alone. `pyn diff --cached` shows what is staged against the last commit, and `pyn diff` shows the edits made
since. A tracked file that was deleted is staged as a removal (`add <path>`, `add -u`, `commit -a`; `-n` prints `remove '<path>'`),
and `pyn commit` records it with the rest; the path leaves the workspace's state at `pyn push`. Without local commits the
commit goes to the server as a deletion in the changeset, prints `<path> was deleted at revision N` and the workspace stops
tracking the path. `pyn diff --cached` shows it as a deleted file. Deleting an exclusive file is published like
changing one, only with the lock held, and publishing consumes the lock. A new file that was staged and is gone again leaves
the staging index with the next `add` that covers it, and a file staged where a folder was takes the place of everything
staged or tracked below it (and the other way round), as in git. `pyn update` removes a file the server deleted when the
workspace has no changes to it, and reports it as skipped when it has. See [deleting a path](README.md#deleting-a-path).

Exclusive files are different only where they are published. `pyn add` stages an exclusive path without
its lock and prints a note naming `pyn lock <path>`; the lock is what publishing a change needs. Lock, edit, commit stays the
exclusive flow, and publishing releases the lock. A new file is added without one. The commit is local and the lock is
checked at `pyn push`; a workspace without local commits publishes on `commit`, so there `commit` (and `commit -a`) refuses
an exclusive path you do not hold, naming `pyn lock <path>`. The server enforces the lock either way, and `pyn rm` and
`pyn mv` still ask for it up front.

### Committing named paths

`pyn commit <path>... -m <message>` records one local commit of just those paths as they are on disk, as `git commit <path>`
does: other staged changes stay staged. A path may be a file, a folder or a [pathspec](git/files.md), and it must be
tracked or staged, so `pyn add` a new file first. A deleted file is committed as a removal. The rules of the staged form
apply: the lock note, the refusal of an [exclusive copy edited on an older revision](#working-in-a-workspace), no partial
commit during a merge, the editor without `-m`, `--author`, `--date` and `--amend` (the tip plus the named paths). `-a` and
`-u` cannot be combined with paths. `--file` and `--base` send content straight to the server, so a workspace with local
commits refuses them (exit `129`), as it does a path under `.pyn/local_only/`. Outside a workspace, one path with
`--file <file>` uploads and publishes.

`add` copies the file's content aside when it stages it, so an edit made afterwards stays unstaged and the commit sends what
was staged. The staging index is `.pyn/local_only/state/index.toml`:

```toml
version = 1

[entries."Source/a.cpp"]
hash = "<blob id of the staged content>"
file_mode = "regular"          # regular, executable or symlink
base_revision = 3              # the revision the workspace was at; the commit is rejected if the server moved on
base_commit = "<commit id>"    # shared files: a commit holding that revision's content, when known
```

A commit straight to the server names that commit for a shared file, so the file is stale only if its content or mode
differs on the branch: a change made and then undone is not. The workspace state records the commit after a commit of its
own; for a file without one (also in a workspace from an older pyn) the head of the branch is named while it still holds
what the copy was built on.

and the staged content is `.pyn/local_only/staged/<blob id>` (a symbolic link's target for a link). Both live in
`local_only/`, so they are never shared; an empty index has no file, and committing or unstaging removes content nothing
refers to. `pyn update` refuses over a staged shared file that the server changed, and skips a staged exclusive one. An index in a newer version than this pyn understands is refused.

## Merging

`pyn merge <branch>` merges into the workspace's branch ([merging](merging.md) has the rules). A merge that fast-forwards or merges
cleanly is done when the command returns, and the workspace follows it. A merge with conflicts, or one stopped with
`--no-commit`, is **in progress** until `pyn commit` concludes it or `pyn merge --abort` gives it up. With local commits the
merge and its commit are local until `pyn push` ([merging](merging.md#merges-in-a-workspace-with-local-commits)); without
them the server makes it.

Files the merge deletes leave the working tree with the rest of the merge: `status` shows them as removed while it is in
progress, and `--abort` brings them back; if a new file has taken the place of one, the abort is refused and nothing changes
until it is moved away. A merge that would delete a file with local changes is refused. Against a server
that does not list removals, a merge in progress keeps those files until it is committed, and a merge commit keeps an edited one
and names it.

While a merge is in progress:

- The files that merged cleanly are in the working tree, text conflicts are in it with diff3 markers (`<<<<<<< HEAD`,
  `||||||| base`, `=======`, `>>>>>>> <branch>`), and a binary conflict or a conflict on an exclusive path leaves our version in the
  file. `pyn checkout --ours -- <path>` and `--theirs` put either side's version in the file.
- `pyn status` says `You have unmerged paths`, and its `STATE` column says `unmerged (both modified)` (or `both added`, `deleted
  on one side`, `converted to exclusive`) for each path still to resolve, and `merged` for the paths that merged cleanly.
- `pyn add <path>` marks a conflicted path resolved by staging what is in the file, even when it still equals our version, and warns
  if conflict markers remain. An exclusive path does not need its lock to be staged, only to be concluded with a new revision
  (a diverged path always needs one; the server asks, and the message names `pyn lock --base N <path>`).
- `pyn commit` (with or without `-m`) concludes the merge once every conflicted path is staged. Anything else staged must be a
  path of the merge. A partial `pyn commit <path>`, `pyn merge`, `pyn switch` and `pyn update` are refused.

A `pyn pull` that stops on conflicts in a workspace with local commits is in progress the same way, concluded with `pyn commit` or
`pyn pull --continue` and given up with `pyn pull --abort` (or `pyn merge --abort`); see
[conflicts in a pull](commits.md#conflicts-in-a-pull).

The record is `.pyn/local_only/state/merge.toml`:

```toml
version = 1
branch = "main"                  # the branch being merged into
source = "feature"               # what was typed; the commit it named is source_commit
source_commit = "<commit id>"
target_commit = "<commit id>"    # the branch's head when the merge started; a server merge fails with merge_stale if it moved
message = "Merge branch 'feature' into main"

[paths."Source/a.cpp"]
mode = "shared"
conflict = "both modified"       # absent for a path that merged cleanly
[paths."Source/a.cpp".ours]
revision = 3
file_mode = "100644"
```

A merge made locally records further fields of its own. Nothing is sent to the server before the merge is concluded (with
local commits, before `pyn push`), so aborting changes nothing there.

## Listing output

Every command that lists things (`status`, `locks`, `files`, `ls`, `log`, `audit`, `summary`, `repo list`, `repo explore`, `key list`,
`invite list`, `token list`, `member list`, `role list`, `config list`) prints one aligned table with a header row and
no colour. Columns are separated by two spaces and fixed-width columns come first; the column that grows most (path,
message, detail) comes last and is not padded, so a long value never pushes the others around. A cell with nothing to
show is `-`, and an empty list prints a short sentence such as `no locks` instead of a bare header. Scripts should read
columns by position from the header rather than split on tabs; revisions are written `rN`.

Dates and times follow one format everywhere the CLI prints them, in tables and in messages. The server sends UTC; the
CLI converts to the operating system's timezone (set `TZ` to override it). A date is `Mon DD YYYY` with a three-letter
month (`Jun 09 2026`), a time is `HH:MM` on a 24-hour clock with no seconds or fractions, and a timestamp is both
(`Jun 09 2026 14:05`). A raw UTC timestamp inside a server message, such as the end of a lock in "locked by alice until
...", is rewritten the same way. The time left on a lock stays relative (`7h 59m`).

## The ignore file

`.pyn/ignore` lists paths that PYN should not report as untracked or add by itself. It follows
[gitignore](https://git-scm.com/docs/gitignore) matching, as the one ignore file at the workspace root: one pattern per
line with `#` for comments, `!` to include a path again (the last matching line wins), a trailing `/` for folders only,
a pattern without a `/` (`*.log`) at any depth, one with a `/` (`Saved/cache.bin`) from the root, and `*`, `?`, `[abc]`
and `**`, where only `**` crosses folders. Nothing inside an ignored folder can be included again. On a disk that ignores
case, matching does too. The file is shared like the rest of `.pyn/`, so a team keeps one list. As git does with a
`.gitignore`, PYN does not follow a symbolic link here: a `.pyn/ignore` that is not a regular file holds no rules, and a
command that meets one warns. The personal file below may be a link.

`pyn add` and `pyn commit` leave out ignored files; naming an ignored file or folder is refused without `-f`. A file the
repository already tracks stays tracked and its changes show, whatever the rules say. A `.git` folder is never listed.
`.gitignore` files are not read in a pyn workspace;
[moving a git repository](git/git-home.md#moving-to-a-pyn-server) writes their rules to `.pyn/ignore`.

### Personal ignore

`.pyn/local_only/ignore` has the same syntax and is for exclusions that are yours alone, as `.git/info/exclude` is in
git. `.pyn/ignore` takes precedence: a line there, `!` or not, decides a path it matches, and the personal file decides the
rest. It is never versioned or pushed and affects only that workspace. `.pyn/local_only/` itself is always ignored and
never needs an entry.

The split elsewhere in `.pyn/` follows the same rule: the policy (`pyn.toml`), the shared ignore and any other file there are
repository content, while `config.toml`, `state/` and `cache/` are per-machine and live only in `local_only/`.

## Submodules

A history moved from git can hold [submodule entries](commits.md#submodule-entries). A workspace keeps them and does not
work with them ([#2560](https://github.com/avalon-initiative/pyn/issues/2560)): as after `git clone` without
`--recurse-submodules`, each has an empty folder.

- `clone`, `switch`, `pull`, `reset`, `merge` and `worktree add` make the folder, and remove it where the commit has no
  submodule; one that is not empty stays, with git's warning.
- What is in the folder is not the workspace's: `status` does not list it, and `add` refuses it
  (`Pathspec '<path>' is in submodule '<folder>'`).
- `worktree remove` without `--force` refuses a work tree with anything in a submodule folder. git refuses only a
  repository there and deletes plain files; nothing else holds them.
- `diff`, `show` and `log` print `Subproject commit <id>`, and `ls` lists the entry as `submodule` with the commit id.
- A [merge](merging.md#submodules) takes the side that changed the entry. A local merge or `pull` where both sides
  changed it is refused; merge those branches with git.

A workspace with local commits off (`--no-local-store`, or `local_store = false`) has no tree to read them from: it
clones without the empty folders, and `diff` of two commits leaves submodules out. Files put where a submodule belongs
are not told apart there: `status` lists them, `add -A` stages them, and `commit` then refuses.

## Paths written to the work tree

Every command that writes, removes or renames a file in a workspace checks the whole set of paths first and, if any is
refused, stops with an error that names it and changes nothing. A path is refused when it is empty or has an empty, `.` or `..` component,
is absolute or starts with a drive or share prefix, contains a backslash or a control character, has more than 1024 components or 4096
bytes, has a component of `.git`, is in `.pyn/local_only/`, or is another spelling of `.pyn`, `.pyn/pyn.toml` or `.pyn/ignore`.
Names are compared case-insensitively and after the folding that macOS and Windows apply (ignorable Unicode characters, short
names such as `git~1`, trailing dots and spaces), and those Linux applies on a disk that ignores case. On Windows, device names such as `con` and the characters `: < > " | ? *` are refused
too. The same check applies in a git repository.

A command also refuses, before changing anything, a set holding two paths that would be one file on its disk, and names
both: Unicode composed and decomposed forms on every disk, and names that differ only by case on a disk that ignores case.
A workspace finds that out once with a probe file and keeps the answer in `.pyn/local_only/state/`; a git repository uses
`core.ignorecase`. On a case-sensitive disk both case variants are written.

On a disk that ignores case, a file or folder that a teammate renamed only in case (`Arena.txt` to `arena.txt`) is renamed
here too, and untracked files in such a folder move along. An edit, staged or not, of the file under its old name stops that
like any other incoming change, or makes `pyn update` skip an exclusive file. When your local commits changed the file under its old
name, `pyn pull` merges them into the new name, as git does; `pyn update` leaves the file under its old name. `pyn pull --rebase`,
`pyn merge`, `pyn cherry-pick` and `pyn revert` do the same across a rename of only the case, whichever side made it: the other
side's change follows the file to its new name. `pyn mv Arena.txt arena.txt` renames a file to another case of its own name,
as `git mv` does, `pyn status` shows one rename and `pyn add` takes the file under the new name, whichever case the disk keeps.
`pyn lock arena.txt` before the rename arrived keeps your copy of `Arena.txt` as an edit of the new path with `--keep-mine`.

A workspace never writes through a symbolic link. A command stops when a folder above a path is a link or a file, and a file
that is a link where a new version arrives is replaced rather than followed. Links themselves are made as git makes them,
wherever they point: to an absolute path, out of the workspace, or to nothing. Only a target that no disk can hold (empty, with a NUL byte, or
of 4096 bytes and more) is refused. A `.pyn/pyn.toml` that is a link is not read in the workspace, like a linked `.pyn/ignore`. The same holds in a git repository.

What is behind a link is not part of the workspace, as in git: `pyn add link/file` is refused. In a pyn workspace, `pyn rm` and
`pyn mv` differ from git on purpose. When a tracked folder was replaced by a link, git removes or moves the file behind it; `pyn` refuses
and leaves that file alone. [Symbolic links](#symbolic-links) has the details.

## Settings

`pyn config get|set|list` reads and writes settings (`pyn config init` runs the first-run prompt). There are eight: `server`, `user` (the development
identity), `repo` (`owner/name`, set by `pyn clone`), `local_store` (`true` or `false`, see [the local store](#the-local-store)), `editor` (see [the editor](#the-editor)), `email` (the author email of [local commits](#local-commits) in a server's workspace, like git's `user.email`, which a repository [with no server](#working-with-no-server) uses; an address, without a name or `<>`) `allow_plaintext` (`true` lets `pyn` reach a server on another machine over `http://`: [plain HTTP](../configuration.md#plain-http-from-the-cli)) and `upload_part_size` (the most one request carries in a [packed push](commits.md#packed-transfer), in the packs of small files that `pyn convert --home pyn`, `pyn commit` in a workspace without a [local store](#the-local-store) and concluding a server merge send, and in a [Git LFS upload](lfs.md#the-tus-transfer-adapter) over tus from a git repository: a size such as `32MiB`, the default, `16M` or a byte count, at least `4MiB`, the largest chunk; set it below the request body limit of a proxy or tunnel in front of the server, see [request body limits](../deployment/operations.md#request-body-limits)). `--repo` or `PYN_REPO` beats the workspace's `repo`, so one
workspace can still reach another repository for a single command. Outside a workspace, repository commands need one of them. `set` writes the workspace's file by default and your user file with `--global`; `get` shows the effective value,
or one layer with `--local` or `--global`. In a git repository the workspace layer is that repository's `.pyn/local_only/config.toml`. A `PYN_SERVER` or `--server` always wins, and `PYN_DIR` points at a `.pyn`
folder kept somewhere else. A workspace's `server`, `editor` and `allow_plaintext` are used only once you
[approved](#approving-what-a-folder-asks-for) them, which `pyn config set` does for what you set and `pyn config trust` for
what a folder you did not set up asks for.

## The editor

Commands that edit a message or an instruction sheet start an editor. The command is the first of `GIT_EDITOR`, `PYN_EDITOR`, the
`editor` setting (the workspace's `.pyn/local_only/config.toml` once [approved](#approving-what-a-folder-asks-for), else the user file; `pyn config set editor "code --wait"`, with
`--global` for the user file), `core.editor` (git homes), `VISUAL`, `EDITOR`, then `vi` (`notepad` on Windows). A todo list asks
`GIT_SEQUENCE_EDITOR` and `sequence.editor` first. The command may carry arguments and is run through the shell with the file as
its last argument; `:` keeps the file as it is. The fallback editor needs a terminal: with none of these set, a dumb terminal (`TERM` unset or `dumb`) or a stdin that is not a terminal (a pipe, a CI step) is an error with exit `128` that names `-m`, `-F` and `PYN_EDITOR`, and no editor is started. An explicitly configured editor is always run.

## The local store

On a pyn server a workspace keeps its commits locally (decision #300, epic #313): `pyn commit` records a commit in a
partial local store and `pyn push` publishes it. A new clone has the store from the start. The `local_store` setting
controls it:

- `pyn clone <source>` turns it on for the new workspace (`--local-store` says the same and is accepted for scripts);
- `pyn clone --no-local-store <source>` opts out and records `local_store = false`: the workspace has no store;
- `pyn config set local_store false` opts an existing workspace out; the store folder stays until you delete it;
- `pyn config set --global local_store false` makes `pyn clone` opt out unless `--local-store` is given, and opts out the
  workspaces that have no setting of their own;
- `pyn config set local_store true` turns it back on, and the store is filled by the next `pyn update`
  (`pyn fetch` and `pyn pull` then fill it from the server's commits instead, see below); `pyn migrate` is the safe way.

**Opting out is the only case in which a commit publishes.** There `pyn commit` goes straight to the server and `pyn push`
says there is nothing to push, and `pyn merge` and `pyn restore` are made by the server at once. In every other workspace only
`pyn push` publishes: commits, [merges](#merging) and [restores](README.md#looking-at-and-restoring-older-versions) are local
until then.

A workspace with no setting and no store (one made by `pyn convert --home pyn` of a repository without tags, or before local commits; with tags the conversion fetches them into a new store, unless `local_store` is `false`)
starts keeping local commits at its first `commit`, `push`, `branch`, `switch`, `checkout`, `tag`, `cherry-pick`, `revert`,
`reset` or `rebase`, and says so. That needs the server and a workspace that is up to date with it; otherwise the command
fails and asks for `pyn update`. `fetch` and `pull` also start it when they can, and otherwise only update the files. A workspace cloned with `--no-local-store` by pyn 0.4.5 or older recorded no setting, so
set `local_store` to `false` there to keep it opted out.

A server too old for local commits is detected from `GET /v1/capabilities` (`local_commits`); a clone that wants the store
and `pyn migrate` refuse against it with a message to upgrade the server or opt out. The web app and workspaceless use keep
the direct routes (`POST .../checkin` and `POST .../changesets`), which the server still serves.

### Migrating a workspace

A workspace made before local commits has no `local_store` setting. `pyn migrate` turns it on (also after an opt-out) and builds the store
(history, and the blobs of the checked-out files). It changes nothing and fails with the reasons listed when the workspace
has staged changes, files changed in the working tree, a merge in progress, or is not up to date with the server (run
`pyn update` first). A workspace that already keeps local commits prints that and does nothing, so the command can be
repeated. If building the store fails the setting is put back.

The store is `.pyn/local_only/store/`, a bare repository in git's on-disk format using the SHA-256 object format that a
pyn server uses, so its ids are the server's own ids:

```text
store/
  HEAD                         symbolic ref to refs/heads/<branch>
  config                       repository format (SHA-256, bare), and branch.<name>.remote and .merge: the server
                               branch a local branch follows
  objects/                     loose objects: commits, trees, and the blobs described below
  refs/remotes/origin/<branch> the server's tip of each branch as of the last fetch or update
  refs/heads/<branch>          the local branches, as in git; the one the workspace is on is moved to the server's tip
                               while it has no local commits
  refs/deleted/<repo>/<commit> the last fetched tip of a branch that `pyn push --delete` removed from the server, or
                               that was made again there without that commit; the server keeps the commits; `<repo>` is a
                               hash of the server's address and the repository's name, and only a command on that
                               repository reads it; a push the server answers with `commit_not_found` or `push_invalid`,
                               as after the repository was made again under its old name, drops them and is worked out
                               again
```

What it holds:

- **Commits and trees for all history.** Every commit reachable from the branches, with its trees, under the id the server
  gives it. A commit and its trees are rebuilt from what the API already returns and checked against the server's ids; a
  mismatch fails the update instead of storing something different from the server.
- **Blobs only for what is checked out and for local work.** After a clone or an update the store holds the blobs of the
  files in the workspace. Every other blob is absent and is fetched on demand by id (`GET .../objects/{id}`), checked
  against the id and stored.

The store is partial by design, so a tool that walks the whole object graph reports missing objects: `git fsck` on the store,
or on a later git clone made from it, lists the blobs of files that were never checked out or edited here as missing
(commits and trees are all present). That is not corruption; the server holds every blob, and `pyn verify` checks the
server's side.

### Local commits

With the store on, `add`, `commit`, `status` and `branch` work against the store (decision #300, slice #336):

- `pyn add` stages as before; an exclusive path needs no lock to be staged, and `add` says the lock is needed to publish.
- `pyn commit` records one commit on the local branch in `store/` and publishes nothing: the commit is git-encoded with
  SHA-256 ids, so the id is the one the server will accept on push, and the blobs of the staged files go into the store.
  The author and committer are your account name with the
  `email` setting (the workspace's, else your user file's: `pyn config set email you@example.org`, `--global` for every
  workspace), else the [commit email](access/accounts.md#your-commit-email) the server reports in `GET /v1/me` (your private commit
  address unless you chose a verified one), else `<name>@pyn.invalid` (a server too old to report one). `--author` still
  sets the author of one commit. `pyn push` keeps the author and committer the client wrote.
- `pyn commit` commits an exclusive path without its lock and prints a note naming `pyn lock <path>` (decisions #1062,
  #300 item 5). Taking a lock needs the server, a lease can lapse while you work, and a change to an exclusive file is published
  only by the account that holds a live lock, so the lock is checked when the commits are pushed. Shared paths and new files
  need no lock.
- Before it sends anything, `pyn push` checks every exclusive path in the unpublished commits: one held by someone else, and
  an existing file with no live lock (never taken, or the lease lapsed), are refused even for a clean fast-forward, naming the
  paths, exit `128`, nothing sent, with the hint to run `pyn lock <path>` (a path someone else holds has to be released
  first, or [taken out of the commits](../troubleshooting.md#a-commit-holds-a-file-someone-else-has-locked), and the hint names
  the commands). When the commits change more existing exclusive files than your [lock limit](pyn-toml.md#lock-limit), the hint says
  to publish them in several pushes instead. A path
  the server does not list yet is judged by the policy file in your commits, and a push that changes `.pyn/pyn.toml` is left
  to the server. An exclusive file that an earlier local commit changed needs the lock even if a later commit, such as a
  merge that took the server's side, leaves it as the server has it: every pushed commit's change becomes a revision, and so
  does the merge's choice. The refusal names such a file and the way to push without that change and without its lock:
  `pyn reset --soft origin/<branch>`, then `pyn commit`, which makes one commit of the local ones and keeps every file as it
  is. When the local commits also merge or build on another server branch, that would drop the merge from the history, so
  only the lock is named. The server makes the same check and stays the guarantee. With the server unreachable the push cannot
  happen, and the commits stay local.
- A local commit never records an exclusive file's changes made on an older revision than the local branch has. After
  `pyn update` moves the branch to the server's tip, a copy it skipped for its changes is still an edit of the revision it
  was recorded at, and committing it on the tip would replace the newer revision unseen: the server cannot tell, since the
  commit builds on its head. So every form of `pyn commit` (staged changes, `-a`, `-u`, `--amend`) refuses such a path,
  exit `128`, before anything is staged or written, naming the revision the changes are on, the one the branch has, and
  the way to keep one side: `pyn lock --keep-mine <path>` or `pyn lock --take-theirs <path>` (see
  [a copy edited on an older revision](#working-in-a-workspace)). A deletion staged on an older revision counts the same.
  Concluding a merge or rebase refuses such a path among the staged ones it did not stop on; the conflicts it stopped on
  are the person's resolution. Without local commits `pyn commit <path>` sends the revision to the server, which refuses a stale one.
- A shared file that is at an older revision than the branch has and was changed there, such as one that was brought to
  it with `pyn update --revision` while it was still exclusive, is
  refused by `pyn commit` in the same way, with no side to keep: copy it aside, put it back with `pyn checkout -- <path>` (after `pyn restore --staged <path>` if
  it is staged), run `pyn update <path>` and make the changes again.
- Each local commit records, for every exclusive path it changes or deletes, the server revision that content was edited
  from (0 for a new file), in `edit_bases.toml` in the repository's `local_only/state` folder, which the work trees of
  a repository share. The record is kept beside the commit, not in it, so commit ids do not change, and it follows the
  commit's content through `pyn update`, a merge, a rebase, an amend, a cherry-pick and a stash; `pyn update` never
  raises it. The same content committed on two branches keeps the revision it was edited from on each. A commit, or an
  amend, of a path that a commit the server lacks already changed keeps that commit's record, or none; what a merge
  took from a commit the server has is no local change, so an edit after it is one of the revision the merge brought.
  A replay of a commit with no record leaves the result without one. Concluding a merge or rebase records, for a
  conflict the person resolved, the server's revision if one side was the server's, also when the person kept the content
  of an older local commit; what is built on that merge goes by it. In a conflict between two local commits the result
  keeps the record of the commit below, or none. A successful push forgets what it sent, except content that another
  local commit the server lacks, on any branch, still has. A damaged file stops `pyn commit` before it changes anything
  and names the file; deleting it makes the commits made before then count as edits of an unknown revision.
- `pyn push` refuses a local commit whose exclusive content was edited on an older revision than the server's commit the
  file came from below them, or that has no record at all (one made by an older pyn), unless the content is the server's own. The
  paths are named with both revisions, exit `128`, nothing sent. The hint is to undo every unpushed commit
  that changes it with `pyn reset HEAD~<n>`, then commit the file again to keep the changes as the next revision, or take
  the server's with `pyn checkout -- <path>`. A deletion is checked the same way. `pyn lock` on a path whose local commit is stale
  takes the lock but warns that the commit is based on an older revision; the lock does not make it current and the push
  is still refused.
- A file in the workspace that pyn does not track, unless a local commit the server lacks already changed that path
  (say, by deleting it), over a path the server has as exclusive with other content (`pyn update`
  skips it), is an edit of an unknown version. `pyn commit` refuses it, exit `128`, with the same way out, and a lock alone
  does not make it current. `pyn lock --keep-mine <path>` takes the lock at the head and keeps the file as the next revision;
  `pyn lock --take-theirs <path>` writes the head and keeps the file as `<path>.mine`.
- `pyn status` adds `added|modified|deleted in a local commit` to the paths the unpublished commits changed, and a
  closing line with the number of local commits the server lacks.
- `pyn update` brings the server's tip and its history into the store but leaves the local branch and the files that
  local commits changed alone. It reports such a file as skipped only when the server has a newer revision than the local
  work builds on; after a pull merged or rebased onto the server's commits, the file is recorded at the server's revision.
- `pyn log` lists every commit reachable from `HEAD` once, merged-in branches included, in git's order, with or without
  `--author`, `--grep`, dates or a path. Unlike git, a branch with an upstream also lists the commits the server's branch
  has and `HEAD` lacks, fetched or not, above the first commit of `HEAD` the server holds; a branch with no upstream lists `HEAD` alone.
  Commits listed as the server gives them follow its [commit order](commits.md#commit-order), which differs from git's only where
  clocks disagree or commits share a second.
- When no server answers (its name is not found, or the connection is refused, has no route or times out), `pyn log` lists what the local store has, as git does, in every form that needs no more
  than that, and prints one warning on standard error. Left out is what only the server knows: revision numbers (`REV` shows `-`),
  accounts' current names, signature checks and commits the store does not have yet. `--ref <branch>` then reads the server's
  branch as last fetched. Any other failure is still an error: a refusal such as no access,
  a certificate or TLS problem, or an address that is not one. With `--repo` naming another repository the store is not used.
- `pyn log --commits` marks the hash of an unpublished commit `(local)`, and `pyn show [<commit>]`
  shows one (`HEAD` or a hash of an unpublished commit; anything else is read from the server). `pyn show <commit>:<path>` and
  `pyn get <path> --commit <commit>` read a file at one the same way: `HEAD` while the branch has unpublished commits, `HEAD~N`
  from there, a local tag, and the hash of an unpublished commit on any local branch come from the store (a blob it lacks is
  read from the server by id); anything else is read from the server. A path the commit does not have, or a folder, fails.
- `HEAD` is the tip of the workspace's branch in the store, as in git, not the server's newest commit: with commits not yet
  pushed or pulled, `pyn checkout HEAD -- <path>` and `pyn update --revision HEAD` take the local tip (`update` refuses one
  the server does not have), and `pyn log HEAD`, `HEAD~N` and ranges of them list unpushed commits. Without a store, `HEAD` is the server's newest commit on the branch. `pyn log` and
  `pyn log <path>` list an unpublished commit with one row per changed path (for a merge, the paths that differ from every parent), the commit's abbreviated hash, `local` as the `REV`
  and `(deleted)` after the message when the commit removes the path; `--filter` and `-n`/`--limit` apply to them too.
- `pyn commit --amend` replaces the tip of the branch while it is an unpublished local commit, as `git commit --amend` does: the
  new commit has the tip's parents and author (name, email and date; `--author` and `--date` change them), its tree is the
  tip's with the staged changes (`-a` and `-u` stage first, and nothing staged is fine), and the committer is you, now. The
  message is the one `-m` or `-F` gives, the tip's with `--no-edit`, or otherwise the tip's opened in [the editor](#the-editor).
  The replaced commit stays in the store unreferenced. It is refused with exit `128`, changing nothing, when the tip is
  published (published commits are immutable: make a new commit, or `pyn revert`), when the branch has no commit, while a
  merge or rebase is in progress, and in a workspace without the local store (where `--amend` with paths is a usage error,
  `129`). An amend keeps the record of the revision an exclusive path was edited from, and so does a commit that changes a
  path again. An amend
  that would leave the commit changing nothing exits `1` (`pyn reset --soft HEAD~1` drops the commit instead).
- `pyn commit <path>` on a file that has not changed since its last revision says `nothing to commit` (exit `1`).
- `pyn status` shows `local` as the revision of a file only a local commit has added.
- A file stays writable after a local commit while you still hold its lock; it goes read-only when you unlock or when the
  push that publishes it releases the lock. After a push, the pushed files and any file a pushed policy change made
  exclusive or shared take the mode the server reports, so an exclusive file without your lock is read-only, as after an
  update.
- `pyn branch -v` shows each local branch's tip, and how many commits a branch that follows a server branch has not
  published.
- Branches are local, as in git ([local branches](#local-branches)); `pyn switch` and `pyn checkout <branch>` leave a branch
  with unpublished commits without touching them.
- `pyn reset [--soft|--mixed|--hard] [<commit>]` moves the local branch back to `HEAD~N`, a hash on its unpublished chain, or
  the last published commit (never further), which is the way out of a commit the server will not accept. The published commit may be
  named `origin/<branch>` (or a tag at it); after a pull that made a merge commit it is not on the local chain, and the branch then
  moves to it, dropping the merge and the local commits from the branch (they stay in the store; `pyn branch <name> <hash>` keeps
  them). A commit that is on no branch any more but builds on the published one, such as `HEAD@{1}` after an amend
  ([the reflog](#the-reflog)), can be gone back to as well. Any other name, or a commit older than the last published one, is refused. `--soft` keeps the
  dropped changes staged, `--mixed` (the default) keeps them in the files unstaged and clears the staging area, `--hard` puts
  the files back to the commit and asks you to type the branch name. `--yes` skips that; without a terminal and without
  `--yes` it refuses and changes nothing, so a script passes `--yes`. A file whose content at the commit is a server revision
  is recorded at that revision, so `pyn status` and `pyn lock` agree with the file. An exclusive file that is
  [newer than the branch](#working-in-a-workspace) stays at its revision, also when a dropped commit changed it: its
  changes stay an edit of that revision, and `--hard` discards them and puts that revision back. When the server does not
  say what a dropped commit was made on, the file is recorded at the commit's version, with a warning. Untracked files are
  left alone, except a file or link that stands where a tracked folder has to go back: it is removed, as in git. Untracked
  files inside a folder that stands where a tracked file was stop the reset, where git deletes them.
- `pyn tag [<name> [<commit>]]`, `-a`/`-m`, `-f`, `-d` and `-l` keep tags as refs in the store, and `pyn show` and `pyn diff` take a tag
  name for a commit. Another clone sees a tag once it is pushed (`pyn push origin <tag>` or `--tags`); see [server tags](branches.md#tags).
- `pyn lock <path>` for a path a local commit changed names the newest server commit the local work has taken in as the
  lock's base: the server's tip once the branch (or the pull or merge in progress) has taken it in, otherwise the commit of
  the revision the file was last updated to. A local version based on an older revision than the server's head is refused with
  `stale_base` and a hint to run `pyn pull`: the pull then stops on the exclusive conflict, and the person chooses a side
  and takes the lock to conclude it ([conflicts in a pull](commits.md#conflicts-in-a-pull)), so a newer revision is never
  overwritten unseen. A path that
  exists only in a local commit or is staged as new (the server has no revision of it) is locked with no base, and `pyn status`
  shows the mode the policy at the local branch's tip gives it, so a new path under an exclusive rule is `exclusive`. `pyn push`
  publishes it with no lock; `pyn lock <path>` is still accepted, to keep others from adding it first.
- `pyn commit` refuses a staged `.pyn/pyn.toml` that is not valid TOML or has the wrong shape (a mode that is not `shared` or
  `exclusive`, a glob that does not compile) and commits nothing; the server's fuller check (unknown keys, path forms,
  an entry in both lists) still runs at push.

The server stays the only authority over commits, locks and policy: what is committed, merged or restored here is judged
when it is pushed.

### Local branches

With the store on, the local branches (`refs/heads`) and the server's (`refs/remotes/origin`) are independent, as in git:
some branches exist only here, some only on the server, and the remote-tracking refs move only on `fetch`, `pull` and
`push` (and `update`, for the branch the workspace is on).

- `pyn fetch` stores every branch of the server and creates no local branch. `pyn branch -r` and `-a` list them.
- `pyn branch <name> [<start>]`, `-d`, `-D`, `-m` and `-M` act on local branches only, and never on the server. A start point is
  a branch, `origin/<branch>`, a tag, a hash, `HEAD~N` or `HEAD@{N}`; starting from a remote-tracking branch makes the new one follow it.
  `-d` refuses a branch that is in neither its upstream nor the current branch. `-u origin/<branch>` and `--unset-upstream`
  change what a branch follows (`branch.<name>.remote` and `.merge` in the store's config, as git writes them).
- `pyn switch <name>` and `pyn checkout <name>` for a name that is not a local branch but is a branch of the server make a
  local branch that follows it (fetching it first when the store does not have it yet), as git does. They work offline for
  anything in the store; a file whose content the store lacks is read from the server by id. Revisions and modes of published content are the server's; content that is only local has revision `0` and the mode the policy file (`.pyn/pyn.toml`) gives it at that commit, so a new path under an exclusive rule is exclusive (read-only without its lock).
- A switch carries the work tree and the staged changes over, and stops, naming the paths, only where a local change
  would be overwritten; `--force` discards them. A branch with unpublished commits can be left and comes back as it was.
- `HEAD` ends up on the commit whose files a switch wrote. Content the store lacks is read from the server first, so without it
  nothing changes. A file that cannot be written, as in a folder without write access, does not stop the others: as in git the
  switch is made and the file shows as a change, but the command exits `1` (git's exits `0`) and names it.
- `pyn push` pushes the current branch to the server branch it follows and refuses a branch with no upstream, as git's
  `push.default=simple` does; `pyn push [-u] origin <local>[:<remote>]` names the branches. `pyn push --delete <branch>` and
  `pyn push origin :<branch>` delete a branch on the server (whatever its state) and its remote-tracking ref.
  A push to a branch the server does not have creates it in the same push (from the first new commit's parent, which the
  server must have) and prints ` * [new branch]`; `pyn push -u origin <branch>` also sets the upstream. A branch with no commit
  that the server lacks is created at its tip. `Everything up-to-date` means that the server has the branch at that very
  commit: a push asks for it. When the server's branch is ahead or elsewhere, a push with nothing to send is refused as
  `non-fast-forward`, also when that was not fetched yet. A refused push leaves `origin/<branch>` where it was, as in git.
- The server judges the push of a branch it does not have by the policy and the versions at the commit the branch starts from,
  but it grants locks by the default branch's until it has the branch. When the push needs a lock that can only be had then,
  because the default branch shares the file by now or has another version of it, the refusal names the commands that publish the
  branch at that commit; after them `pyn lock` works and the push goes through. A `pyn lock` refused for that reason names them too.
- A branch the server does not have (a local-only branch) has no server counterpart, so `pyn update`
  refuses on it, `pyn pull` needs an upstream, and the server's file listing, modes and locks are those of the default branch.
  `pyn merge <branch>` is still the server's merge of two server branches.
- When the server branch a local one follows is deleted, `pyn status` says the upstream is gone, as git does (`[gone]` with
  `-sb`), and reports the local state with the default branch's modes and locks. Other reads and `pyn lock` answer from the
  default branch in the same way, and `pyn update` refuses. `pyn push` publishes the branch again, with the commits it had, which
  need no new lock, and the unpublished ones. As in git, what counts is the server's branch as it is now, not as it was last
  fetched: a local branch that lacks fetched commits of the deleted one is published without them.
  `pyn rebase`, `cherry-pick` and `revert` go on working on it, and `pyn pull` has nothing to bring in.
- When somebody made the server's branch again at another commit, `pyn push` moves it forward from there if the local branch has
  that commit, and is refused as `non-fast-forward` if not. The commits it had before are pushed like new ones, though the server
  has them already: an existing exclusive file they change needs your lock, and so does one that a commit of them added and a
  later one changes. Run `pyn fetch` before you take such a lock, as the refusal says.
- In a workspace cloned with `--no-local-store` the branch commands, and the web app, act on the server as before.

### The reflog

The local store records every move of `HEAD`, of a branch and of a remote-tracking ref, in git's own files (`logs/` in
the store) and with git's messages, so a commit that `reset`, `commit --amend`, `rebase` or a deleted detached position left
behind can be found again. It needs no server and is never sent to one.

```bash
pyn reflog                         # where HEAD has been, newest first
pyn reflog main                    # where the branch main has been
pyn reset --hard HEAD@{1}          # back to where HEAD was before the last move
pyn branch rescued main@{2}        # a branch where main was two moves ago
```

- `HEAD@{<n>}`, `<branch>@{<n>}` and `@{<n>}` (the current branch) name where a ref was `n` moves ago, wherever a commit is
  accepted, with `~<n>` and `^` after them. `@{-<n>}` is the branch or commit checked out before: `pyn switch @{-1}` goes
  back to that branch. Dates (`HEAD@{yesterday}`) are not read.
- `pyn reflog [show] [-n <count>] [<ref>]`, `list`, `exists <ref>`, `expire` and `delete <ref>@{<n>}` take the options they
  have [in a git repository](git/inspection.md#reflogs). Nothing expires by itself: PYN removes no commit from the store, and
  real git run on the store keeps what its reflogs name.
- Deleting a branch deletes its log, and renaming one takes the log along, in place of the log of a branch that `-M`
  replaces. What the workspace was on is in the log of `HEAD` all the same.
- `pyn config core.logAllRefUpdates false` starts no new logs in this workspace; as in git, a log that is there goes on.
  The same setting in the user's git configuration does not count, as in a repository made by `git init`, and a user
  configuration that cannot be read does not stop the log.
- A workspace made before this has no logs; they start with the next move.
- `pyn convert --home git` carries branches, tags and unpublished commits over, not the logs: give a commit that only the
  reflog names a branch first.
- A line is added before the ref moves, and a line that a crash cut off is skipped when the log is read. When the line cannot
  be written, as on a full disk, the ref does not move. A switch that is already done stands, says so, and the next command
  records it, as it does for a switch that was cut off.

As in git a rebase is one move of its branch (`main@{1}` is the branch before the rebase) and many of `HEAD`. Two things
differ, because PYN moves the branch only once a cherry-pick or revert of several commits is done: the branch's lines all carry
the time it ended, and after `--abort` only the log of `HEAD` has the commits that were given up.

### Linked work trees

`pyn worktree add <path>` gives the repository another work tree without a second clone (decision #2377): a second folder with its
own files, branch and staging, on the same store, so a commit made in one is there for the others at once. It is meant for
several people or programs working on one machine, each in a folder of their own. The commands and flags are those of
[git's `worktree`](git/work-trees.md#on-a-pyn-repository); it needs the local store.

| Shared by every work tree (in the main workspace's `.pyn/local_only/`) | Own to each work tree |
| --- | --- |
| the store: commits, branches, tags, stashes and its configuration | the branch it is on, its `HEAD` and the log of it |
| `config.toml` (the server, the repository and the other [settings](#settings)), `repo.toml`; the [approvals](#approving-what-a-folder-asks-for) are yours, by value, and need no copy | `state/`: the record of its files, a merge or rebase under way, the autostash |
| the personal `ignore` | the staging index and the content staged |
| the registry `store/worktrees/<name>/` | the [workspace lock](#one-command-at-a-time) and its pointer file `worktree` |

`.pyn/pyn.toml` and `.pyn/ignore` are files of the checkout like any other, so each tree has the ones of its commit.

- A branch is on one work tree at a time, unless `worktree add -f` says otherwise, as in git. Any number of trees can be
  detached, each at its own commit. When another tree takes, moves, renames or deletes a branch while a switch to it is writing the files,
  the switch ends on a detached `HEAD` at the commit of those files, keeps the changes it carried, says what happened to the branch
  and how to get on one, and exits `1`. Renaming a branch another tree has moves that tree along, and is refused while it rebases
  the branch or runs a command.
- `worktree remove` refuses to lose work (changes, a merge under way, changes put aside by `--autostash`, another repository or work
  tree inside) and says what to do first; `-f` removes the tree all the same, but never while a command runs in it. A refused
  or failed `worktree` command leaves everything as it was.
- The workspace lock is per tree, so commands run in two trees at once; the refs they share are written with git's per-ref lock
  files, the shared settings are read and written under a lock of their own, and the clean-up after a killed command leaves a lock alone while any other tree is running a command.
- A work tree neither knows nor stores a credential. Locks belong to whoever runs the command, through `PYN_TOKEN` or the sign-in,
  so two trees run with two tokens hold separate [locks](../guides/locks.md), and exclusive files are read-only in each tree without its
  own account's lock.
- A tree inside another one's folder is not part of it: it is not listed, staged or cleaned as untracked content. It counts as
  one only while the registry names that folder; after moving it by hand, run `pyn worktree repair` in it.
- If the main workspace is moved or deleted, a linked tree says so and names `pyn worktree repair`, run from the main workspace
  at its new place with the linked folders as arguments; a linked folder that was moved is repaired by running the command in it.
  A damaged record of files is rebuilt in a linked tree as it is anywhere.
- `pyn convert --home git` refuses while linked work trees exist.

### Fetch, pull and push

Slice #337 of the same move. With the setting on, `pyn fetch` stores the server's new commits and trees (every object checked
against its id) and moves `refs/remotes/origin/<branch>`; `pyn pull` is a fetch and then a fast-forward or, when the
histories diverged, a merge commit as in git (`pyn pull --rebase` replays the local commits onto the fetched tip instead); a conflict stops either in progress for the person to resolve;
`pyn push` uploads the blobs and publishes the local commits, merge commits included, in one request, after which none of
them is unpublished. Details, output and the refusals are in
[commits](commits.md#fetch-pull-and-push-with-a-local-store). Deletions and policy-file commits are pushed like any other
commit. A merge commit is pushed too: a descendant exclusive pointer is adopted without a lock, a shared
file is merged by content, and an exclusive path both sides changed needs the person's lock, whichever side the
merge takes, because the local commit that changed it is pushed too (see
[merge commits in a push](commits.md#merge-commits-in-a-push)).

### Limits on what a server may send

The CLI reads at most 256 MiB of JSON from one API response, waits at most 15 seconds to connect, and gives up after 120
seconds with no progress: nothing more of a body sent, no response, or no next chunk of one (a long upload or download is
not cut off while data keeps moving). It follows a redirect only on the same host, so credentials never go elsewhere. One fetch stores at most 1,000,000 commits or 10,000 pages of history, and
nesting deeper than 1024 folders is refused.

## The user configuration file

The user file is `~/.config/pyn/config.toml` (`$XDG_CONFIG_HOME/pyn/config.toml`, `%APPDATA%\pyn\config.toml` on Windows, or `$PYN_CONFIG_DIR/config.toml`) and
is read on every run. `PYN_CLI_CONFIG=/path/to/file.toml` makes the CLI read and write that TOML file instead; it is
separate from the server's `PYN_CONFIG`, which names a policy file. The keys are the settings above (`server`, `user`,
`repo`, `local_store`, `editor`, `email`, `upload_part_size`, `allow_plaintext`). Sign-in tokens never go in it: `pyn login` keeps them in `credentials.toml`, and no prompt asks for a password
or token.

The first time a command needs the server and none is set by a flag, `PYN_SERVER`, the workspace or a user file, and
the user file does not exist:

- in a terminal (stdin and stdout both), pyn offers to create the file: it asks for the server URL and the dev
  identity, shows the recommended or current value in brackets, and a blank answer accepts it;
- anywhere else (a pipe, CI, a script) the command fails with a message that names the missing `server` setting and the
  ways to set it, and never waits for input.

A user file that does not parse stops every command that reads it, as git stops on a bad configuration file: the message
names the file and the line, exit `128`, and `pyn config set --global` leaves it as it is.

`pyn config init` runs the same prompt again at any time (terminal only), with the current values as the defaults.
`pyn config get|set|list` keep editing single values. When the file exists, a missing `server` falls back to the
built-in default, `http://127.0.0.1:7878`.
