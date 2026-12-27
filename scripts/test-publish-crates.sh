#!/usr/bin/env bash
# Tests publish-crates.sh against stubbed cargo, curl and sleep.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

expect() { # expect <name> <command...>
  local name=$1
  shift
  if "$@"; then echo "ok   $name"; else echo "FAIL $name"; failures=$((failures + 1)); fi
}

r="$work/repo"
mkdir -p "$r/scripts" "$work/bin"
cp "$here/publish-crates.sh" "$r/scripts/"
printf '[workspace.package]\nversion = "1.2.3"\n' > "$r/Cargo.toml"
git -C "$r" init -q

# pyn-app needs pyn-mid, which needs pyn-base; pyn-private is never published.
cat > "$work/bin/cargo" <<'STUB'
#!/usr/bin/env bash
if [ "$1" = metadata ]; then
  echo '{"packages":[
    {"name":"pyn-app","publish":null,"dependencies":[{"name":"pyn-mid","kind":null},{"name":"pyn-private","kind":"dev"}]},
    {"name":"pyn-base","publish":null,"dependencies":[]},
    {"name":"pyn-mid","publish":null,"dependencies":[{"name":"pyn-base","kind":null}]},
    {"name":"pyn-private","publish":[],"dependencies":[]}]}'
  exit
fi
name=${*: -1}
if [ "$2" = --dry-run ]; then
  echo "dry $name token=${CARGO_REGISTRY_TOKEN:-none}" >> "$STUB/calls"
  if [ "$name" = "${BROKEN_CRATE:-}" ]; then echo "error: could not compile" >&2; exit 101; fi
  if [ "$name" = "${LAGGING_CRATE:-}" ] && [ ! -e "$STUB/lagged" ]; then
    touch "$STUB/lagged"
    echo "error: no matching package named \`pyn-base\` found" >&2
    exit 101
  fi
  exit 0
fi
echo "$2 $name token=${CARGO_REGISTRY_TOKEN:-none}" >> "$STUB/calls"
echo "$name" >> "$STUB/published"
if [ "$name" = "${FAIL_CRATE:-}" ]; then echo "error: failed to verify" >&2; exit 101; fi
if [ "$name" = "${LIMIT_CRATE:-}" ] && [ ! -e "$STUB/limited" ]; then
  touch "$STUB/limited"
  echo "status 429 Too Many Requests: Please try again after Thu, 01 Jan 1970 00:00:00 GMT and see" >&2
  exit 101
fi
STUB
cat > "$work/bin/curl" <<'STUB'
#!/usr/bin/env bash
while [ $# -gt 1 ]; do [ "$1" = -o ] && out=$2; shift; done
name=${1##*/}
case " ${ON_INDEX:-} " in
  *" $name "*) echo '{"vers":"1.2.3"}' > "$out"; printf 200 ;;
  *) printf 404 ;;
esac
STUB
printf '#!/usr/bin/env bash\necho "$1" >> "$STUB/slept"\n' > "$work/bin/sleep"
chmod +x "$work/bin/"*

run() { # run [VAR=value...]
  rm -f "$work/published" "$work/limited" "$work/lagged" "$work/slept" "$work/calls"
  (cd "$r" && env PATH="$work/bin:$PATH" STUB="$work" CARGO_REGISTRY_TOKEN=t "$@" scripts/publish-crates.sh) >"$work/out" 2>&1
}
published() { tr '\n' ' ' < "$work/published"; }
refused() { ! run "$@"; }

expect "publishes in dependency order" run
expect "leaves out private crates" test "$(published)" = "pyn-base pyn-mid pyn-app "
expect "each crate is verified without the token, then uploaded" test "$(tr '\n' ' ' < "$work/calls")" = \
  "dry pyn-base token=none --no-verify pyn-base token=t dry pyn-mid token=none --no-verify pyn-mid token=t dry pyn-app token=none --no-verify pyn-app token=t "
expect "a failed verification stops the run" refused BROKEN_CRATE=pyn-mid
expect "an unverified crate is not uploaded" test "$(published)" = "pyn-base "
expect "a lagging index is waited out" run LAGGING_CRATE=pyn-mid
expect "the lagging crate is uploaded once" test "$(published)" = "pyn-base pyn-mid pyn-app "
expect "a rerun succeeds" run ON_INDEX="pyn-base"
expect "a rerun skips what is published" test "$(published)" = "pyn-mid pyn-app "
expect "a 429 is waited out" run LIMIT_CRATE=pyn-mid
expect "the refused crate is tried again" test "$(published)" = "pyn-base pyn-mid pyn-mid pyn-app "
expect "it waited once" test "$(wc -l < "$work/slept")" -eq 1
expect "another failure stops the run" refused FAIL_CRATE=pyn-mid
expect "nothing after the failed crate is published" test "$(published)" = "pyn-base pyn-mid "

# Each published package carries the license.
for manifest in $(grep -l '^publish = true' "$here"/../crates/*/Cargo.toml); do
  expect "$(basename "${manifest%/*}") has the license" cmp -s "$here/../LICENSE" "${manifest%/*}/LICENSE"
done

[ "$failures" -eq 0 ] || { cat "$work/out"; exit 1; }
