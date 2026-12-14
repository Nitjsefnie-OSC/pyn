---
title: "Work trees and submodules"
description: "Sparse checkout, linked work trees, submodules, bare repositories, a separate git directory and clean."
audience: user
---

# Work trees and submodules

Part of [Git compatibility](../git-compatibility.md). Sparse checkout, linked work trees, submodules, bare repositories, a separate git directory and `clean` on a git home.

## Sparse checkout

`pyn sparse-checkout init|set|add|list|reapply|disable|check-rules` keeps git's own state, so git and pyn read each other's:
`core.sparseCheckout` and `core.sparseCheckoutCone` in the work tree's config (`config.worktree`, with
`extensions.worktreeConfig` turned on in the shared config, as git does, and read back by pyn when that extension is set), the
patterns in `info/sparse-checkout` of the work tree's git directory, and the skip-worktree flag of the index entries. `set` and
`init` default to cone mode, as git does; `--cone` and `--no-cone` choose, and `--stdin` and `--skip-checks` work as in git.
`--sparse-index` is a usage error (pyn has no sparse index; `--no-sparse-index` is the default). A cone file that is not valid
cone patterns is read as non-cone patterns. Files with local changes that the new patterns leave out stay, with git's warning.
`check-rules` takes `-z`, `--rules-file` and `--cone`/`--no-cone`.

`switch`, `checkout <branch>`, `reset --hard`, `reset --mixed`, `restore --staged`, a fast-forward `merge`, `clone --sparse`
(the root files only, cone mode) write only the files the patterns include and add the other entries with
the skip-worktree flag. `status` ignores skipped entries and adds the line `You are in a sparse checkout with N% of tracked files
present.` after the branch line; `add` and `rm` refuse a path that only names skipped entries, with git's message and status `1`.
`ls-files -t` and `-v` show `S` for them.

Also sparse-aware, with git's rules: files outside the patterns stay out of the work tree and keep their skip-worktree
flag, and results are computed in the index and trees.

- A merge that is not a fast-forward, `cherry-pick`, `revert`, `rebase` (all backends pyn has) and `am` update the index for
  skipped paths without writing them. A conflict on a path outside the patterns is written to the work tree with its unmerged
  entries (the flag is dropped), is reported, and `merge --abort`, `reset --merge` and `reset --hard` put the file back as
  git does.
- `stash` (push, pop, apply, branch) leaves skipped files out; applying a stash that changes paths outside the patterns writes
  them to the work tree and drops their flag, as git does.
- `restore` and `checkout` of paths from the index leave skipped entries alone (a pathspec that names only skipped entries is an
  error); `--ignore-skip-worktree-bits` restores them and drops the flag. `restore -p` and `checkout -p` from the index, `reset -p`
  and `add -p` skip them.
- `reset --keep` and `--merge` update skipped entries in the index only. `apply --index`, `--cached` and `--3way` treat a skipped
  path the patch names as an ordinary one.

Still refused with an error that changes nothing, because git's result there is not worth copying yet: `restore` or `checkout`
from a tree when the tree has a different version of a skipped path or a path outside the patterns that the index lacks;
`--ignore-skip-worktree-bits` together with a tree; `restore -p`, `checkout -p`, `reset -p` from a tree that differs in a skipped
file; `stash -p`; applying a stash with `--index`, or one that conflicts, when it changes paths outside the patterns.
`add --sparse` and `rm --sparse` are not built. Covered by `git_sparse.rs` and `git_sparse_replay.rs`, which run each scenario on
two copies of a repository, pyn on one and git on the other, and compare the patterns file, the `ls-files -t` tags, the files,
`HEAD` and the in-progress state, for cone and non-cone patterns.

## Linked work trees

`pyn worktree` keeps git's own layout, so git and pyn work on the same linked work trees: `.git/worktrees/<name>/` holds `HEAD`,
`gitdir`, `commondir` and, while locked, `locked` (the reason and a newline, or empty), and the work tree has a `.git` file
`gitdir: <admin folder>`. `<name>` is the last component of the path, with a number appended when it is taken. Paths are written
absolute (no `worktree.useRelativePaths`).

| Command | Behaviour |
| --- | --- |
| `add [-f] [--detach] [--no-checkout] [--lock [--reason <text>]] [-b <branch>\|-B <branch>] [--orphan] [-q] <path> [<commit-ish>]` | Without `-b`/`-B`/`--detach`: a branch named `commit-ish` is checked out (refused when another work tree has it, unless `-f`), any other commit-ish is detached, and with no commit-ish the branch named like the folder is used or created at `HEAD`. `--orphan` makes an unborn branch with an empty work tree. A path that is registered but whose folder is gone needs `-f`, and `-f -f` when it is locked. Prints `Preparing worktree (...)` and `HEAD is now at ...` on stderr. The admin folder is `locked` (`initializing`) until the end, so `prune` leaves it alone. A failure removes what it made, and nothing else. |
| `list [-v] [--porcelain [-z]] [--expire <time>]` | The main work tree first, then the linked ones by admin folder name; `[branch]`, `(detached HEAD)`, `(bare)`, `locked` and `prunable`. Porcelain output is git's (`worktree`, `HEAD`, `branch`/`detached`/`bare`, `locked [reason]`, `prunable <reason>`). |
| `lock [--reason <text>] <worktree>`, `unlock <worktree>` | Create and remove `locked`. A work tree is named by its path or by a unique trailing part of it. |
| `move [-f -f] <worktree> <new-path>` | Renames the folder and rewrites `gitdir`; an existing folder as destination receives it. A locked work tree needs `-f -f`. Refused, forced or not, when the folder has no `.git` file or one that does not point back to the admin folder. |
| `remove [-f [-f]] <worktree>` | Refuses the main work tree, a locked one (`-f -f` overrides), one with changes or untracked files, or with a checked-out submodule (`-f` overrides the last two). A folder that has no `.git` file or one that does not point back is never removed, forced or not; one that is gone is dropped from the registry. |
| `prune [-n] [-v] [--expire <time>]` | Removes admin folders whose work tree is gone and that are not locked. |
| `repair [<path>...]` | Rewrites `gitdir` and the `.git` file so each points at the other, for the given work trees and for the others whose folder still exists. Exits with `1` when one could not be repaired. |

`repair` differs from git where git would take a folder from its owner: it leaves alone a folder that is the work tree of another
repository or another admin folder, a copy of a work tree that is still in its place, and a `.git` file behind a symbolic link.

Not built: `add --track`/`--guess-remote` and `worktree.guessRemote`, `--[no-]relative-paths`, carrying sparse and per-worktree config over to a new work tree
(`config.worktree`), the `HEAD` reflog of a new work tree, and `ORIG_HEAD`. `remove` and `move` do not run hooks.

### On a pyn repository

`pyn worktree` also works in a pyn repository that keeps the [local store](../workspace.md#the-local-store), with a server or
without one, with the same commands and flags. The layout is the same idea: the registry is `.pyn/local_only/store/worktrees/<name>/`
in the main workspace (`HEAD`, `commondir`, `gitdir` and, while locked, `locked`), and a linked folder has a file
`.pyn/local_only/worktree` holding `gitdir: <registry folder>`. Everything below is how a linked work tree behaves; see
[Linked work trees](../workspace.md#linked-work-trees) for what is shared and what is not.

Differences from a git home, besides the folders:

- **Needs the local store.** A workspace that opted out is refused with a message that names `pyn migrate`.
- **Any number of detached trees.** Each linked tree keeps its own detached `HEAD` in its registry folder (`refs/heads/HEAD`), so
  trees can be detached at different commits, and a rebase in one, which detaches, leaves the others alone. The main workspace's
  stays in the store's `refs/heads/HEAD`, where it always was. (In a git repository a ref of that name is shared, as any other.) The commit to start a branch from is named with
  `-b <new-branch> <commit-ish>`.
- **`--orphan`** needs a repository with no server, as only there a branch can exist before its first commit.
- **A branch used by another tree is not moved by the others.** `switch`, `checkout`, `rebase <upstream> <branch>`, `branch -d`, `-D`
  and `-M` over it refuse, as git's do. `branch -m` renames it and takes the other tree along: its `HEAD`, its record of the branch and
  a merge in progress there follow, and its `HEAD` log gets the one `Branch: renamed` line git writes. As in git it refuses while
  that tree is rebasing the branch, and it also refuses while that tree is running a command (it waits a second for its
  [workspace lock](../workspace.md#one-command-at-a-time), and then goes by the branch the tree is on). A tree that is gone or was
  moved by hand still has its branch, as in git. `worktree add <path> <branch>` refuses a branch another tree has unless
  `-f`; `fetch`, `pull` and `update` only move the branch of the tree that runs them, so a branch another tree has stays where it is
  until that tree pulls.
- **A branch that goes during a switch.** When another tree takes, moves, renames or deletes the branch while `switch`, `checkout` or the
  switch that starts a `rebase <upstream> <branch>` writes the files, `HEAD` is left detached at the commit of those files, so `status` and the
  next commit hold only the person's own changes. The command names the tree or says the branch is gone, gives the command that
  gets on a branch, and exits `1`; a rebase stops there. (git looks only at the start and then puts `HEAD` on the name.)
- **The `HEAD` log of a new tree** starts as git's: the commit it starts at, then `reset: moving to HEAD` when a branch's files
  are checked out. `reflog` and `HEAD@{n}` in a linked tree read that tree's log only.
- **`remove`** refuses (without `-f`) a tree with edited, deleted or staged files, files that no commit has, a merge or rebase
  under way, changes that `--autostash` put aside, or a git repository or another linked work tree inside it (git removes an inner
  work tree that is ignored; PYN asks for `-f`). The message says what to do: commit or stash, end the merge, move the inner one
  away, or `--force`. It also refuses the main workspace and, without `-f -f`, a locked tree.
- **`remove` and `move` wait** a second for a command that runs in the tree, or in one inside it, and then refuse, also with `-f`.
- **`move`** takes the registry entries of work trees inside the folder along (git leaves them pointing at the old place), and like
  `add` refuses a place inside a `.pyn` folder of the repository.
- **A refusal changes nothing.** A failed `add` takes back the files, folders, registry entry and branch it made, also in a folder
  that was there and empty, and puts back an entry it was replacing with `-f`. What another command made meanwhile stays.
- **Only the registry makes a folder a work tree.** A folder inside a work tree counts as another one only if the registry entry its
  pointer file names points back to it, so a commit that holds such a file hides nothing. A copy of a linked work tree is refused
  while the original is in its place, as both would share one `HEAD`.
- **Files** are written only through the workspace's own write helpers, never through a symbolic link, and neither is the pointer
  file by `repair`; a path that is a link is refused. Content the store lacks is fetched from the server
  (and with no server, the command stops with the usual "never downloaded" message before anything is written).
- **Not built here:** `add --track`, `--guess-remote`, `--[no-]relative-paths`, and carrying
  `config.worktree` over. `remove` and `move` run no hooks.
- **Locks go by account**, so two trees run by two different tokens hold separate locks, and a lock taken in a linked tree frees
  that tree's file only.
- **`pyn convert --home git`** refuses while linked work trees exist (remove them first). In the git repository it makes,
  `pyn worktree` is the git-home command above, and git reads its work trees.

## Submodules

`pyn submodule` keeps git's layout so git and pyn can continue each other's work: `.gitmodules` in the work tree
(`submodule.<name>.path`, `url`, `branch`, `update`, `shallow`, `ignore`, `fetchRecurseSubmodules` are read; `add`, `set-branch` and
`set-url` write `path`, `url` and `branch`), `submodule.<name>.url`, `active` and `update` in `.git/config`, the submodule's git
directory in `.git/modules/<name>` with `core.worktree` pointing back, and a `.git` file `gitdir: <relative path>` in its work tree.
A repository pyn builds passes `git submodule status`, `git fsck` and a clean `git status`, and the other way round; the tests check
both against git 2.43 and 2.56 (`crates/pyn-cli/tests/git_submodule_lifecycle.rs`). Nested repositories are cloned and fetched
through the same code as `pyn clone` and `pyn fetch`; no git program runs. `-q`/`--quiet` goes before or after the subcommand.

| Command | Behaviour |
| --- | --- |
| `add [-b <branch>] [-f] [--name <name>] [--depth <n>] [--] <repository> [<path>]` | Clones into `.git/modules/<name>`, writes `.gitmodules` and the config, and stages `.gitmodules` and the gitlink. A relative repository (`./`, `../`) is recorded as given and resolved against the current branch's remote (else `origin`, else the work tree) for the clone. An existing repository at the path is adopted (`Adding existing repo at ...`). A path already in the index is `fatal` (`128`); a kept git directory is reused only with `-f`. Not built: `--reference`, `--dissociate` (usage error), and refusing an ignored path. |
| `status [--cached] [--recursive] [<path>...]` | ` ` current, `-` not checked out, `+` at another commit than recorded, `U` merge conflict, then the id and the path, and for a checked-out submodule its name in git's order (`describe`, `--tags`, `--all`; git's `--contains` step is not tried). No command defaults to `status`. |
| `init [<path>...]` | Registers `submodule.<name>.url` (a relative url resolved), `update` (not `!command`) and `active`, and prints `Submodule '<name>' (<url>) registered for path '<path>'`. Without paths it follows `submodule.active`. |
| `update [--init] [--recursive] [--remote] [--checkout\|--merge\|--rebase] [-f] [-N] [--depth <n>] [<path>...]` | Clones a submodule that is not checked out (or reconnects its kept git directory), fetches when the recorded commit is missing (then that commit by id), and moves it by `submodule.<name>.update` or the flag: detached checkout, merge or rebase, with git's `Submodule path '<path>': checked out '<id>'` lines; `!command` runs the command with the id appended. `--remote` follows `origin/<branch>` (`submodule.<name>.branch`, `.` for the superproject's branch, else the remote `HEAD`) instead of the recorded commit. `update = none` skips. `shallow = true` in `.gitmodules` clones at depth 1. |
| `deinit [-f] (--all \| [--] <path>...)` | Refuses local changes without `-f` and a `.git` directory (not a gitdir file), empties the folder, removes `submodule.<name>` from `.git/config`; the git directory stays. |
| `sync [--recursive] [<path>...]` | Copies the resolved `.gitmodules` url to `.git/config` and to the submodule's remote. |
| `set-branch (-b <branch> \| -d) <path>`, `set-url <path> <url>` | Edit `.gitmodules`; `set-url` then syncs. |
| `foreach [--recursive] <command>` | Runs `sh -c` in each checked-out submodule with `name`, `sm_path`, `path`, `displaypath`, `sha1` and `toplevel` set; a failure is `fatal: run_command returned non-zero status for <path>` (`128`). |
| `summary [--cached \| --files] [-n <n>] [<commit>] [--] [<path>...]` | git's `* <path> <a>...<b> (<n>):` blocks with `>` and `<` first-parent commit subjects. Type changes between a file and a submodule are not summarized. |
| `absorbgitdirs [<path>...]` | Moves a `.git` directory inside a submodule to `.git/modules/<name>` and links both ways, recursively. |

**Recursion.** `fetch --recurse-submodules` fetches in every checked-out active submodule, and `=on-demand` (the default) only where the
index or a ref records a commit the submodule lacks (git decides by the commits it just fetched); `fetch.recurseSubmodules`,
`submodule.<name>.fetchRecurseSubmodules` and `submodule.recurse` are read. `switch`, `checkout` and `reset --hard` take
`--recurse-submodules` (and `--no-recurse-submodules`; `submodule.recurse` turns it on): afterwards each checked-out submodule is moved to the commit
now recorded, without cloning or fetching, and a missing commit is `fatal`. Without it a changed gitlink is left alone in the work tree and
shows as modified; a populated submodule never counts as an untracked directory in the way. `pull --recurse-submodules=yes` fetches and then updates. Committing a changed gitlink is an ordinary
`add <path>` and `commit`.

Not built: `diff --submodule`, `--also-filter-submodules`, `submodule.<name>.update` set to `!command` from `.gitmodules` (it is
not copied by `init`), `submodule.fetchJobs` and `-j` (one at a time), `--reference`, `fetch.recurseSubmodules` on `remote update`,
`merge`, `rebase` and `cherry-pick --recurse-submodules`, `mv` and `rm` of a submodule keeping `.gitmodules` in step, and `push
--recurse-submodules`. Messages for some failures (a clone that fails, a bad `--branch`) carry pyn's wording after the same `fatal:` line.

## Bare repositories

A folder that is itself a git directory (`HEAD`, `objects/` and `refs/`, and `core.bare = true` or no work tree) is a git home, found from
the folder or any folder inside it. `pyn init-git --bare` and `pyn clone --bare` / `--mirror` make one. A command that git runs
only with a work tree fails as git does, before looking at its options: `fatal: this operation must be run in a work tree` (`128`)
for `status`, `add`, `rm`, `mv`, `commit`, `restore`, `switch`, `checkout`, `merge`, `pull`, `rebase`,
`cherry-pick`, `revert`, `am`, `stash`, `clean`, `reset --hard`/`--merge`/`--keep`, `diff` with fewer than two revisions and no
`--cached`, `grep` without a revision or `--cached`, and `ls-files -o`/`-m`/`-d`. `reset --soft` works, and `reset` and `reset --mixed`
are `fatal: mixed reset is not allowed in a bare repository`.

Everything that reads history or refs works unchanged: `log`, `show`, `diff <a> <b>`, `blame` (of `HEAD` unless a revision is given),
`grep <rev>`, `branch` (a branch is never "checked out" in a bare repository, so its `HEAD` branch can be moved or deleted), `tag`,
`ls-tree`, `cat-file`, `rev-parse` (`--git-dir` prints `.` at the top; `--is-bare-repository`, `--show-toplevel` fails), `fetch`,
`push`, `remote`, `bisect` (which never checks out) and `worktree list` (`(bare)`). A bare repository writes no reflogs unless
`core.logAllRefUpdates` is set, as in git. `pyn`'s own folder is not created in one.

There is no work tree, so `log a.txt` without `--` is `fatal: ambiguous argument 'a.txt': unknown revision or path not in the working tree.` (`128`) unless `a.txt` is a revision, and paths after `--` are relative to the git directory wherever in it `pyn` runs: `../a.txt` is `outside repository` (`128`), as in git.

## Separate git directory

`pyn init-git --separate-git-dir` and `pyn clone --separate-git-dir` keep the git directory away from the work tree, which holds a
`.git` file `gitdir: <absolute path>`. Nothing else differs: git and pyn open the repository through that file, and a command run
inside the git directory itself fails as git does for the commands that need a work tree. 
`pyn init-git --separate-git-dir <dir>` in the work tree of an existing repository moves its git directory to `<dir>` (absent or empty,
its parent existing) and leaves or rewrites the `.git` file, then points each linked work tree's `.git` file at the moved
`worktrees/<name>` folder; it prints `Reinitialized existing Git repository in <dir>/`. The configuration is not edited, so
`core.worktree` stays as written, as in git. `-b` is ignored with `warning: re-init: ignored --initial-branch=<name>`, and an
`--object-format` that differs from the repository's is `fatal: attempt to reinitialize repository with different hash` (`128`,
before anything moves, where git moves first). A non-empty `<dir>` is `fatal: unable to move <old> to <dir>: Directory not empty`
(`128`), and a linked work tree is refused. Submodule work trees keep their relative `.git` files, which git does not rewrite
either. `pyn worktree list` names the real work tree as main where git names the moved git directory.

## Clean

`clean` removes the files git does not track from the work tree, and prints git's lines: `Would remove <path>` with `-n`,
otherwise `Removing <path>` (`-q` prints neither), paths relative to where you stand and a folder with a trailing `/`. It
refuses with `fatal: clean.requireForce defaults to true and neither -i, -n, nor -f given; refusing to clean` (`128`) unless
`-n`, `-f` or `-i` is given (or `clean.requireForce` is `false`), and `-x` with `-X` is `128`. Tracked files, submodule folders,
`.git` and pyn's own `.pyn` folder are never removed, and a link is removed as a link, never followed.

- Default: untracked files that no ignore rule hides (every `.gitignore`, `.git/info/exclude`, the global excludes file).
  Untracked folders stay unless `-d` or a path is named; with either, a folder whose contents are all to be removed is one
  `dir/` entry, and one that also holds ignored files is listed file by file so those stay.
- `-x` also removes ignored files (the standard rules are not read); `-X` removes only ignored files, and lists them inside
  untracked folders without `-d`.
- `-e <pattern>` adds an ignore rule for this run that wins over every file, including with `-x`; with `-X` it also selects.
- A nested repository the index does not track is left alone, silently when it is the folder itself and as
  `Would skip repository <path>` / `Skipping repository <path>` when it is inside an untracked folder (the rest of that folder
  is still removed). `-ff` removes nested repositories whole.
- Paths limit the clean to themselves and what is under them; standing in a folder limits it to that folder. Paths are
  git pathspecs, see [Pathspecs](files.md#pathspecs) (a folder also matches with a trailing slash, so `dir/*` takes `dir/` itself).
  A path outside the repository is `128`.
- `-X` with a glob lists an all-ignored folder as one `dir/` entry when the text before the glob's first wildcard can lead into
  it (`*.log` and `?` lead into every folder, `u*` only into folders starting with `u`), even if nothing inside matches, as git does.
- A folder you stand in is not removed: `Would refuse to remove current working directory` / `Refusing to ...`, then the
  folder's entries are listed with paths built from it, as git does.
- A path that cannot be removed prints `warning: failed to remove <path>` and the exit status is `1`.

With `-i` the items to remove are listed first (`Would remove the following items:`, in columns down the page of the
`COLUMNS` width, else 80), then the menu, with git's prompts and texts:

| Command | Does |
| --- | --- |
| `1` clean | Removes what is listed, with the usual `Removing <path>` lines (`-n`, `-q` and `-ff` apply). |
| `2` filter by pattern | Lists the items, then asks `Input ignore patterns>> ` until an empty line. Patterns are separated by spaces and are ignore rules (`!` negates, the last match wins); an item is dropped when a rule matches it, a folder above it, or a folder item with its trailing slash. A line that matches nothing prints `WARNING: Cannot find items matched by: <line>`. |
| `3` select by numbers | Numbers the items in rows (`*` marks the chosen), asks `Select items to delete>> `, and keeps only the chosen. Answers are numbers, `3-5` ranges (`3-` to the end), `*`, a case-insensitive unique name prefix, and `-` before any of them to unselect, separated by spaces or commas; `?` shows the help and an empty line finishes. A word that names nothing prints `Huh (<word>)?`. |
| `4` ask each | Asks `Remove <path> [y/N]? ` for each item; `y`, `ye` and `yes` in any case remove it, anything else keeps it. |
| `5` quit | Prints `Bye.` and removes nothing. |
| `6` help | Describes the commands. |

A menu answer is a number or a case-insensitive prefix of a command name (`c`, `f`, `s`, `a`, `q`, `h`); an empty answer or
`?` shows the menu or its help again, and anything else prints `Huh (<answer>)?`. A list that becomes empty prints
`No more files to clean, exiting.` and ends the run. End of input quits (`Bye.`), cancels a selection, and stops
asking. A folder holding a nested repository is one entry that, chosen, prints `Skipping repository <path>` for the
repository and removes the rest; a folder you stand in is the entry `./` and is handled as above once chosen. Nothing is
listed, and nothing printed, when there is nothing to clean. Colours (`color.interactive`) are not applied.

Differences from git: the order of the
lines inside a folder that holds a nested repository is by name, where git uses the file system's order (and prints the
folders in it without a trailing `/`, which pyn copies); names are laid out by their character count, not their
display width; and a last answer without a newline in `ask each` is read the way git reads it (an `y` stays the answer for
the items after it), but the filter prompt stops at the end of input where git can loop. Git 2.43 and 2.55 behave alike
for every answer the menu reads. Covered against the real git, on SHA-1 and SHA-256 repositories, by
`crates/pyn-cli/tests/git_clean.rs`, which compares exit status, the work tree and the actions taken, not the menu text.
