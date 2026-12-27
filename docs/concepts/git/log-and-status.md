---
title: "Log, show and status"
description: "log, show, rename and copy detection and the short status format on a git home."
audience: user
---

# Log, show and status

Part of [Git compatibility](../git-compatibility.md). `log`, `show`, rename and copy detection and the short status format on a git home.

## Log on a git home

`pyn log [<options>] [<rev>...] [--] [<path>...]` prints what `git log` prints. Arguments up to the first one that is not a
revision are revisions, the rest are paths; `--` ends the revisions explicitly. A name that is both a revision and a file needs
`--` (exit `128`, as git); a name that is neither fails with `ambiguous argument`. With no revision it starts at `HEAD`, and
`^<rev>` alone prints nothing, as git. Paths are taken relative to where you stand and limit the history with git's default
simplification.

| Revision | Meaning |
| --- | --- |
| `<rev>` | Everything reachable from it (`HEAD`, `@`, a branch, a tag, an abbreviated id, with `~N`, `^`, `^N`). |
| `^<rev>` | Leaves out what is reachable from it. |
| `<a>..<b>`, `..<b>`, `<a>..` | Reachable from `<b>` and not from `<a>`; a missing side is `HEAD`. |
| `<a>...<b>` | Reachable from either, but not from both. |

Formats: `--oneline` (abbreviated id and subject), `--format=<f>` and `--pretty[=<f>]` with `oneline`, `short`, `medium`
(the default), `full`, `fuller`, `raw`, `format:<template>` (a newline between commits) and `tformat:<template>` (a newline
after each; also a bare template or `--format=<template>`). Templates take `%H %h %T %t %P %p %an %ae %ad %aD %ai %aI %as %at
%ar %cn %ce %cd %cD %ci %cI %cs %ct %cr %s %b %B %d %D %n %%`, and the mailmap forms `%aN %aE %al %aL %cN %cE %cl %cL` (see [Mailmap](inspection.md#mailmap)); `%gd %gD %gs %gn %gN %ge %gE` are empty, as in git without `-g`; any other `%` sequence is printed as written. `%h`, `%t` and `%p`
use the git home's abbreviation policy described below. `%d` and `%D` list `HEAD -> <branch>` (or `HEAD`), then the other
branches, remote-tracking branches, `tag: <name>` and `refs/stash` that point at the commit, in git's order. `--date=` takes every mode git does, as `blame` does (`default`, `iso`, `iso-strict`, `rfc`, `short`,
`relative`, `unix`, `raw`, `human`, each with a `-local` suffix, `local`, `format:<strftime>`, `format-local:<strftime>` and `auto:<mode>`) and applies to `Date:` and `%ad`/`%cd`; commit dates print in the offset recorded in the commit unless the mode is a local one (the zone read from `TZ`). `show` takes the same formats and `--date=`. `log.date` sets the style when `--date` is not given, for `log` and `show` (a value git does not know is fatal, `128`, even with `--date`).

On a git home, abbreviated ids (including patch headers) lengthen until unique across loose objects, packs and
recursive alternates. The minimum defaults to at least seven, estimated from packed object counts;
`core.abbrev=auto` or unset selects it. Numeric `core.abbrev` accepts decimal, octal, hexadecimal and binary
`k`/`m`/`g` suffixes. Values below four, malformed or missing values and integer overflow fail;
valid integers above the hash width (`999`, `1k`, `64` for SHA-1) are accepted and render full ids; git 2.43 rejects them,
and pyn deliberately does not. A bad value is reported only by commands that read it;
`remote` (without a fetch), `prune` and `prune-packed` never do, so they succeed where git does.
`no`, `off`, `false` (case-insensitive) or an empty value selects full ids. Duplicate objects do not extend
prefixes; null patch ids also lengthen for uniqueness. The `index` line of a combined diff and the `(from <parent>)` label of
`-m --oneline` follow the same policy; a combined diff prints whole ids with `--full-index` and, as git does, ignores `--abbrev=<n>` and `--no-abbrev`. Server-home conventions are unchanged.

Filters apply in this order: `--author` and `--committer` (regular expressions on `Name <email>`, any of several of the same
kind), `--grep` (on the whole message; any of several, or all with `--all-match`, or none with `--invert-grep`), `-i` for all
three, `--since`/`--after` and `--until`/`--before` (on the committer date), `--merges` and `--no-merges`, then `--skip`, `-n`,
and `--reverse` last (it reverses the commits that were selected). The different kinds must all match. Regular expressions are
POSIX basic ones with GNU's `\|`, `\+` and `\?`, matched line by line; back-references are not supported. A date is a Unix
time (`1700000000` or `@1700000000`), `YYYY-MM-DD` with an optional `HH:MM[:SS]` and zone, an RFC 2822 date, `now`,
`yesterday`, or `<n> <unit> ago` (units from seconds to years, combinable). As in git a bare date takes the current time of day,
and a date without a zone is in the local timezone.

Output after each commit: `--stat[=<widths>]`, `--shortstat`, `--raw`, `--dirstat`, `--name-only`, `--name-status` and `-p`/`--patch`/`-u`, with `-U<n>` (which
implies `-p`) for the context. `--stat` and `--shortstat` combine with `-p` (git prints `---` between the message and the stat
when `--stat` and `-p` are both given); the other combinations are a usage error. The diff is against the first parent, or
against the empty tree for a root commit, limited to the paths. A merge commit prints none unless `-m`, `-c`, `--cc`,
`--first-parent` or `--diff-merges` asks for one (see [Merge commits in `show` and `log`](#merge-commits-in-show-and-log)). The
engine is the one `pyn diff` uses, including its `--stat` layout and the options of `diff` that shape a patch
(`-b`, `-w`, `-W`, `--word-diff`, `--color`, `--no-prefix`, `-R`, `--full-index`, ...); `--diff-filter`, which also selects commits, is a usage error (`129`).

`-<n>` is the same as `-n <n>`. `--all` starts from `HEAD` and every ref (`refs/`, including tags, remote-tracking branches and the
stash), together with any revisions named. `--first-parent` follows only the first parent of each commit, with git's
simplification when a path is given (with a range too, a merge can differ: see the differences below), and shows a merge's
diff against its first parent. `--decorate[=short|full|auto|no]` (and git's boolean spellings;
`--no-decorate`, the last of the two wins) names the refs at a commit after its id in `--oneline`, `oneline`, `short`, `medium`,
`full`, `fuller` and `raw`; `%d` and `%D` always do, in the `full` form (`refs/heads/main`) under `--decorate=full`. Without a flag
`log.decorate` decides (`short`, `full`, `auto`, `no`, git's booleans; a bare key is true, an unknown value is off) and
otherwise `auto`: decorate when standard output is a terminal, so captured output has none. `auto` also decides for `--decorate=auto`.
`--pretty=raw` is decorated only when a `--decorate` flag asks, as in git. `show` takes the same flags and config. A pyn server
refuses them (`129`). `--decorate-refs=<pattern>` names only the refs that match, `--decorate-refs-exclude=<pattern>` and
`log.excludeDecoration` (repeatable; ignored when `--decorate-refs` is given) leave refs out; they also filter `%d` and `%D`. A
pattern without `refs/` gets it prepended (`tags/*` is `refs/tags/*`; `HEAD` stays), a glob uses `wildmatch` and any other pattern
also matches the refs below it (`refs/heads/feature` matches `refs/heads/feature/x`). `HEAD -> <branch>` needs both to pass.
`--source` is not built.

`--follow -- <path>` needs exactly one path and walks the whole history, dropping the commits that do not touch the tracked
path; when a commit adds it, git's rename detection (identical content, then at least half similar, see `pyn diff`) names the
old path and the walk goes on with that (`-M<n>` sets the similarity it needs and `-l` the limit; renames are tracked even with `--no-renames` or `diff.renames=false`, as in git). Merges are dropped (unless `--first-parent`). With diff output (`-p`, `--stat`,
`--name-only`, `--raw`, ...) each commit shows only the followed path, as a rename when the commit moved it. `-S`/`-G`, copy detection (`-C`) and `-B` with `--follow` are usage errors (`129`). `-S<string>` keeps the commits that change the number of occurrences of the
string in a file, `-G<regex>` those with an added or removed line matching an extended regular expression (never binary
files); `-i` makes both ignore case. Both look at each file after rename detection, drop merges (unless `--first-parent`) and
print only the matching files with a diff option. `-n` counts the commits that were kept, while `--skip` counts the ones the
walk selected (as git). `-S` and `-G` together fail (`128`).

`--graph` draws git's graph without colors in front of every line of every format, and orders the commits topologically (no commit
before all of its children, as `--topo-order`), as git does. It works with revisions, `--all`, `--first-parent`, `--decorate`,
`--skip`, `-n`, paths, diff output (every diff line carries the graph), `--author`, `--committer`, `--grep`, `--merges`,
`--no-merges`, `--since`, `--until`, `-S` and `-G`. With a path, a commit's parents are rewritten past the commits that changed
nothing (and `-p` diffs against the rewritten parent), and a parent is drawn only when the walk would show it, so the filters
leave no dangling lines; `-S` and `-G` leave a `...` row where a commit they drop was drawn. It fails (`128`, as git does)
with `--reverse`; `--follow` and the merge diff options (`-m`, `-c`, `--cc`, `--remerge-diff`, ...) are usage errors (`129`).

`-E` and `-F` change how `--grep`, `--author` and `--committer` read their patterns: extended regular expressions (the
operators `( ) | + ? { }` without backslashes) or fixed strings; `--basic-regexp` restores the default, and the last of
the three wins. `-G` is always extended. Back-references fail in both regular expression dialects.

On a git home, `log` and `show` accept `--abbrev[=<n>]` and `--no-abbrev`. A numeric width overrides
configuration and clamps to the valid range; a bare flag retains the configured default. Repeating `--abbrev`
uses its last numeric or bare occurrence. The revision parser accepts a signed decimal prefix (`12junk` selects
twelve, `-1` full width); `no` and `0` select four. `--no-abbrev` selects full commit ids while patch index ids
keep the configured/default width; an explicit numeric width applies to both.

Differences from git:

- With both a revision range that excludes history and a path, `pyn log` can list more commits than git. This happens at a
  merge with a parent that is an ancestor of the excluded commit, but not that commit itself:
  - If that parent has the path as the merge leaves it, pyn goes on into the other side of the merge. Git does so too or
    stops there, depending on the commit dates.
  - With `--first-parent`, if that parent is the first and the merge changed the path, pyn lists the merge. Git can leave
    it out.

  Ranges alone, and paths alone, match.
- `--since` and `--until` only filter; git also stops walking at the first commit older than `--since`, which differs only for
  histories whose commit dates are not in order. A date git cannot read is `now`, as in git, and a time before 1970 counts as far in the future (git reads it as a huge unsigned number, so `--since="100 years ago"` shows nothing and `--until="100 years ago"` everything). Dates are read as git's `approxidate` reads them (`2 days ago`, `in 5 years`, `noon yesterday`, `Dec 25`, years from 2100 on, and `GIT_TEST_DATE_NOW` for the current time). A date git writes (an ISO or RFC 2822 form, `<seconds> <zone>`, `YYYYMMDDTHHMMSS`, a zone name such as `PST`) is read by a port of git's strict `parse_date_basic` first, so a month name, a time and a year with no day land two days before the first of the month, as in git. About one random multi-part string in a thousand still reads differently (a time followed directly by `.<digits>` after a relative phrase such as `3 weeks 1:02.3:04`, or a phrase with `never` followed by a relative amount, where git ends at the epoch).
- `%d` does not hide `refs/notes/*` or other namespaces: they print by full name. Unlisted placeholders (`%C`, `%w`, `%<`,
  `%x`) are printed as written.
- `--format` and `--pretty` win over `--oneline` whatever their order.
- `log --stat` takes the width forms of `diff --stat`; the graph is scaled to the terminal width as in `diff`.
- Passing a revision that is not a commit, a dated reflog selector (`HEAD@{yesterday}`) or `:/<text>` fails with exit `128`
  where git accepts them.

## Merge commits in `show` and `log`

A merge commit's diff follows git's merge-diff options. The last one given wins:

| Option | Merge shows |
| --- | --- |
| `--cc`, `--diff-merges=cc` (also `dense-combined`) | A dense combined diff, `diff --cc <path>` with `@@@` hunks: the paths that differ from every parent, leaving out the hunks where the result took one parent's text. The default of `show`. `--cc` also implies `-p` in `log`. |
| `-c`, `--diff-merges=c` (also `combined`) | The same without the omissions (`diff --combined <path>`). `-c` implies `-p` in `log`. |
| `-m`, `--diff-merges=m` (`on`, `separate`) | One ordinary diff per parent, each under its own copy of the header, `commit <id> (from <parent>)` (`<abbrev> (from <abbrev>) <subject>` with `--oneline`; none with a `--format` template). `-m` and `on` use `log.diffMerges` (`separate` when unset). `-m` alone prints no diff in `log`. |
| `--first-parent`, `--diff-merges=first-parent` (`1`, `--dd`) | A diff against the first parent only. `--first-parent` chooses this unless one of the options above is given, in `show` and in `log -p`. |
| `--remerge-diff`, `--diff-merges=remerge` (`r`) | The merge's result against a fresh merge of its two parents, conflict markers included, so only what the committer changed while resolving shows. `--remerge-diff` implies `-p` in `log`. See below. |
| `--no-diff-merges`, `--diff-merges=off` (`none`) | Nothing: the default of `log`. |

`log` shows a merge's diff only when asked, and `--diff-merges=<mode>` alone shows merges (and no other commit) with the patch;
`-c`, `--cc` and `--dd` show every commit's diff. `show` prints a merge's header, then a blank line, then the diff, even when
the combined diff is empty (a clean merge) and with `--oneline`; `-s` and an empty `--format=` have no blank line. The combined layout is a port of git's:
two-column `+ `, `- `, ` +`, `++` prefixes, `index a,b..c`, `mode a,b..c` and `new file mode` lines, `Binary files differ`
for a binary file, one hunk comment of at most 40 bytes after the `@@@` line, and octopus merges with a column per parent.
Paths are the ones every parent differs from, after the same rename detection as `pyn diff` (`-M`, `-C`, `--no-renames`
and `-l` apply per parent); `-U<n>` sets the context. `--stat`, `--shortstat`, `--numstat` and `--summary` describe the
result against the first parent, and `--name-only` and `--name-status` list the combined paths (`--name-status` with a
letter per parent, `MM`); with a patch, a blank line separates them from it. `--stat -p` in `log` has no `---`.

A remerge diff merges the two parents again with the tree merge of `pyn merge` (markers labelled `<abbrev> (<subject>)`, git's
two-sided style unless `merge.conflictStyle` is `diff3`; `zdiff3` is a usage error) and diffs the result against the merge commit as
any other diff; each conflicted path gets `remerge CONFLICT (...)` (and `remerge warning:` for a binary file) lines after its
`diff --git` line, and a path whose resolution equals the fresh merge still gets the header and those lines. An octopus merge prints
`diff: warning: Skipping remerge-diff for octopus merges.` in place of its diff. Differences: renames are not followed when merging
(so a merge git resolves through a rename shows a conflict), a merge with several merge bases is a usage error (`129`) where git
builds a virtual base, and the blobs of the fresh merge are written to the object store (unreferenced).

Not built, each a usage error (`129`): `-w` and `--check` with a combined diff; a combined diff of a submodule; a merge of more than 62 parents; `-c`, `-m`
and the other merge options with `log --graph`, `--follow`, `-S` or `-G`; `log -m`, `--diff-merges=separate` or
`--diff-merges=first-parent` with a path, which also turns history simplification off. `--combined-all-paths` is an unknown
option. An invalid `--diff-merges` value fails (`128`) as in git. `-m` and `--first-parent` diffs are `pyn diff`'s per parent,
so they carry its alignment, which is the xdiff port's and matches git's.

A commit message is printed with tabs expanded to multiples of eight columns in the `medium`, `full` and `fuller` formats (the text is
expanded before the four-space indent, as git does); `--expand-tabs[=<n>]` sets the width for any format and `--no-expand-tabs`
(or `--expand-tabs=0`) keeps tabs. `--abbrev-commit` abbreviates the id on the `commit` line (and in `--pretty=oneline`);
`log.abbrevCommit` is not read.

## Rename and copy detection

On a git home `diff`, `show`, `log` and `stash show` pair a deleted file with an added one the way git's diffcore does, so
their output matches git's byte for byte: `similarity index N%` with `rename from` and `rename to` (or `copy from` and `copy to`)
in a patch, `{old => new}` names in `--stat` and `--numstat`, ` rename old => new (N%)` in `--summary`, and `R<nnn>` or `C<nnn>`
in `--name-status`. A rename with no content change prints only its header. A mode change prints `old mode` and `new mode`
first. The order of the steps is git's:

1. Files with identical content, preferring a source with the same name, then a source no rename has used yet.
2. Sources and added files whose name (after the last `/`) is unique on each side, when they are at least 75% alike (halfway
   between the threshold and 100%).
3. Every remaining pair, scored as git scores it (lines up to 64 bytes hashed into spans, with the share of the larger file's
   bytes the two have in common), best first; a source is used once. Files that differ in size by more than the threshold, and
   anything but regular files, are not compared.

The threshold is 50%; `-M<n>` or `--find-renames=<n>` sets it (`-M90%`, `-M9`, `-M.5`; a score of 0 is the default), and the
last of `-M`, `-C` and `--no-renames` wins. Detection is on by default (`diff.renames`), `diff.renames=copies` also finds copies,
and `false` turns it off. `-C` adds copies from files the change modified; `-C -C` and `--find-copies-harder` (and a bare `-C`
while `diff.renames=copies`) take every unmodified file in the compared trees as a source too, so a path filter also limits the
sources. A deleted source copied to several places is a rename for the last destination in path order and a copy for the others.
`-l<n>` and `diff.renameLimit` (default 1000) skip the exhaustive step when destinations times sources exceed the square of the
limit, with git's warning; under `-C -C` the unmodified sources are dropped first (git's "only found copies from modified paths").
A path filter limits the files before pairing, so a rename across it shows as a deletion or an addition. `log -S` and `-G` pair
with the detection the command line asks for before they filter. Paths with a quote, backslash, control or (under
`core.quotePath`) non-ASCII byte are quoted in `diff --git`, `---`, `+++`, `rename` and `copy` lines as in git, and a name with a
space is followed by a tab on its `---` and `+++` lines.

`-B[<n>][/<m>]` (`--break-rewrites`) looks for files that are mostly rewritten: a modified regular file of at least 400 bytes
whose removed plus added bytes are at least `n` (default 50%) of its size is split into a deletion and an addition, which
rename detection may pair with other files (a rewritten file can be where another file went, or the source of a rename). A
split pair nothing claimed is joined again; when at least `m` (default 60%) of the old content is gone it is a complete rewrite,
shown as `M<nnn>` (`--name-status`, `--raw`), ` rewrite <path> (N%)` (`--summary`), `dissimilarity index N%` and one hunk
removing every old line and adding every new one (`--patch`), with all lines counted in `--stat` and `--numstat`, and selected
by `--diff-filter=B`. Not built, each a usage error (`129`): `-B` with a combined diff, `--no-index`, color, `--word-diff`,
whitespace options, `--check` and `--dirstat`.

Git 2.43 does not count a file's final span when it has no newline (or 64 bytes) to end it, so a similarity score can differ from
git's by a few percent there; pyn follows git 2.55.

`status` reads `status.renames` (else `diff.renames`) and shows a staged rename as `R  old -> new` (`C` for a copy), and a rename
between the index and the work tree, which needs an intent-to-add file, as ` R`. `--renames` turns detection on (as renames, even
over `status.renames=copies`), `--no-renames` off, the last of the two wins, and `-M[<n>]` or `--find-renames[=<n>]` turns it on
when it is off, keeping `copies`, and sets the threshold (text after the score is ignored; 0 is the default). `status -C` is a
usage error, as in git.

## The short status format

`-s`/`--short` prints one `XY <path>` line per path, `--porcelain` (version 1) the same lines with paths always from the
repository root, and `-b`/`--branch` leads with `## <branch>...<upstream> [ahead N, behind M]`. Without `-b` there is no branch
line; with `-b` alone (no `-s` or `--porcelain`) the table is printed as before. A clean tree prints nothing.

On a git home `X` is `HEAD` against the index and `Y` the index against the work tree: `A`, `M`, `D`, `T` (type change),
space for no change, ` A` for an intent-to-add path, `??` for untracked, and for an unmerged path the pair git prints
from the stages the index holds (`UU`, `AA`, `DU`, `UD`, `UA`, `AU`, `DD`). A path staged for deletion that is back in the
work tree is two lines, `D ` and `??`. Changes come in path order, untracked paths last. `-s` shows paths relative to the
folder you stand in (`../a`, `./` for it), quoted as git does for a space, a control character, a quote, a backslash or a
non-ASCII byte (`core.quotePath`).

The branch line is `No commits yet on <branch>` before the first commit and `HEAD (no branch)` when detached. The upstream
comes from `branch.<name>.remote` and `branch.<name>.merge` mapped through the remote's fetch refspecs; `[gone]` marks a
tracking ref that does not exist. Counts are commits reachable from one side and not the other.

A pathspec decides how an untracked folder shows, as in git: `dir/` when the pathspec takes the folder whole and a
selected file lies in it, the files or folders inside when it names only part of it. Pathspecs are git's, see
[Pathspecs](files.md#pathspecs).

On a pyn server `STAGED` becomes `X` (`added` is `A`, `modified` `M`, `deleted` `D`) and the work tree state becomes `Y`
(`modified` is `M`, `deleted locally` `D`, `untracked` is `??`). A conflicted path is `UU`, or `AA` when both sides added it
(the server does not say which side deleted a path, so `DU` and `UD` are not used). States that are about the server and
not the work tree (`behind`, `new`, locks, local commits not yet published, modes) have no place in the short format and
print nothing. Lock state is shown in the default table's lock column and by `pyn lock`/`pyn locks`.
A staged removal and addition of the same or similar content is one line, `R  old -> new`, found as on a git home:
`--renames`, `--no-renames` and `-M[<n>]` work the same, detection is on by default and there is no `status.renames` or
copy detection to configure. `pyn status --json` keeps listing the two paths.
`-b` prints `## <branch>...origin/<branch>` with `[ahead N]` for local commits not yet published, and just
`## <branch>` for a workspace without a local store. Pathspecs follow the same rules as `add`.
