---
title: "CI and the pinned git"
description: "How CI builds, caches and moves the pinned git version the compatibility tests compare against."
audience: maintainer
---

# CI and the pinned git

Many git-home tests use a real `git` as an oracle (decision #718). CI does not use the runner image's git, which drifts
between releases: every job that runs tests builds the pinned version from the kernel.org tarball with the composite
action `.github/actions/setup-git`, caches it by version, puts it first on `PATH` and prints `git --version` in the log.
The action fails the job if the built git is not exactly the pinned version. `ci.yml` (`test` shards and `live`) and
`release.yml` (`gate` and `live`) use it.

The build keeps libcurl, because the HTTP transport tests need `git-remote-http`; gettext, Tcl/Tk, Perl, Python and expat are
off.

## Pinned actions

Every `uses:` in the workflows, including the org's reusable workflows, is pinned to a full commit SHA with the tag it was resolved from in a trailing comment. `dtolnay/rust-toolchain` is pinned to a commit of its `stable` branch and takes `toolchain: stable` as an input. Dependabot's `github-actions` ecosystem moves the SHAs.

## Rust caches

Pull requests restore the Rust caches and never save them; only a run of `ci.yml` on `main` does. The caches hold third-party dependencies, keyed by the toolchain, `Cargo.lock` and the manifests, so `ci.yml` also runs on a push to `main` that changes `Cargo.lock` or a manifest. A new stable toolchain changes the key without a push: the weekly scheduled run covers it, or run `gh workflow run ci.yml --ref main`.

## Dependency checks

The `deny` job runs `cargo deny check` against [`deny.toml`](https://github.com/avalon-initiative/pyn/blob/main/deny.toml) on every pull request and in the weekly scheduled run, so a new RustSec advisory fails CI without a code change. It checks advisories (a failing check), licenses (an allow-list compatible with Apache-2.0 distribution), duplicate crate versions (a warning) and sources (crates.io only). Every ignored advisory carries a reason, an issue and a review date.

The job is part of the [required check](#required-check), so a new advisory blocks every pull request until one of them updates the dependency or adds an ignore entry to `deny.toml`.

## Compose database TLS

[`deploy/docker-compose.yml`](https://github.com/avalon-initiative/pyn/blob/main/deploy/docker-compose.yml) is the source
of the bundled database's TLS settings: the `db` service and the server's `PYN_DATABASE_URL`. `deploy/docker-compose.server.yml`
and the root `docker-compose.yml` repeat them, since each file must work on its own. Change the source first, then the copies:
`scripts/test-compose.py` (`make install-test`, the `script-tests` job) fails when they differ. Only the `db` image and log
rotation may differ.

The `compose-tls` job of `ci.yml` runs on every pull request that changes code. It runs
[`scripts/test-compose-tls.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/test-compose-tls.sh), which builds
the server image from the tree and runs it with `deploy/docker-compose.yml`, not the root file. It covers an upgrade of a
database volume written without TLS, TLS 1.3 only, unencrypted TCP refused (also on PostgreSQL 15) and its opt-out,
certificate and name verification, key file access, restarts, and a backup and restore.

## Script tests

The `script-tests` job of `ci.yml` runs on every pull request that changes code and is part of the required `ci` check. It runs `make release-test install-test`: the release scripts and the setup token extraction, `scripts/install.sh`, `scripts/check-env.sh`, the Compose files (rendered with Python and PyYAML; the real `docker compose config` step is skipped without Docker) and the bucket backup scripts, all against stubbed tools. Nothing needs Docker, a database or the network.

## Restore drills

Running `ci.yml` by hand (`gh workflow run ci.yml --ref <branch>`) also runs `restore-drill` and `restore-bucket-drill`:
the backup and restore scripts against real containers (Compose, and PostgreSQL with RustFS), with injected failures that
must roll back. They are [`scripts/drill-restore.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/drill-restore.sh)
and [`scripts/drill-restore-bucket.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/drill-restore-bucket.sh).
Run them after changing a backup or restore script. Pull requests do not run them.

## Dev images

[`dev-image.yml`](https://github.com/avalon-initiative/pyn/blob/main/.github/workflows/dev-image.yml) publishes a server image for trying a change before it is released: `ghcr.io/avalon-initiative/pyn-core:<contributor>-dev` (linux/amd64 only), for example `ann-dev`. The contributor is the GitHub login of whoever started the run, in lowercase; there is no name input, and the tag is overwritten by each build. Every dev image is described on its registry page as "Development image for <login>. Not for hosting; use a vX.Y.Z release." (an image label and a manifest annotation set by the dev-image workflow).

It runs only by hand, on any branch (Actions, "Dev image", "Run workflow", or `gh workflow run dev-image.yml --ref <branch>`). Opening or pushing to a pull request builds nothing.

Each contributor has exactly one dev image: after a successful build and push, the image that held the tag before, and any older `<contributor>-dev-<hash>` image, is deleted together with the untagged platform images and attestations its index lists, so nothing is left orphaned. A dev that runs a deleted image keeps it cached on the nodes until the next deploy. A failed build deletes nothing, and closing or merging a pull request deletes nothing. One contributor's runs go one at a time, across branches; if several are waiting, GitHub runs only the latest of them. Only package versions whose every tag is a dev tag are ever deleted, so release images, `latest` and untagged versions are untouched. A dev image never moves `latest` or a version tag, and carries no provenance attestation. The naming and deletion rules are in [`scripts/dev_image.py`](https://github.com/avalon-initiative/pyn/blob/main/scripts/dev_image.py) (`make dev-image-test`).

Nothing is deployed. The run summary names the image with its digest (`<contributor>-dev@sha256:<digest>`); deploying it means pinning that reference in the versions file in the release repository, so the tag moving is seen as a change and Argo rolls the pods.

## Moving the pin

1. Change `version` (the `default`) in `.github/actions/setup-git/action.yml`. It is the only place the version is written.
2. Run the suite locally against that git and fix any oracle test that drifted (tests assert semantics, not exact output).
3. Open the PR: the cache key includes the version, so CI builds the new git once and reuses it afterwards.

Local runs use whatever `git` is on your `PATH`; install the pinned version there to reproduce CI.

## Comparing pyn with git in tests

pyn and git must behave the same, not word things the same. A twin test (`crates/pyn-cli/tests/common/behavior.rs`) runs one
command with both tools on two copies of a repository and compares what they did:

- Repository state, read with real git plumbing on both copies (`Snapshot`): refs and `HEAD`, reachable objects, index
  entries (`mode id stage path`), work tree files with modes, local config, and the state of an operation in progress
  (`MERGE_HEAD`, `rebase-merge`, `rebase-apply`, ...).
- Exit status: the stable codes (0, 1, 2, 128, 129) exactly; any other code by `status_class`.
- Standard output only for a machine format, marked explicitly with `Format::Machine` (porcelain, plumbing, `-z`,
  `--numstat`, `--raw`, `--name-only`, `ls-files`, `rev-parse`).
- Standard error: not compared by default (git moves advice between stdout and stderr across releases). A caller passes
  `Stderr::Quiet` only for a command git leaves silent in every release, such as a clean `apply --check`; both must then
  print nothing.

Never compare: message wording, hints, human-readable output (use `Ran::has_facts` for the few facts it must state),
stderr text, abbreviation widths, or anything that branches on git's version or one release's output. Local and CI gits
differ (see above), and pyn's own messages are free to differ.

A test builds a `Twin` (the `patchfix` helpers for the patch family), then `twin.same(sub, args, stdin)` for human output
or `twin.same_as(Format::Machine, Stderr::Ignored, sub, args, stdin)`; both return the two outputs for extra checks. For a custom flow call
`assert_same_behavior(what, format, stderr, (&git_out, &git_dir), (&pyn_out, &pyn_dir))` or `assert_same_state(what, &git_dir,
&pyn_dir)`. A test that compares wording instead asserts state, exit status and facts.

`scripts/check_oracle_text.py` (run by `make lint` and CI, self-test in `scripts/test_check_oracle_text.py`) fails a test that compares git's stderr or
stdout text outside the shared comparator, branches on git's version, or rewrites `pyn` to `git` in output (decision #1032). Files that
still do are listed in `scripts/oracle_text_allowlist.txt`; the list only shrinks, so a listed file that is clean must be removed. A
single justified line carries `// oracle-text: allowed <reason>`.

## Panic lints

Runtime code does not panic on bad input or a bad state. The workspace `Cargo.toml` denies `unwrap_used`, `expect_used`,
`panic`, `unreachable`, `indexing_slicing` and the truncating or sign-changing casts (`cast_possible_truncation`,
`cast_sign_loss`, `cast_possible_wrap`) for every crate (`lints.workspace = true`), so clippy's `-D warnings` fails on a
new one. Return an error, handle the `None`, use `get()` or `strip_prefix`, and convert with `try_from`, `cast_signed` or
`cast_unsigned`. Where a panic really cannot happen (a just-checked invariant), keep it under the narrowest
`#[allow(clippy::<lint>, reason = "...")]` that says why. Clippy does not see `&str` range slicing or overflow, so slice
text with `get` or `split_at_checked` and use checked or saturating arithmetic on numbers from a server, a file or an
argument.

`clippy.toml` lets unwrap, expect, panic and indexing through in unit tests (`#[cfg(test)]`), but not the cast lints; a
crate with its own `clippy.toml` must repeat those keys, since it replaces the workspace one. Test support behind a
feature (`testing`, `fake` modules) carries one module-level allow with a reason. Integration tests (`tests/*.rs`) and
`pyn-testkit` are outside these lints: each test crate root has a crate-level allow.

## Test binaries and the two gates

Each crate with integration tests builds them as one binary, `it`: `Cargo.toml` sets `autotests = false` and a single
`[[test]]` whose root, `tests/it.rs`, declares every `tests/<name>.rs` as a module, with the shared helpers
(`tests/common/`) declared once. Linking one binary per crate instead of one per file is most of the build time saved.
The files stay where they are, so a test is still named by its file: `tests/locks.rs` is the module `locks`.
`make test-modules-check` (part of `make lint` and the `fmt-docs` job) fails on a `tests/*.rs` file `it.rs` leaves out,
since cargo would never compile it.

`make upgrade-check` (part of `make lint` and the `fmt-docs` job) guards upgrades against the last release tag. Migrations
added since it must not lock a large table (`revisions`, `commits`, `audit_events`, `path_keys`, `locks`, `commit_pointers`,
`trees`) for long: an unbatched `UPDATE` or `DELETE`, `ALTER COLUMN TYPE`, `SET NOT NULL`, `ADD CONSTRAINT` without `NOT VALID`
and `CREATE INDEX` without `CONCURRENTLY` fail (a migration using `CONCURRENTLY` must start with a `-- no-transaction` line) unless the file has a `-- lock-ok: <reason>` line. `docs/generated/openapi.json`
must not remove a path, property or enum value, or require a new request field, that the tag had.

Helpers more than one crate needs live once in `crates/pyn-testkit`, a dev-dependency only (`scripts/check_public_boundary.py`
fails a manifest that lists it anywhere else), with their own tests: `gitsrv` (hermetic real git, `program`, `IDENTITY`,
sample repositories and `git http-backend` behind a test server), `lfssrv` and `lockssrv` (Git LFS Batch and Locks API
servers), `script` (shell scripts that are safe to run at once), `server` (an axum app on a fresh port, and `bound_addr` for a
spawned `pyn-server`) and `fs` (copying fixture trees). A crate's own `tests/common/` keeps what only that crate uses.

Pick tests by module path through the test filter, not by `--test <file>`:

```
cargo test -p pyn-core --test it -- locks::                       # one former file
cargo test -p pyn-core -- racing                                 # every test whose path contains `racing`
cargo test -p pyn-postgres --test it -- --ignored contract::      # the Postgres contract (needs PYN_DATABASE_URL)
cargo nextest run -p pyn-vcs -E 'test(/^e2e::/)'                  # one former file, with nextest
```

Under nextest every test is its own process, as before. Plain `cargo test` runs a crate's tests as threads of one process,
so a test must not change process-wide state (environment, current directory) without holding a lock. A command that
sets `PATH` names its program by path (`gitsrv::program("git")`): with a bare name, `Command` forks the whole test
process for every spawn instead of using posix_spawn, which is slow once that process holds a few gigabytes.

The measurements of the object record (`measure_*` in `crates/pyn-postgres/tests/object_record.rs`: ten million rows, a
thousand versions of a 1 GB file, a million pieces) take minutes, so `make test-live` and CI pass over them. Ask for them with
`PYN_MEASURE=1`, with the database in `PYN_DATABASE_URL`:

```
PYN_MEASURE=1 cargo test -p pyn-postgres --test it -- --ignored --nocapture object_record::measure
```

`crates/pyn-server/tests/history_cost.rs` seeds 1,000 and 100,000 commits of the same files and fails when a read or a small
push takes more than twice as long plus 20 ms on the long history. It is gated the same way and runs weekly, in
[`history-cost.yml`](https://github.com/avalon-initiative/pyn/blob/main/.github/workflows/history-cost.yml). Opening
folders and files, listing, the snapshot, a push, a lock, an upload, the repository summary, the history pages
and the commit pages are held to that. A page of 200 commits also has to answer within 150 ms on the short one. The commits
listed after one named far back ([#1863](https://github.com/avalon-initiative/pyn/issues/1863)), the history of a file removed
long ago, the first read of a branch's authors and a merge of a branch that edits a locked file
([#2832](https://github.com/avalon-initiative/pyn/issues/2832)) still grow, so each is marked in the test with its cause:
it is reported and not held to the allowance. A fixed one loses its mark.
`PYN_MEASURE_SMALL` and `PYN_MEASURE_LARGE` change the sizes:

```
PYN_MEASURE=1 cargo test --release -p pyn-server --test it -- --ignored --nocapture history_cost
```

The end-to-end tests (`crates/pyn-cli/tests/common/real.rs`) run the real `pyn-server` binary on port 0 and read the address it took
from its `listening on` log line, so no two tests race for a port. Run alone, they build `pyn-server` first; `make test` and
`make test-live` set `E2E_SERVER_PREBUILT=1` instead, since their workspace build already made it and a `cargo build -p pyn-server`
would compile the server a second time with a different feature set.

Debug info is `line-tables-only` for the workspace and off for dependencies (`[profile.dev]` in the workspace
`Cargo.toml`, which the test profile inherits): backtraces keep files and lines, and links need much less memory.
Hashing and compression crates (argon2, the SHA families, zlib) are optimized even there: unoptimized, each password hash in a
test costs about a second.

`make check-fast` is fmt-check, lint (clippy and the Python checks) and the tests: the quick local gate. `make check` adds
the release and install script tests and is the gate `make release` and the release workflow's `gate` job run. Pull
request CI runs fmt, the lint checks, clippy, the sharded tests and the `quickstart` job (`make quickstart-smoke`, the
commands of `docs/quickstart.md` run as two users against a server built from the tree; see
[the smoke test](releasing.md#smoke-test)) as separate jobs.

## Required check

The `ci` job is the one required status check. It runs even when a job fails (`if: always()`) and passes only if every
job it needs finished `success`: `changes`, `fmt-docs`, `clippy`, `test`, `quickstart`, `windows`, `helm`, `compose-tls`,
`script-tests` (`make release-test install-test`), `deny` ([dependency checks](#dependency-checks)) and `live` (the tests
that need PostgreSQL). A cancelled job fails it, and so does a skipped one, except for a
[change of documentation alone](#documentation-only-changes). `docker`, `restore-drill` and `restore-bucket-drill` run only
on a manual run, so none of them is part of it.

## Documentation-only changes

The `changes` job runs `scripts/ci_scope.py` on what the pull request changes. When that is only pages and images under
`docs/` and the root `README.md`, every job but `changes` and `fmt-docs` (which checks the links) is skipped, and `ci` passes
without them. Pages that a test or a script reads count as code: `docs/cli/`, `docs/generated/`, `docs/configuration.md`,
`docs/quickstart.md` and the others in the script's `READ_BY_CODE`. `make ci-scope-test` fails when Rust code opens a page that
is missing there. Runs on `main`, by hand and on the schedule run everything.

A run that skipped the code jobs does not let a release [skip its gate](releasing.md#when-the-gate-is-skipped).

## Windows

The `windows` job (part of the required `ci` check) runs in two shards, clippy in the first. It covers clippy and the tests of `pyn-vcs` and the crates it is built from
on `windows-latest`, so a change that breaks the `pyn` command on Windows fails the pull request. The server is not
supported there; it is only built for the end-to-end tests (`E2E_SERVER_PREBUILT=1`). The job uses the runner's own git,
not the pinned one: the tests that compare pyn with git are Unix only. Tests that need a Unix tool or file system feature
(a `/bin/sh` editor or hook script, an ssh stand-in, symbolic links, the executable bit, permission bits) are compiled out
with `#[cfg(unix)]` and a comment saying why: the git-home modules, `editor_setting` and `local_rebase` in
`crates/pyn-cli/tests/it.rs`, `exchange` and `ssh` in `crates/pyn-gittransport/tests/it.rs`, and single tests elsewhere.
Code that differs by platform uses `#[cfg(unix)]` and `#[cfg(windows)]`; `crates/pyn-cli/src/platform.rs` holds the home
folder, console colour and file replacement differences.
