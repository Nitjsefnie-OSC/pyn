---
title: "pyn documentation"
description: "Every page of the pyn documentation, grouped by who it is for."
audience: user
---

# pyn documentation

Version control that merges what can be merged and locks what shouldn't be. Each page's front matter names who it is
for (`audience`), and `_nav.yml` orders the pages for the documentation site.

## New to version control

- [Start here](start-here/README.md): plain-language pages, no commands: [what version control is](start-here/version-control.md),
  [two ways to share files](start-here/two-ways.md), [what PYN does](start-here/what-pyn-does.md) and
  [a day with PYN](start-here/a-day-with-pyn.md)

## Using pyn

- [Quickstart: on your own with no server, or two people and a first lock in about ten minutes](quickstart.md)
- [Downloads: the `pyn` command, the server and the web app for each platform](downloads.md)
- [Install the `pyn` command: install, check, update and remove it, and point it at a server](install-cli.md)
- [Shared and exclusive paths: the idea on one page](concepts/shared-and-exclusive.md)
- [Concepts](concepts/README.md): the model, in the order to read it
- [Coming from git, Perforce or Unity Version Control](coming-from.md)
- [Using pyn for a game project: policy starters for Godot, Unity and Unreal](engines.md)
- [Troubleshooting: errors and what to do](troubleshooting.md)
- How-to guides: [make a folder exclusive](guides/make-a-folder-exclusive.md), [take, renew and release a lock](guides/locks.md),
  [resolve a merge conflict](guides/resolve-a-merge-conflict.md), [review and merge a pull request](guides/review-and-merge-a-pull-request.md),
  [create a token for CI](guides/token-for-ci.md), [work with coding agents](guides/work-with-coding-agents.md)
- Who can see and override what: [oversee a repository](guides/oversee-a-repository.md),
  [oversee an organization](guides/oversee-an-organization.md),
  [what a server administrator can do](guides/administer-a-server.md), [audit logs and integrity](guides/audit-and-integrity.md)
- [pyn.toml specification](concepts/pyn-toml.md)
- [Repositories: owners, names, visibility and the API shape](concepts/repositories.md)
- [Browsing a repository: folder listing and summary](concepts/browsing.md)
- [Access: roles, permissions and tokens](concepts/access.md): [roles and permissions](concepts/access/roles.md),
  [accounts](concepts/access/accounts.md), [sessions, two-factor and SSH keys](concepts/access/sign-in.md),
  [server access and joining](concepts/access/joining.md), [tokens and credentials](concepts/access/tokens.md),
  [route reach and errors](concepts/access/route-reach.md), [audit logs](concepts/access/audit.md)
- [Profiles: display name, bio, links and avatar, and who sees what](concepts/profiles.md)
- [The `.pyn/` folder](concepts/workspace.md)
- [Commits: the commit record, changesets and snapshots](concepts/commits.md)
- [Branches: branch heads, commits on a branch, exclusive paths across branches](concepts/branches.md)
- [Merging: merge base, merge commits, conflicts and resolution](concepts/merging.md)
- [Diffs: line hunks between two revisions, context expansion, lock state per path](concepts/diff.md)
- [Colours: when the CLI paints its output, how to switch colour off or on, and how to change a colour](concepts/colours.md)
- [Pull requests: proposing a merge, comments, merging with lock awareness](concepts/pull-requests.md)
- [Issues: who reads and writes them, internal issues, labels and limits](concepts/issues.md)
- [Tamper-evident history: the frozen hash encoding, chained audit log, `pyn verify`](concepts/integrity.md)
- [Git compatibility: where the CLI follows git and where it deliberately differs](concepts/git-compatibility.md)
- [Git LFS API: locks and large files against a pyn server](concepts/lfs.md)
- [CLI commands: every `pyn` command with its options and the exit codes](cli/README.md)
- [CLI JSON output: the versioned `--json` shapes for integrations](cli-json.md)

## Running a server

- [Getting started: the installer script, or run a release by hand, set it up in the browser, connect the CLI](getting-started.md)
- [Configuration: every environment variable](configuration.md)
- [Deployment and backups: Docker Compose, native systemd install, TLS, upgrades, backup and restore](deployment.md):
  [Docker Compose](deployment/compose.md), [HTTPS and certificates](deployment/https.md),
  [running and upgrading](deployment/operations.md), [native install](deployment/native.md), [Kubernetes with Helm](deployment/kubernetes.md),
  [several copies](deployment/several-copies.md), [backups and restore](deployment/backups.md), [recovery](deployment/recovery.md)
- [Security model: who can do what, credentials, what the server enforces, secrets at rest, audit](security.md)
- [Load balancing: layouts, health checks, draining, timeouts, client addresses and a DigitalOcean example](load-balancing.md)
- [Running several server copies: what is safe and what is not](concepts/scale-out.md)
- [Signing in with an external provider: OpenID Connect](concepts/external-sign-in.md)
- [Limits and usage: optional per-owner caps](concepts/limits.md)
- [Content storage: streaming, ranges and the chunked format](concepts/storage.md)
- [Events: the lifecycle event schema](concepts/events.md): [delivery and receiving](concepts/events/receiving.md), payloads of
  [account](concepts/events/accounts.md), [organization and repository](concepts/events/repositories.md),
  [owner limit](concepts/events/owners.md) and [lock](concepts/events/locks.md) events
- [Webhooks: subscriptions, secrets and rotation](concepts/webhooks.md)
- How-to guides: [add a webhook](guides/add-a-webhook.md), [back up and restore a server](guides/back-up-and-restore.md)

## Working on pyn

These pages stay in the repository and are not published on the documentation site.

- [Architecture: the crates, the trait seams, the two homes, a lock and a push end to end](architecture.md)
- [How work is planned: epics, issues, milestones, the roadmap and who does what](planning.md)
- [Releasing: from `make release` to the published image and binaries](releasing.md)
- [Adding a hash algorithm: where SHA-256 is assumed and the steps to add another](hash-algorithms.md)
- [CI and the pinned git: how the oracle git version is built, cached and moved](ci.md)
- [Fuzzing: the libFuzzer targets, the nightly run and what to do with a crash](fuzzing.md)

`make docs-check` checks every page's front matter, that `_nav.yml` lists every published page, that links stay inside
`docs/` (anything else is a full repository link), and every relative link and anchor in the repository.

### API contract


[`generated/openapi.json`](generated/openapi.json) is the server's OpenAPI document, the contract `pyn-web` generates its
client from. It is generated, not edited: `make openapi` rewrites it, and `make check` fails when it is stale. Changes
are additive by default (new routes, new optional fields); removing or renaming something is a breaking change that
needs its own decision issue.

### Public boundary

`pyn` builds and runs with no private dependency, and anything built on top of a server uses only the documented API.
`make boundary-check` (part of `make lint`, and a CI step) fails on submodules, git or alternate-registry
dependencies, path dependencies outside the repository, references to private code, files or content that look like
secrets, and wording in `docs/` about one particular hosted offering. Do not add any of these, and keep credentials
out of the tree (`.env` is ignored; `.env.example` holds placeholders only).
