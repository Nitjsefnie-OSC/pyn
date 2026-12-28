---
title: "Architecture"
description: "The crates and what each owns, the trait seams, the two homes, the request flow of a lock and a push, how the web app consumes the API, and how to build and run from a checkout."
audience: maintainer
---

# Architecture

For contributors: how the workspace is put together. The [security model](security.md) covers the same system from the
point of view of who may do what.

## The shape

One server is the authority. The `pyn` command, the web app, editor integrations and stock git or Git LFS clients are all
clients of its HTTP API. The server keeps three things apart: file content history, collaboration policy (`.pyn/pyn.toml`)
and branch state ([concepts](concepts/README.md)).

```text
pyn (CLI)  ─┐                        ┌─ pyn-postgres  (MetadataStore and the other stores)
web app    ─┼─ HTTP ─▶ pyn-server ─▶ pyn-core ─┼─ pyn-fs / pyn-s3 (ObjectBackend)
git, LFS   ─┘   (axum, translates)   (policy)  ├─ pyn-oidc      (OidcProvider)
                                               └─ pyn-smtp      (EmailSender)
```

## The crates

| Crate | Owns |
| --- | --- |
| `pyn-core` | The domain: types, `Rules` (parsing and matching `pyn.toml`), `RepoService` (every policy decision) and the access, audit, webhook, review and limit services, plus the seam traits and in-memory reference implementations (`memory`). No database, HTTP or filesystem crate, and no `pyn-proto`: it raises plain domain facts and the server builds the wire events. |
| `pyn-proto` | The wire types (serde and utoipa schemas), independent of core. The OpenAPI document generated from them, `docs/generated/openapi.json`, is the contract the web app generates its client from. |
| `pyn-server` | The axum server. Handlers translate between HTTP and `pyn-core` and hold no policy. `routes.rs` is the one table of routes, each with its declared credential reach; `caller.rs` identifies the caller and applies the server access mode. |
| `pyn-vcs` | The `pyn` command (in `crates/pyn-cli`). Depends on `pyn-proto` and leaf crates, never on `pyn-core`. |
| `pyn-postgres` | The PostgreSQL stores: `MetadataStore`, `AccessStore`, `AuditStore`, `WebhookStore`, `RateLimitStore`, `ReviewStore` and `PullStore`, with the migrations. |
| `pyn-fs`, `pyn-s3` | `ObjectBackend` (an `ObjectStore` per owner and repository) on a local folder and on an S3-compatible bucket. |
| `pyn-oidc`, `pyn-smtp` | `OidcProvider` over HTTP and `EmailSender` over SMTP. |
| `pyn-webauthn` | WebAuthn registration and assertion checks, without I/O; core calls it directly. |
| `pyn-chunk` | Content-defined chunking, shared by the server and the CLI. |
| `pyn-diff`, `pyn-merge` | Myers diff and three-way merge. |
| `pyn-hash` | The frozen revision and audit hash encodings ([integrity](concepts/integrity.md)). |
| `pyn-tls` | Telling a TLS version refusal apart from other connection errors, so each client can name the way to allow TLS 1.2. |
| `pyn-object`, `pyn-pack`, `pyn-git` | Git object ids and encodings, packs, and a reader and writer for a `.git` directory. |
| `pyn-gitattr`, `pyn-gitwork` | `.gitattributes` matching (with the `lockable` lint) and work tree logic: ignore rules, revisions, history, status. |
| `pyn-gitwire`, `pyn-gittransport` | The git wire protocol client, and the ssh and smart HTTP transports with credentials. Nothing spawns `git`. |
| `pyn-testkit` | Test helpers shared by several crates; a dev-dependency only. |

The leaf crates depend on no other `pyn` crate that holds policy, so they can be lifted into other projects.

## Seams

Infrastructure sits behind traits defined in `pyn-core`, so an implementation can be swapped without touching policy:

| Trait | Implementations |
| --- | --- |
| `MetadataStore` (history, branches, locks, policy) | in-memory, `pyn-postgres` |
| `ObjectBackend` / `ObjectStore` (content) | in-memory, `pyn-fs`, `pyn-s3`; `ChunkedBackend` / `ChunkedStore` wrap any of them; keys are laid out by owner and repository ([storage](concepts/storage.md#layout)) |
| `AccessStore`, `AuditStore`, `WebhookStore`, `RateLimitStore`, `ReviewStore`, `PullStore` | in-memory, `pyn-postgres` |
| `AuthProvider` | the server's bearer-token and development-header providers |
| `Clock` | the system clock, and manual and scaled clocks for tests |
| `EmailSender` | `pyn-smtp`, and the server's log sender |
| `OidcProvider` | `pyn-oidc` |
| `PasswordWorker` | the server's worker pool for password hashing |

Locking is part of `MetadataStore`: there is no separate lock manager. Every `MetadataStore` method is an atomic
check-and-write primitive, and every implementation passes one shared contract suite (`crates/pyn-core/src/contract.rs`).

## Two homes

A repository lives on a pyn server or in git. The CLI runs its commands against a `Backend` trait
(`crates/pyn-cli/src/backend.rs`) and picks the home by detection: `PynServer` (`pyn_server.rs`, the blocking HTTP client)
or `GitHome` (`git_home/`, a real `.git` written by PYN's own code). A command that needs a server on the working repository
asks `Backend::pyn_server(feature)`, so a git home refuses it with a message; account and server commands run anywhere.
`pyn convert` moves a repository between the homes ([on a git home](concepts/git/git-home.md)).

## A lock, end to end

1. `pyn lock art/hero.png` sends `POST /v1/repos/{owner}/{name}/checkout` with the path and the commit the workspace is
   based on (`base_commit`).
2. The route is declared in `routes.rs` with the reach of a lock write; `caller.rs` resolves the credential to a principal,
   and the `checkout` handler passes it to `RepoService`.
3. `RepoService` checks the permission, works out the path's revision at that commit from its own history, refuses
   `stale_base` when it is not the branch's current one, and calls the store.
4. `MetadataStore::acquire_lock_with_events` takes the lock and queues the `lock.acquired` event in one transaction, or
   refuses with `lock_held` when someone else holds a live lease. The holder is the authenticated principal; the request
   never names one.
5. The CLI makes the file writable on disk, a convenience only.

## A push, end to end

1. `pyn push` checks the locks of the exclusive paths in the unpublished commits and stops early, with a hint, when one is
   missing.
2. It sends the commits to `POST .../push/packed` (or `POST .../push` on a server without packed transfer).
3. Both handlers call `RepoService::push_commits_recorded`, which validates the commits and any policy file change.
4. `MetadataStore::push_commits_on_with_events` records them in one transaction: each exclusive file the branch already has
   must be under the pusher's live lock and based on the current revision (`lock_required`, `lock_held`, `stale_base` otherwise), the locks
   it consumes are released, and the events are queued with the change. A refused push leaves nothing behind.

## The last-change index

Beside each stored folder tree, an index record names the commit that last changed each entry, found as git's history
simplification does: the first parent holding an equal entry gives the answer. A folder equal to a later parent's, while an
earlier parent has a different folder of that name, keeps that parent's last change and builds its record against every
parent up to it, in order. Presence events (`MetadataStore::path_events`) say where a path appeared, vanished or changed
between file and folder against a commit's first parent, under the topmost name only: a folder that appears is one event,
not one per file in it. Both are derived from the commits, written in the transaction that stores a commit, and rebuilt by
the start-up fill, so they are an index and never a second history. A release that does not know them ignores their tables.

`MetadataStore::file_at` answers what a commit holds at a path from its tree and this index, and answers nothing for a
path the tree lacks, without looking at history. For a shared path the commit it names is the last one that changed the
tree entry, as git's log says, except that a path turned shared keeps the commit of its exclusive revision until its
content changes. For an exclusive path it is the one that made the current revision, whose number is the lock and stale
base: a conversion or an identical check-in makes a new revision of the same content, and the index records that commit
beside the last change to the entry, which path logs follow. A removed path has no index entry, so `removal_at`, which finds the
commit that removed it, takes the presence events and a walk from the commit back to them: its cost grows with the
history since the removal, and no read uses it. Each commit also records the user who pushed it (`commits.pushed_by`),
which need not be its git author. A null there with no revision of the commit to fill it from means the pusher is
unrecorded (as for an older merge that only adopted revisions); the git author never stands in.

## The web app and the component library

The web app ([pyn-web](https://github.com/avalon-initiative/pyn-web)) is a Vue 3 client of the same API. It generates its
API client from `docs/generated/openapi.json`, so a change to a wire type in `pyn-proto` reaches it through `make openapi`.
It holds routing, the API client, session state and views; every component and style comes from the component library
([pyn-common-ui](https://github.com/avalon-initiative/pyn-common-ui)), which is presentation only: props in, events out, no
network. The web app is released on its own version and declares the oldest server it needs
([compatibility](deployment/compose.md#compatibility)).

## Build and run from a checkout

Building from a checkout needs Linux or macOS with:

- Rust through [rustup](https://rustup.rs), at the version the build stage of the [`Dockerfile`](https://github.com/avalon-initiative/pyn/blob/main/Dockerfile) names
- `make`, a C compiler and `curl`
- for the tests, `git`. CI compares against the version pinned in [`.github/actions/setup-git`](https://github.com/avalon-initiative/pyn/blob/main/.github/actions/setup-git/action.yml),
  so if a compatibility test fails only on your machine, check your git version first

[`cargo-nextest`](https://nexte.st) is optional and makes the tests faster. Before opening a pull request, run:

```bash
make check-fast          # format check, clippy and tests; no database or Docker needed
```

One command brings up a server with a seeded demo, in memory, with no database to set up:

```bash
make dev                 # builds, starts the server in the background, creates accounts, repositories, files and locks
```

It prints the URL and the sign-ins: `root` / `demo-password` (owns `root/demo`), `alice` / `alice-password` and
`bob` / `bob-password` (`bob` owns the public `bob/tools`). `root/demo` has nested folders, the policy in
[`scripts/demo.pyn.toml`](https://github.com/avalon-initiative/pyn/blob/main/scripts/demo.pyn.toml) (shared `Source/`, `docs/`; exclusive `Content/`, `*.uasset`) and four
locks held by alice and bob. `make dev` is safe to repeat, `make stop` stops the server and `make demo` re-seeds a server
that is already running. Log: `_running/logs/pyn.log`.

Drive it from the CLI; `make dev` keeps each account's sign-in under `_running/demo-config/<user>`:

```bash
export PYN_SERVER=http://127.0.0.1:7878 PYN_REPO=root/demo PYN_CONFIG_DIR=_running/demo-config/bob
./target/debug/pyn ls Content          # modes, last change and locks, one folder at a time
./target/debug/pyn summary
./target/debug/pyn lock Content/World/Main.umap # lock_held (409): alice has it
```

And in the browser, with the web app from the `pyn-web` repo (it proxies `/v1` to `http://127.0.0.1:7878`, or to
`PYN_API` if set):

```bash
cd ../pyn-web && npm ci && npm run dev    # http://localhost:5173, sign in as alice or bob
```

The web app's component library is on the public npm registry, so `npm ci` needs no account or token.

To run a release on your own machine, run the installer (`scripts/install.sh`) or follow [Getting started](getting-started.md). For your own server from a checkout instead of the demo: `cp .env.example .env`, then `make run` (foreground, reads `.env`; add `PYN_DATABASE_URL` and `PYN_DATA_DIR` there to keep what you do, as without them everything is in memory and lost on exit). A new
server is uninitialised and prints a one-time setup token on stderr; `pyn setup <name> --setup-token <token>` (or
`POST /v1/setup`) creates the first administrator, then `pyn login <name>`. See
[first-run setup](concepts/access/joining.md#first-run-setup) and [configuration](configuration.md) for every
environment variable.
