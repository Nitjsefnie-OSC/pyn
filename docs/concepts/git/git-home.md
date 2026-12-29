---
title: "On a git home"
description: "How pyn behaves in a git repository: which home, moving between homes and the refused commands."
audience: user
---

# On a git home

Part of [Git compatibility](../git-compatibility.md). How pyn behaves in a git repository: which home, moving between homes, the command table and the refused commands.

Decision #245: a repository has one home, a pyn server or git. In a git repository (a `.git` is found) pyn behaves as git,
through its own implementation of git's object store, refs and index, with no git library or binary. A
`.pyn/pyn.toml` there is ignored: no path is exclusive, and the commands that need a pyn server refuse and name it. Going
from a git home to a pyn server is one explicit step, `pyn convert --home pyn`: see [Moving to a pyn server](#moving-to-a-pyn-server). The other direction is [Leaving a pyn server](#leaving-a-pyn-server).

**Nothing git sees changes except what you asked for.** Hooks, notes, configuration and line endings are never touched, and
the work tree changes only where a command you ran says it does (`switch`, `checkout`, `restore`, `merge`, `stash`), never
over local changes you have not saved unless you forced it. Reading commands change nothing in `.git/`. `pyn convert` writes
`info/exclude` once. Each writing command writes what git writes for the same command (objects, refs, reflog lines, the index,
`ORIG_HEAD` and the `MERGE_*` files), and the sections below list exactly what. A test asserts that the `.git` directory and
the work tree are byte-identical before and after every reading command and after every refusal, and the writing commands
are compared with what git left on disk for the same commands.

## Which home

pyn looks upward from the working directory, folder by folder, and the first (nearest) folder that makes a claim decides:

1. a `repo_tool` marker in `.pyn/local_only/repo.toml` ([the marker](../workspace.md#the-repo_tool-marker)) wins over everything
   else in its folder: `pyn` makes it a pyn home even when a `.git` is there, and `git` makes it a git home even when it also
   looks like a pyn server workspace. A `git` marker needs a `.git` in the same folder; without one it decides nothing and the
   search goes on;
2. without a marker, a `.git` (a folder, or a `gitdir:` file as in a linked worktree or a submodule) makes it a git home, and
   a pyn server workspace (a `.pyn` folder that `pyn clone` filled in, holding `local_only/state/files.toml`) makes it a pyn
   home. Where both sit in one folder, the pyn server workspace wins.

So a clone made inside a git repository is a pyn workspace, and a git repository inside a pyn workspace is a git home. A nearer
`.git` beats a marker in a parent folder, and a nearer marker beats a `.git` above it. Any other `.pyn` folder, such as one
a pre-marker `pyn init` created or a committed `.pyn/pyn.toml`, leaves the home git. A marker that is not `git`
or `pyn` is an error naming the file.
`GIT_DIR` and `GIT_WORK_TREE` are not read.

`pyn convert` in a git repository adds `.pyn/` to `.git/info/exclude` (the shared one, found through the `.git` file in a
worktree or submodule) unless a line there already hides it, creates `.pyn/local_only/`, where pyn keeps its own state
for a git home, and records `repo_tool = "git"` there. It is safe to run again.

## Leaving a pyn server

`pyn convert --home git` turns a pyn server workspace into a git home and keeps the history. It lists what is lost
and asks `Continue? [y/N]`; `-y` or `--yes` skips the question, and without a terminal and without `--yes` it fails (`128`).

- **Kept:** every branch, and every commit with its author, committer, times, parents, message and signature, the trees and the
  content of every file. The server's SHA-256 ids are kept, so the result is a SHA-256 repository (`extensions.objectformat`) and
  signatures stay valid; a SHA-1 git home is rehashed on the way to a server, see [Moving to a pyn server](#moving-to-a-pyn-server). Local commits the server lacks, and the local tags
  with the commits and files they lead to, come along from the local store; a branch that has diverged from the server's is refused (`pull` or `rebase` first), and so
  are [stashes](../stash.md) (put them back or drop them first).
- **The server's [tags](../branches.md#tags)** come along too, on the same commits, and stay on the server. One with a message
  becomes an annotated tag whose tagger and time are the account that made it on the server and when. The command lists those
  that it leaves out: a tag on a commit that is on no branch, one whose name a local tag of another commit has, and one
  this disk cannot hold (names that differ only in case on Windows or macOS, names Windows refuses).
- **Submodules:** the entries come back naming the same commits, a SHA-1 id as its 40 digits followed by 24 zeros. Each
  submodule of the current branch gets an empty folder where nothing stands, also in a workspace that had none
  (`--no-local-store`), so `git commit -a` keeps the entry; `.gitmodules` is a file like any other.
- **Lost:** locks (a lock held on the server stays there and no longer applies), revision numbers, the shared and exclusive
  modes (`.pyn/pyn.toml` stays as local state that a git home ignores), changes staged with `pyn add`, the reflog, and the record of which
  revision each file is at. Files that were read-only because of
  the exclusive mode become writable.
- **Ignore rules:** `.pyn/ignore` becomes `.gitignore`, to be committed. A `.gitignore` already there is not changed: rules
  it lacks go to `.git/info/exclude`, for this clone only. `.pyn/local_only/ignore` goes to `.git/info/exclude`. A symlink in
  place of any of these files is neither read nor written through.
- **How:** the commits and trees come through the fetch route (all branches), each file by its id, verified by hash. The new
  `.git` is built in `.git.pyn-convert` and renamed into place only when complete, so an error leaves the workspace as it was.
  The index is written from `HEAD`, so unmodified files are clean and edited ones show as modified. The command then records
  `repo_tool = "git"`, hides `.pyn/` in `.git/info/exclude`, and removes `.pyn/local_only/state/` and `store/` (the marker alone
  decides the home; the settings in `config.toml` stay). It refuses when a `.git` exists or a merge is in progress, and when
  `.pyn/`, `local_only/` or the latter's `config.toml`, `repo.toml`, `state/` or `store/` is a symbolic link or not the expected
  file or folder.

## Moving to a pyn server

`pyn --server <url> convert --home pyn --repo <owner/name>` (decision #562, issue #572) moves a git home repository to a
repository on a pyn server and keeps the history. It asks for the [default branch](#the-default-branch-of-a-moved-repository),
shows what it will do and asks `Continue? [y/N]`; `-y` or `--yes` skips only that last question, and without a terminal and
without `--yes` it fails (`128`) with nothing changed. `--server` goes before `convert` (after it, it is a usage error)
and can come from `PYN_SERVER` or the user config instead; `--repo` is required (`129` without it).

- **The repository on the server:** created first (with the server's default settings, no policy file and an
  [import policy](../pyn-toml.md#the-import-policy) that makes every path shared) when it does not exist and
  the server lets the caller create it; an existing repository must be empty, and one with history is refused, because the
  command never merges histories.
- **Kept:** every local branch (and the default branch, when only the remote has it) with its commits (author, committer, times, parents, message), trees and file contents, and the
  files on disk as they are. A SHA-256 git repository keeps every id. The server stores SHA-256, so a SHA-1 repository is
  rehashed: every commit, tree and file gets a new id, the parent links and trees follow, and all other bytes of a commit are
  kept. Commit ids therefore change for SHA-1 sources and the confirmation says so. The server records only messages that end with a newline, so a message without one (every
  GitHub squash or web merge) gets a final newline appended, which changes that commit's id even in a SHA-256 repository; an
  empty message is refused.
- **Tags:** every tag on a commit that moves becomes a [server tag](../branches.md#tags) of the same name on the new commit, once
  the branches are there. An annotated tag keeps its message, and a tag on another tag goes to the commit it leads to in the end. A server
  tag has no tagger, tagger's time or signature: it names the account that converts and the time of the move, and the confirmation
  says how many tags lose something by that. A tag on a commit that is on no moved branch, on a tree or a file, with a name the
  server does not take or a message that is not UTF-8 stays in `.git` only. The command lists each of these with the reason before it
  asks, and again at the end, with any that the server refused.
- **Signed commits can show as unverified:** a known limitation
  ([#1983](https://github.com/avalon-initiative/pyn/issues/1983)). The server verifies [SSH signatures](../commits.md#signed-commits)
  only, over the exact bytes that were signed, so every signed commit of a SHA-1 repository (rehashed) shows as
  unverified, and so do OpenPGP and X.509 signatures in a SHA-256 one, including those a git host adds to commits made on
  its web pages, and a signed commit whose id changed. The command counts them before it asks to continue. Keep the
  original `.git` then: it is the only copy that can still verify them.
- **Branch names:** every branch keeps its name, except one you rename into the default branch. A detached `HEAD` is
  refused, and so is a branch whose name cannot be carried (not UTF-8, or with a control character), which is named in the
  refusal; rename or delete it.
- **Submodules:** each entry is kept as a [submodule entry](../commits.md#submodule-entries) and no file of a submodule
  moves. When the history has any, the command warns before it asks, naming every path with each commit id it has had:
  note them down, as converting back writes a SHA-256 repository, where a SHA-1 id reads as its 40 digits followed by 24
  zeros. A server that does not keep submodules is refused before anything is sent. See
  [submodules in a workspace](../workspace.md#submodules).
- **Policy:** after the history, the [starter policy](../pyn-toml.md#the-starter-policy) is committed to the default branch as
  `.pyn/pyn.toml`, with the `--exclusive <glob>` paths added to its exclusive list, and written into the folder. The matching
  existing files become exclusive and read-only until locked; the default branch gets one more commit, which records the
  change of mode of all of them (one per 10,000 files), and a different version of one on another branch is
  [stranded](../pyn-toml.md#changing-policy) and listed when the move ends. An untracked `.pyn/pyn.toml` in the folder is sent instead of the starter policy.
  A default branch whose history already tracks `.pyn/pyn.toml` keeps it, and `--exclusive` is then a usage error.
- **Ignore rules:** the `.gitignore` files in the folder (those of the checked-out branch, uncommitted edits included) are
  written to [`.pyn/ignore`](../workspace.md#the-ignore-file) and committed to the default branch, before the policy and as
  its own commit. A nested file's rules are rewritten to apply from its folder, and deeper files follow shallower ones, so
  negations keep their effect. A line that only hides `.pyn/` is left out. `.git/info/exclude`, git's global excludes file
  and any `.gitignore` that git itself ignores (as a virtual environment writes) go to `.pyn/local_only/ignore`, which is
  not shared. An existing `.pyn/ignore` is never overwritten: one the default branch's history tracks stays as it is, and
  an untracked one in the folder is committed instead of the `.gitignore` rules. Other branches get the file when the
  default branch is merged into them; until then it shows as untracked on a branch without it. If the repository's policy
  makes `.pyn/ignore` exclusive during the move and someone else holds a lock on it, the command warns and leaves it in the folder to lock and commit. The
  `.gitignore` files stay, and PYN no longer reads them.
- **Regular files only:** the command reads and writes `.pyn/pyn.toml`, `.pyn/ignore` and `.pyn/local_only/` only as folders and
  regular files. A symbolic link or anything else there, or a folder where a file belongs, stops it with nothing changed.
- **No locks during the move:** the history is sent before the policy, under the new repository's
  [import policy](../pyn-toml.md#the-import-policy), so nothing in it needs a lock, whatever the server's initial policy
  makes exclusive. Until the policy is committed, anyone who can write to the new repository can push to it without locks, and
  a move that fails midway leaves a repository where every path is still shared. A change to an exclusive file needs a lock,
  which a move does not take, so these can be refused:
  - an existing empty repository, which keeps the policy it was created with until the history brings its own
    `.pyn/pyn.toml`: a history that changes or deletes a file that policy makes exclusive. A repository that does not exist
    yet may take it, and the refusal says so when it does;
  - a history that tracks `.pyn/pyn.toml` and changes or deletes a file that it makes exclusive, or merges
    such a change.

  Adding a file back after deleting it takes a lock too ([new files](../enforcement.md#new-files-need-no-lock)). For a
  repository that does not exist yet, a history that would be refused for it sends its whole default branch as the
  [first push](../commits.md#the-first-push-is-an-import), which takes no lock, within that push's limits. Otherwise the
  command locks the files added back, up to the [lock limit](../pyn-toml.md#lock-limit), before the push that adds them,
  and releases them after it; past the limit, or where the path is not exclusive on the server before that push, the move is
  refused.

  [Adding a file needs no lock](../enforcement.md#new-files-need-no-lock), and the server judges a push as a whole: a file that is
  added and changed again within one push is new, and one that an earlier push or a merge brought is changed, also when
  that push or merge brought only its deletion. So whether a
  history is taken depends on where the pushes are cut, which the command chooses (see **How**). Where two branches both change an
  exclusive file they already had when they parted, one of them cannot be moved.
- **A mode change partway through the default branch:** when a commit of the history makes existing files exclusive, the
  server adds its own commit recording the change on top of the push that carries it, so no later push of the default
  branch can follow. The command sends that commit and everything after it in one push, merged branches included. Where that is
  not possible the move is refused before anything is sent, naming the commit: more than 2000 commits or 50 merges follow it.
  Rewrite the default branch's history so that no commit touches `.pyn/pyn.toml` and keep the file in the folder untracked.
- **How:** everything the server would refuse is checked first, and a refusal lists the commits and changes nothing, on the server
  or in the folder: a submodule entry when the server is too old to keep one, a merge of more than two parents, a commit that changes no file when the server is too old to take one, a commit that changes more than
  10000 files, a tree over 100000 entries, a commit the server cannot store byte-for-byte (not in git's canonical form, or not
  UTF-8, or empty), a path or branch name the server does not take (a Windows device name, a
  file in `.pyn/local_only/`, a branch named as the folder of another), one path in two spellings, a `.pyn/pyn.toml` that is not valid, more than one
  root commit, a shallow clone, and an operation in progress (merge, rebase, cherry-pick, revert, bisect).
  The pushes are planned and judged by the server's rules before the first one, and exactly those are sent. Where the server
  would refuse one way to cut the history, others are tried: cuts in other places, larger pushes, another branch first. The move is
  refused when none of them is taken, naming the commits and files, and the branches to leave out where the rest can move
  without them (the first ten). A search takes at most 30 seconds; when it is given up, the refusal says so, as there may still be
  a way.
  Then every file the server lacks is uploaded, those at or under 1 MiB in [packs](../commits.md#packed-transfer) of at most
  `upload_part_size`, and the pushes are made, each of at most 2000 commits, 50 merges, 20000 changed files and 16 MiB of
  commits and trees; where only a larger push will do, 50000 changed files and 44 MiB. A commit merged into a branch whose branch is
  gone goes along with the merge, or through a temporary branch, deleted at the end, when the merge has no room for it.
  Where the default branch's history adds `.pyn/pyn.toml`, the commits that do not hold the adding one are normally pushed first.
- **Progress:** when standard error is a terminal, the command counts the commits it reads, the files it sizes and uploads and the
  commits it pushes and the tags it creates, each out of the total. Otherwise it prints no counts.
- **The server's version:** the rules the pushes are judged by are those of 0.4.6 and later, so an older server is refused before
  anything is sent. A server whose version is not a release number, such as a development build, counts as current. Only a
  missing capabilities route (404) means a server that is too old; any other failure of that request is reported as it is.
- **Storage limits:** the owner's, its resource owner's and the repository's own storage cap are read first. A limit already
  reached, or one that the history's files of up to 1 MiB plus the pieces of its largest larger file would pass (larger
  files are kept in pieces that versions share), refuses it before anything is sent, naming the limit, what counts against it and
  what the history needs. If the limits cannot be read the command warns that it could not check and goes on.
- **Times:** a commit whose author or commit time is out of range is refused before anything is sent.
- **The policy file in history:** it is always an exclusive file, so the same holds for it: the
  default branch may add `.pyn/pyn.toml` and change it again within one push, and another branch may add one of its own, which is
  not in force. Deleting it in the default branch's history, a version the server does not take as a policy, and a change on a
  branch that forked after it was added are refused before anything is sent, naming the branches and commits. For a
  branch, leave it out of the move (keep it as a tag in
  `.git`, then delete it) and make its change on the server afterwards. For the default branch's history, rewrite it so that
  no commit touches the file and keep the file in the folder untracked. A default branch tip (or untracked file) whose
  policy [shares `.pyn/pyn.toml`](../pyn-toml.md#pyntoml-is-a-tracked-file) is refused too, naming the entry; remove it or
  list the file under `[exclusive]` first. Earlier history may share the file as long as no push ends with that in force:
  the command cuts the pushes so, or sends a new repository the history as one import, and where neither works (an
  existing repository, or a history past an import's limits) it refuses before anything is sent.
- **The folder:** only after every branch is on the server does the command write `.pyn/local_only/config.toml` (server and
  repository), the revision each file is at, the branch the workspace is on, and `repo_tool = "pyn"`, last, which is what turns
  the folder into a pyn home. If the folder cannot be set up it stays a git home. If the server refuses midway, the repository
  stays on the server partly filled: the command deletes the temporary `pyn-convert-N` branches it made itself, where it can, and says
  which branches are left and how to start again (delete the repository when this run created it, or convert into another name; the command deletes
  only an empty repository it created, and says that nothing was sent when that is so). At the end it also checks that the default branch is at the converted tip, or on top of it
  where the server made its own commits for the mode changes (one per policy commit that locks files, and one per 10,000 paths);
  when that check itself cannot be made it says so rather than that the tip is wrong. When such a stop leaves a repository in which
  no path needs a lock yet, the command says so; delete the repository and convert again, or clone it, commit a
  `.pyn/pyn.toml` and push. If nothing reached a repository this run created
  (a refusal while uploading or pushing the first branch), it is deleted again.
- **`.git` is kept**, untouched, and ignored by pyn (a line in `.pyn/local_only/ignore`). Remove or move it when it is no longer
  needed (keep a copy if it holds signed commits); `pyn convert --home git` refuses while one exists.
- **Not carried over:** stashes, the index (staged changes), hooks, remotes and
  other git configuration. Files tracked through Git LFS arrive as their pointer files, with a warning. Files whose content on disk
  differs from the committed content (line-ending or filter conversions) show as modified in `pyn status`.

### The default branch of a moved repository

The command never picks the [default branch](../branches.md#branches-and-the-default-branch) by itself. Its policy applies
to the whole repository and clones start on it, so a branch you happen to have checked out does not become it unasked.

On a terminal it asks, listing the local branches and those of the remote (`origin`, else the checked-out branch's remote,
else the only one):

```text
Which branch is the default of acme/game? Its policy applies to the repository, and clones start on it.
   1) develop             only on origin, origin's HEAD
   2) acv-12-testing-pyn  checked out, not on origin
   3) main                only on origin
   +) a new branch: 'acv-12-testing-pyn' renamed
Number, name, part of a name to search, or + [develop]:
```

- Enter takes the branch in brackets: the remote's `HEAD`, else the default of the existing empty repository, else
  `main`, if one of them is a branch. Otherwise nothing is preselected.
- Part of a name narrows the list. A name that matches no branch offers to rename the checked-out branch to it.
- `+` renames the checked-out branch to a new name (`main` is suggested while no branch has it), which becomes the
  default; the old name is not created on the server. The branches in `.git` are not renamed.

`--default-branch <branch>` answers without asking, and `--default-from <branch>` added to it renames that local branch to
the new name. Without a terminal `--default-branch` is required, `--yes` or not. A name that is not a branch, or a new
name that already is one, fails (`128`) with nothing changed.

A default that only the remote has is moved as the last fetch left it, so run `pyn fetch` first for newer commits (and
when the list says a branch is not fetched). Where a local branch and the remote's differ, the local one moves, and the
confirmation says so. The remote is asked for its branches only when the command asks you; if it does not answer, the
list is what the last fetch saw. Other branches that exist only on the remote are not moved.

An existing empty repository whose default branch is another one has it changed before the history is sent, which needs
the administrator role. A server too old to choose a default branch accepts only `main`; with any other choice the
command stops and leaves no repository behind.

## Commands

| Command | On a git home |
| --- | --- |
| `status` | Also `-s`, `--porcelain` and `-b` in git's short format, and pathspecs (see [the short format](log-and-status.md#the-short-status-format)). Header (`On branch main`, or `HEAD detached at <id>`), a `STAGED`, `UNSTAGED`, `PATH` table, and a count line; `nothing to commit, working tree clean` when clean. States are `added`, `modified`, `deleted`, `typechange`, `untracked` and `unmerged`. Staged is `HEAD` against the index, unstaged is the index against the work tree, so a path can be in both. A folder with nothing tracked in it is listed once, as `dir/`. Paths are from the repository root. Mode changes count as modified; symlinks are compared by their target. |
| `diff` | Index against the work tree; one commit against the work tree (the paths in the commit or the index); two commits, or `a..b`. A name that is both a revision and a file needs `--`. Shows `old mode` and `new mode`, symlinks and binary files as git does. `--cached` and `--staged` compare the index with `HEAD` (or with one named commit). |
| `show [<rev>]` | Commit header and message, then the diff against the first parent; a merge commit prints git's dense combined diff (see [Merge commits in `show` and `log`](log-and-status.md#merge-commits-in-show-and-log)). |
| `log [<options>] [<rev>...] [--] [<path>...]` | Git's output: commit blocks, newest first across all parents, with git's history simplification for a path; revision ranges, formats, filters and diff output are in [Log on a git home](log-and-status.md#log-on-a-git-home). `--commits` is the pyn table. `--filter` fails. |
| `grep [<options>] [-e] <pattern> [<rev>...] [[--] <path>...]` | git's output over the work tree, the index (`--cached`) or revisions; see [Grep](inspection.md#grep). |
| `bisect <subcommand>` | git's binary search, output and state; see [Bisect](inspection.md#bisect). |
| `blame`, `annotate` | git's output for the line history of a file, following renames and merges; see [Blame](inspection.md#blame). |
| `files`, `ls` | `files` lists the index and `ls` lists `HEAD`'s tree. Every entry is `shared`, with no revision, lock or last change. |
| `add`, `restore --staged`, `commit` | See [staging](commits-and-branches.md#staging-and-committing). |
| `rm`, `mv` | See [Removing and moving](commits-and-branches.md#removing-and-moving). |
| `branch`, `switch`, `checkout`, `restore` | See [Branches, switching and the work tree](commits-and-branches.md#branches-switching-and-the-work-tree). |
| `reset` | See [Reset](commits-and-branches.md#reset). |
| `merge` | See [Merging](merge.md#merging). |
| `rebase` | See [Rebase](rebase.md#rebase). |
| `tag` | See [Tags](tags-and-signing.md#tags). |
| `stash` | See [Stashing](stash-and-hunks.md#stashing). |
| `clean` | See [Clean](work-trees.md#clean). |
| `submodule` | See [Submodules](work-trees.md#submodules). |
| `reflog` | See [Reflogs](inspection.md#reflogs). |
| `lfs` | See [Git LFS commands](lfs.md#git-lfs-commands). |
| `rev-parse`, `ls-files`, `ls-tree`, `cat-file`, `show-ref`, `shortlog`, `describe`, `name-rev` | See [Inspection commands](inspection.md#inspection-commands). |
| `verify-commit`, `verify-tag` | See [Signing](tags-and-signing.md#signing). |
| `sparse-checkout` | See [Sparse checkout](work-trees.md#sparse-checkout). |
| `format-patch`, `apply`, `am` | See [Patches](patches-and-hooks.md#patches). |
| `init` | See above. `pyn init` starts a pyn repository; `pyn init-git` starts a git one. |
| `login`, `logout`, `register`, `password`, `account`, `profile`, `key`, `token`, `user`, `org`, `invitation`, `team`, `repo`, `watch`, `unwatch`, `watching`, `activity`, `usage`, `setup`, `admin`, `whoami`, `version`, `member`, `role`, `invite` | Run as anywhere else; see [Refused commands](#refused-commands). |
| `lock`, `unlock`, `locks` | The Git LFS Locks API client, see [Git LFS](lfs.md). |
| `policy`, `audit`, `verify`, `summary`, `pr`, `issue`, `label` | Refuse; see [Refused commands](#refused-commands). |
| `config`, `clone` | Unchanged: they do not depend on the repository's home. A clone from a pyn server made inside a git repository is its own pyn workspace; a clone from a git URL is its own git repository. |

Revisions are `HEAD`, `@`, a branch, a tag (annotated tags are followed to their commit), a full or abbreviated id of 4 or
more digits, and any of `~N`, `^` and `^N` after one. Reflog forms (`HEAD@{2}`, `@{-1}`, `@{upstream}`, `@{push}`) are
described in [Reflogs](inspection.md#reflogs). SHA-1 and SHA-256 repositories are both read. Dates print in the
offset recorded in the commit, as git does.

On a git home, recorded submodules are inspected read-only for `status` and `diff`: a different submodule `HEAD`,
tracked edits (including staged edits), and untracked content are distinguished. Short status uses `M`, `m` and `?`
respectively; porcelain and the default table report these as modified. Dirt in recorded nested submodules keeps
its tracked or untracked category at the enclosing submodule. An uninitialized directory is clean;
a missing checkout is deleted. An initialized checkout with an unborn `HEAD` is inspected for staged and untracked
content; its diff uses the recorded gitlink ID. A submodule's files are not listed as superproject files.

On a git home, gitlink diffs use full-hex `Subproject commit <id>` lines, with `-dirty` for visible worktree dirt.
`--cached` compares recorded commits only. `submodule.<name>.ignore` in git config overrides the setting in the
worktree's `.gitmodules` (falling back to the index, then `HEAD`, when that file is absent), then
`diff.ignoreSubmodules`, then the command default (status includes untracked
content; diff ignores untracked-only content, including in nested submodules). `none`, `untracked`, `dirty` and `all`
select what is ignored; staged gitlinks remain visible in status even under `all`. `status` and `diff` take `--ignore-submodules[=<when>]` (a bare flag is `all`), which beats every configured setting and, under `all`, also hides staged gitlinks, as in git; a bad value is `fatal: bad --ignore-submodules argument: <value>` (`128`). Creating and updating submodules is `pyn submodule`, see [Submodules](work-trees.md#submodules). `diff --submodule` is not built.
With no worktree `.gitmodules`, an unmerged index entry for that file disables the recorded configuration fallback.

Differences from git, all deliberate or not yet done:

- Line endings and `ident` are converted as git does (see [Attributes and line endings](files.md#attributes-and-line-endings));
  `working-tree-encoding` is not applied.
- In color, `log` and `show` paint the `commit` line, the ref names (`color.decorate.<slot>`) and the diff; the lines of `--graph` are not colored.
- A nested repository that the index does not track is one untracked `dir/`.
- `stash apply` does not write `AUTO_MERGE`; `switch` and `checkout` print their own wording where git's differs, and the
  status after `stash pop` is pyn's table.

## Refused commands

Only the commands that act on the repository in the working directory refuse, with exit `128` and this message, naming the
home that has them:

```text
fatal: `pyn policy` needs a pyn server, and this repository is a git repository; `pyn convert --home pyn` will move it to one
```

These are `policy` (except `policy lint`, which runs on a git home), `audit`, `verify`, `summary`, `pr`, `issue` and `label`. `lock`, `unlock` and `locks` run on a git home against the LFS server's Locks API, or on a pyn server when the run names a repository there, see [Git LFS](lfs.md).

The account and server-level commands run from anywhere, including inside a git repository, because they address a server
through the global config (`--server`, `PYN_SERVER`, the user config file) and not the repository in the working directory:
`login`, `logout`, `register`, `password`, `account`, `profile`, `key`, `token`, `user`, `org`, `invitation`, `team`,
`repo`, `watch`, `unwatch`, `watching`, `activity`, `usage`, `setup`, `admin`, `whoami` and `version`. So are `member`, `role` and `invite`, which address one repository on a server: a git home has no workspace to name
it, so the repository comes from `--repo owner/name`, `PYN_REPO` or the user config, and without one they fail with
`no repository: this is a git repository, so pass --repo owner/name (or set PYN_REPO)` instead of the refusal above. The same
holds for `user add`, `whoami` (it prints the account when no repository is given) and `token create` without `--repos`. A
`.pyn` folder in a git repository is never read for these commands.

Two commands fail on a git home with exit `1`, as the other git-only commands do:

| Command | Why |
| --- | --- |
| `update` | Says it needs git transport. |
| `get` | Per-path revisions, which git has no equivalent of; not scheduled. |

`pyn convert` adopts the repository as a git home; moving it to a pyn server is `pyn convert --home pyn`, see [Moving to a pyn server](#moving-to-a-pyn-server).

## What pyn will not write

Any command that would write a work tree file with `working-tree-encoding` (other than UTF-8) stops first and changes
nothing (exit `128`, naming the path), because pyn does not apply it. Line endings, `ident` and filters are applied by every
writer, including `apply` and the patch modes of `checkout` and `restore`, which read the work tree file in repository form,
patch it and write it back converted. Filters run as described in [Filter drivers](files.md#filter-drivers).
The hooks pyn does not run yet (see [Client hooks](patches-and-hooks.md#client-hooks)) draw one warning naming the ones that exist
for the command. The split index, a sparse index and `GIT_DIR` are not supported, and the commands that talk to a remote are `ls-remote`, `fetch`, `pull`, `push`, `clone`, `remote show`, `update` and `prune`, and the submodule commands that clone or fetch (see [Transports and credentials](transports.md)).
