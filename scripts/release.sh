#!/usr/bin/env bash
# `release.sh` bumps the version on a release branch and opens a pull request; `release.sh publish`
# tags the merged commit on main. Inputs: VER, TITLE, SKIP_CHECKS=1, FORCE_CHECKS=1, YES=1 (skip the questions),
# WEB_VER (the pyn-web version the Helm chart deploys by default; the newest release if unset).
set -Eeuo pipefail

die() { echo "release: $*" >&2; exit 1; }

# Asks a question on the terminal; YES=1 answers yes, and a non-terminal stdin fails instead of hanging.
confirm() {
  [ "${YES:-}" = 1 ] && return 0
  [ -t 0 ] || die "no terminal to ask '$1'; set YES=1 to answer yes"
  local answer
  read -r -p "$1 [y/N] " answer || answer=""
  [[ $answer =~ ^[Yy]([Ee][Ss])?$ ]]
}

# Prompts for a value, failing on a non-terminal stdin.
ask() {
  [ -t 0 ] || die "no terminal to ask '$1'; pass $2 on the command line"
  local value
  read -r -p "$1: " value || die "no input"
  printf '%s' "$value"
}

preconditions() {
  [ "$(git rev-parse --abbrev-ref HEAD)" = main ] || die "not on main"
  [ -z "$(git status --porcelain)" ] || die "the working tree is not clean; commit or stash first"
  git fetch --quiet origin main || die "cannot fetch origin"
  [ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not up to date with origin/main"
  gh auth status >/dev/null 2>&1 || die "gh is not authenticated (gh auth login)"
}

# True when a tag v<X.Y.Z> or v<X.Y.Z>-* exists locally or on origin; the image tag is the plain version.
tag_exists() {
  local v=${1%%-*}
  [ -n "$(git tag -l "$v" "$v-*")" ] && return 0
  [ -n "$(git ls-remote --tags origin "refs/tags/$v" "refs/tags/$v-*")" ]
}

cli=crates/pyn-cli/Cargo.toml

workspace_version() { sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml; }

# The release branch is cut from HEAD, which preconditions made equal to origin/main, so the tree check is on that commit.
run_checks() {
  [ "${SKIP_CHECKS:-}" = 1 ] && [ "${FORCE_CHECKS:-}" = 1 ] && die "SKIP_CHECKS and FORCE_CHECKS contradict each other"
  if [ "${SKIP_CHECKS:-}" = 1 ]; then
    echo "release: skipping the checks (SKIP_CHECKS=1)"
    return
  fi
  if [ "${FORCE_CHECKS:-}" != 1 ]; then
    local note
    if note=$(scripts/ci-green-for-tree.sh origin/main 2>&1); then
      echo "release: skipping the local checks; $note"
      return
    fi
    echo "release: running the local checks; $note"
  fi
  make check || die "the checks failed; nothing was changed"
}

release() {
  preconditions
  run_checks

  [ "$(grep -c '^version = ' Cargo.toml)" -eq 1 ] || die "expected exactly one 'version = ' line in Cargo.toml"
  local current ver title slug tag branch
  current=$(workspace_version)
  [[ $current =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "cannot parse the workspace version '$current' from Cargo.toml"

  ver="${VER:-}"
  [ -n "$ver" ] || ver=$(ask "Release version (current: $current)" VER)
  [[ $ver =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "invalid version '$ver' (expected X.Y.Z)"
  [ "$ver" != "$current" ] && [ "$(printf '%s\n%s\n' "$current" "$ver" | sort -V | tail -n 1)" = "$ver" ] ||
    die "version $ver is not greater than the current $current"

  if [ -n "${TITLE+set}" ]; then title="$TITLE"; else title=$(ask "Release title (optional)" TITLE); fi
  slug=$(printf '%s' "$title" | sed -E 's/[[:space:]]+/-/g; s/[^A-Za-z0-9._-]//g; s/^-+//; s/-+$//')
  tag="v$ver"
  [ -z "$slug" ] || tag="$tag-$slug"
  git check-ref-format --allow-onelevel "$tag" || die "invalid tag name '$tag'"
  tag_exists "$tag" && die "a tag for $ver already exists"
  branch="release-v$ver"
  git rev-parse -q --verify "refs/heads/$branch" >/dev/null && die "branch '$branch' already exists"
  [ -z "$(git ls-remote --heads origin "refs/heads/$branch")" ] || die "branch '$branch' already exists on origin"

  local web="" values=deploy/helm/pyn/values.yaml
  if [ -f "$values" ]; then
    if [ -n "${WEB_VER:-}" ]; then
      web="v$WEB_VER"
    else
      web=$(scripts/web-releases.sh | tail -n 1) || die "cannot list the pyn-web releases (set WEB_VER)"
    fi
    [[ $web =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "invalid pyn-web version '$web' (set WEB_VER to X.Y.Z)"
  fi

  trap 'echo "release: failed after creating the branch; clean up with: git switch main && git branch -D $branch" >&2' ERR
  git switch --quiet -c "$branch"

  # The members require each other at exactly the workspace version, so an installed release gets no newer library.
  sed -i "s/^version = \"$current\"/version = \"$ver\"/" Cargo.toml
  sed -i "s/^\\(pyn-[a-z0-9-]* = { version = \"=\\)$current\"/\\1$ver\"/" crates/*/Cargo.toml
  # The lock pins the member versions, so metadata re-resolves and rewrites it.
  cargo metadata --format-version 1 >/dev/null
  # The published OpenAPI document embeds the workspace version.
  make openapi
  # cargo-binstall finds the archives by the full tag, title included.
  if [ -f "$cli" ]; then
    sed -i -E -e "s#releases/download/v[^/]+/#releases/download/$tag/#" \
      -e "s#pyn-cli-v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z._-]+)?-(linux|macos|windows)-#pyn-cli-$tag-\2-#g" "$cli"
  fi
  git add Cargo.toml Cargo.lock crates/*/Cargo.toml docs/generated/openapi.json
  # The Helm chart follows the release: its version and the server image tag it deploys.
  if [ -f deploy/helm/pyn/Chart.yaml ]; then
    sed -i -e "s/^version: .*/version: $ver/" -e "s/^appVersion: .*/appVersion: v$ver/" deploy/helm/pyn/Chart.yaml
    git add deploy/helm/pyn/Chart.yaml
  fi
  if [ -n "$web" ]; then
    sed -i "/^web:/,/^[^ #]/ s/^    tag: .*/    tag: $web/" "$values"
    grep -qx "    tag: $web" "$values" || die "no web.image.tag to set in $values"
    git add "$values"
  fi
  local subject="[RELEASE] - $tag"
  git commit --quiet -m "$subject"

  echo "release: tag $tag, version $ver, branch $branch"
  git show --stat --format= HEAD
  if confirm "Push the branch and open the pull request?"; then
    git push -u origin "$branch"
    gh pr create --base main --head "$branch" --title "$subject" \
      --body "Releases $tag. The tag is created on the merged commit with \`make release-publish\`, which starts the release pipeline."$'\n\n## TLDR\n\n## Thanks\n'
  else
    echo "release: to continue later:"
    echo "  git push -u origin $branch"
    echo "  gh pr create --base main --head $branch --title '$subject'"
  fi
  echo "release: fill in the ## TLDR section of the pull request description before merging; it opens the release notes, and its first sentences are the Discord announcement"
  trap - ERR
}

publish() {
  preconditions
  local subject tag ver bad
  subject=$(git log -1 --format=%s)
  # The earlier "[noissue] - Release" form still publishes.
  [[ $subject =~ ^(\[RELEASE\]\ -\ |\[noissue\]\ -\ Release\ )(v([0-9]+\.[0-9]+\.[0-9]+)(-[0-9A-Za-z._-]+)?)\ \(#[0-9]+\)$ ]] ||
    die "HEAD is not a merged release commit ('[RELEASE] - v<version>[-title] (#N)'): $subject"
  tag="${BASH_REMATCH[2]}"
  ver="${BASH_REMATCH[3]}"
  scripts/verify-release-version.sh "$tag" >/dev/null || die "the workspace version at HEAD is not $ver"
  bad=$(grep -Hn "^pyn-[a-z0-9-]* = { version = " crates/*/Cargo.toml | grep -v "version = \"=$ver\"" || true)
  [ -z "$bad" ] || die "intra-workspace pins are not =$ver:"$'\n'"$bad"
  [ ! -f "$cli" ] || ! grep '^pkg-url = ' "$cli" | grep -qv "/$tag/pyn-cli-$tag-" || die "the binstall URLs in $cli are not for $tag"
  grep -q "^    \"version\": \"$ver\"" docs/generated/openapi.json || die "docs/generated/openapi.json is not at $ver"
  tag_exists "$tag" && die "tag '$tag' already exists"
  confirm "Create tag $tag on $(git rev-parse --short HEAD) and push it? This starts the release pipeline." || die "aborted"
  git tag -a "$tag" -m "$tag"
  git push origin "$tag"
}

cd "$(git rev-parse --show-toplevel)"
case "${1:-}" in
  "") release ;;
  publish) publish ;;
  *) die "usage: $0 [publish]" ;;
esac
