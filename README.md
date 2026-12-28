<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/pyn-logo-horizontal-dark.svg">
    <img alt="PYN" src=".github/assets/pyn-logo-horizontal-light.svg" height="64">
  </picture>
</h1>

**Version control, evolved.** Share what can be merged, lock what can't, in one repository for code and art.

*Merge freely. Lock deliberately.*

**Documentation: [docs.pynlab.cloud](https://docs.pynlab.cloud)**, the pages in [`docs/`](https://docs.pynlab.cloud/server/latest/) with search and a version per release.

![Two terminals side by side. Avery locks a sprite. Blake is refused the lock, forces the file writable, overwrites it and commits, and the server rejects Blake's push.](.github/assets/lock-demo.gif)

*A lock is enforced by the server: making the file writable on your own machine does not get a change past it.*

Git is great for text. It fails on files that cannot be merged: a `.uasset`, a `.glb`, a scene, a texture, a binary
blob. Two people edit the same one, and the second has to throw their work away. Teams that hit this bolt on Git LFS
locking or move to Perforce, and then live in two tools.

pyn is one tool for both. It works like git day to day, and when a path should only ever have one editor, you mark it
`exclusive` and the server enforces a leased lock on it. A repository with no exclusive paths behaves like any other
version-controlled repository, and git is enough for it. pyn is for when you sometimes need the lock, and want to have it
without switching tools later.

## How it works

Each path in a repository is either:

- **shared**: edited concurrently and merged, as in git.
- **exclusive**: one editor at a time. `pyn lock <path>` takes a lease (8 hours by default), the file is otherwise
  read-only, and `pyn push` uploads your commit and releases the lock. Locks expire, so an abandoned one cannot block a
  file forever.

Which is which is a versioned part of the repository, set per path in `.pyn/pyn.toml`:

```toml
[meta]
default = "shared"              # what a path becomes when no rule below matches it

[exclusive]                     # one editor at a time: take a lock with `pyn lock`, release it by pushing the change
paths = ["Content/", "**/*.uasset", "**/*.glb"]    # folders, globs or single files

[shared]                        # edited concurrently, merged like git
paths = ["Source/", "docs/"]
```

The mode is a policy choice, not a file-type rule: a text file can be exclusive and a binary can be shared. See the
[`pyn.toml` specification](https://docs.pynlab.cloud/server/latest/concepts/pyn-toml).

The CLI uses git's command names, flags and output shapes wherever pyn has an equivalent (`clone`, `status`, `commit`,
`log`, `diff`, `show`, `restore`), so `alias git=pyn` is the goal for everyday flows. Every difference is listed in the
[git compatibility table](https://docs.pynlab.cloud/server/latest/concepts/git-compatibility). History is tamper-evident (`pyn verify`), and pyn has no
dependency on git.

## Status

Alpha: usable and self-hostable, with the interfaces still allowed to change. What works today: a server hosting many repositories, the `pyn` CLI, the web UI
([`pyn-web`](https://github.com/avalon-initiative/pyn-web)), shared and exclusive paths, leased locks, atomic
multi-path commits, per-path and per-commit history, branches and merge (three-way text merge, whole-file conflicts for
binaries, `pyn merge --abort`), diff and show, restore, chunked content storage, accounts,
organizations and teams, roles, API tokens, linking SSH keys (signing in over SSH waits for the SSH transport), optional OpenID Connect sign-in, passkeys and other second factors, email, signed webhooks, and an audit log.

Pull requests (with lock-aware merging), forks, tags, stars, watching a repository, history filters by author and time,
branch metadata (ahead and behind, stale), and repository descriptions, websites and topics are in place as well.

Remotes (`push`, `pull`, `fetch`), stash, per-branch policy and git import and export have landed too. A shared file's
commit must be based on the revision its branch has, so a stale edit is rejected rather than silently overwriting someone
else's work. Rows in the compatibility table marked *planned* are the roadmap.

## Coding agents

Give each coding agent its own token, with locks of its own: `pyn token create agent-1 --agent --read-write --repos alice/game`.
Two agents of one person then stop each other on exclusive paths, and the server enforces it. It works with any agent that can
run commands, adds nothing to commits, and each agent needs a work tree of its own (`pyn worktree add`), or a clone when it runs on another machine. See [work with coding agents](https://docs.pynlab.cloud/server/latest/guides/work-with-coding-agents).

## Quickstart

New to version control? [Start here](https://docs.pynlab.cloud/server/latest/start-here/) explains it in plain language. Ready to try it? The [quickstart](https://docs.pynlab.cloud/server/latest/quickstart) goes from nothing to two people and a lock in about ten minutes. Coming from another tool: [git, Perforce or Unity Version Control](https://docs.pynlab.cloud/server/latest/coming-from); building a game: [engines](https://docs.pynlab.cloud/server/latest/engines).

Working on your own? No server is needed: install the `pyn` command, run `pyn init` in a folder and commit. Branches,
merges, rebases and tags all work locally ([quickstart](https://docs.pynlab.cloud/server/latest/quickstart)).

To run a release on a server (an Ubuntu or Debian host or LXC is easiest), fetch and run the installer:

```bash
curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/main/scripts/install.sh -o install.sh
chmod +x install.sh && sudo ./install.sh
```

It installs into the current folder by default (a `pyn` subfolder if that is your home folder or a source checkout). It asks what to install (the server with the web app, the server only, the web app only, or just the `pyn` command),
how to run it (Docker, or the release binary under systemd), and which release (the latest one, or a tag). It installs missing tools after asking, or stops and lists what to install first, and it
prints a one-time setup token. Open the address it shows, enter the token and create the first administrator.

To use the server from your own machine, run the same installer there and choose "The pyn command only" (macOS: the
`pyn` command on Apple silicon, and Docker deployments if Docker is installed; native hosting is Linux only), then:

```bash
pyn config set --global server http://<your-server>:8080
pyn config set --global allow_plaintext true   # no TLS yet: only on a network you trust
pyn login <name>
```

With a Rust toolchain, `cargo install pyn-vcs` or `cargo binstall pyn-vcs` installs the `pyn` command alone
([With Cargo](https://docs.pynlab.cloud/server/latest/install-cli#with-cargo)).

Every answer is also a flag, so it runs unattended (`./install.sh --help`). The steps by hand are in
[Getting started](https://docs.pynlab.cloud/server/latest/getting-started).

## Run it

Building from a checkout needs Linux or macOS with:

- Rust through [rustup](https://rustup.rs), at the version the build stage of the [`Dockerfile`](Dockerfile) names
- `make`, a C compiler and `curl`
- for the tests, `git`. CI compares against the version pinned in [`.github/actions/setup-git`](.github/actions/setup-git/action.yml),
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
[`scripts/demo.pyn.toml`](scripts/demo.pyn.toml) (shared `Source/`, `docs/`; exclusive `Content/`, `*.uasset`) and four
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

The web app's component library is published on GitHub Packages, so `npm ci` needs a token with `read:packages`:
`export NODE_AUTH_TOKEN=$(gh auth token)` first (see the `pyn-web` README).

To run a release on your own machine, run the installer (`scripts/install.sh`) or follow [Getting started](https://docs.pynlab.cloud/server/latest/getting-started). For your own server from a checkout instead of the demo: `cp .env.example .env`, then `make run` (foreground, reads `.env`; add `PYN_DATABASE_URL` and `PYN_DATA_DIR` there to keep what you do, as without them everything is in memory and lost on exit). A new
server is uninitialised and prints a one-time setup token on stderr; `pyn setup <name> --setup-token <token>` (or
`POST /v1/setup`) creates the first administrator, then `pyn login <name>`. See
[first-run setup](https://docs.pynlab.cloud/server/latest/concepts/access/joining#first-run-setup) and [configuration](https://docs.pynlab.cloud/server/latest/configuration) for every
environment variable.

## Layout

pyn is a few repositories, each public under [avalon-initiative](https://github.com/avalon-initiative):

| Repository | What it holds |
| --- | --- |
| [`pyn`](https://github.com/avalon-initiative/pyn) (this one) | The server, the `pyn` CLI, the shared libraries and the [documentation](https://docs.pynlab.cloud/server/latest/) |
| [`pyn-web`](https://github.com/avalon-initiative/pyn-web) | The web UI: routing, the API client and the views that talk to the server |
| [`pyn-common-ui`](https://github.com/avalon-initiative/pyn-common-ui) | The shared Vue component library the web UI is built on (presentation only) |

New to pyn? Start with the [concepts](https://docs.pynlab.cloud/server/latest/concepts/).

## Contributing

Not sure where to start? The [PYN Contributor Board](https://github.com/orgs/avalon-initiative/projects/4) lists the open work across all public PYN
repositories. Begin with its [good first issues](https://github.com/orgs/avalon-initiative/projects/4/views/1), and comment `/claim` to reserve an issue in its Ready column (`status: ready`); only those can be claimed.
The [roadmap](https://github.com/orgs/avalon-initiative/projects/4/views/7) shows the larger themes, and [how work is planned](docs/planning.md) explains how an issue gets into a release.
Ask questions in [Discussions](https://github.com/orgs/avalon-initiative/discussions) or on [Discord](https://discord.gg/FFDsFw9F4g).

The organization's [contributing guide](https://github.com/avalon-initiative/.github/blob/main/CONTRIBUTING.md) applies. Before changing code, read the [architecture](docs/architecture.md) (the
crates, the trait seams, the two homes and how a lock and a push flow through them) and the
[security model](https://docs.pynlab.cloud/server/latest/security) (who can do what, the credentials and what the server enforces).

Issues from community contributors are labelled `contribution`, and their pull requests touching
security-relevant files `sensitive change`. Neither blocks anything; they mark where review looks closer.

Licensed under Apache-2.0.

## Support the project

[![Support the effort on Ko-fi](https://img.shields.io/badge/Support_the_effort-on_Ko--fi-FF5E5B?style=for-the-badge&logo=kofi&logoColor=white)](https://ko-fi.com/pynlab)
