---
title: "Search and inspection"
description: "grep, bisect, blame, reflogs, config flags, the inspection commands and the mailmap on a git home; blame also in a pyn workspace."
audience: user
---

# Search and inspection

Part of [Git compatibility](../git-compatibility.md). `grep`, `bisect`, `blame`, reflogs, config flag forms, the inspection commands and the mailmap on a git home.

## Grep

`grep` prints git's lines for the pattern: `<path>:<line>` (with `-n`, `<path>:<number>:<line>`), paths relative to where you
stand, quoted as git quotes them, in index order, and with revisions `<rev>:<path>` for each revision in turn. The exit
status is `0` when anything matched (also under `-q`), `1` when nothing did, `128` for a fatal error (no pattern, a bad
pattern, an unknown revision or path, `--cached` with a revision) and `129` for a usage error. A file is binary when its `diff`
attribute is unset (`-diff`, or a driver with `diff.<name>.binary` true), not binary when it is set (or the driver's `binary` is
false), and otherwise when it has a NUL in its first 8000 bytes; a binary file prints `Binary file <name> matches` once (`-a` searches it as text without reading attributes, `-I` skips it); `-c` and `-l`
treat it like any other file. Without a revision only tracked, regular files are searched, from the work tree (a file deleted
there is skipped, an intent-to-add file is searched, an unmerged path once); `--cached` reads the index and leaves out
unmerged and intent-to-add paths. Symbolic links and submodules are never searched. Options go before the pattern, as git
requires, and `--` ends the revisions. Pathspecs are git's (see [Pathspecs](files.md#pathspecs)) and default to the current folder. The settings `grep.lineNumber`, `grep.patternType`
(`default`, `basic`, `extended`, `fixed`), `grep.extendedRegexp`, `grep.fullName` and `core.quotePath` are read; colour is
never produced.

Patterns are POSIX basic expressions by default (`-G`), extended with `-E` (the last of `-G`, `-E`, `-F` wins), or fixed
strings. The GNU additions git relies on work in both: `\w \W \s \S \b \B \< \>`, and in basic expressions `\| \+ \?`.
Expressions are translated for the `regex` crate in `crates/pyn-cli/src/git_home/grep_regex.rs`, with the error messages of
the GNU library (`fatal: command line, '<pattern>': Unmatched ( or \(`; `-e option, '...'` for `-e`). A pattern is split at
newlines into several, as git does. `--and`, `--or`, `--not` and parentheses combine patterns per line with git's
precedence (`--not`, then `--and`, then `--or`, which juxtaposed patterns also mean); a stray `--or` is ignored as git does.
A plain pattern list that matches an empty line also matches the empty line git imagines after a final newline (so
`grep -n '^$'` reports one more line for a file that ends in a newline), exactly as git does, but not with `-v`, `-w` or
`--and`/`--not`/parentheses.

`-M[<num>]` looks for lines a commit moved within the file and `-C[<num>]` for lines it copied from other files, a port of git's `find_move_in_parent` and `find_copy_in_parent`: the lines still blamed on the commit after the diff against a parent are cut into entries (runs contiguous in both files), an entry whose letters and digits (plus one) do not exceed the score (`-M` 20, `-C` 40) stays on the commit, and the best run an entry shares with the parent file (ties go to the later one) is blamed on the parent, the rest searched again. `-C` also searches the parent files the commit changed, `-C -C` every file of the parent when the commit's file is new, `-C -C -C` always. The score is attached (`-M30`, not `-M 30`), and as in git `-CC` is one `-C` with the score `C`, which reads as 0, the default. `--incremental` lists a commit's entries in git's order (what scored too little is listed first, in the order the search left it), except that entries that start at the same source line and reach a commit in separate batches (a merge, a move and a diff) can be ordered differently from git.

What differs, all of it refused or documented rather than silently different:

| Difference | pyn |
| --- | --- |
| Back-references (`\1`, `(a)\1`) | Fatal error `back-references are not supported` (`128`); a reference to a group that does not exist gives git's `Invalid back reference`. |
| Alternation with `-w` | The regex engine takes the first branch that matches, where the GNU library takes the longest: `grep -Ew 'a\|ab'` can miss a word git finds. Without `-w` a line matches either way. |
| ``\` ``, `\'` | Refused (`128`): git's result depends on how it reads the file, not on the line. With `-i`, a backslash before a lowercase letter that is not an operator (`\a`) is refused: git matches nothing there. |
| Locale | Matching is by characters in UTF-8, as in a UTF-8 locale; `[[:alpha:]]` and similar classes are ASCII only. A pattern that is not valid UTF-8 is refused. |
| Binary attributes | `-diff` (and `binary`) makes a file binary and `diff` forces text, as in git; `--textconv` searches the output of the driver's `textconv` (and a NUL in that output makes it binary), which is off without the flag. |
| Revisions | Commits and tags that peel to one (`HEAD~2`, a branch, a hash); a tree such as `HEAD:sub` is not a revision here, so it is read as a path and fails with git's `ambiguous argument`. |
| Not built (usage error `129`) | `--untracked`, `--no-index` (so also searching outside a repository), `--recurse-submodules`, `--exclude-standard`, `-o`, `-L`, `-z`, `-f`, `-m`, `-P`, `-A`, `-B`, `-C`, `-p`, `-W`, `--column`, `--heading`, `--break`, `--color`, `--all-match`, `--max-depth` and abbreviated long options. |

Covered against the real git, on SHA-1 and SHA-256 repositories, by `crates/pyn-cli/tests/git_grep.rs` (output, order and
exit status for the work tree, the index, revisions, binary files, subfolders, conflicts and a few hundred patterns of
both syntaxes) and `crates/pyn-cli/tests/git_exit_status.rs`, which compare only behaviour the git releases in use agree on.

## Bisect

`bisect` is `git bisect` with the same search, text, exit statuses and state. `start [<bad> [<good>...]] [-- <path>...]`
begins (a bare `start` waits for `bad` and `good`), `good`/`old` and `bad`/`new` (or the words chosen with
`--term-good`/`--term-old` and `--term-bad`/`--term-new`) answer for the commit checked out or the revisions named, `skip`
takes revisions or `<a>..<b>` ranges, `next` repeats the step, `reset [<commit>]` ends it, `log` prints the record,
`replay <file>` redoes one, `terms` prints the words and `run <command>...` answers by exit status until the bad commit is
found. `--no-checkout` leaves `HEAD` alone and moves `BISECT_HEAD`; `--first-parent` follows only first parents.

Each step prints `Bisecting: N revisions left to test after this (roughly M steps)` and `[<id>] <subject>`, and checks the
commit out detached (the reflog line is `checkout: moving from <branch or id> to <id>`). The commit tried is the one git
picks: the candidates are the commits reachable from the bad one and not from the good ones (history-simplified for a path
limit), each weighed by how many candidates it reaches, and the one closest to half wins, with git's tie rules and its
choice away from skipped commits. When a bad commit has no candidate before it, `<id> is the first bad commit` follows with
the commit message and diffstat, and the bisection stays recorded until `reset`. Good commits that are not ancestors of the
bad one make it test their merge base first (`Bisecting: a merge base must be tested`). Exit statuses are git's: `0` for a
step and for the report, `1` for an error, `2` when only skipped commits are left, `3` for a bad merge base, `4` when a path
limit leaves nothing to test, `129` for a usage error and `128` for a fatal one. `run` ends with `0` once the first bad
commit is found. The command's status `0` means good, `125` skip and `1` to `127` bad; a status of `128` or more ends the
run, and `bisect run` then exits with `256` minus that status. A first status of `126` or `127` makes `run` try the command on
a good commit before it believes the status.

The state is git's, byte for byte: `BISECT_START`, `BISECT_LOG`, `BISECT_TERMS`, `BISECT_NAMES`, `BISECT_EXPECTED_REV`,
`BISECT_ANCESTORS_OK`, `BISECT_FIRST_PARENT`, `BISECT_HEAD` and `BISECT_RUN` in the git directory of the work tree, and
`refs/bisect/<bad>`, `refs/bisect/<good>-<id>` and `refs/bisect/skip-<id>`. A bisection started by either tool continues
in the other, and a log from either replays in the other.

What differs, all of it refused or documented rather than silently different:

| Difference | pyn |
| --- | --- |
| `visualize`, `view` | Usage error (`129`): they start `gitk` or `git log`. |
| `skip <a>...<b>` | Usage error (`129`); `<a>..<b>` is built. |
| Pathspecs | Git's, see [Pathspecs](files.md#pathspecs), relative to where `start` and the later steps run. |
| Prompts | With a terminal on standard input, the questions git asks (`Do you want me to do it for you [Y/n]?`, `Are you sure [Y/n]?`) are asked and answered there; otherwise git's non-interactive answers apply. |
| Wording | Messages say `pyn bisect` where git says `git bisect`; the text in `BISECT_LOG` stays `git bisect` so both tools read it. The report quotes the terms (`first 'bad' commit`) as git 2.55 does; older gits print them bare. |
| `bisect run` | The command runs through `sh -c` from the work tree root, as git runs it. |
| Linked work trees | Each work tree has its own state, as in git. |

Covered against the real git, on SHA-1 and SHA-256 repositories, by `crates/pyn-cli/tests/git_bisect.rs` (a bad commit at
several places of a straight history, random merge histories with equal and skewed commit times, skipped commits and
ranges, path limits, `--first-parent`, `--no-checkout`, custom terms, `run`, `reset`, `replay`, and bisections that git
starts and pyn continues, and the reverse; output, exit statuses, `HEAD`, refs and files are compared) and
`crates/pyn-cli/tests/git_exit_status.rs`, which compare only behaviour the git releases in use agree on.

## Blame

`blame` and `annotate` print git's lines: for each line of the file at `<rev>` (the work tree file when no revision is
given) the commit that last changed it, found by diffing along the parents as git does. A parent whose file is identical
takes all of it; otherwise each parent in order takes the lines that are unchanged against it, so a merge hands a line to
its first parent when both have it. A file that is not in a parent under the same path is looked up as a rename (exact
content, then a uniquely same-named file at least 75% similar, then the best match of at least 50%) and
followed; `-f` shows the old names. The diff is a port of git's own line diff with its hunk placement and
`diff.indentHeuristic`, so ambiguous insertions land on the same lines. Every layout is git's: the default (abbreviated id
with `^` on boundary commits, author, date, line number, aligned), `-e`, `-s`, `-f`, `-n`, `-l`, `-t`, `-b`, `--root`,
`--abbrev=<n>`, `--date=<mode>`, `-p` and `--line-porcelain`, and
`annotate`'s tab-separated layout (also `-c`). `-L <start>,<end>`, `,+<n>`, `,-<n>`, `/<regex>/` (a basic expression)
and `^/<regex>/` anchors work as git reads them, repeated or overlapping, and so does `-L :<funcname>` (see below). `-w` ignores whitespace when comparing a commit
with its parent. `--incremental` prints each entry in the order the walk settles it (the line, its original line and the run length, then the commit's details the first time and the `previous` and `filename` lines every time), the way git prints it, and nothing else; `--progress` is refused with it as with the porcelain formats. `--minimal` spends extra cycles on a smaller diff. `--first-parent` follows only the first parent of each merge. Revisions are `<rev>` (before or after the file, with or without `--`), `<a>..<b>`, `<a>...<b>` (the merge bases are excluded, so one side must contain the other) and `^<rev>`;
commits reachable from the excluded side are boundaries, and so are root commits unless `--root` or `blame.showRoot`.
`blame.blankBoundary`, `blame.showEmail`, `blame.date`, `blame.coloring`, `color.blame.repeatedLines`, `color.blame.highlightRecent`, `blame.ignoreRevsFile`, `blame.markIgnoredLines`, `blame.markUnblamableLines`, `diff.indentHeuristic` and `core.abbrev` are read. Author and committer names and emails are mapped by the [mailmap](#mailmap).

`--date` takes git's modes: `default`, `iso`, `iso-strict`, `rfc`, `short`, `relative`, `unix`, `raw`, `human`, each of them with a `-local` suffix (the local zone, read from `TZ`; `local` alone is `default-local`), `format:<strftime>` and `format-local:<strftime>` (`%z`, `%s` and `%%` as git reads them, `%Z` empty unless local), and `auto:<mode>`, which is the mode only when standard output is a terminal and `default` otherwise. `annotate` always prints ISO dates, in the local zone when `blame.date` says `-local`, as git does.

`--ignore-rev <rev>` (repeatable) and `--ignore-revs-file <file>` (also `blame.ignoreRevsFile`, any number of files, an empty name clears the list so far) blame past a commit: the lines it changed are matched to the parent lines they most resemble (a port of git's byte-pair fingerprint matcher, which keeps the line order), and a line with no match stays on the ignored commit as unblamable. A file holds full ids, with `#` comments and blank lines allowed; an id that is not a commit is skipped, a name that is not an id is a fatal error (`128`), as is a missing file or an `--ignore-rev` that does not resolve. `blame.markIgnoredLines` marks lines blamed past an ignored commit with `?` before the id and `blame.markUnblamableLines` marks the ones that could not be matched with `*` (and the porcelain formats print `ignored` and `unblamable` after the line's header, as git 2.51 and later do; earlier git prints neither).

`--reverse` walks forward: for each line of the file at `<old>` it shows the last commit in `<new>` that still has it. It takes `<old>..<new>` (or `^<old> <new>`), or a lone `<old>` for `<old>..HEAD`; `<old>` and its ancestors are boundaries. It cannot be combined with `--contents` (`128`). With `--first-parent` the walk goes up the first-parent chain from the newest commit to `<old>`: that commit must be named (`HEAD` alone is `128`), more than one is `128`, and a `<old>` the chain does not reach is `128` (`--reverse --first-parent together require range along first-parent chain`).

`-L :<funcname>` takes a basic regular expression (up to the first `:`) and blames from the first line that matches it and is a function line, up to the line before the next function line, or the end of the file. A function line is one the path's diff driver's `funcname` or `xfuncname` pattern accepts, else one starting with a letter, `_` or `$`. A path with the built-in `diff=ini` driver is a usage error (`129`), as that pattern is not built. As in git, the expression cannot be an end of a range (`3,:name` is `129`), and a second `-L` searches from the line after the previous range unless it is `^:`.

`--color-lines` paints the id, name and date columns of every line of an entry after its first (a run of lines from one commit) in `color.blame.repeatedLines` (cyan), and `--color-by-age` paints each line by the author time of its commit with `color.blame.highlightRecent`, a list of `<color>,<date>,<color>,<date>,...,<color>` (default `blue,12 month ago,white,1 month ago,red`): the first color whose date is not before the commit. When both are given a repeated line takes the repeated-line color. `blame.coloring` (`repeatedLines`, `highlightRecent` or `none`) chooses the same when no flag is given, and any flag replaces it. The colors are written whether or not output is a terminal, as git does; `-c`, `annotate` and the porcelain formats are not colored. An invalid color in either setting is reported as git does (a fatal error, `128`, for `highlightRecent`).

`-S <file>` reads grafts: each line is a commit id followed by the ids that become its parents, one per line (blank lines and `#` lines are skipped, a malformed line is reported on standard error and skipped, a later line for a commit wins, an unreadable file is `128`). The blame walk then sees the commits with those parents, and a commit given none is a root. The grafts reach the revision walk too: with a revision range or `--reverse` the excluded side, the merge bases of `<a>...<b>`, the children `--reverse` walks and the `~` and `^` steps in a revision name all see the replaced parents, so a name such as `HEAD~4` that no longer exists after a graft is a fatal error (`128`).

A modified work tree file is blamed on `Not Committed Yet <not.committed.yet>` at the current time, with `HEAD` (and
`MERGE_HEAD`) as parents; `--contents <file>` (or `-` for standard input) does the same for another file's content as
`External file (--contents)`. A file that is not in `HEAD` or the index is a fatal error (`128`), as is a path missing
from the named revision. A binary file is blamed line by line like git does, not refused. The exit status is `0`, `128`
for a fatal error and `129` for a usage error.

### Blame in a pyn workspace

In a [workspace with a local store](../workspace.md#the-local-store), `blame` and `annotate` are the same code on the
store, a repository in git's format that holds the whole history: every option, the output and the exit status are git's,
byte for byte, for shared files. Revisions, ranges and `<rev> -- <path>` name what `pyn log` does there (`HEAD`, branches,
tags, abbreviated ids, a detached `HEAD`), and `blame.*` and the other settings are read from the git configuration pyn
already reads (the user's and the store's). What differs:

- **Contents are fetched.** The store holds the contents of what was checked out only. When blame reads a version the
  store lacks, it fetches that version and the next few older ones of the file (up to eight, side by side, never past a
  `^<rev>` boundary), each checked against its id and kept in the store, so a `-L` near the top asks for few and the next
  blame asks for none. The server has no route for several contents in one request, so each is one
  `GET .../objects/<id>`. Nothing is printed until blame is done, so with no server connection and a content missing the
  command fails and prints nothing; a repository made with `pyn init` and never given a server has the whole content and
  never asks for one. A commit or tree missing from the store is not fetched: the store says it is damaged.
- **Uncommitted lines** read the work tree file as `Not Committed Yet`, with `HEAD` as the parent, or with `HEAD` and the
  commit being merged as parents during a merge; a file added with `pyn add` and not yet committed is blamed whole on
  it. What `pyn add`, `pyn mv` and `pyn rm` staged stands in for git's index, so a staged rename is followed.
  `--contents` and the work tree file are used as they are, without the line-ending conversion of attributes.
- **Exclusive files show their revision.** For a path whose newest revision is exclusive, the default layout adds the
  revision of each line's commit (`r3`) as a column directly after the commit id, as `pyn log <path>` does for its `REV`
  column, taken from the server's history of the path in one request. It is left out when the workspace does not record
  the path as exclusive (by its record of the files, or the policy for a new file; no request is made), in a
  repository with no server, and when the server cannot be asked; it is never in `-p`, `--line-porcelain`,
  `--incremental`, `annotate` or `-c`. This is the one output difference from git.
- A workspace without the local store is refused, with how to turn it on (`pyn config set local_store true`, then
  `pyn update`).

What differs, all of it refused or documented rather than silently different:

| Difference | pyn |
| --- | --- |
| Not built (usage error `129`) | `-L :<funcname>` on a path with the `diff=ini` driver, abbreviated long options and the other revision-list options. |
| Work counters | `--show-stats` prints git's three counters after the output (none with `--incremental`, as in git): the blobs it read, the patches it computed and the commits it passed blame through. They follow git's origin cache (a file is held while an origin may need it, handed to a parent that has the same file, and dropped once a commit has passed its blame on or a parent is left with no lines), which pyn mirrors; the tests compare them with git on merges, moves, copies and ignored revisions. |
| Score debug | `--score-debug` prints each entry's score (letters and digits of its lines, plus one) and its origin's reference count after the id, as git does (not with `-c` or `annotate`, which git keeps unchanged). The count is the origin's entries plus the live origins that name it as their previous one; with `--ignore-rev` across merges it can differ from git's by one on rare histories. |
| Progress | `--progress` is accepted and prints nothing; with a porcelain format it is fatal as in git. |
| Dates | A `format-local:` pattern with `%s` pads its column as git does in an eastern zone, which may differ by spaces in a western one. `%Z` in a local format prints the offset, not the zone name. |
| Diff algorithm | `--diff-algorithm=<name>` is checked (an unknown name is a usage error) and, as in git, changes nothing: blame always finds changes with Myers (`--minimal` aside), and `diff.algorithm` is not read (git 2.43 does the same; a newer git reads it, so a bad value can fail there). |
| Colors | Whether lines of one commit split by a deleted source line count as one entry (and so get the repeated-line color) differs between git releases; pyn keeps them as separate entries, as git 2.43 does, and the tests do not compare that case. `color.blame.highlightRecent` dates are read as `--since` reads them. |
| Abbreviation length | The [abbreviation policy](log-and-status.md#log-on-a-git-home) (`core.abbrev`, else the object-count default), grown until the abbreviation of every blamed commit is unique, plus one for the boundary mark. |
| Content filters | `textconv` is applied to every version and to the work tree file (`--no-textconv` turns it off), and the lines shown are the converted ones. The work tree file (or `--contents`) is converted to its repository form first, so a file that differs only in line endings the attributes convert is not blamed on the work tree. |
| Commit encodings | Author names and subjects are printed as stored, without re-encoding from an `encoding` header. |
| Renames | The single added path is matched as git's rename detection would, but `diff.renameLimit` is not applied. |

Covered against the real git, on SHA-1 and SHA-256 repositories, by `crates/pyn-cli/tests/git_blame.rs` (every layout,
ranges, renames, merges, boundaries, a dirty work tree, awkward files and seeded random histories), in a workspace by
`crates/pyn-cli/tests/local_blame.rs` (git run on the store: layouts, ranges, revisions, uncommitted lines, fetched
contents, no server, exclusive revisions) and
`crates/pyn-cli/tests/git_exit_status.rs`, which compare only behaviour the git releases in use agree on.

## Reflogs

pyn appends the reflog lines git would, when `core.logAllRefUpdates` would: `HEAD`, `refs/heads/*`, `refs/remotes/*` and
`refs/notes/*` get a log created (the default in a work tree, and `true`); `always` creates one for every ref; `false` creates
none; an existing log is appended to either way. The lines are `commit: <subject>` (`commit (initial)`, `commit (merge)`, `commit (amend)`),
`checkout: moving from <old> to <new>`, `branch: Created from <start>`, `Branch: renamed <old> to <new>`, `merge <name>:
Fast-forward` or `Merge made by the 'ort' strategy.`, `reset: moving to HEAD`, the stash message and, for a fetch, `fetch <arguments>: fast-forward` and its siblings (see [Fetch on a git home](remotes.md#fetch-on-a-git-home)). A line names the committer
identity (with the committer date from `GIT_COMMITTER_DATE`); with no identity configured a reflog line falls back to the login name
so branching and switching still work. A moved branch is also logged in `HEAD`'s log, as git does.

Every command that moves a ref writes git's line: `commit: <subject>`, `commit (initial)`, `commit (merge)`, `commit (amend)`,
`merge <name>: ...` (`pull <arguments>: ...` when a pull ran the merge), `reset: moving to <rev>`, `cherry-pick: ...`, `revert: ...`,
`rebase (start|pick|continue|finish|abort): ...`, `checkout: moving from <old> to <new>`, `branch: Created from <start>`,
`tag: tagging <abbreviation> (<subject>, <date>)` (tags only get a log with `core.logAllRefUpdates=always`), `update by push`
and the stash and fetch lines above. `ORIG_HEAD` gets `reset: updating ORIG_HEAD` (`rebase: ...`, or no prefix after a merge) when
it already has a log or `core.logAllRefUpdates=always`. Covered against the real git, one step at a time, by
`crates/pyn-cli/tests/git_reflog.rs`.

### Reflog revisions

`<ref>@{N}` is where `<ref>` was `N` moves ago, from its reflog (`@{0}` is the current value, and `N` equal to the length reads
the value before the oldest line when there is one); `@{N}` alone is the current branch's. `@{-N}` is the branch (or commit,
when `HEAD` was detached) checked out `N` checkouts ago, read from the `checkout: moving from <old> to <new>` lines of `HEAD`'s
reflog; `switch`, `checkout` and every command that takes a revision accept it, and `switch @{-1}` is `switch -`.
`[<branch>]@{upstream}` (also `@{u}`, any case) is the remote-tracking ref `branch.<name>.remote`/`merge` names through the
remote's fetch refspec (or the local branch for remote `.`), and `[<branch>]@{push}` the one a `push` would update
(`branch.<name>.pushRemote`, `remote.pushDefault`, `remote.<name>.push` and `push.default` as git reads them, including
`cannot resolve 'simple' push to a single destination`). `~N` and `^N` may follow any of them. A name with no reflog, or `N`
past its end, fails (`log for '<ref>' only has <n> entries`, `128`). Not built: dated selectors (`@{yesterday}`,
`@{2.days.ago}`) and `:/<text>`. In code, `Repo::resolve` (`pyn-gitwork`) understands all of the above and
`Repo::previous_checkout(n)` returns the `@{-n}` name for commands that need the branch rather than its commit.

### The `reflog` command

`reflog [show] [-n <N>] [<ref>]` (`reflog` alone is `show HEAD`) prints `<abbreviation> <ref>@{N}: <message>` per line, newest
first, with `<ref>` as typed (`HEAD`, a branch's short name, otherwise the full name). `reflog list` prints `HEAD` and every ref
with a log. `reflog exists <full-ref>` is silent and exits `1` when the ref has no log. `reflog expire [--expire=<time>]
[--expire-unreachable=<time>] [--all] [--rewrite] [--updateref] [-n|--dry-run] [--verbose] [<ref>...]` removes lines older than
`--expire` (default `gc.reflogExpire`, 90 days) and older lines whose commits the ref no longer reaches (default
`gc.reflogExpireUnreachable`, 30 days; for `HEAD`, reachability is from any ref), leaving an empty file as git does. `<time>` is
`never`, `all`, `now`, a count of seconds, an ISO date or `N.days.ago`. `reflog delete [--rewrite] [--updateref] [-n]
[--verbose] <ref>@{N}...` removes single lines, one selector after the other as git does (so a later `@{N}` counts in the log
as the earlier one left it). `--rewrite` makes each kept line start where the one before it ended and `--updateref` points a
non-symbolic ref at the newest kept line when the newest was removed. `--verbose` prints `keep`, `prune` or `would prune` and
the message per line to standard error. Not built: `show --all`, other `log` options (`--format`, `--date`), and the per-ref
`gc.<pattern>.reflogExpire` settings. The log of `refs/stash` is the list of stashes,
which only goes by age when one is given on the command line.

## Config flag forms

`pyn config` with a git flag or a key (`--list`, `-l`, `--get`, `--get-all`, `--add`, `--unset`, `--unset-all`, `<key>`,
`<key> <value>`, with `--global`, `--system`, `--local` or `-f <file>`) reads and writes git's config files, not pyn's
settings: the system file (`/etc/gitconfig`, or `GIT_CONFIG_SYSTEM`; none with `GIT_CONFIG_NOSYSTEM`), the user's
(`GIT_CONFIG_GLOBAL`, else `$XDG_CONFIG_HOME/git/config` or `~/.gitconfig`) and the repository's `.git/config`. The
subcommands `list`, `get`, `set` and `init` keep addressing pyn's own store (the two stores stay apart, so a
subcommand never touches git config and a flag form never touches `config.toml`).

Without a scope flag, reads layer system, user and repository (the last value wins) and writes go to the repository's file;
outside a repository reads use the first two and a write is `fatal: not in a git directory` (`128`). Output, exit statuses
(`1` for a missing key or an invalid key, `5` for an `--unset` that finds nothing or several values, `255` for a file that
cannot be written) and the resulting files match git; edits keep every other line, comment and the order of the file.
`include` directives are not followed. Not built (usage error, `129`): `--replace-all`, `--get-regexp`, `--get-urlmatch`,
`--remove-section`, `--rename-section`, `--edit`, `--type` and its shorthands, `--show-origin`, `--show-scope`, `-z`,
`--name-only`, `--default` and value patterns. `crates/pyn-cli/tests/git_config_flags.rs` compares each form with real git.

## Inspection commands

`rev-parse`, `ls-files`, `ls-tree`, `cat-file`, `show-ref`, `shortlog`, `describe`, `name-rev` and `check-attr` print what git prints, byte for
byte, with git's exit statuses; `crates/pyn-cli/tests/git_plumbing.rs` compares each with the real git on the same repository
(SHA-1 and SHA-256, loose and packed objects, from the root and from folders). They read the repository and never write it.
Options that are not listed here are a usage error (`129`), where git would accept them. Outside a git repository they fail
with `fatal: not a git repository (or any of the parent directories): .git` (`128`).

| Command | Supported |
| --- | --- |
| `rev-parse` | `<rev>` in any form `log` takes, plus `^{}`, `^{commit}`, `^{tree}`, `^{blob}`, `^{tag}`, `^{object}`, `<tree-ish>:<path>` (also `./` and `../` paths), `:<path>` and `:<n>:<path>` for the index, `^<rev>`, `<a>..<b>`, `<a>...<b>`, `<rev>^@`, `<rev>^!`; `--verify`, `-q`, `--short[=<n>]`, `--abbrev-ref[=strict\|loose]`, `--symbolic`, `--symbolic-full-name`, `--git-dir`, `--absolute-git-dir`, `--git-common-dir`, `--show-toplevel`, `--show-prefix`, `--show-cdup`, `--is-inside-work-tree`, `--is-inside-git-dir`, `--is-bare-repository`, `--is-shallow-repository`, `--show-object-format`, `--all`, `--branches`, `--tags`, `--remotes`. Options act on the revisions after them, as in git; a name that is no revision is printed back and must be a file. |
| `ls-files` | `-c`, `-d`, `-m`, `-o`, `-s`, `-u`, `-i` with `--exclude-standard`, `-t` and `-v` (the `S` tag marks a skip-worktree entry), `--sparse` (accepted, as pyn has no sparse index), `-z`, `--full-name`, `--error-unmatch`, `--eol` (`i/<index> w/<work tree> attr/<attributes>` before each name, git's column widths; a conflicted path shows the index side of its first stage, as git does), and pathspecs (see [Pathspecs](files.md#pathspecs)). Paths are relative to the current folder, and only that folder is listed unless a pathspec says otherwise. `-m` lists deleted files too, so `-m -d` lists them twice, as git does. |
| `check-attr` | `[-a\|--all \| <attr>...] [--] <path>...`, `--stdin`, `-z`, `--cached` (`.gitattributes` from the index) and `--source <tree-ish>` (from that tree, else `GIT_ATTR_SOURCE`, else `attr.tree`). Paths are taken from the current folder. Output is `<path>: <attr>: <set\|unset\|unspecified\|<value>>`, or NUL-terminated records with `-z`; `-a` lists the attributes that are not unspecified in the order they were first set. In a bare repository attributes come from `HEAD`'s tree. A trailing `--` with no path is "No file specified". Usage errors exit `129`, a bad attribute name or tree-ish `128`. |
| `ls-tree` | `-d`, `-r`, `-t`, `-l`, `-z`, `--name-only`, `--name-status`, `--object-only`, `--full-name`, `--full-tree`, `--abbrev[=<n>]`, and paths. Paths are literal (a `*` is an ordinary character), `:(top)`, `:/` and `:(literal)` are read, and any other magic is git's `pathspec magic not supported by this command` (`128`); `.` and `..` name a folder's contents. |
| `cat-file` | `-t`, `-s`, `-p`, `-e`, `<type> <object>` (tags are followed to the type), `--batch` and `--batch-check` with git's default format. |
| `show-ref` | `--head` (shown whatever the other options say, as git documents), `--heads`, `--tags`, `-d`, `-s`/`--hash[=<n>]`, `--abbrev[=<n>]`, `--verify`, `--exists`, `-q`, and patterns that match the end of a ref name on a `/`. |
| `shortlog` | `-n`, `-s`, `-e`, `-c`, a revision range and `-- <path>...`; with no revision it reads a `git log` on standard input unless that is a terminal, then it uses `HEAD`. Names and emails (of the committer with `-c`) are mapped by the [mailmap](#mailmap), also from a log on standard input, and outside a repository from a `.mailmap` in the current folder. |
| `check-mailmap` | `<contact>...` and `--stdin`, each as `Name <user@host>` or `<user@host>`; the canonical form is printed. A contact without angle brackets is a fatal error. |
| `describe` | `--tags`, `--all`, `--always`, `--long`, `--abbrev=<n>`, `--dirty[=<mark>]`, `--match`, `--exclude`, `--exact-match`, `--candidates=<n>`, and commit-ishes. The nearest tag is chosen by the walk git uses, including its limit of candidate tags. Describing a blob and `--first-parent`, `--contains` and `--broken` are not built. |
| `name-rev` | `--tags`, `--name-only`, `--no-undefined`, `--always` and commit-ishes. `--all`, `--stdin`, `--annotate-stdin`, `--refs` and `--exclude` are not built; with no commit it prints nothing, as git. |

Every abbreviated id these commands print (`--short`, `--abbrev`, `--hash=<n>`, `describe`, `name-rev --always`, the `blame` id
column, `worktree list`) follows the [abbreviation policy](log-and-status.md#log-on-a-git-home): `core.abbrev` read as git reads it, the
object-count default when it is unset or `auto`, and a prefix lengthened until unique. An explicit `<n>` is a minimum of 4 or more.

## Mailmap

One mailmap is read for every command that maps identities, from the sources git reads, later ones overriding earlier
ones: the work tree's `.mailmap` (not when it is a symbolic link; not in a bare repository), the blob named by
`mailmap.blob` (`HEAD:.mailmap` in a bare repository when unset; a blob that does not exist is skipped) and the file
named by `mailmap.file` (`~/` and work-tree-relative paths; `~user/` is refused with `128`). The four line forms
(`Proper Name <commit@email>`, `<proper@email> <commit@email>`, `Proper Name <proper@email> <commit@email>` and
`Proper Name <proper@email> Commit Name <commit@email>`), comments and git's whitespace and malformed-line rules are read
as git reads them. Emails and names compare ignoring ASCII case, a line that names the commit's name wins over one that
names only the email, and a later line replaces the parts it sets. A line whose first email is empty is ignored.

It maps: `blame` and `annotate` (the author and committer columns and porcelain lines), `shortlog` (also `-e` and `-c`),
the `%aN %aE %aL %cN %cE %cL` placeholders of `log` and `show` (always, as in git), the `Author:` and `Commit:` lines of
the `short`, `medium`, `full` and `fuller` formats when `--use-mailmap` (or `--mailmap`) is given or `log.mailmap` is
true (the default; `--no-use-mailmap` and `--no-mailmap` turn it off, the last flag wins), the `rebase.instructionFormat`
placeholders, `--author` and `--committer` with the same condition, and `check-mailmap`. `%an`, `%ae`, `%al` and
`--pretty=raw` stay as recorded. With `--committer` git maps the committer line only when the author line mapped too, and
pyn follows that (observed on git 2.43). A pyn server does not map: `--use-mailmap` there is a usage error.

Not built: `cat-file --mailmap` and `--use-mailmap`, `for-each-ref` and `branch` `:mailmap` modifiers, `rev-list
--use-mailmap`, and `check-mailmap` contacts that are only an email.
