---
title: "pyn blame"
description: "Show what commit last changed each line of a file, as `git blame`."
audience: user
---

# pyn blame

Show what commit last changed each line of a file, as `git blame`.

See also: [Search and inspection](../concepts/git/inspection.md).

## Usage

```text
pyn blame [OPTIONS] [ARGS]...
```

## Arguments

- `[<ARGS>...]`: Options, revisions and the file, as for `git blame`.

```text
Options (output and exit status are git blame's):
  -L <range>            only these lines: <start>,<end>, +<n> and -<n> offsets, /<regex>/ anchors, :<funcname>; repeatable
  -w                    ignore whitespace when finding the lines a commit changed
  --first-parent        follow only the first parent of a merge
  -s  -e  -f  -n        no author and date, author email, original file name, original line number
  -l  -t  -b            long ids, raw timestamps, blank ids of boundary commits
  --root                do not treat root commits as boundaries
  -p, --porcelain       machine output; --line-porcelain repeats the commit details for every line
  --abbrev=<n>          digits of the id; --date=<format> sets the date style
  --contents <file>     blame this file's contents (`-` for standard input) as the newest version
  --ignore-rev <rev>    blame past this commit (repeatable); --ignore-revs-file <file> lists them (`blame.ignoreRevsFile`)
  --incremental         print each entry as it is settled, in porcelain form
  --reverse             find where lines last existed: `<old>..<new>`, or `<old>` alone for `<old>..HEAD`
  --color-lines         color repeated lines of an entry; --color-by-age colors by age (`blame.coloring`, `color.blame.*`)
  -S <file>             take parents from a graft file: a commit id and its parents per line
  --minimal             spend extra cycles to find better diffs
  --diff-algorithm <a>  accepted and checked; blame always finds changes with Myers, as git does
  -M[<num>]             find lines moved within a file; <num> is the least letters and digits (default 20), attached: -M30
  -C[<num>]             also lines copied from files the commit changed; -C -C: from any file when the file is new;
                        -C -C -C: from any file of the parent; default 40
  --show-stats          print git's work counters after the output (not with --incremental)
  --score-debug         show each entry's score and its origin's reference count after the id
Revisions: <rev>, <a>..<b>, <a>...<b>, ^<rev>. Not built (usage error 129): -L :<funcname> with a built-in diff driver that is not ported and
other revision options.
In a workspace with a local store, older contents are fetched from the server when missing, and an exclusive file shows the revision
(`r3`) after the commit id in the default layout (not with -p, --line-porcelain, --incremental or annotate).
```
