#!/usr/bin/env bash
# Tests release.sh, release-all.sh, release-body.sh, release-latest.sh, ci-green-for-tree.sh and verify-release-version.sh in a throwaway repository with a bare origin and a stub gh. No network.
set -euo pipefail
unset YES VER WEB_VER TITLE SKIP_CHECKS FORCE_CHECKS GATE_FAILS GH_AUTH_EXIT GH_API_FAIL GH_REPO GITHUB_REPOSITORY PYN_WEB_DIR PYN_COMMON_UI_DIR

src=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
fails=0
pass() { echo "ok   $1"; }
fail() { echo "FAIL $1" >&2; fails=$((fails + 1)); }
expect() { # expect <name> <condition-command...>
  local name=$1; shift
  if "$@" >/dev/null 2>&1; then pass "$name"; else fail "$name"; fi
}

# verify-release-version.sh: tag shape and version match.
v="$work/verify"
mkdir -p "$v/scripts"
cp "$src/scripts/verify-release-version.sh" "$v/scripts/"
printf '[workspace.package]\nversion = "1.2.3"\n' > "$v/Cargo.toml"
verify() { GITHUB_OUTPUT="$work/out" "$v/scripts/verify-release-version.sh" "$1" >/dev/null 2>&1; }
for t in v1.2.3 v1.2.3-first-stable v1.2.3-Big.Title_2 v1.2.3-rc.1; do expect "verify accepts $t" verify "$t"; done
for t in v1.2.4 1.2.3 v1.2 v1.2.3- "v1.2.3-bad title" v1.2.3+x; do expect "verify rejects $t" bash -c '! "$0" "$1" >/dev/null 2>&1' "$v/scripts/verify-release-version.sh" "$t"; done
: > "$work/out"; verify v1.2.3-title
expect "verify writes the plain version" grep -qx 'version=1.2.3' "$work/out"
expect "verify writes no prerelease" bash -c '! grep -q prerelease "$0"' "$work/out"
for t in v1.2.3-alpha v1.2.3-rc.1; do : > "$work/out"; verify "$t"; expect "$t is only a title" test "$(cat "$work/out")" = version=1.2.3; done

# Stub gh: `auth status` follows GH_AUTH_EXIT; `api` answers from the JSON files in $GH_FIX through the real --jq filter
# (and fails on a missing file or GH_API_FAIL); everything else is logged to $GH_LOG.
cat > "$work/gh-stub" <<'STUB'
#!/bin/bash
[ "$1 $2" = "auth status" ] && exit "${GH_AUTH_EXIT:-0}"
if [ "$1" = api ]; then
  ep=$2; shift 2; q=.
  while [ $# -gt 0 ]; do [ "$1" = --jq ] && q=$2; shift; done
  [ -z "${GH_API_FAIL:-}" ] || exit 1
  case $ep in
    */pulls) f=$GH_FIX/pulls.json ;;
    */releases/generate-notes) f=$GH_FIX/notes.json ;;
    */releases) f=$GH_FIX/releases.json ;;
    */git/commits/*) f=$GH_FIX/commit-${ep##*/}.json ;;
    */actions/runs/*/jobs*) f=$GH_FIX/jobs.json ;;
    */actions/runs*) f=$GH_FIX/runs.json ;;
    *) exit 1 ;;
  esac
  [ -f "$f" ] || exit 1
  exec jq -r "$q" "$f"
fi
echo "$@" >> "$GH_LOG"
STUB
export GH_FIX="$work/fix"

# A stand-in for the pyn-web repository, for the tags the chart's web version comes from.
export PYN_WEB_REPO="$work/web-releases.git"
git init -q --bare -b main "$PYN_WEB_REPO"
git init -q -b main "$work/web-src"
git -C "$work/web-src" commit -q --allow-empty -m web
for t in v0.9.0 v0.10.0-Title v0.2.0 v1.0 nightly; do git -C "$work/web-src" tag "$t"; done
git -C "$work/web-src" push -q "$PYN_WEB_REPO" --tags
expect "web releases are listed oldest first by version" test "$("$src/scripts/web-releases.sh" | tr '\n' ' ')" = "v0.2.0 v0.9.0 v0.10.0 "

# Fixture: a two-crate workspace, a bare origin and a clone on main with a stub gh.
new_repo() {
  local d=$1
  rm -rf "$d" "$d.git" "$GH_FIX"; mkdir -p "$GH_FIX"
  git init -q --bare -b main "$d.git"
  git clone -q "$d.git" "$d" 2>/dev/null
  mkdir -p "$d/scripts" "$d/crates/pyn-a/src" "$d/crates/pyn-s3/src" "$d/docs/generated" "$d/bin"
  cp "$src/scripts/release.sh" "$src/scripts/verify-release-version.sh" "$src/scripts/ci-green-for-tree.sh" "$src/scripts/release-all.sh" "$src/scripts/web-releases.sh" "$d/scripts/"
  mkdir -p "$d/deploy/helm/pyn"
  printf 'version: 0.0.1\nappVersion: v0.0.1\n' > "$d/deploy/helm/pyn/Chart.yaml"
  printf 'server:\n  image:\n    tag: ""\nweb:\n  image:\n    # comment\n    tag: v0.0.1\nother:\n  image:\n    tag: keep\n' > "$d/deploy/helm/pyn/values.yaml"
  printf '[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n\n[workspace.package]\nversion = "0.0.1"\n' > "$d/Cargo.toml"
  printf '[package]\nname = "pyn-a"\nversion.workspace = true\nedition = "2021"\n\n[dependencies]\npyn-s3 = { version = "=0.0.1", path = "../pyn-s3" }\n' > "$d/crates/pyn-a/Cargo.toml"
  printf '[package]\nname = "pyn-s3"\nversion.workspace = true\nedition = "2021"\n' > "$d/crates/pyn-s3/Cargo.toml"
  mkdir -p "$d/crates/pyn-cli/src"
  printf '[package]\nname = "pyn-vcs"\nversion.workspace = true\nedition = "2021"\n\n[package.metadata.binstall]\npkg-url = "{ repo }/releases/download/v0.0.1-old/pyn-cli-v0.0.1-old-linux-x86_64.tar.gz"\n' > "$d/crates/pyn-cli/Cargo.toml"
  : > "$d/crates/pyn-cli/src/lib.rs"
  : > "$d/crates/pyn-a/src/lib.rs"; : > "$d/crates/pyn-s3/src/lib.rs"
  printf '{\n  "info": {\n    "version": "0.0.1"\n  }\n}\n' > "$d/docs/generated/openapi.json"
  printf 'check:\n\t@test -z "$$GATE_FAILS"\nopenapi:\n\t@sed -i "s/^    \\"version\\": .*/    \\"version\\": \\"$$(sed -n "s/^version = \\"\\(.*\\)\\"$$/\\1/p" Cargo.toml)\\"/" docs/generated/openapi.json\n' > "$d/Makefile"
  cp "$work/gh-stub" "$d/bin/gh"
  chmod +x "$d/bin/gh"
  printf 'bin\n' > "$d/.gitignore"
  (cd "$d" && cargo metadata --format-version 1 >/dev/null 2>&1 && git add -A && git commit -qm init && git push -q origin main)
}
r="$work/repo"
export GH_LOG="$work/gh.log"
run() { (cd "$r" && PATH="$r/bin:$PATH" "$@" </dev/null 2>"$work/err"); }
release() { run env "$@" scripts/release.sh; }
publish() { run env "$@" scripts/release.sh publish; }
expect_refused() { # expect_refused <name> <message-substring> <command...>
  local name=$1 msg=$2; shift 2
  if ! "$@" >/dev/null && grep -q -- "$msg" "$work/err"; then pass "$name"; else fail "$name"; fi
}
unchanged() { [ -z "$(git -C "$r" status --porcelain)" ] && [ "$(git -C "$r" rev-parse --abbrev-ref HEAD)" = main ]; }

new_repo "$r"
expect_refused "refuses a bad version" "invalid version" release VER=1.0 TITLE= YES=1
expect_refused "refuses an equal version" "not greater" release VER=0.0.1 TITLE= YES=1
expect_refused "refuses a lower version" "not greater" release VER=0.0.0 TITLE= YES=1
expect_refused "refuses a missing version without a terminal" "no terminal" release TITLE= YES=1
expect_refused "refuses a missing title without a terminal" "no terminal" release VER=0.1.0 YES=1
expect_refused "refuses an unauthenticated gh" "not authenticated" release GH_AUTH_EXIT=1 VER=0.1.0 TITLE= YES=1
echo dirty > "$r/dirty"
expect_refused "refuses a dirty tree" "not clean" release VER=0.1.0 TITLE= YES=1
rm "$r/dirty"
git -C "$r" tag -a v0.1.0 -m x
expect_refused "refuses an existing local tag" "already exists" release VER=0.1.0 TITLE= YES=1
git -C "$r" tag -d v0.1.0 >/dev/null
git -C "$r" tag -a v0.1.0-other -m x
expect_refused "refuses another title for a tagged version" "already exists" release VER=0.1.0 TITLE=new YES=1
git -C "$r" tag -d v0.1.0-other >/dev/null
git -C "$r" push -q origin HEAD:refs/tags/v0.2.0
expect_refused "refuses an existing remote tag" "already exists" release VER=0.2.0 TITLE= YES=1
expect_refused "refuses another title for a version tagged on origin" "already exists" release VER=0.2.0 TITLE=new YES=1
git -C "$r" push -q origin :refs/tags/v0.2.0
expect "refusals change nothing" unchanged
echo more >> "$r/docs/generated/openapi.json"; git -C "$r" commit -qam local-only
expect_refused "refuses a main that differs from origin" "not up to date" release VER=0.1.0 TITLE= YES=1
git -C "$r" reset -q --hard origin/main

expect_refused "a failing gate changes nothing" "checks failed" release GATE_FAILS=1 VER=0.1.0 TITLE= YES=1
expect "a failing gate leaves main untouched" unchanged
expect "SKIP_CHECKS skips the gate" bash -c 'cd "$0" && PATH="$0/bin:$PATH" GATE_FAILS=1 SKIP_CHECKS=1 VER=0.1.0 TITLE="First stable!" YES=1 scripts/release.sh </dev/null >"$1" 2>&1' "$r" "$work/out"

# The branch from the SKIP_CHECKS run: a title is slugged, every version file is bumped, the PR is opened.
tag=v0.1.0-First-stable
expect "release makes the branch" git -C "$r" rev-parse --verify -q release-v0.1.0
expect "commit subject names the tag" test "$(git -C "$r" log -1 --format=%s release-v0.1.0)" = "[RELEASE] - $tag"
changed=$(git -C "$r" diff --name-only main release-v0.1.0 | tr '\n' ' ')
expect "release changes exactly the version files" test "$changed" = "Cargo.lock Cargo.toml crates/pyn-a/Cargo.toml crates/pyn-cli/Cargo.toml deploy/helm/pyn/Chart.yaml deploy/helm/pyn/values.yaml docs/generated/openapi.json "
expect "release bumps the workspace version" git -C "$r" grep -q '^version = "0.1.0"' release-v0.1.0 -- Cargo.toml
expect "release bumps the intra-workspace pin" git -C "$r" grep -q 'pyn-s3 = { version = "=0.1.0"' release-v0.1.0 -- crates/pyn-a/Cargo.toml
expect "release points binstall at the tag" git -C "$r" grep -qF "download/$tag/pyn-cli-$tag-linux-x86_64.tar.gz" release-v0.1.0 -- crates/pyn-cli/Cargo.toml
expect "release bumps the lock" bash -c 'git -C "$0" show release-v0.1.0:Cargo.lock | grep -q "version = \"0.1.0\""' "$r"
expect "release bumps the openapi document" git -C "$r" grep -q '"version": "0.1.0"' release-v0.1.0 -- docs/generated/openapi.json
web_tags() { git -C "$r" show "$1:deploy/helm/pyn/values.yaml" | sed -n 's/^ *tag: //p' | tr '\n' ' '; }
expect "release sets the chart's web version to the newest release, and only that" test "$(web_tags release-v0.1.0)" = '"" v0.10.0 keep '
expect "release pushes the branch" git -C "$r" ls-remote --exit-code --heads origin release-v0.1.0 >/dev/null
expect "release pushes no tag" test -z "$(git -C "$r" ls-remote --tags origin)"
expect "release does not move origin main" test "$(git -C "$r" rev-parse origin/main)" = "$(git -C "$r" rev-parse main)"
expect "release opens the pull request" grep -q -- "pr create --base main --head release-v0.1.0 --title \[RELEASE\] - $tag" "$GH_LOG"
expect "release opens the pull request with an empty TLDR section" grep -qx '## TLDR' "$GH_LOG"
expect "release reminds about the TLDR" grep -q "fill in the ## TLDR" "$work/out"
expect "release leaves no tag" test -z "$(git -C "$r" tag)"
expect "release stays on its branch" test "$(git -C "$r" rev-parse --abbrev-ref HEAD)" = release-v0.1.0

# Declining the question pushes nothing.
new_repo "$r"
: > "$GH_LOG"
declined=$(cd "$r" && PATH="$r/bin:$PATH" VER=0.3.0 TITLE= bash -c 'scripts/release.sh <<<n' 2>&1 || true)
expect "no terminal and no YES refuses the question" grep -q "no terminal" <<<"$declined"
expect "declining pushes no branch" test -z "$(git -C "$r" ls-remote --heads origin 'release-*')"
expect "declining opens no pull request" test ! -s "$GH_LOG"

new_repo "$r"
release WEB_VER=0.11.0 VER=0.3.0 TITLE= YES=1 >/dev/null
expect "WEB_VER names the chart's web version before it is released" test "$(web_tags release-v0.3.0)" = '"" v0.11.0 keep '
new_repo "$r"
expect_refused "refuses when the web releases cannot be listed" "cannot list the pyn-web releases" release PYN_WEB_REPO="$work/nowhere" VER=0.3.0 TITLE= YES=1
expect "that refusal changes nothing" unchanged

# publish on a simulated squash merge.
new_repo "$r"
release VER=0.1.0 TITLE=first-stable YES=1 >/dev/null
merge() { # merge <subject>: squash-merge the release branch into main and publish it to origin
  git -C "$r" switch -q main
  git -C "$r" merge -q --squash release-v0.1.0 >/dev/null
  git -C "$r" commit -qm "$1"
  git -C "$r" push -q origin main
}
expect_refused "publish refuses a branch other than main" "not on main" publish YES=1
git -C "$r" switch -q main
expect_refused "publish refuses a non-release HEAD" "not a merged release commit" publish YES=1
merge "[RELEASE] - v0.1.0-first-stable (#7)"
expect_refused "publish needs a terminal or YES" "no terminal" publish
expect_refused "publish refuses an unauthenticated gh" "not authenticated" publish GH_AUTH_EXIT=1 YES=1
git -C "$r" tag -a v0.1.0-first-stable -m x
expect_refused "publish refuses an existing tag" "already exists" publish YES=1
git -C "$r" tag -d v0.1.0-first-stable >/dev/null
publish YES=1 >/dev/null
expect "publish tags the merged commit" test "$(git -C "$r" rev-parse 'v0.1.0-first-stable^{commit}')" = "$(git -C "$r" rev-parse HEAD)"
expect "publish makes an annotated tag" test "$(git -C "$r" cat-file -t v0.1.0-first-stable)" = tag
expect "publish pushes only the tag" test "$(git -C "$r" ls-remote --tags origin | grep -c 'v0.1.0-first-stable$')" = 1

# publish still accepts the earlier "[noissue] - Release" subject, and refuses lookalikes.
new_repo "$r"
release VER=0.1.0 TITLE=first-stable YES=1 >/dev/null
merge "[noissue] - Release v0.1.0-first-stable (#7)"
publish YES=1 >/dev/null
expect "publish accepts the earlier subject form" test "$(git -C "$r" rev-parse 'v0.1.0-first-stable^{commit}')" = "$(git -C "$r" rev-parse HEAD)"
new_repo "$r"
release VER=0.1.0 TITLE= YES=1 >/dev/null
merge "[RELEASE] - Release v0.1.0 (#7)"
expect_refused "publish refuses a subject with the old word after the new prefix" "not a merged release commit" publish YES=1
new_repo "$r"
release VER=0.1.0 TITLE= YES=1 >/dev/null
merge "[release] - v0.1.0 (#7)"
expect_refused "publish refuses a lower-case prefix" "not a merged release commit" publish YES=1

# publish refuses a merge whose subject disagrees with the files.
new_repo "$r"
release VER=0.1.0 TITLE= YES=1 >/dev/null
merge "[RELEASE] - v0.2.0 (#8)"
expect_refused "publish refuses a version that differs from the files" "workspace version" publish YES=1
new_repo "$r"
release VER=0.1.0 TITLE= YES=1 >/dev/null
merge "[RELEASE] - v0.1.0-other (#9)"
expect_refused "publish refuses binstall URLs for another tag" "binstall URLs" publish YES=1
new_repo "$r"
release VER=0.1.0 TITLE= YES=1 >/dev/null
sed -i 's/version = "=0.1.0"/version = "0.1.0"/' "$r/crates/pyn-a/Cargo.toml"
git -C "$r" commit -qam caret
merge "[RELEASE] - v0.1.0 (#10)"
expect_refused "publish refuses a pin that allows newer versions" "intra-workspace pins" publish YES=1

# ci-green-for-tree.sh: a passing CI run on a PR head with the same tree, else non-zero with a reason.
head=1111111111111111111111111111111111111111
other=2222222222222222222222222222222222222222
fixtures() { # fixtures <pr-head-tree> <ci-conclusion> [clippy-conclusion]
  printf '{"jobs":[{"name":"ci","conclusion":"success"},{"name":"clippy","conclusion":"%s"}]}\n' "${3:-success}" > "$GH_FIX/jobs.json"
  printf '[{"number":7,"head":{"sha":"%s"}}]\n' "$head" > "$GH_FIX/pulls.json"
  printf '{"tree":{"sha":"%s"}}\n' "$1" > "$GH_FIX/commit-$head.json"
  printf '{"workflow_runs":[{"name":"Other","conclusion":"failure","created_at":"2026-01-02T00:00:00Z","html_url":"x"},{"id":1,"name":"CI","conclusion":%s,"status":"in_progress","created_at":"2026-01-01T00:00:00Z","html_url":"https://example.invalid/run/1"}]}\n' "$2" > "$GH_FIX/runs.json"
}
tree=$(git -C "$r" rev-parse 'origin/main^{tree}')
green() { run scripts/ci-green-for-tree.sh "$@"; }
new_repo "$r"
tree=$(git -C "$r" rev-parse 'origin/main^{tree}')
fixtures "$tree" '"success"'
expect "tree check passes on a matching tree with a green run" green origin/main
expect "tree check names the PR and run" bash -c 'grep -q "PR #7 (https://example.invalid/run/1)" <<<"$(cd "$0" && PATH="$0/bin:$PATH" scripts/ci-green-for-tree.sh origin/main)"' "$r"
expect "tree check defaults to HEAD" green
fixtures "$other" '"success"'
expect_refused "tree check refuses a different tree" "different tree" green origin/main
fixtures "$tree" '"failure"'
expect_refused "tree check refuses a failing run" "is failure" green origin/main
fixtures "$tree" '"success"' skipped
expect_refused "tree check refuses a run that skipped the code jobs" "without the code jobs" green origin/main
fixtures "$tree" null
expect_refused "tree check refuses a run still in progress" "is in_progress" green origin/main
printf '{"workflow_runs":[{"name":"Other","conclusion":"success","created_at":"2026-01-01T00:00:00Z","html_url":"x"}]}\n' > "$GH_FIX/runs.json"
expect_refused "tree check refuses a head with no CI run" "is none" green origin/main
printf '[]\n' > "$GH_FIX/pulls.json"
expect_refused "tree check refuses a commit with no pull request" "no pull request" green origin/main
fixtures "$tree" '"success"'
expect "tree check fails on an API error" bash -c '! (cd "$0" && PATH="$0/bin:$PATH" GH_API_FAIL=1 scripts/ci-green-for-tree.sh origin/main)' "$r"
expect_refused "tree check says why on an API error" "cannot decide" run env GH_API_FAIL=1 scripts/ci-green-for-tree.sh origin/main
expect "tree check fails on an unknown commit" bash -c '! (cd "$0" && PATH="$0/bin:$PATH" scripts/ci-green-for-tree.sh nonexistent)' "$r"

# release.sh: the local gate is skipped on a green tree; FORCE_CHECKS and a non-matching tree run it.
new_repo "$r"
tree=$(git -C "$r" rev-parse 'origin/main^{tree}')
fixtures "$tree" '"success"'
expect_refused "FORCE_CHECKS runs the gate despite a green tree" "checks failed" release FORCE_CHECKS=1 GATE_FAILS=1 VER=0.1.0 TITLE= YES=1
expect_refused "SKIP_CHECKS with FORCE_CHECKS is refused" "contradict" release SKIP_CHECKS=1 FORCE_CHECKS=1 VER=0.1.0 TITLE= YES=1
expect "refusals leave main untouched" unchanged
out=$(release GATE_FAILS=1 VER=0.1.0 TITLE= YES=1 2>&1)
expect "a green tree skips the failing local gate" test -n "$(git -C "$r" rev-parse -q --verify release-v0.1.0)"
expect "the skip says why" grep -q "skipping the local checks; ci-green-for-tree: tree .* passed CI on PR #7" <<<"$out"
new_repo "$r"
tree=$(git -C "$r" rev-parse 'origin/main^{tree}')
fixtures "$other" '"success"'
expect_refused "a different tree still runs the gate" "checks failed" release GATE_FAILS=1 VER=0.1.0 TITLE= YES=1
fixtures "$tree" '"failure"'
expect_refused "a failing CI run still runs the gate" "checks failed" release GATE_FAILS=1 VER=0.1.0 TITLE= YES=1
expect "SKIP_CHECKS still wins without any CI data" bash -c 'cd "$0" && PATH="$0/bin:$PATH" GH_API_FAIL=1 GATE_FAILS=1 SKIP_CHECKS=1 VER=0.1.0 TITLE= YES=1 scripts/release.sh </dev/null >/dev/null 2>&1' "$r"

# release-all.sh refusals, all before anything is changed: a sibling pyn-web fixture beside the pyn one. The two versions are independent.
new_repo "$r"
w="$work/web"
rm -rf "$w"; mkdir -p "$w/scripts"
git init -q -b main "$w"
printf '{\n  "name": "pyn-web",\n  "version": "0.0.2",\n  "dependencies": {\n    "@avalon-initiative/pyn-common-ui": "^0.1.5"\n  }\n}\n' > "$w/package.json"
printf '#!/bin/sh\nexit 0\n' > "$w/scripts/release.sh"
(cd "$w" && git add -A && git commit -qm init)
: > "$GH_LOG"
all() { run env PYN_WEB_DIR="$w" PYN_COMMON_UI_DIR="$work/none" "$@" scripts/release-all.sh; }
expect_refused "release-all needs a version" "VER (pyn) or WEB_VER (pyn-web) is required" all YES=1
expect_refused "release-all refuses a bad version" "invalid version" all VER=1.0 YES=1
expect_refused "release-all refuses a bad web version" "invalid version" all WEB_VER=1.0 YES=1
expect_refused "release-all refuses a pyn version that is not greater" "pyn version 0.0.1 is not greater" all VER=0.0.1 YES=1
expect_refused "release-all refuses a web version that is not greater" "pyn-web version 0.0.1 is not greater" all WEB_VER=0.0.1 YES=1
expect_refused "release-all refuses a missing pyn-web checkout" "no pyn-web checkout" all PYN_WEB_DIR="$work/nowhere" WEB_VER=0.2.0 YES=1
expect_refused "release-all asks for confirmation" "no terminal" all VER=0.2.0 WEB_VER=0.0.3
echo dirty > "$w/dirty"
expect_refused "release-all refuses a dirty pyn-web" "pyn-web has a dirty" all VER=0.2.0 WEB_VER=0.0.3 YES=1
rm "$w/dirty"
echo dirty > "$r/dirty"
expect_refused "release-all refuses a dirty pyn" "pyn has a dirty" all VER=0.2.0 WEB_VER=0.0.3 YES=1
rm "$r/dirty"
git -C "$w" switch -q -c topic
expect_refused "release-all refuses pyn-web off main" "pyn-web is not on main" all WEB_VER=0.0.3 YES=1
git -C "$w" switch -q main
git -C "$r" switch -q -c topic
expect_refused "release-all refuses pyn off main" "pyn is not on main" all VER=0.2.0 YES=1
git -C "$r" switch -q main
expect "release-all refusals change nothing" unchanged
expect "release-all refusals open no pull request" test ! -s "$GH_LOG"

# release-latest.sh: --latest only for the highest X.Y.Z among the release tags; the title slug is ignored.
latest_for() { PATH="$work/ghbin:$PATH" GITHUB_REPOSITORY=o/r "$src/scripts/release-latest.sh" "$1"; }
mkdir -p "$work/ghbin" "$GH_FIX"; cp "$work/gh-stub" "$work/ghbin/gh"; chmod +x "$work/ghbin/gh"
printf '["v0.1.3-alpha","v0.1.2-alpha","v0.1.10","v0.0.9-beta","v0.1.9-first"]\n' | jq 'map({tag_name: .})' > "$GH_FIX/releases.json"
expect "a higher version is Latest" test "$(latest_for v0.2.0)" = --latest
expect "version order is numeric, not textual" test "$(latest_for v0.1.11-x)" = --latest
expect "the highest existing version stays Latest" test "$(latest_for v0.1.10)" = --latest
expect "a backport is not Latest" test "$(latest_for v0.1.4)" = --latest=false
expect "a lower patch with a title is not Latest" test "$(latest_for v0.0.10-alpha)" = --latest=false
printf '[]\n' > "$GH_FIX/releases.json"
expect "the first release is Latest" test "$(latest_for v0.1.0-alpha)" = --latest
expect "latest refuses a bad tag" bash -c '! PATH="$0/ghbin:$PATH" GITHUB_REPOSITORY=o/r "$1/scripts/release-latest.sh" nope >/dev/null 2>&1' "$work" "$src"
expect "latest fails on an API error" bash -c '! PATH="$0/ghbin:$PATH" GH_API_FAIL=1 GITHUB_REPOSITORY=o/r "$1/scripts/release-latest.sh" v1.0.0 >/dev/null 2>&1' "$work" "$src"

# release-image-tags.sh: the version tag always, `latest` only for the newest version; the title slug is ignored.
tags_for() { PATH="$work/ghbin:$PATH" GITHUB_REPOSITORY=o/r "$src/scripts/release-image-tags.sh" "$1" ghcr.io/o/img; }
printf '["v0.1.3-alpha","v0.1.10"]\n' | jq 'map({tag_name: .})' > "$GH_FIX/releases.json"
expect "the newest release gets the version tag and latest" test "$(tags_for v0.2.0-first)" = $'ghcr.io/o/img:v0.2.0\nghcr.io/o/img:latest'
expect "a backport gets only the version tag" test "$(tags_for v0.1.4)" = ghcr.io/o/img:v0.1.4
expect "the highest existing version keeps latest on a rebuild" test "$(tags_for v0.1.10)" = $'ghcr.io/o/img:v0.1.10\nghcr.io/o/img:latest'
expect "image tags refuse a bad tag" bash -c '! PATH="$0/ghbin:$PATH" GITHUB_REPOSITORY=o/r "$1/scripts/release-image-tags.sh" nope ghcr.io/o/img >/dev/null 2>&1' "$work" "$src"
expect "image tags fail on an API error" bash -c '! PATH="$0/ghbin:$PATH" GH_API_FAIL=1 GITHUB_REPOSITORY=o/r "$1/scripts/release-image-tags.sh" v1.0.0 ghcr.io/o/img >/dev/null 2>&1' "$work" "$src"
printf '[]\n' > "$GH_FIX/releases.json"

# release-body.sh: the pull request's TLDR, then the generated notes; the notes alone without a TLDR.
body_for() { PATH="$work/ghbin:$PATH" GITHUB_REPOSITORY=o/r GITHUB_SHA=abc "$src/scripts/release-body.sh" v1.0.0; }
pr() { jq -n --arg b "$1" '[{number: 7, body: $b}]' > "$GH_FIX/pulls.json"; }
notes() { jq -n --arg b "$1" '{name: "v1.0.0", body: $b}' > "$GH_FIX/notes.json"; }
gen=$'## What\'s Changed\n* A fix by @LunarVagabond in #7\n\n**Full Changelog**: https://example.invalid/compare/a...b'
notes "$gen"
pr $'Releases v1.0.0.\n\n## TLDR\n\nFirst line.\n\n- two\n\n## Other\nignored\n'
expect "body is the TLDR, a blank line, then the notes" test "$(body_for)" = $'First line.\n\n- two\n\n'"$gen"
notes $'## What\'s Changed\n* A by @LunarVagabond in u\n* B by @dependabot in u\n* C by @newdev in u\n* D by @newdev in u'
expect "body thanks outside authors once" test "$(body_for | grep -c '^Thank you for contributing to this release: @newdev$')" = 1
pr $'## TLDR\n\n## Thanks\n\n@tester for the report.\n'
expect "body adds the Thanks section of the pull request" test "$(body_for | grep -c '^@tester for the report.$')" = 1
notes "$gen"
pr $'Releases v1.0.0.\n\n## TLDR\n\nFirst line.\n\n- two\n\n## Other\nignored\n'
notes $'## What\'s Changed\n* A by @LunarVagabond in u'
expect "body has no thanks without outside authors" test "$(body_for | grep -c 'Special thanks')" = 0
notes "$gen"
expect "body has one What's changed heading" test "$(body_for | grep -ci "^## what's changed")" = 1
pr $'## TLDR\r\nCRLF text\r\n'
expect "TLDR at the end of the description, CRLF" test "$(body_for | head -n 1)" = "CRLF text"
pr $'Releases v1.0.0.\n\n## TLDR\n'
expect "an empty TLDR gives the notes alone" test "$(body_for)" = "$gen"
pr $'Releases v1.0.0.\n\n## TLDR\n\n  \n## Other\ntext'
expect "a blank TLDR gives the notes alone" test "$(body_for)" = "$gen"
pr $'Releases v1.0.0.'
expect "no TLDR section gives the notes alone" test "$(body_for)" = "$gen"
pr $'text mentioning ## TLDR inline\n'
expect "an inline mention is not a TLDR" test "$(body_for)" = "$gen"
printf '[]\n' > "$GH_FIX/pulls.json"
expect "no pull request gives the notes alone" test "$(body_for)" = "$gen"
printf '[{"number":7,"body":null}]\n' > "$GH_FIX/pulls.json"
expect "a null description gives the notes alone" test "$(body_for)" = "$gen"
rm "$GH_FIX/pulls.json"
expect "a failed pull request lookup gives the notes alone" test "$(body_for)" = "$gen"
notes $'* A fix in #7'
pr $'## TLDR\nShort.'
expect "notes without their own heading get one" test "$(body_for)" = $'Short.\n\n## What\'s changed\n\n* A fix in #7'
rm "$GH_FIX/notes.json"
expect "body fails when the notes cannot be generated" bash -c '! PATH="$0/ghbin:$PATH" GITHUB_REPOSITORY=o/r GITHUB_SHA=abc "$1/scripts/release-body.sh" v1.0.0 >/dev/null 2>&1' "$work" "$src"

if [ "$fails" -ne 0 ]; then echo "$fails release test(s) failed" >&2; exit 1; fi
echo "release tests passed"
