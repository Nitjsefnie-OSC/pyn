---
title: "pyn.toml"
description: "The pyn.toml specification: which paths are shared or exclusive, and how policy changes are validated."
audience: user
---

# `pyn.toml`

The repository's collaboration policy, stored at `.pyn/pyn.toml` (see [the `.pyn/` folder](workspace.md)): which paths are `exclusive` (one editor at a time, enforced by the server) and
which are `shared` (concurrent edits; merged, see [merging](merging.md) and [git compatibility](git-compatibility.md)).

```toml
[meta]
default = "exclusive"            # what an unlisted path is; "exclusive" if this is omitted
max_locks_per_user = 5           # optional: locks one user may hold at once (1 to 10000)
max_lease_hours = 72             # optional: longest one lock may be held, renewals included (1 to 8760)
exclusive_read_only = true       # optional: exclusive files are read-only in a work tree until locked (default true)

[exclusive]
paths = [
  "Content/",                    # a folder: trailing slash, everything beneath it
  "Config/ProductionConfig.cpp", # an exact file
  "**/*.uasset",                 # a glob
]

[shared]
paths = [
  "Source/",
  "docs/",
  "README.md",
]
```

One entry per line keeps diffs readable. Every section is optional; a missing or empty file means everything is
exclusive.

## The starter policy

A new repository starts `shared` with a policy that locks the file kinds that cannot be merged. The server checks the
text in as `.pyn/pyn.toml`, the repository's first commit, when the repository is created (the option is on by default), and
`pyn init` writes it into the work tree, so it is a visible file to edit; the server uses the
same text (`DEFAULT_INITIAL_POLICY`) as the initial policy of a repository that has no policy file and no `PYN_CONFIG`. In short:

```toml
[meta]
default = "shared"

[exclusive]
paths = [
  ".pyn/pyn.toml",     # the policy file stays exclusive: an exact entry beats the glob below
  "**/*.psd",          # 3D models and art, images, audio and video, engine assets,
  "**/*.png",          # archives and documents, compiled binaries: about 35 well-known kinds
  "**/*.uasset",
]

[shared]
paths = ["**/*.toml"]  # an example of a shared kind
```

Text, source and other mergeable files need no lock, so a code-only repository works without setup, while a binary that
two people edit at once cannot be merged and is locked. Edit the file to fit the project: add a kind to `[exclusive]`
to lock it, or add a path or glob to `[shared]` to release it. Precedence is the one described under
[precedence](#precedence): a more specific entry (an exact file, then a glob, then the deepest folder) beats a
less specific one, and between two globs `exclusive` wins. So `.pyn/pyn.toml` stays exclusive although `**/*.toml` is shared.

The safety net is unchanged: a missing policy file, an empty one, or a file without `meta.default` means **everything is
exclusive**. That is the safe side: the worst outcome is someone has to check a file out, never two people silently editing
something unmergeable. Only the starter, written when a repository is created, says `shared`. This differs from the original
proposal, where unlisted paths were shared.

## Lock limit

`meta.max_locks_per_user` caps how many live locks one user may hold in this repository. Locking past it is refused
with `lock_limit_reached` (HTTP 409), and the message names the limit; renewing a lock already held is never refused.
Unlocking, a forced unlock and expiry each free a slot.
Adding a new file needs no lock, so it takes no slot ([new files](enforcement.md#new-files-need-no-lock)). A push that
changes or deletes more existing exclusive files than the limit cannot hold all their locks at once: publish them in
several pushes of at most that many files each.

Where the limit comes from, first match wins:

1. `meta.max_locks_per_user` in the repository's `.pyn/pyn.toml`;
2. the repository's `max_locks_per_user` setting (see [repositories](repositories.md#what-each-repository-has));
3. the server's `PYN_MAX_LOCKS_ALLOWED_PER_USER`, 5 if unset.

The file wins over the setting: while it sets a limit, the setting cannot be changed (the API refuses with
`invalid_request`) and the repository reports `max_locks_set_by_policy`, so a settings page shows the value read-only.
Remove the key from the file and the setting applies again. Changing the limit in the file takes effect with the revision
and releases nothing: a user already over a lowered limit keeps their locks and cannot take new ones until they are under it.

## Lease cap

A lock lasts the repository's lease (`lease_hours`, 8 by default) and its holder can renew it: `pyn lock --renew`
([leases and renewal](README.md#leases-and-renewal)) or locking the path again. `meta.max_lease_hours` caps how long one
lock may be held in all, counted from when it was taken, so a client that keeps renewing cannot hold a path forever. It is
optional; without it renewal has no end. It must be a whole number from 1 to 8760 (a year); anything else is `invalid_rules`.

- A renewal moves the lease to now plus the lease, but never past the time the lock was taken plus `max_lease_hours`.
- A renewal of a named lock that already ends at that point is refused with `lease_limit_reached` (HTTP 409), and nothing is
  renewed. `pyn lock --renew` without paths renews the others and lists that one as held as long as the policy allows.
- Locking the path again as the holder is never refused; it just does not move the lease past the cap.
- A cap shorter than the lease shortens the first lease too.
- A new lock starts a new hold: once the lock is released, committed or removed, the path can be locked again for the full
  cap. An administrator can still remove it at any time with a forced unlock.

Changing the cap takes effect with the revision, for renewals from then on; it never shortens a lease already granted.
A repository reports the value in force as `max_lease_hours` (absent when the file sets none), and `lock.expiring` events
carry `renewable_until` so an integration can tell whether a renewal will help.

## Read-only default

`meta.exclusive_read_only` says whether an exclusive file is made read-only in a work tree until its lock is held. It is a
courtesy: anyone can `chmod` the file, and the server still publishes an exclusive path only for the account that holds its
lock ([workspace](workspace.md#working-in-a-workspace)). Turn it off when the tools a team uses write their files
themselves, or when the check at publish time is enough. It must be `true` or `false`; any other value is `invalid_rules`.

Where the default comes from, first match wins:

1. `meta.exclusive_read_only` in the repository's `.pyn/pyn.toml`;
2. the owning organization's `exclusive_read_only` setting, for a repository an organization owns
   ([repositories](repositories.md#organization-settings));
3. on.

The setting travels with the file, so a repository started locally and pushed to an empty server repository carries its
choice with the first push. A repository reports the value in force as `exclusive_read_only`, and which of the three decided
it as `exclusive_read_only_source` (`repository`, `organization` or `default`). The setting changes only the permission bit
on the files in a work tree; modes, locks and what the server accepts are unchanged.

## Entries

| Form | Example | Matches |
| --- | --- | --- |
| Exact file | `Config/ProductionConfig.cpp` | that file only |
| Folder (trailing `/`) | `Content/` | everything beneath it, whole path segments only (`ContentExtra/` is not inside `Content/`) |
| Glob | `**/*.uasset` | `*` stays within one segment, `**` crosses segments, `?` one character, `[abc]` a class, `{psd,kra}` either one |

Paths are repository-relative with `/` separators: no leading `/` or `./`, no `.` or `..` segments.

The extension of a file name matches whatever its case: `**/*.png` covers `Hero.PNG`, and `Art/Key.psd` covers
`Art/Key.PSD`. Everything else is case-sensitive, so `Art/` does not cover `art/`. Unicode composed and decomposed forms
(NFC and NFD) of a name match alike.

## Paths that name one file

Windows and macOS usually ignore case, and macOS also treats NFC and NFD forms as one name. PYN handles this in three ways:

- **Same path.** Two paths that differ only in the case of the extension (`Hero.png`, `Hero.PNG`) or only in Unicode form
  are one path. A write that would give a branch both, also by merge, is refused with `409 path_collision`; the message says
  whether the contents are identical (probably a duplicate) or differ. Renaming one to the other is accepted when the same
  change removes the old spelling and the bytes are unchanged.
- **Separate paths.** Paths whose names differ by case (`Arena.png`, `arena.png`, or `Art/` and `art/`) stay separate files
  with their own history.
- **One lock.** A lock covers every path that differs from it only by case or Unicode form: holding `Arena.umap` refuses
  another account's lock on `ARENA.umap`, and its writes to it (`409 lock_held`, naming the locked path). A lock on a
  shared path (an advisory LFS lock) still stops no write. Writing an exclusive path needs the lock on that exact path.

A repository that already holds a colliding pair keeps it: history is not rewritten. Such pairs are listed:

- `pyn status` ends with a table of them (`GROUP`, `NAME`, `KIND`, `PATH`), and `pyn status --json` has a `collisions`
  field. Paths given to `status` keep the groups that hold one of them. `--short` and `--porcelain` leave them out.
- `pyn audit --collisions` reports those of the workspace's branch and needs only read access. It is a report of what
  the branch holds now; nothing is added to the audit log.
- `GET /v1/repos/{owner}/{name}/collisions` is readable like the file list, takes `branch` or `ref`, and is paged by
  group (`after`, `limit`: default 200, max 1000). Each group is `{key, names}`: `key` is the folded form the paths
  share, and each entry of `names` is one path with its spellings. Every page reads all the branch's files, at most
  1,000,000; a larger branch is `400 invalid_request`.

Rows with the same `GROUP` and `NAME` are spellings of one path (`KIND` `same path`); different `NAME`s in a group are
separate files (`separate name` when a file has one spelling).

### Path rules for new writes

A path written by a check-in, changeset, push or lock is at most 4096 bytes, each segment at most 255 bytes, and holds no
control characters (C0, DEL or C1). Two names are reserved: a segment that is `.git` or its Windows short name `git~N`, compared case-insensitively
and after dropping the characters NTFS and HFS+ ignore (trailing dots and spaces, a `:stream` suffix), at any depth,
and the folder `.pyn/local_only` at any depth, compared the same way (its short names are `LOCAL_~N` and `LO` with four hex digits and `~N`),
which belongs to a workspace's machine-local state. A `.pyn` recorded as a symbolic link, at any depth, is refused with `400 invalid_request`. [Any other file in `.pyn/`](workspace.md#shared-and-local-files) is an
ordinary path. A write that moves a branch also refuses any path a client could not write
into a work tree on some platform: `.pyn` itself or another spelling of it, another spelling of `.pyn/pyn.toml` or `.pyn/ignore`
or a path below one, Windows device names, reserved characters and trailing dots or spaces ([write rules](enforcement.md#the-rules)). A refused path is `400 invalid_path`; a reserved segment is named in the message. Paths already in a repository's history
are still readable, listable, unlockable and removable whatever their name.

## Precedence

When several entries cover a path, the most specific wins:

1. an exact file entry;
2. a glob entry. If a path matches globs in both lists, `exclusive` wins;
3. a folder entry, the deepest folder winning (`Content/docs/` beats `Content/`);
4. `meta.default`.

The same exact file or folder in both lists is an error, not a silent choice. Unknown tables, unknown keys and
invalid values are errors too: with a safe default, a typo like `[exlusive]` must not be quietly ignored. So is a policy
file larger than 1 MiB.

## Reading the active policy

![The Policy tab of a repository: set by a commit, default mode Shared, and two exclusive rules, .pyn/pyn.toml and locked/.](../images/policy.png)

*The policy in force on the default branch, as the web app shows it from this route.*


`GET /v1/repos/{owner}/{name}/policy` returns the policy in force at the default branch head, parsed, so a client never
parses TOML. It is readable under the same rules as the tree (a public repository needs no credential; a private one
is not found for anyone without a role). The body:

- `default_mode`: `shared` or `exclusive`, the mode of a path no rule covers.
- `rules`: the path entries as written, `exclusive` list first, then `shared`: `{pattern, mode}`. The file has no
  per-entry comments, so there is no `comment` field.
- `source`: `file` when `.pyn/pyn.toml` is read, `initial` when the repository has no policy file yet (the initial
  policy of the repository applies).
- `commit`: the default branch head the policy was read at; absent in a repository with no commits.
- `warning`: present, with `source: initial`, when the file at the head does not parse. The route answers rather than
  failing, and the message says why.
- `paths`: one `{path, mode, rule?}` per repeated `path` query parameter (at most 20, else `400 invalid_request`; a
  malformed path is `400 invalid_path`), in request order. `rule` is `{index, pattern}`, the entry of `rules` that
  decided the mode, and is absent when `meta.default` (or the policy file's own rule) did. It uses the same matcher as
  enforcement, so it states why a path is exclusive.

## Changing policy

The server is the only authority on a path's mode. A path's mode changes only by a commit to the default branch's
`.pyn/pyn.toml`, and a branch cannot override it. A commit to `.pyn/pyn.toml` on another
[branch](branches.md#policy-and-modes) is a change to a file there, and takes effect when it is merged into the default
branch by a [merge](merging.md#what-a-merge-commit-holds) (or fast-forward), which then applies it and converts paths as a direct
policy commit does.

The policy applies to the default branch from that commit on. Another branch takes it when it gets the commit, by merge or
update from the default branch, and keeps the policy it had until then: a branch's
[effective policy](branches.md#the-effective-policy-of-a-branch) is the default branch's policy as of the latest policy
commit the branch contains.

A policy change is a check-in of `.pyn/pyn.toml`, made by someone with the `edit_policy` permission. It can arrive through
a pull request or as a direct commit; which one is the team's choice. The server validates the file before recording it: it
must be UTF-8 TOML that parses with no unknown table or key, invalid value or contradictory entry, and must not
[share itself](#pyntoml-is-a-tracked-file). A file that fails is
rejected with `invalid_rules`, and nothing changes, including the lock the committer holds. The new policy applies the
moment the revision is recorded, with no restart, and a server that starts reads the head revision of each repository's
file. Every write is judged under the policy stored when it is written, even on a server process that has not read the new
one yet; a write that a policy commit overtakes between its check and its write is refused with `409 policy_changed`, to
be sent again ([write rules](enforcement.md#the-rules)). Restoring an older revision of the file goes through the same checks and applies that revision's policy.

If the head of the file cannot be parsed when the repository is opened, the server refuses to open the repository rather
than guess at a policy.

These entries, and the message of the commit that converts paths (`Convert to exclusive: policy <commit>`), name the
policy by the first 12 characters of the commit that made it. Entries written before v0.4.8 name it by its revision
number (`r3`).

Conversions are computed per path, so a folder rule converts path by path. Each converted path is recorded in the audit
log as `mode_converted`, and the change itself as `policy_changed`. Storage is unaffected: nothing is copied or moved.

- **Exclusive to shared** is always allowed. The path keeps its history. Live locks on it are released,
  each recorded in the audit log as a `force_unlock` by whoever made the change, and each raises a `lock.forced`
  [event](events/locks.md#lock-events) with the reason `now shared by policy`. Nothing else notifies the holders yet.
- **Shared to exclusive**: the path's current content is recorded as the next revision of its history (a conversion
  revision, made under the exclusive mode and authored by whoever made the change), and later changes need the lock.
  It is never refused. Branches that hold diverged versions of the path become [stranded](#stranded-versions): their
  versions stay in history but can no longer merge into the path's single line. The server reports the affected branches
  and revisions to whoever made the change and to the branch owners, and shows it again at merge time (a
  [merge](merging.md#exclusive-paths) reports the path as a conflict that blocks only itself). To keep a stranded
  version, take the lock and check it in as the new head.

**Preview.** `POST /v1/repos/{owner}/{name}/policy/preview` (needs `edit_policy`) reports, without applying anything, which paths
would change mode in each direction, which live locks would be released, which branch versions would be stranded
(`stranded`, the same entries the change itself returns, without the conversion revision) and which paths have a `lockable`/mode disagreement under the proposed policy
(`disagreements`: `path` and `kind`, `lockable_shared` or `exclusive_not_lockable`, read from the `.gitattributes` files at the
default branch tip; advisory, see [Git LFS](lfs.md)). `pyn policy preview <file>` calls it and prints the mode changes as a
`CHANGE PATH` table, the locks it would release and the stranded versions; it does not print the disagreements, which are
only in the API response. In a git work tree, `pyn policy lint` lists the same two kinds from the local files. The
conversion rules are decision #195.

## Stranded versions

When a path becomes exclusive on the default branch, a **diverged version** of it on another branch is a revision of the
path that was made under the shared mode, that the default branch's history does not contain, and whose content differs
from the default branch's. It is stranded: it stays in history, nothing is deleted, and it cannot merge into the path's
single line. A branch that has not picked the policy up can still commit the path as a shared one, so a version made after
the conversion is diverged too.

- **To the person making the change.** The response to checking in (or restoring) `.pyn/pyn.toml` on the default branch,
  and the report of a merge that brings a policy file into it, list every stranded version in `stranded`: the path, the
  branch, who created the branch, the revision (none for a version that has no number; the commit names it), its commit,
  author and time, and the conversion revision. `pyn commit` and
  `pyn merge` print it as a table. The preview lists the versions the change would strand.
- **To the branch owners.** Notifications do not exist yet, so each stranded version is written to the
  repository's [audit log](access.md) as one `version_stranded` event for the path, by whoever made the change, naming the
  branch, the person who created it, the revision with its author and time, the policy's commit and the conversion
  revision. `pyn audit --action version_stranded` lists them.
- **At a later merge.** Merging the branch into the default branch, or the default branch into the branch, reports the path
  as an `exclusive_conversion` conflict that carries what happened and when: the conversion revision, the policy revision,
  who made the change and when, and the stranded version with its author and time ([merging](merging.md#exclusive-paths)).

Branches whose copy of the path equals the default branch's content, and branches that have already taken the conversion,
are not reported. Changing a path to shared never strands anything.

Each revision records the mode its path had when it was made (`mode` on the revision in the API), so a path's history shows
where it changed. Revisions made before this was recorded have no mode.

A repository gets an **initial policy** when it is created, like an empty git repository starts with default settings. It is
the server's `PYN_CONFIG` file if one is configured, and otherwise the [starter policy](#the-starter-policy), so mergeable files
need no lock until the owner commits a policy. It is stored with the repository (not a commit, so the repository stays empty and its first push
may be a parentless root) and applies to every branch that has no policy commit in its ancestry. A repository created before
this existed has no stored initial policy and keeps using the server's `PYN_CONFIG` file, or everything exclusive. An
initial policy stops applying once the repository has its own file; the two are never merged. So the operator's `PYN_CONFIG` policy
is the fallback for a repository with no policy file (one created with the starter policy turned off); a repository
created with the default options carries the starter file instead.

### The import policy

A repository created to receive existing history can be given an **import policy**: `import_policy` in `POST /v1/repos`, the
text of a `pyn.toml`, which needs `starter_policy` `false` (`invalid_request` otherwise; text that does not parse is
`invalid_rules`). It replaces the initial policy until the default branch has its first policy file, and from then on the
initial policy applies as above, including to branches with no policy commit in their ancestry. A fork keeps its source's.
[`pyn convert --home pyn`](git/git-home.md#moving-to-a-pyn-server) sets one that makes every path shared.

## `pyn.toml` is a tracked file

`.pyn/pyn.toml` is a tracked path, and on a server it is **always exclusive**, whatever the entries and `meta.default`
say: changing it takes its lock. It cannot be shared for now (decision #2702).

- A new policy that shares it is refused with `invalid_rules`: one where the entry that decides the file's own mode, by
  [precedence](#precedence), is under `[shared]` (`".pyn/pyn.toml"`, a folder such as `.pyn/`, or a glob such as
  `**/*.toml` with nothing more specific under `[exclusive]`). Listing it under `[exclusive]` is always fine. A push is
  judged by the policy it leaves in force, so an earlier commit of the same push may still share it. `pyn commit` on the
  default branch refuses such a file when the server can be asked which branch that is; offline, the push refuses it.
- A policy stored before this rule, a `PYN_CONFIG` file or a stored initial policy that shares it still loads; the file
  is exclusive all the same. The next change to the policy has to drop the entry.
- A branch version of the file written while it was shared is a [stranded version](#stranded-versions) like any other: a
  merge reports it as an `exclusive_conversion` conflict.

The very first `pyn.toml` is the owner's initial policy. It is accepted as submitted, without a lock (it still needs
`edit_policy`). Until it exists, the initial policy applies. Only the first revision skips the lock: once any
revision exists, a submission that claims to be the first is rejected as a stale base.

Creating a repository makes the server commit the starter text as its first `.pyn/pyn.toml`, a visible file the owner edits
(`pyn init` writes the same text into the work tree). The server does this alone; clients only pass the option. In the API
(`POST /v1/repos`) `starter_policy` is a boolean that defaults to `true`; `false` leaves the repository empty, so its
initial policy applies and the first push may be a parentless root. `pyn repo create --no-policy` sends `false`.
`pyn repo create --policy <file>` creates the repository without the starter and checks in that file as its first policy.

The starter's `default` is chosen at creation: `starter_default` in the API (`shared` or `exclusive`, `shared` if omitted).
`pyn repo create` in a terminal asks whether paths no entry covers are `shared` (edits are merged) or `exclusive` (a lock is
needed), taking `shared`, `exclusive`, their first letters, or Enter for `shared`. `--default shared|exclusive` answers up
front. With no terminal on standard input or output the answer is `shared` and nothing is asked. Only that one line changes;
the exclusive list and the `[shared]` example stay. `--default` conflicts with `--policy` (the file decides) and with
`--no-policy` (there is no file). If the first commit cannot be made, the creation fails and leaves no repository.
