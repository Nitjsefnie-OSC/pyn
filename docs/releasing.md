---
title: "Releasing"
description: "How a pyn release is tagged, built and published."
audience: maintainer
---

# Releasing

A release is a `v<MAJOR>.<MINOR>.<PATCH>[-title-slug]` tag on `main`. Pushing the tag starts the
[release workflow](https://github.com/avalon-initiative/pyn/blob/main/.github/workflows/release.yml); nothing publishes without a `v*` tag, and there is no manual
publish path.
Every release, a hotfix included, gets its own version number.

The optional suffix is a free-text title slug (`v1.0.0-first-stable`). It is only a title and changes no flag: no release is
marked as a pre-release, whatever the suffix. The Release title is the tag. The newest release (the highest `X.Y.Z`, the
title ignored) is marked Latest; a release for an older line (a backport) is created with `--latest=false`, so it never
takes Latest from a higher version.

## Supported versions

- Before 1.0, security fixes go to the newest release only, and the release notes say so: add that sentence to the
  `## TLDR` section of the release pull request.
- From 1.0, the newest minor release and the one before it get security fixes.
- A setting, command or API field is announced as deprecated at least one minor release before it goes, and the server logs
  its use.
- There is no long-term support release until someone needs one that these rules do not cover.

## Cutting a release

`main` is protected, so the version bump goes through a pull request and the tag goes on the merged commit.

1. On an up-to-date, clean `main`, run `make release` (optionally `VER=1.0.0 TITLE="First stable"`; `make release-skip-tests`
   or `SKIP_CHECKS=1` skips the gate, `FORCE_CHECKS=1` always runs it). [`scripts/release.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/release.sh)
   requires `gh` to be logged in, runs `make check` unless [CI already passed on this tree](#when-the-gate-is-skipped), asks for the version (it must be greater than the current one) and an optional title, and refuses a tag
   that already exists locally or on origin, and any existing tag for the same `X.Y.Z`, whatever its title, since the image tag would be overwritten.
2. It creates `release-v<version>`, bumps the workspace version and the intra-workspace requirements (exact, `=X.Y.Z`, so an installed release never takes newer PYN libraries), refreshes
   `Cargo.lock`, regenerates `docs/generated/openapi.json` (it embeds the version), writes the tag into the `cargo binstall` URLs in `crates/pyn-cli/Cargo.toml`, sets the Helm chart's `version` and `appVersion` (`deploy/helm/pyn/Chart.yaml`, checked by `scripts/check-helm-versions.sh`), sets the chart's default `web.image.tag` to the newest pyn-web release (or to `WEB_VER`, which `make release-all` passes on) and commits
   `[RELEASE] - v<version>[-slug]`, which is also the pull request title. After a confirmation it pushes the branch and opens the pull request; declining
   prints the two commands to run later. Nothing is pushed to `main`, and a failure after the branch exists prints how to
   remove it. The pull request description has an empty `## TLDR` section and the script reminds you to fill it in before merging.
3. Merge the pull request (squash); the commit subject becomes `[RELEASE] - v<version>[-slug] (#N)`.
4. On the updated `main`, run `make release-publish`. It checks that HEAD is the squash-merged release commit (the earlier `[noissue] - Release v<version>[-slug] (#N)` subject is still accepted) and that the
   version files match, asks for confirmation, then creates the annotated tag on that commit and pushes only the tag.

`YES=1` answers the confirmation questions for scripted use; the other checks still apply, and a missing `VER` or `TITLE`
fails instead of prompting when there is no terminal. `make release-test` exercises the scripts against a throwaway
repository with a stub `gh`; it is part of `make check`.

### Both repositories at once

The server (`pyn`) and the web app (`pyn-web`) have independent versions: either is released alone, and no release needs the
other to be at any version (see [compatibility](deployment/compose.md#compatibility)). Maintainers with a sibling `pyn-web` checkout can
release one or both in one go as a convenience: `make release-all VER=0.2.0 WEB_VER=0.1.4 TITLE="First stable"`
([`scripts/release-all.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/release-all.sh); the checkout is `../pyn-web` unless `PYN_WEB_DIR` says otherwise).
`VER` is the pyn version and `WEB_VER` the pyn-web version; give either or both, and `TITLE` (`WEB_TITLE` for pyn-web, defaulting
to `TITLE`). It refuses to start unless each repository being released is on `main` with a clean tree and its version is greater
than its own current one. It then runs `release.sh` in each (with `YES=1`), waits for the pull requests to turn green
(`mergeStateStatus` is `CLEAN`; a failed check or a pull request that fell behind aborts, `RELEASE_WAIT_MAX` seconds at most),
squash-merges them, checks that each version on `main` equals the one asked for, and tags pyn-web first and pyn second, so the
web image the pyn smoke test pulls is likely published by then.

- **It publishes tags** (images, binaries, GitHub Releases), which cannot be undone, so it prints that and asks for
  confirmation unless `YES=1`.
- A failure part-way leaves what already happened in place (open or merged pull requests, a tag in one repository); finish
  the rest by hand with the single-repository steps above.
- pyn-common-ui is not released by it. It must be released first when it changed; the script only warns when its `origin/main`
  version differs from the one pinned in pyn-web's `package.json` (and says so when it cannot look).
- `SKIP_CHECKS` and `FORCE_CHECKS` pass through to both repositories' `release.sh`.

## What the pipeline does

The `preflight` job (cheap) refuses a tag whose commit is not on `main`, checks the tag against the workspace version
([`scripts/verify-release-version.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/verify-release-version.sh)) and decides whether the gate must run (see
[below](#when-the-gate-is-skipped)). Everything after it starts at once, except the two public steps (4 and 5), which wait
for the gate.

1. `gate` (`make check`: fmt, clippy, docs links, public boundary, tests) and `live` (`make test-live` against a Postgres 16
   service) run unless preflight found a passing CI run on the same tree; they are skipped or run together.
2. Builds release binaries and packs each program in its own archive (the program plus `LICENSE`), so people can
   download only the CLI, only the server, or both:

   | Platform | CLI archive | Server archive |
   | --- | --- | --- |
   | Linux x86_64 | `pyn-cli-<tag>-linux-x86_64.tar.gz` | `pyn-server-<tag>-linux-x86_64.tar.gz` |
   | Linux arm64 | `pyn-cli-<tag>-linux-arm64.tar.gz` | `pyn-server-<tag>-linux-arm64.tar.gz` |
   | macOS Apple silicon | `pyn-cli-<tag>-macos-arm64.tar.gz` | none (the server runs on Linux or in Docker) |
   | Windows x86_64 | `pyn-cli-<tag>-windows-x86_64.zip` (`pyn.exe`) | none |

   Each build runs the packed program's `--version` before uploading it. Every target is required (`required: true` in the
   `binaries` matrix): one that fails to build stops the release, so no GitHub Release is created and the run shows the
   failed target. The image tag of step 4 may already be published by then; fix forward with a new patch version. A target
   added later as `required: false` may fail without stopping the release, which is then created with the archives that did build.
3. Builds the server image on a native runner per architecture and pushes each by digest, untagged: nothing can pull it
   by a version yet.
4. Once the image is built and the gate passed or was skipped, publishes the multi-arch manifest
   `ghcr.io/avalon-initiative/pyn-core:v<MAJOR>.<MINOR>.<PATCH>` (linux/amd64 and linux/arm64). The image tag is the plain
   version only, never the title (`v1.0.0-first-stable` publishes `pyn-core:v1.0.0`). When the release is the newest by version, the same step also moves `pyn-core:latest` to it; a backport does not ([`scripts/release-image-tags.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/release-image-tags.sh)). Version tags never move, so pin one where a deployment must not change under it.
5. Once the same condition holds and every required binary is built, creates the GitHub Release with the archives, the installer (`install.sh`), a `SHA256SUMS` file and the release notes; the title is the tag. The body
   ([`scripts/release-body.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/release-body.sh)) is the non-empty `## TLDR` section of the release pull request
   of the tagged commit (up to the next `##` heading), then GitHub's generated "What's changed"; without a TLDR it is the
   generated notes alone. [`scripts/release-latest.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/release-latest.sh) picks `--latest` or `--latest=false`
   by comparing `X.Y.Z` with the existing release tags.
6. In parallel with step 5, after step 4, runs the [smoke test](#smoke-test) against the published images. It is not a dependency of the
   GitHub Release and never blocks it.

7. After step 5, the `crates` job
   ([`publish-crates.yml`](https://github.com/avalon-initiative/pyn/blob/main/.github/workflows/publish-crates.yml))
   publishes the `pyn-vcs` crate and the workspace crates it needs to [crates.io](https://crates.io/crates/pyn-vcs), with
   the repository secret `CARGO_REGISTRY_TOKEN`. The server crates are not published, and the published libraries carry no
   API promise. Nothing waits for this job.

[`scripts/publish-crates.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/publish-crates.sh) publishes in
dependency order, building each package without the token (`cargo publish --dry-run`) before uploading it, and skips
what crates.io already has, so a failed or timed-out run is simply repeated: "Re-run failed
jobs", `gh workflow run publish-crates.yml -f tag=v<version>`, or the script itself in a checkout of the tag with
`CARGO_REGISTRY_TOKEN` set. crates.io limits new crates to 5 at once and then one every 10 minutes, so the first publish
of 14 new crates takes about 90 minutes; new versions of existing crates are limited to 30 at once and then one a minute.
The script waits out each refusal and continues. A published version cannot be replaced, only yanked (`cargo yank`). A
crate published for the first time needs a token; once it exists it can be switched to trusted publishing.

Between the TLDR and the generated list, a "Special thanks" section names every outside author in that list. To also thank
people who reported, tested or reviewed, write a line under `## Thanks` in the release pull request. The section is left out
when there is nobody to name.

Invariant: no public tag or Release exists unless the gate passed or was legitimately skipped. Only untagged digests
(unreachable by version) are pushed before that. The image and archives are built from the same tagged commit. A failed run
publishes no release. If it fails after the manifest in step 4, fix forward with a new patch version rather than re-tagging.

## When the gate is skipped

The gate would repeat what CI already ran on the release pull request. [`scripts/ci-green-for-tree.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/ci-green-for-tree.sh)
`[<commit>]` exits 0 only when the commit came from a pull request whose head has the same git tree and whose latest `CI`
run concluded `success` with its code jobs run, not skipped for a [documentation-only change](ci.md#documentation-only-changes) (the `ci` workflow covers the unit, Postgres and image jobs, so `gate` and `live` are skipped
together). It prints one line saying which pull request and run satisfied it, or why not; any error is non-zero.

- The tag workflow runs it on the tagged commit (the `preflight` job's `gated` output is `skip` or `run`).
- `release.sh` runs it on `origin/main`, the commit the release branch is cut from, and skips the local `make check` with a message.
  `FORCE_CHECKS=1` runs the gate regardless; `SKIP_CHECKS=1` skips it without looking; both together is refused.

It fails safe: when the check cannot decide (another pull request merged in between so the tree differs, a failed or
missing CI run, an API error), the gate simply runs. A squash merge of an unchanged release branch keeps the pull request's
tree, which is the normal case.

Outcomes of the tag workflow, with `gate` and `live` as one column (a gate that was skipped counts as success):

| preflight | gate and live | image | `manifest` | `release` |
| --- | --- | --- | --- | --- |
| failed | skipped | skipped | skipped | skipped |
| ok, `gated=skip` | skipped | ok | runs | runs if every required binary built |
| ok, `gated=run` | passed | ok | runs | runs if every required binary built |
| ok | failed or cancelled | any | skipped | skipped |
| ok | passed or skipped | failed | skipped | skipped |

## Announcement

Once the GitHub Release is out, the last job posts it to the Discord releases channel: the product and version, a short
summary and the link. The summary is the text that opens the `## TLDR`, so start it with one or two sentences for people who
use PYN and put the list below them. A TLDR that starts with the list is announced by its first three points. A post that
fails is a warning and never fails the release.

## Smoke test

[`scripts/smoke-release.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/smoke-release.sh) checks what was actually published: it takes `deploy/docker-compose.yml`
from the checkout, writes a throwaway `.env` (`PYN_SERVER_VERSION=v<version>`, `PYN_WEB_VERSION`, random secrets, a free web port) in a temporary
directory and starts the stack under its own compose project, so it does not touch a real deployment (it still needs host
port 7878 for the server). It then checks `/healthz` and the web app, that the server's database connections are TLS 1.3, completes first-run setup with the token from the
server log through `POST /v1/setup` (as `ana` with open registration, the administrator the [quickstart](quickstart.md) creates), and confirms `GET /v1/setup` reports `initialised`. With
`SMOKE_PYN` set to a `pyn` binary it then runs the quickstart pass against the web app's address (below). It always removes the stack and its
volumes (`docker compose down --volumes`), and on failure prints `compose ps` and the logs first.

The quickstart pass runs the commands of [`quickstart.md`](quickstart.md) as two users, `ana` and `ben`: every `bash` block
preceded by a `<!-- smoke: <user> -->` line, in page order, each in a clean environment that keeps that user's folder and
exported `PYN_` variables. `http://localhost:8080` in a block is replaced by the server under test, and `pyn login` and
`pyn register` get the password on standard input. A block marked `<!-- smoke: <user> fails <code> -->` must be refused with
that error code (the second user's `lock_held`); every other block must succeed. At the end both workspaces must hold the
same sample files and no lock may be left. Any difference fails the run. `make quickstart-smoke` (`scripts/smoke-release.sh
--quickstart`) runs the same pass without Docker against `pyn-server` and `pyn` built from the tree, and the `quickstart` job of
pull request CI runs it on every change, so a change to the page or to the commands it uses must keep the two in step.

The release workflow runs it as the `smoke` job once the images are published ([`smoke.yml`](https://github.com/avalon-initiative/pyn/blob/main/.github/workflows/smoke.yml)),
with `SMOKE_PYN` pointing at the CLI built from the tagged tree.
The web version is an optional second argument and defaults to the latest pyn-web release (the two are versioned independently).
The web image is built by pyn-web's own tag workflow, which can finish after this one, so the script retries the pull for
about ten minutes (`SMOKE_PULL_ATTEMPTS`, `SMOKE_PULL_WAIT`).

A failed smoke run means look at it, not that the release is bad: the job is not part of the gate, the GitHub Release is
created regardless, and the cause is as often a late web image or a runner problem as a defect. Read the logs the job
prints before deciding anything.

Run it by hand on a machine with Docker (`docker compose`, `curl`, `openssl`), or trigger the workflow:

```bash
scripts/smoke-release.sh 0.1.0 [0.1.3]   # server version, then optionally the web version; or: make release-smoke VER=0.1.0 WEB_VER=0.1.3
SMOKE_PYN=target/debug/pyn scripts/smoke-release.sh 0.1.0   # adds the quickstart pass
make quickstart-smoke                    # the quickstart pass only, no Docker
gh workflow run smoke.yml -f version=0.1.0
```

## Verifying a release

The release workflow signs what it publishes with keyless build provenance attestations (Sigstore, tied to the workflow's identity; no keys or secrets): the multi-arch image `pyn-core:v<version>` and every `pyn-cli-` and `pyn-server-` archive. The attestations live in GitHub's attestation store, not in the image registry, which holds only release images (`vX.Y.Z`) and one developer image per person (`<login>-dev`, not for use).

```bash
gh attestation verify oci://ghcr.io/avalon-initiative/pyn-core:v<version> --repo avalon-initiative/pyn
gh attestation verify pyn-cli-<tag>-linux-x86_64.tar.gz --repo avalon-initiative/pyn
```

Releases cut before this was added carry no attestation.

## Using a release

- Server: set `PYN_SERVER_VERSION=v<version>` (for example `v1.0.0`; the title is not part of the image tag) in the `.env` beside
  `deploy/docker-compose.yml` and follow [deployment](deployment.md); an upgrade is a new version in the same place. The
  repository's root `docker-compose.yml` takes `PYN_IMAGE=ghcr.io/avalon-initiative/pyn-core:v<version>` instead.
- CLI and server binaries: download the `pyn-cli-` and/or `pyn-server-` archive for your platform from the release page and check it with
  `sha256sum --check --ignore-missing SHA256SUMS` (on Windows, compare `Get-FileHash pyn-cli-<tag>-windows-x86_64.zip` with
  its line in `SHA256SUMS`).
