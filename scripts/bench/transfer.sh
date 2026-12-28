#!/usr/bin/env bash
# Commit, push, clone and pull of many small files and of a few large binaries: pyn against git over smart HTTP (issue #1546).
# Both servers sit behind the same counting proxy, which reports HTTP requests, bytes each way and the wall time.
#
#   make bench-transfer                      # 20000 small files, 3 x 200 MB binaries
#   SMALL=2000 LARGE=1 LARGE_MB=20 make bench-transfer
#   BENCH_OUT=results.md make bench-transfer  # also write the table to a file
set -euo pipefail

SMALL=${SMALL:-20000}
LARGE=${LARGE:-3}
LARGE_MB=${LARGE_MB:-200}
HERE=$(cd "$(dirname "$0")" && pwd)
TARGET=${CARGO_TARGET_DIR:-$HERE/../../target}
PYN=${PYN:-$TARGET/release/pyn}
PYN_SERVER_BIN=${PYN_SERVER_BIN:-$TARGET/release/pyn-server}
for bin in "$PYN" "$PYN_SERVER_BIN"; do
  [ -x "$bin" ] || { echo "missing $bin; build with cargo build --release -p pyn-vcs -p pyn-server" >&2; exit 1; }
done
command -v git >/dev/null || { echo "git is needed as the reference" >&2; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/pyn-bench.XXXXXX")
PIDS=()
cleanup() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
wait_port() {
  for _ in $(seq 1 200); do
    (echo >"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return
    sleep 0.05
  done
  echo "nothing listens on $1" >&2
  exit 1
}

echo "generating $SMALL small files and $LARGE x $LARGE_MB MB binaries in $WORK" >&2
python3 - "$WORK/small" "$SMALL" <<'EOF'
import os, random, sys
root, count = sys.argv[1], int(sys.argv[2])
rng = random.Random(1546)
words = ["alpha", "beta", "gamma", "delta", "value", "return", "struct", "impl", "fn", "let", "match", "self",
         "string", "vector", "map", "error", "result", "option", "some", "none", "loop", "while", "for", "in"]
for i in range(count):
    folder = os.path.join(root, f"d{i // 100:03}")
    os.makedirs(folder, exist_ok=True)
    lines = [" ".join(rng.choice(words) for _ in range(rng.randint(4, 12))) for _ in range(rng.randint(20, 80))]
    with open(os.path.join(folder, f"f{i:05}.txt"), "w") as f:
        f.write(f"// file {i}\n" + "\n".join(lines) + "\n")
EOF
mkdir -p "$WORK/large"
for i in $(seq 1 "$LARGE"); do
  head -c "$((LARGE_MB * 1024 * 1024))" /dev/urandom >"$WORK/large/blob$i.bin"
done

SERVER_PORT=$(free_port)
PROXY_PORT=$(free_port)
GIT_PORT=$(free_port)
mkdir -p "$WORK/data" "$WORK/git-root" "$WORK/config"
PYN_ADDR=127.0.0.1:$SERVER_PORT PYN_SETUP_TOKEN=bench-setup-token-0123456789abcdef PYN_REGISTRATION=open \
  PYN_EMAIL_VERIFICATION=false PYN_DATA_DIR="$WORK/data" PYN_ACCESS_LOG=false PYN_DATABASE_ALLOW_IN_MEMORY=true \
  env -u PYN_DATABASE_URL -u PYN_CONFIG "$PYN_SERVER_BIN" >"$WORK/server.log" 2>&1 &
PIDS+=($!)
python3 "$HERE/git_http.py" "$GIT_PORT" "$WORK/git-root" &
PIDS+=($!)
wait_port "$SERVER_PORT"
wait_port "$GIT_PORT"

export PYN_SERVER=http://127.0.0.1:$PROXY_PORT PYN_CONFIG_DIR=$WORK/config HOME=$WORK/home
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_AUTHOR_NAME=Bench GIT_AUTHOR_EMAIL=bench@example.com \
  GIT_COMMITTER_NAME=Bench GIT_COMMITTER_EMAIL=bench@example.com \
  GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=gc.auto GIT_CONFIG_VALUE_0=0
unset PYN_TOKEN PYN_USER PYN_REPO PYN_DIR
mkdir -p "$HOME"

# through <target-port> <stats-file> <command...>: runs a command with the proxy in front of the target, timing it.
through() {
  local target=$1 stats=$2
  shift 2
  python3 "$HERE/counting_proxy.py" "$PROXY_PORT" "$target" "$stats" &
  local proxy=$!
  wait_port "$PROXY_PORT"
  local start end
  start=$(date +%s.%N)
  "$@" >"$WORK/last.out" 2>&1 || { cat "$WORK/last.out" >&2; kill "$proxy"; exit 1; }
  end=$(date +%s.%N)
  kill -TERM "$proxy"
  wait "$proxy" || true
  python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); d["seconds"]=float(sys.argv[3])-float(sys.argv[2]); json.dump(d,open(sys.argv[1],"w"))' \
    "$stats" "$start" "$end"
}
pyn_step() { through "$SERVER_PORT" "$@"; }
git_step() { through "$GIT_PORT" "$@"; }

cd "$WORK"
pyn_step "$WORK/setup.json" bash -c "printf 'bench-password\n' | '$PYN' setup root --setup-token bench-setup-token-0123456789abcdef --registration open --password-stdin && printf 'bench-password\n' | '$PYN' login root --password-stdin"
printf '[meta]\ndefault = "shared"\n' >"$WORK/policy.toml"

# The top-level entries of a folder in comma-joined groups of 50, so no commit changes more than the server's
# 10000 files per commit; both tools get the same commits.
batches() { (cd "$1" && ls | paste -sd' ' | xargs -n 50 | tr ' ' ','); }

# Every tenth file, the files a pull brings in.
edited() { (cd "$1" && find . -type f | sort | awk 'NR % 10 == 1'); }
edit() { for f in $(edited "$1"); do printf 'edited %s\n' "$RANDOM" >>"$2/$f"; done; }

for case in small large; do
  pyn_step "$WORK/setup.json" "$PYN" repo create "$case" --policy "$WORK/policy.toml"
  pyn_step "$WORK/setup.json" "$PYN" clone "root/$case" "$WORK/pyn-$case"
  cp -r "$WORK/$case/." "$WORK/pyn-$case/"
  n=0
  for batch in $(batches "$WORK/$case"); do
    n=$((n + 1))
    (cd "$WORK/pyn-$case" && pyn_step "$WORK/setup.json" "$PYN" add ${batch//,/ } &&
      pyn_step "$WORK/pyn-commit-$case-$n.json" "$PYN" commit -m "$case $batch")
  done
  (cd "$WORK/pyn-$case" && pyn_step "$WORK/pyn-push-$case.json" "$PYN" push)
  pyn_step "$WORK/pyn-clone-$case.json" "$PYN" clone "root/$case" "$WORK/pyn-$case-clone"
  diff -r -q -x .pyn "$WORK/$case" "$WORK/pyn-$case-clone" >/dev/null || { echo "the pyn clone of $case differs" >&2; exit 1; }
  edit "$WORK/$case" "$WORK/pyn-$case"
  (cd "$WORK/pyn-$case" && pyn_step "$WORK/setup.json" "$PYN" commit -a -m edits &&
    pyn_step "$WORK/setup.json" "$PYN" push)
  (cd "$WORK/pyn-$case-clone" && pyn_step "$WORK/pyn-pull-$case.json" "$PYN" pull)
  diff -r -q -x .pyn "$WORK/pyn-$case" "$WORK/pyn-$case-clone" >/dev/null || { echo "the pyn pull of $case differs" >&2; exit 1; }

  git init -q --bare -b main "$WORK/git-root/$case.git"
  mkdir "$WORK/git-$case"
  cp -r "$WORK/$case/." "$WORK/git-$case/"
  (cd "$WORK/git-$case" && git init -q -b main)
  n=0
  for batch in $(batches "$WORK/$case"); do
    n=$((n + 1))
    (cd "$WORK/git-$case" && git add ${batch//,/ } && git_step "$WORK/git-commit-$case-$n.json" git commit -q -m "$case $batch")
  done
  (cd "$WORK/git-$case" && git_step "$WORK/git-push-$case.json" git push -q "http://127.0.0.1:$PROXY_PORT/$case.git" main)
  git_step "$WORK/git-clone-$case.json" git clone -q "http://127.0.0.1:$PROXY_PORT/$case.git" "$WORK/git-$case-clone"
  diff -r -q -x .git "$WORK/$case" "$WORK/git-$case-clone" >/dev/null || { echo "the git clone of $case differs" >&2; exit 1; }
  edit "$WORK/$case" "$WORK/git-$case"
  (cd "$WORK/git-$case" && git commit -q -a -m edits &&
    git_step "$WORK/setup.json" git push -q "http://127.0.0.1:$PROXY_PORT/$case.git" main)
  (cd "$WORK/git-$case-clone" && git_step "$WORK/git-pull-$case.json" git pull -q --ff-only)
  diff -r -q -x .git "$WORK/git-$case" "$WORK/git-$case-clone" >/dev/null || { echo "the git pull of $case differs" >&2; exit 1; }
  rm -rf "$WORK/pyn-$case" "$WORK/pyn-$case-clone" "$WORK/git-$case" "$WORK/git-$case-clone"
done

python3 - "$WORK" "$SMALL" "$LARGE" "$LARGE_MB" <<'EOF' | tee "${BENCH_OUT:-/dev/null}"
import glob, json, sys
work, small, large, mb = sys.argv[1], *sys.argv[2:]
print(f"| case | tool | operation | requests | bytes up | bytes down | seconds |")
print(f"| --- | --- | --- | ---: | ---: | ---: | ---: |")
names = {"small": f"{small} small files", "large": f"{large} x {mb} MB binaries"}
mib = lambda n: f"{n / 1048576:.1f} MiB"
for case in ("small", "large"):
    for op in ("commit", "push", "clone", "pull"):
        for tool in ("pyn", "git"):
            # Commits are made in batches: their steps add up.
            steps = [json.load(open(f)) for f in glob.glob(f"{work}/{tool}-{op}-{case}*.json")]
            d = {k: sum(s[k] for s in steps) for k in ("requests", "bytes_up", "bytes_down", "seconds")}
            print(f"| {names[case]} | {tool} | {op} | {d['requests']} | {mib(d['bytes_up'])} | {mib(d['bytes_down'])} | {d['seconds']:.1f} |")
EOF
