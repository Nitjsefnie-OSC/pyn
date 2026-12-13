---
title: "Ignored files, attributes and pathspecs"
description: "How a git home reads ignore rules, .gitattributes (line endings, diff, merge and filter drivers) and pathspecs."
audience: user
---

# Ignored files, attributes and pathspecs

Part of [Git compatibility](../git-compatibility.md). How a git home reads ignore rules, `.gitattributes` (line endings, diff, merge and filter drivers) and pathspecs.

## Ignored files

`status` honors git's ignore rules in full: every `.gitignore` from the work tree root down (a deeper file wins),
`.git/info/exclude`, and the global excludes file (`core.excludesFile`, else `$XDG_CONFIG_HOME/git/ignore`, else
`~/.config/git/ignore`). Patterns follow git's own matching: negation, folder-only patterns, `**`, character classes,
escapes and `core.ignoreCase`. A file inside an ignored folder cannot be re-included, and a tracked file stays tracked
whatever the rules say.

## Attributes and line endings

`pyn-gitwork` has one attributes engine, shared by every command that needs it. It reads the system attributes file
(`/etc/gitattributes`, skipped when `GIT_ATTR_NOSYSTEM` is set), the global attributes file
(`core.attributesFile`, else `$XDG_CONFIG_HOME/git/attributes`, else `~/.config/git/attributes`), every `.gitattributes` from the
work tree root down to the path's folder (a deeper file wins, and a later line wins within a file) and `.git/info/attributes`
(which wins over all of them). Where the per-folder files come from follows git: `check-attr --source`, else the `GIT_ATTR_SOURCE`
environment variable, else the `attr.tree` setting, each naming a tree-ish whose `.gitattributes` files replace the work tree's;
without one, the work tree, or `HEAD`'s tree in a bare repository (git versions differ on that default, an explicit source is the
same everywhere). A bad `--source` or `GIT_ATTR_SOURCE` is fatal (`128`), a bad `attr.tree` is ignored, and a bare repository whose
`HEAD` is unreadable is fatal as well. `--cached` still reads the index. A `diff` that prints a patch, `--stat` or `--check` is fatal too, as git's is, and so
are `ls-files --eol` (at the first path it lists), `format-patch` of a commit with changes and `grep` of a file (not with `-a`). git reads attributes only when a command needs them for a path: `status`
and `ls-files -m` go on with a bad `GIT_ATTR_SOURCE` while no file needs a content comparison (see below), and `ls-files --eol` or `grep` whose pathspec selects nothing go on too. The attribute lookup of `diff --color` whitespace marks treats a bad
source as no attributes, which no output shows, because the `diff` attribute lookup of the same file fails first. Patterns follow git: a pattern without a slash matches names at any depth below its file,
others are anchored to it, `**` and character classes work, `core.ignoreCase` folds case, negative (`!`) and folder-only
(`dir/`) patterns are ignored, and a symbolic link named `.gitattributes` is not read. Attribute states are set, unset
(`-name`), reset (`!name`) and valued (`name=value`); `[attr]` macros are defined in the top-level `.gitattributes`,
`info/attributes`, the global file and the system file only, and the built-in `binary` macro is `-diff -merge -text`. The system
file sits where a distribution's git puts it; a git built with another prefix looks under that prefix, which pyn does not follow.
`pyn check-attr` and `pyn ls-files --eol` show what the engine decides, see [Inspection commands](inspection.md#inspection-commands).

Conversion follows git's `convert.c`. `text`, `text=auto`, `eol`, the legacy `crlf`, `core.autocrlf` (`true`, `input`),
`core.eol` and `core.safecrlf` (`true`, `warn` by default, `false`) decide what `add` stores and what a checkout writes:
CRLF becomes LF on the way in, LF becomes CRLF on the way out when the effective end of line is CRLF, `auto` leaves binary
files (a NUL, a lone CR or mostly non-printable bytes) and files that already mix endings alone, and an index blob that
already holds carriage returns is not converted when an auto path is added again. `ident` expands `$Id$` to
`$Id: <blob id> $` on checkout and collapses it on `add`. With `core.safecrlf` set to `true`, `add` of a file whose line
endings would not survive a round trip fails with `fatal: LF would be replaced by CRLF in <path>` (or the CRLF form) and
exit `128`; with `warn` it prints `warning: in the working copy of '<path>', ... will be replaced by ... the next time Git
touches it`. Warnings are only printed when something is written to the object store.

These apply to `add`, `commit -a`, `stash`, `status`, `diff`, `ls-files -m`, `add -p`, `rm` and `mv` (through the index
comparison), `blame` (the work tree file, or `--contents`, is converted to the repository form before its lines are compared)
and `diff --no-index` (a file inside the work tree of the repository you are in is converted by the attributes of its path), and to every command that writes work tree files (`switch`, `checkout`, `restore`, `reset --hard`, `merge`,
`cherry-pick`, `revert`, `rebase`, `stash apply`, `clone`, `pull`), including conflict files. A `.gitattributes` that a checkout
brings in applies to the files written after it, and to itself. `status` and `diff` compare the converted work tree file with the
index, so a repository that relies on conversions shows no phantom changes. `status` and `ls-files -m` decide as git does: a file whose size differs
from its index entry's is modified without comparing converted content, so a CRLF file written outside git under `text` is listed (`diff` prints nothing for it) until
it is added or restored; a file whose size and stat data (mtime and ctime in whole seconds, inode, owner and group; `core.checkStat=minimal` keeps only size and mtime, `core.trustCtime=false` drops ctime) match the index entry is clean, and only a file with the same size and other stat data is compared by its converted content, and the attributes are read only then. `restore` of
a path from the index refreshes that entry's stat data, as git does. `-diff` makes a file binary in `diff` and `diff` forces text.

`pyn convert --home git` keeps a work tree file's stat data in the new index only when its converted form is the committed blob.

Not built: `working-tree-encoding`,
`export-ignore`/`export-subst` (there is no `archive`), the built-in `diff=ini` driver, `diff.<name>.cachetextconv`. `diff --no-index` on a file outside the work tree of a repository (or with no
repository) converts it by `core.autocrlf` and `core.eol` and the line-ending attributes of the global attributes file (`text`, `eol`, `crlf`), from the repository's config or the global one. The diff
attributes (`diff`, `whitespace`) there come from the system and global attributes files only, as in git; the per-folder
files and `info/attributes` do not apply. Covered by
`crates/pyn-cli/tests/git_attributes.rs`, which compares blob ids, work tree bytes and `status`
and `diff` output with git, `crates/pyn-cli/tests/git_check_attr.rs` (`check-attr`, `ls-files --eol`, attributes read
from the index and trees, `blame` and `diff --no-index`), and `git_diff_attributes.rs` and `git_merge_attributes.rs` for
the next section. git has no way to point its system attributes file elsewhere (only `GIT_ATTR_NOSYSTEM` switches it off), so
its precedence is covered by a unit test in `pyn-gitwork` that gives the engine another path, not by an oracle test. The path is
fixed at `/etc/gitattributes`; a git built with another prefix reads elsewhere, which pyn cannot learn without running git.
The bare-repository default of reading `HEAD`'s attributes has an oracle test that skips itself when the installed git does not do that.

### Diff, merge and whitespace attributes

`diff=<name>` picks a diff driver; `diff.<name>.binary`, `textconv`, `command`, `funcname`, `xfuncname` and `wordRegex` are read, and a name with
no such settings changes nothing. `-diff` is binary and `diff` forces text, as before.

- `textconv`: `diff`, `log -p` and `show` run the command on a temporary file holding each side (the file name is appended
  to the command, which goes through `sh -c`) and diff its output; the sides are not checked for binary content. Added and
  deleted files convert one side, and a file replaced by a link (or the other way) is split into a deletion and a creation of which only
  the file converts. `--no-textconv` turns it off and `--textconv` turns it back on. `blame` blames the converted text of every
  version, the work tree file and `--contents` included (`--no-textconv` turns it off); `grep --textconv` searches the converted text
  (off by default, as in git, and `--no-textconv` turns it off again). It does not apply to `--stat`, `--numstat`, `--check` or
  `format-patch`, as in git. A command that fails stops the diff (`fatal: unable to read
  files to diff`). Only regular files are converted. The command runs at the top of the work tree, as git's does, wherever you are in it.
- `command`: `diff.<name>.command` is an external diff program for the path, run by `diff` (and by `log` and `show` with `--ext-diff`;
  `--no-ext-diff` turns it off) in place of the patch, for every changed path with the driver, including binary files, mode
  changes, deletions and creations (the missing side is `/dev/null`) and both halves of a type change. It gets git's seven
  arguments (`path old-file old-hex old-mode new-file new-hex new-mode`), plus the new name and the `similarity index` and
  `rename from/to` (or `copy`) lines for a rename or copy, in the environment `GIT_DIFF_PATH_COUNTER` and `GIT_DIFF_PATH_TOTAL`.
  A work tree file is passed as it is (by absolute path, where git gives a relative one) with a zero id, anything else in a
  temporary file named after the path's last component, `.` for the id and mode of a missing side. A nonzero exit stops the diff
  (`fatal: external diff died, stopping at <path>`, `128`). Its output is captured and printed in place of the patch, so
  a program that needs a terminal does not get one, and output that is not UTF-8 is converted lossily. `GIT_EXTERNAL_DIFF` and
  `diff.external` are not read, and `diff --no-index` does not run external diff programs.
- `binary`: `diff.<name>.binary` true or false forces binary or text for every output that decides it.
- `xfuncname` (extended expression) and `funcname` (basic expression) choose the heading after `@@`: the nearest line
  above the hunk that matches, shown as its first group or else its match, at most 80 bytes. Several patterns are separated
  by newlines in the value and the first that matches a line decides; one beginning with `!` rejects the line. A path
  with a pattern uses it instead of the default (a line starting with a letter, `_` or `$`). The expressions are
  translated onto the `regex` crate, as in `grep`. When both are set for a driver, the one read last from the
  configuration wins. `-W` finds the start of a function with the same pattern (a line it matches), else the default one.
  An invalid pattern is a fatal error, and so is a `funcname`, `xfuncname`, `textconv` or `wordRegex` with no value (`error: missing value`, exit `128`, as git).
- `wordRegex`: `diff.<name>.wordRegex` is the word pattern of `--word-diff` and `--color-words` for the path (an extended expression, as
  `--word-diff-regex`). A regular expression on the command line wins over it, and it wins over `diff.wordRegex`.
- Built-in language drivers: `diff=<lang>` with no `diff.<lang>.funcname` or `xfuncname` uses git's pattern for the language
  (`ada`, `bash`, `bibtex`, `cpp` (also C), `csharp`, `css`, `dts`, `elixir`, `fortran`, `fountain`, `golang`, `html`, `java`,
  `kotlin`, `markdown`, `matlab`, `objc`, `pascal`, `perl`, `php`, `python`, `ruby`, `rust`, `scheme`, `tex`), ported from git's
  published `userdiff.c`; `ada`, `fortran` and `fountain` match case-insensitively. Hunk headers and `blame -L :<funcname>`
  use them. Only the funcname patterns are built, not the per-language word patterns (`--word-diff`), and `ini`, which
  newer gits have, is not ported.
- `merge=`: where both sides changed a file, `merge=binary` and `-merge` conflict without a line merge (`-X ours` and `-X theirs`
  pick a side), `merge=text`, `merge` and an unspecified attribute merge by lines (a file with NUL bytes is binary),
  `merge=union` keeps both sides of each conflicting hunk with ours first and no markers, and
  `merge=<name>` runs `merge.<name>.driver`. A name with no `driver` setting is `binary`, `union` or text, and any other name is
  text. `merge.default` names the driver of paths with no attribute. The command goes through `sh -c` in the work tree root with
  `%O` (base), `%A` (ours; the result is read back from it), `%B` (theirs), `%L` (marker size), `%P` (path) and
  `%S`, `%X`, `%Y` (the base, ours and theirs labels) replaced by quoted values; exit `0` is a clean merge and any other
  status up to `128` is a conflict that leaves the file as the driver wrote it. `merge.<name>.recursive` is not read. It applies to `merge`,
  `cherry-pick`, `revert`, `rebase`, `am --3way`, `stash apply`, `pull` and `apply --3way` (where `merge=binary` and `-merge` leave the file as ours with the three stages, and a driver gets the labels `base`, `ours` and `theirs`); `--remerge-diff` merges by lines whatever the attribute says.
- `whitespace`: sets the rule for a path in `diff --check` and in colored whitespace errors. `whitespace` is git's default
  rules plus `indent-with-non-tab`, `-whitespace` none, and a list (`trailing-space,tabwidth=4`) starts from the default rules
  rather than `core.whitespace`, skipping tokens it does not know. Unspecified leaves `core.whitespace`. `apply` (and `am`) use the
  same rules for the lines a patch adds: every rule token (`trailing-space`, `space-before-tab`, `indent-with-non-tab`, `tab-in-indent`, `cr-at-eol`, `blank-at-eol`, `blank-at-eof`, `tabwidth=<n>`), from `core.whitespace` and the attribute, decides what is reported.

### Filter drivers

`filter=<name>` runs the commands of `filter.<name>.clean`, `smudge`, `process` and `required` where git applies them:
`clean` when content goes into the repository (`add`, `commit -a`, `stash`, and in `status` and `diff` to compare the work
tree file with the index), `smudge` when a command writes a work tree file (`switch`, `checkout`, `restore`, `reset --hard`,
`merge`, `stash apply`, `clone` and the rest of the list above). The order is git's: `clean` sees the raw file and its result
then goes through the line-ending and `ident` conversion, while `smudge` sees the already converted content. A driver exists
only when some `filter.<name>.*` key is set; an attribute naming an unconfigured driver changes nothing. A command is run by
`sh -c` in the work tree root with the content on standard input; `%f` in it is the quoted path and `%%` is `%`. When
`process` is set it is used and `clean` and `smudge` are ignored. The long-running protocol is git's: one process per
command line and per pyn invocation, the `git-filter-client`/`git-filter-server` version 2 handshake, pkt-lines of up to
65516 bytes, `command=` and `pathname=` per file, and a final `status=` (`success`, `error`, or `abort`, after which the
process is not asked again). A failing command, a non-zero exit, `status=error` or a missing command for the direction leaves
the content unfiltered with `error: external filter ... failed`, unless `filter.<name>.required` is true, which makes it
`fatal: <path>: clean filter '<name>' failed` (or `smudge`) with exit `128`; for a required driver with no command it is fatal
too, as in git.

Not built: the `delay` capability (pyn does not advertise it, so a filter never delays a file), the `ref`, `treeish` and `blob`
metadata that git sends with `smudge` requests, and `restore` rewrites every matching path rather than only the changed ones, which a
`smudge` that does not invert `clean` makes visible. Covered by `crates/pyn-cli/tests/git_filters.rs`, which compares blob
ids, work tree bytes, `status`, `diff` and exit status class with git.

## Pathspecs

One matcher serves every command that takes paths (`add`, `rm`, `restore`, `checkout`, `reset`, `stash push`, `clean`,
`status`, `diff`, `log`, `show`, `shortlog`, `bisect start`, `grep`, `ls-files`, `ls-tree`), as git's pathspec matching does,
and it is the one a pyn server or local-store workspace uses for `add`, `rm`, `status`, `diff` and `restore --staged`.

- **Plain paths.** A file, or a folder with everything under it. A trailing slash names a folder only (`a.txt/` matches no
  file `a.txt`). `.` and `..` are resolved against where you stand, and a path outside the repository is
  `fatal: <arg>: '<path>' is outside repository at '<root>'` (`128`), as is an empty string
  (`empty string is not a valid pathspec. please use . instead if you meant to match all paths`). An absolute path inside
  the work tree is taken from the root.
- **Wildcards.** `*`, `?`, `[...]` and a backslash escape. In a plain pathspec a `*` also matches `/` (`src/*.rs` takes
  `src/deep/a.rs`), and a name that exists literally still matches itself. The text up to the first wildcard, and the folder
  you stand in, are never read as patterns.
- **Magic.** `:(top)` (`:/`), `:(literal)`, `:(glob)` (a `*` stops at `/`, and `**` crosses folders as a whole path segment),
  `:(icase)` (ASCII letters; inside a bracket class git keeps the members as written), `:(exclude)` (`:!`, `:^`), combined
  as `:(top,exclude)`. Only excludes means everything else (the working folder alone for `clean`, `grep`, `ls-files` and
  `rm`). A bad magic is `Invalid pathspec magic '<name>' in '<arg>'`, `Missing ')' at the end of pathspec magic in '<arg>'`,
  `Unimplemented pathspec magic '<c>' in '<arg>'`, or `<arg>: 'literal' and 'glob' are incompatible` (`128`).
  `ls-tree` refuses the magic git refuses there (`<arg>: pathspec magic not supported by this command: 'attr'`), and so does `add` on a pyn server.
- **Settings.** `GIT_LITERAL_PATHSPECS`, `GIT_GLOB_PATHSPECS`, `GIT_NOGLOB_PATHSPECS` and `GIT_ICASE_PATHSPECS` are read as
  git reads them (`bad boolean environment value`, and the `incompatible` pair messages, are `128`). On a pyn server they
  are not read.
- **Reporting.** A pathspec that selects nothing is git's per-command error (`pathspec '<arg>' did not match any files` for
  `add` and `rm`, `error: pathspec '<arg>' did not match any file(s) known to git` for `restore`, `checkout`, `stash` and
  `ls-files --error-unmatch`); an exclude is never reported. Like git, a command that reports unmatched pathspecs stops
  matching a pathspec that has named a path exactly (`a*c` taken for the file `a*c` leaves out `abc`).
- **Attributes.** `:(attr:...)` selects by the attributes of the [attributes engine](#attributes-and-line-endings): `name` (set),
  `-name` (unset), `!name` (unspecified) and `name=value`, several separated by spaces (all must hold). Like git, a value is
  letters, digits, `,`, `-` and `_` (a backslash quotes any character), and only one `attr:` is allowed. The attributes are
  those of the work tree, also for `log` and `show` on history. An untracked folder that fails the requirement is not entered
  (`status`, `clean`, `ls-files -o`), but an ignored one is, as in git. Errors use git's words (`attr spec must not be empty`,
  `invalid attribute name <name>`, `cannot use '<c>' for value matching`, `Only one 'attr:' specification is allowed.`).
  `ls-tree` refuses it. `add` and `stash push` read it as git 2.55 does; git 2.43 refuses it there, and pyn follows 2.55.
  `builtin_objectmode` is not built.
- **From a file.** `--pathspec-from-file=<file>` (`-` for standard input) with `--pathspec-file-nul` on `add`, `rm`, `reset`,
  `restore`, `checkout` and `stash push`: one pathspec per line (a line may be C-quoted, and may end in CR), or NUL-separated
  and unquoted. Pathspec arguments with it, `--pathspec-file-nul` without it, and `--patch` / `--interactive` with it are
  `fatal` (`128`) with git's words; a blank line is an empty pathspec. Paths in the file are relative to where you stand.
- **Symbolic links.** `add` refuses a pathspec with a symbolic link on the way (`pathspec '<arg>' is beyond a symbolic link`, `128`).
  Where a tracked folder was replaced by a link, its files are gone, as in git: `status` and `diff` show them as deleted, `add -A`,
  `add -u` and `commit -a` record that, and `stash` is refused (`1`) with nothing changed. The files behind the link are not read,
  and a command that would write over one (`switch`, `merge`, `reset --keep`, `rm`) takes it for a local change. Two differences
  protect them: `add --renormalize` records the deletion too, where git stores their content, and `rm -f` leaves them on disk. `ls-files -m`, `grep`,
  `blame` follow the link, as git's do. `mv` is another difference: it refuses (`128`, `beyond a symbolic link`) a source or
  destination behind a link, where git moves through it, so that nothing is moved out of or into a folder the repository does not hold.

Not built: `prefix:N` magic (git aborts on it), for `clean` a `:(glob)` pattern that names folders (it ends in a slash:
usage error, `129`), `commit --pathspec-from-file`, and the `GIT_*_PATHSPECS` settings on a pyn server. On a pyn server `log`
sends a literal path to the server, `update`, `lock` and `restore <path> <revision>` take exact paths, `mv` stays literal,
and so does `commit <paths>` in a workspace without local commits: they need a server contract change to take patterns.

Names in `diff --name-only`, `--name-status`, `--raw`, `--stat`, `--summary` and `log` / `show` with them are quoted as git
quotes them (`core.quotePath`), and left as they are with `-z`.
