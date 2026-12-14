---
title: "Git compatibility"
description: "Where the pyn CLI follows git and where it deliberately differs, with exit codes and the pages per area."
audience: user
---

# Git compatibility

Decision #218: where pyn has an equivalent of a git command it uses git's name, flags, argument order and output shape,
so `alias git=pyn` works for everyday flows. pyn owns what git lacks (`lock`, `unlock`, `policy`, modes, leases,
organizations and teams). This page and the per-area pages it links are the compatibility table: every difference from git is deliberate and listed in them.
The table describes the CLI as it is. Conformance tests against git are tracked in #224. Everything below is about a repository on a pyn server unless it says *git home*; a
repository that lives in git is described in [On a git home](git/git-home.md).

## Conventions

Divergence rules:

1. **Every divergence is deliberate and listed.** A command, flag or argument form that differs from git has a row with a
   reason. If it is not in a table below, pyn behaves as git does or the gap is a bug.
2. **Never silently different.** A flag or argument form pyn cannot honour fails with a message; it is never ignored and
   never does something else. Where a `fatal:` message explains the refusal (for example a commit named to `diff --cached` on a pyn server), the table says so.
3. **A command pyn cannot run says so.** A name pyn has no command for, a git one such as `archive` or `notes` included,
   prints `pyn: '<cmd>' is not a pyn command. See 'pyn --help'.` and exits `1`, as git does for an unknown command. A command
   that needs a git repository refuses in a pyn server workspace: `clean` (and `rebase` without a local
   store) prints `pyn: '<cmd>' is a git command pyn does not support yet; see docs/concepts/git-compatibility.md.` (`1`),
   `grep`, `lfs`, `worktree` and `submodule` say that this is not a git repository (`1`), `blame` and `annotate` work in a
   workspace with a local store and say that this is not a repository anywhere else (`1`), and the
   inspection, maintenance and patch commands and `bisect` fail with `fatal: not a git repository (or any of the parent
   directories): .git` (`128`).
4. **`checkout` is reserved for git's meaning** (switch branches, restore paths). Taking a lock is `pyn lock`; a `checkout`
   that names neither a branch nor a file points at it.
5. **`checkin` is gone.** `pyn commit` is the command and there is no alias (decision #229, renamed in #230). `pyn checkin`
   is an unknown command. The server's `checkin` permission, route and audit action keep their names (API contract).
6. **pyn-owned commands are listed as pyn only** and are never given a git name: `lock`, `unlock`, `locks`, `policy`,
   `audit`, and the account, organization, team and server administration commands.
7. **Commits are git commits**: identified by their git commit id (SHA-256 on a pyn server), shown
   abbreviated, and named by hash, `HEAD`, `~N` and `^`. Git's wire protocol is spoken in process
   (see [Transports and credentials](git/transports.md)), and there is no dependency on git: git does not
   need to be installed. `pyn convert` moves a repository between the two homes.
8. **Listings are aligned tables** with the path or variable column last, not git's free-form blocks. This is a
   repository-wide difference: it keeps columns such as mode, lock and revision readable.

9. **A repository has one home**: a pyn server or git (or neither yet: `pyn init` with no server starts a local pyn
   repository, see [working with no server](workspace.md#working-with-no-server)). In a git repository pyn behaves as git, through its own
   implementation, and commands that act on the repository and only a pyn server provides refuse and say so; see [On a git home](git/git-home.md).

Exit codes follow git: `0` success, `128` for a failure (message prefixed `fatal: `), `129` for a usage error such as
an unknown flag on a supported command (raised by the argument parser, which names the flag and the command's usage),
`1` for an unknown or git-only command. `diff --exit-code` and `-q` exit `1` when there are differences, as in git.
When the reader of standard output goes away early (`pyn log | head -1`), every command stops quietly with `0`, where git
is killed by `SIGPIPE`.
Messages that git writes to standard output (for example the nothing-to-commit notice and the unmerged-path listing of a
conflicted commit) go to standard output, and errors to standard error. `fetch`, `pull` and `push` outside any repository fail
with `fatal: not a git repository (or any of the parent directories): .git` (`128`). The statuses are checked against git by
`crates/pyn-cli/tests/git_exit_status.rs`, which runs the same command on twin repositories under git and pyn, for error
paths and for successful runs of the supported commands, and compares the exit status and whether standard output and
standard error carry anything, and that a line both print (paths and ids normalised) is on the same stream; a line only
one of them prints is not compared; its allow-list names the differences that remain. During a rebase, a replayed
commit that merges cleanly prints no `Auto-merging` line, as git (a merge commit recreated by `--rebase-merges` does); a
conflicted one prints it with the `CONFLICT` lines on standard output. Where git exits `128` for a bad
value of an option of `log` or `show` (a missing `--since` value), and `255` for a failed
`reflog expire` or `reflog delete`, pyn does the same.

Deliberate status differences that remain:

- **Options of `log`, `show` and `reflog`**: a long option git does not have is `fatal: unrecognized argument` (`128`), as in
  git. pyn checks the name against a list of git's long options taken from its manual (`git_log_options.rs`), so a real git
  option that is not built stays a usage error (`129`). Short options and `reflog expire` or `delete` options are not checked
  against a list: an unknown short one is `128`.
- **`status --porcelain=<version>`** takes `v1` (or `1`); an unknown version such as `v9` is `fatal: unsupported porcelain
  version` (`128`), as git, and `v2` is not built, a usage error (`129`).
- **`rev-parse` with an option it does not know** echoes the option and exits `0`, as git does; `name-rev` with no commit
  prints nothing and exits `0`; `shortlog` outside a repository reads a log from standard input, and with a terminal or a
  revision is a usage error (`129`).
- **`config --remove-section` and `--rename-section`** are not built, a usage error (`129`) where git succeeds or says `fatal: no such
  section` (`128`).
- **`pyn diff` outside a repository** compares two existing paths as `--no-index` does, as git does; anything else asks for a
  server (`128`), where git prints its `--no-index` usage (`129`).

Statuses used below:

| Status | Meaning |
| --- | --- |
| same | Name, arguments and output shape as git. |
| different | Supported, with a deliberate difference; the reason is given. |
| unsupported | Fails with a message; no plan (see [Not planned](git/commands.md#not-planned)) or no pyn equivalent. |
| pyn only | No git equivalent; pyn's own. |

Global options: pyn takes `--server`, `--token` and `--user` before the command and `--repo` before or after it (also as
`PYN_SERVER`, `PYN_TOKEN`, `PYN_USER`, `PYN_REPO`), and has no git global flags: `-C <dir>`, `-c <key=value>`, `--git-dir` and
`--work-tree` fail with a usage error (exit `129`). `--version` and `--help` behave as in git.

## Pages

| Page | Covers |
| --- | --- |
| [Command tables](git/commands.md) | The daily set, history and inspection, branching and merging, the pyn-only commands, and what is not planned. |
| [Remotes](git/remotes.md) | Remotes on both homes, querying them, fetch, shallow repositories and partial clones. |
| [Pull, clone and push](git/pull-clone-push.md) | Pull, clone from a git URL, bundles, push, and text from a remote. |
| [Transports and credentials](git/transports.md) | URLs, local paths, ssh, smart HTTP, credentials and limits. |
| [On a git home](git/git-home.md) | Which home, moving between homes, the git-home command table, refused commands and what pyn will not write. |
| [Ignored files, attributes and pathspecs](git/files.md) | Ignore rules, line endings, diff, merge and whitespace attributes, filter drivers and pathspecs. |
| [Log, show and status](git/log-and-status.md) | `log`, merge commits in `show` and `log`, rename and copy detection, and the short status format. |
| [Commits, branches and reset](git/commits-and-branches.md) | Staging and committing, commit flags and editor, removing and moving, branches and switching, and reset. |
| [Merging on a git home](git/merge.md) | `merge`, strategies and options, octopus merges, renames and the merge message editor. |
| [Cherry-pick, revert and rebase](git/rebase.md) | `cherry-pick`, `revert`, `rebase` and rebasing merges. |
| [Tags and signing](git/tags-and-signing.md) | Tags, signing and verifying. |
| [Stash and choosing hunks](git/stash-and-hunks.md) | `stash`, the patch modes and interactive `add`. |
| [Work trees and submodules](git/work-trees.md) | Sparse checkout, linked work trees, submodules, bare repositories, a separate git directory and `clean`. |
| [Search and inspection](git/inspection.md) | `grep`, `bisect`, `blame`, reflogs, config flag forms, inspection commands and the mailmap. |
| [Patches and hooks](git/patches-and-hooks.md) | Patch commands and client hooks. |
| [Storage maintenance and packs](git/storage.md) | Storage maintenance, auto gc and the pack library. |
| [Git LFS](git/lfs.md) | Git LFS on a git home and the `pyn lfs` commands. |

## Where sections moved

Each section of this page moved to a per-area page under the same heading, so its anchor is unchanged there.

| Former section | Now |
| --- | --- |
| Daily set | [commands.md](git/commands.md#daily-set) |
| History and inspection | [commands.md](git/commands.md#history-and-inspection) |
| Branching and merging | [commands.md](git/commands.md#branching-and-merging) |
| Remotes, and its subsections up to Partial clones | [remotes.md](git/remotes.md) |
| Pull, Clone from a git URL, Bundles, Push, Text from a remote | [pull-clone-push.md](git/pull-clone-push.md) |
| Transports and credentials, and its subsections | [transports.md](git/transports.md) |
| pyn only | [commands.md](git/commands.md#pyn-only) |
| Not planned | [commands.md](git/commands.md#not-planned) |
| On a git home, Which home, Leaving a pyn server, Moving to a pyn server, Commands | [git-home.md](git/git-home.md) |
| Refused commands, What pyn will not write | [git-home.md](git/git-home.md) |
| Ignored files, Attributes and line endings, Pathspecs | [files.md](git/files.md) |
| Log on a git home, Merge commits in `show` and `log`, Rename and copy detection, The short status format | [log-and-status.md](git/log-and-status.md) |
| Staging and committing, Removing and moving, Branches, switching and the work tree, Reset | [commits-and-branches.md](git/commits-and-branches.md) |
| Merging, Merge message editor | [merge.md](git/merge.md) |
| Cherry-pick, Revert, Rebase | [rebase.md](git/rebase.md) |
| Tags, Signing | [tags-and-signing.md](git/tags-and-signing.md) |
| Stashing, Choosing hunks, Interactive add | [stash-and-hunks.md](git/stash-and-hunks.md) |
| Sparse checkout, Linked work trees, Submodules, Bare repositories, Separate git directory, Clean | [work-trees.md](git/work-trees.md) |
| Grep, Bisect, Blame, Reflogs, Config flag forms, Inspection commands, Mailmap | [inspection.md](git/inspection.md) |
| Patches, Client hooks | [patches-and-hooks.md](git/patches-and-hooks.md) |
| Storage maintenance, Packs (library) | [storage.md](git/storage.md) |
| Git LFS | [lfs.md](git/lfs.md) |

## Open items

- Unknown flags on supported commands are a usage error (`129`) from the argument parser, not a message that says the git
  flag is unsupported; the remaining gaps are tracked in #223 and #224.
- On a pyn server the output shapes of `pyn status` and `pyn commit` are not aligned with git's, and `-C <dir>` and other
  global git flags are not taken.
