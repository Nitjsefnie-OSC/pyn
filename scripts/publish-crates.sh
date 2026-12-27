#!/usr/bin/env bash
# Publishes the workspace's publishable crates to crates.io in dependency order, skipping versions already there, so a
# run that stopped part-way can be repeated. Needs CARGO_REGISTRY_TOKEN, jq and curl.
set -Eeuo pipefail

die() { echo "publish-crates: $*" >&2; exit 1; }

INDEX="${PYN_CRATES_INDEX:-https://index.crates.io}"
ATTEMPTS="${PUBLISH_ATTEMPTS:-10}"

# The publishable crates, each after the workspace crates it needs.
ordered() {
  cargo metadata --locked --format-version 1 --no-deps | jq -r '
    [.packages[] | select(.publish != [])] as $crates | [$crates[].name] as $names | $crates[] | .name as $crate
    | "\($crate) \($crate)", (.dependencies[] | select(.kind != "dev" and (.name | IN($names[]))) | "\(.name) \($crate)")' |
    tr -d '\r' | tsort
}

# True when the sparse index lists this version. Only the four-or-more letter layout is needed here.
published() {
  local name=$1 version=$2 body status
  body=$(mktemp)
  status=$(curl -sS --retry 5 -A pyn-release -o "$body" -w '%{http_code}' "$INDEX/${name:0:2}/${name:2:2}/$name") ||
    die "cannot read the index for $name"
  case $status in
    200) if jq -e --arg v "$version" 'select(.vers == $v)' "$body" >/dev/null; then rm -f "$body"; return 0; fi ;;
    404) ;;
    *) die "the index answered $status for $name" ;;
  esac
  rm -f "$body"
  return 1
}

# Seconds to wait after a 429, from the time in cargo's error; ten minutes (the new-crate interval) without one.
retry_wait() {
  local at until
  at=$(sed -n 's/.*[Pp]lease try again after \(.* GMT\).*/\1/p' "$1" | head -n 1)
  if [ -n "$at" ] && until=$(date -d "$at" +%s 2>/dev/null); then
    local left=$((until - $(date +%s) + 5))
    echo $((left > 5 ? left : 5))
  else
    echo 600
  fi
}

# Builds the package without the token, which dependencies' build scripts would see. An upload of this run's can take a
# while to reach the index, so an unresolved dependency is retried.
verify() {
  local name=$1 version=$2 log=$3 attempt
  for ((attempt = 1; attempt <= ATTEMPTS; attempt++)); do
    if env -u CARGO_REGISTRY_TOKEN cargo publish --dry-run --locked -p "$name" 2>&1 | tee "$log"; then
      return
    fi
    grep -qE "no matching package|failed to select a version" "$log" || break
    sleep 30
  done
  die "verifying $name $version failed; rerun to continue"
}

publish_one() {
  local name=$1 version=$2 log attempt wait
  log=$(mktemp)
  verify "$name" "$version" "$log"
  for ((attempt = 1; attempt <= ATTEMPTS; attempt++)); do
    if cargo publish --no-verify --locked -p "$name" 2>&1 | tee "$log"; then
      rm -f "$log"
      return
    fi
    # The index can lag behind an upload of an earlier run.
    if grep -qE "already (uploaded|exists)" "$log"; then
      echo "publish-crates: $name $version is already published"
      rm -f "$log"
      return
    fi
    grep -qE "429|Too Many Requests" "$log" || die "publishing $name $version failed; rerun to continue"
    wait=$(retry_wait "$log")
    echo "publish-crates: rate limited; trying $name again in ${wait}s"
    sleep "$wait"
  done
  die "$name $version is still rate limited after $ATTEMPTS attempts; rerun to continue"
}

cd "$(git rev-parse --show-toplevel)"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml)
[ -n "$version" ] || die "no workspace version in Cargo.toml"
[ -n "${CARGO_REGISTRY_TOKEN:-}" ] || die "CARGO_REGISTRY_TOKEN is not set"
crates=$(ordered) || die "cannot order the crates"
for crate in $crates; do
  if published "$crate" "$version"; then
    echo "publish-crates: skipping $crate $version, already published"
  else
    publish_one "$crate" "$version"
  fi
done
