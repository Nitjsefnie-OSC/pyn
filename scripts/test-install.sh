#!/usr/bin/env bash
# Tests install.sh against a PATH of fakes (curl serving fixtures, docker, apt-get, systemctl, su, ...) that log their calls. No network, no root.
set -euo pipefail

src=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fails=0
pass() { echo "ok   $1"; }
fail() { echo "FAIL $1" >&2; fails=$((fails + 1)); }
expect() { # expect <name> <condition-command...>
  local name=$1; shift
  if "$@" >/dev/null 2>&1; then pass "$name"; else fail "$name"; fi
}
has() { grep -qF -- "$2" "$1"; }
lacks() { ! grep -qF -- "$2" "$1"; }

real_bash=$(command -v bash)
fix="$work/fix"
tags="v0.1.2-alpha v0.1.1-alpha v0.1.0-alpha"
platforms="linux-x86_64 linux-arm64 macos-arm64"

# Fixtures: release list, archives with real checksums (v0.1.0-alpha has wrong ones), raw deploy files.
mkdir -p "$fix"
{
  echo '['
  sep=''
  for t in $tags; do printf '%s  {\n    "tag_name": "%s",\n    "prerelease": true\n  }' "$sep" "$t"; sep=$',\n'; done
  echo; echo ']'
} >"$fix/releases.json"
for t in $tags v1.0.0; do
  d="$fix/dl/$t"; mkdir -p "$d"
  for p in $platforms; do
    for k in server cli; do
      [ "$k$p" != servermacos-arm64 ] || continue
      n="pyn-$k-$t-$p"; mkdir -p "$work/pack/$n"
      printf '#!/bin/sh\necho %s %s\n' "$k" "$t" >"$work/pack/$n/$([ "$k" = cli ] && echo pyn || echo pyn-server)"
      chmod +x "$work/pack/$n"/pyn*; echo license >"$work/pack/$n/LICENSE"
      tar -czf "$d/$n.tar.gz" -C "$work/pack" "$n"
    done
  done
  (cd "$d" && sha256sum pyn-*.tar.gz >SHA256SUMS)
done
sed -i 's/^[0-9a-f]\{64\}/0000000000000000000000000000000000000000000000000000000000000000/' "$fix/dl/v0.1.0-alpha/SHA256SUMS"
caddy_svc='  caddy:
    profiles: [caddy]
    image: caddy:2
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - caddy-data:/data
volumes:
  caddy-data:'
for ref in v1.0.0 v0.1.2-alpha v0.1.1-alpha v0.1.0-alpha main; do
  mkdir -p "$fix/raw/$ref"
  for f in docker-compose.yml docker-compose.server.yml docker-compose.web.yml; do
    printf '# %s at %s\nservices:\n  server:\n    image: ghcr.io/avalon-initiative/pyn-core:x\n    environment:\n      PYN_PUBLIC_URL: ${PYN_PUBLIC_URL:-${PYN_SITE:+https://}${PYN_SITE:-http://localhost:8080}}\n%s' "$f" "$ref" \
      "$([ "$f" != docker-compose.server.yml ] && printf '  web:\n    image: ghcr.io/avalon-initiative/pyn-web:x\n%s\n' "$caddy_svc")" >"$fix/raw/$ref/$f"
  done
done
printf '# web only\nservices:\n  web:\n    image: ghcr.io/avalon-initiative/pyn-web:x\n%s\n' "$caddy_svc" >"$fix/raw/main/docker-compose.web.yml"
cp "$fix/raw/main/docker-compose.web.yml" "$fix/raw/v0.1.2-alpha/"
cp "$fix/raw/main/docker-compose.web.yml" "$fix/raw/v0.1.1-alpha/"
cp "$fix/raw/main/docker-compose.web.yml" "$fix/raw/v0.1.0-alpha/"
cp "$fix/raw/main/docker-compose.web.yml" "$fix/raw/v1.0.0/"
cat >"$work/env.example" <<'EOF'
PYN_SERVER_VERSION=
PYN_WEB_VERSION=
POSTGRES_PASSWORD=
PYN_SECRET_KEY=
PYN_PUBLIC_URL=http://localhost:8080
# PYN_WEB_PUBLISH=127.0.0.1:8080
# PYN_SERVER_PUBLISH=127.0.0.1:7878
EOF
cp "$work/env.example" "$fix/raw/main/.env.example"
cp "$work/env.example" "$fix/raw/main/.env.server.example"
printf 'PYN_WEB_VERSION=\nPYN_API_URL=\n# PYN_WEB_PUBLISH=127.0.0.1:8080\n' >"$fix/raw/main/.env.web.example"
cp "$work/env.example" "$fix/raw/v0.1.2-alpha/.env.example"
cp "$work/env.example" "$fix/raw/v0.1.1-alpha/.env.example"
cp "$work/env.example" "$fix/raw/v0.1.0-alpha/.env.example"
cp "$work/env.example" "$fix/raw/v1.0.0/.env.example"
cp "$src/scripts/check-env.sh" "$fix/check-env.sh"
printf '{\n  "tag_name": "v0.1.2-alpha"\n}\n' >"$fix/latest.json"
printf '{\n  "tag_name": "v1.0.0"\n}\n' >"$fix/latest-v1.json"
printf '{\n  "tag_name": "v0.3.0-alpha"\n}\n' >"$fix/latest-web.json"
{
  echo '['
  sep=''
  for t in v0.3.0-alpha v0.2.0-alpha v0.1.0-alpha; do printf '%s  {\n    "tag_name": "%s"\n  }' "$sep" "$t"; sep=$',\n'; done
  echo; echo ']'
} >"$fix/web-releases.json"
mkdir -p "$fix/webmin"
printf '{\n  "min_server": "0.1.2"\n}\n' >"$fix/webmin/v0.3.0-alpha"
printf '{\n  "min_server": "0.1.1"\n}\n' >"$fix/webmin/v0.2.0-alpha"
printf 'ID=ubuntu\nID_LIKE=debian\n' >"$fix/os-debian"
printf 'ID=fedora\n' >"$fix/os-fedora"
printf '#!/bin/sh\necho docker-installer >>"$LOG"\ncp "$FIX/stub-docker" "$BIN/docker"\n' >"$fix/get-docker.sh"

token_block() { printf '%s\n' '----- pyn one-time setup token -----' 'TOKEN-ABC-123' '------------------------------------' 'finish setup with the CLI: pyn setup <username>'; }
{ declare -f token_block; echo 'token_block'; } >"$fix/token.sh"

cat >"$fix/stub-docker" <<'EOF'
#!/bin/bash
echo "docker[$PWD] $*" >>"$LOG"
case "$*" in
  "compose version") [ -z "${FAKE_NO_COMPOSE:-}" ] ;;
  "compose logs server") bash "$FIX/token.sh" ;;
  "compose cp "*) [ -n "${FAKE_CP_FAIL:-}" ] && exit 1; echo "-----BEGIN CERTIFICATE-----" >"${!#}" ;;
  "compose pull") echo PULL-PROGRESS; [ -z "${FAKE_DOCKER_EXIT:-}" ] || { echo "pull denied" >&2; exit "$FAKE_DOCKER_EXIT"; } ;;
  *) exit "${FAKE_DOCKER_EXIT:-0}" ;;
esac
EOF
cat >"$fix/stub-curl" <<'EOF'
#!/bin/bash
echo "curl $*" >>"$LOG"
out="" url="" wfmt="" fail=0
while [ $# -gt 0 ]; do
  case $1 in
    -o) out=$2; shift ;;
    -w) wfmt=$2; shift ;;
    -H) shift ;;
    http*) url=$1 ;;
    -*f*) fail=1 ;;
  esac
  shift
done
if [ -n "${FAKE_CURL_NOISE:-}" ]; then echo NOISE-OUT; echo NOISE-ERR >&2; fi
if [ -n "${FAKE_CURL_FAIL:-}" ] && [[ $url == *"$FAKE_CURL_FAIL"* ]]; then exit 22; fi
if [ -n "${FAKE_NET_DOWN:-}" ]; then [ -z "$wfmt" ] || printf 000; exit 6; fi
code=200
case $url in
  *api.github.com/repos/*/pyn-web/releases/latest) f=$FIX/latest-web.json ;;
  *api.github.com/repos/*/pyn-web/releases?per_page=100) f=$FIX/web-releases.json; [ -z "${FAKE_WEBLIST_DOWN:-}" ] || f=/nonexistent ;;
  *raw.githubusercontent.com/avalon-initiative/pyn-web/*/min-server.json) f=$FIX/webmin/$(basename "$(dirname "$url")"); [ -z "${FAKE_WEBMIN_DOWN:-}" ] || code=500 ;;
  *api.github.com*releases/latest) f=$FIX/latest.json; [ -z "${FAKE_LATEST_V1:-}" ] || f=$FIX/latest-v1.json; [ -z "${FAKE_NO_RELEASES:-}" ] || f=/nonexistent; code=${FAKE_API_CODE:-200} ;;
  *api.github.com*per_page=100) f=$FIX/releases.json; code=${FAKE_API_CODE:-200} ;;
  *github.com/*/releases/download/*) f=$FIX/dl/$(basename "$(dirname "$url")")/$(basename "$url") ;;
  *raw.githubusercontent.com/*/scripts/check-env.sh) f=$FIX/check-env.sh ;;
  *raw.githubusercontent.com/*/deploy/*) ref=${url#*githubusercontent.com/avalon-initiative/pyn/}; ref=${ref%%/*}; f=$FIX/raw/$ref/${url##*/} ;;
  *get.docker.com*) f=$FIX/get-docker.sh ;;
  *healthz*) [ -z "${FAKE_HEALTH_FAIL:-}" ]; exit ;;
  *) f=/nonexistent ;;
esac
[ -f "$f" ] || code=404
if [ "$code" = 200 ]; then
  if [ -n "$out" ]; then cp "$f" "$out"; else cat "$f"; fi
elif [ "$fail" = 1 ] && [ -z "$wfmt" ]; then exit 22
fi
[ -z "$wfmt" ] || printf '%s' "$code"
exit 0
EOF
cat >"$fix/stub-apt-get" <<'EOF'
#!/bin/bash
echo "apt-get $*" >>"$LOG"
for a in "$@"; do
  case $a in
    openssl) ln -sf "$REAL_OPENSSL" "$BIN/openssl" ;;
    postgresql) cp "$FIX/stub-psql" "$BIN/psql"; touch "$BIN/.pg-active" ;;
  esac
done
EOF
printf '#!/bin/bash\necho "psql $*" >>"$LOG"\n' >"$fix/stub-psql"
cat >"$fix/stub-systemctl" <<'EOF'
#!/bin/bash
echo "systemctl $*" >>"$LOG"
case "$*" in
  "is-active --quiet postgresql") [ -f "$BIN/.pg-active" ] || [ -n "${FAKE_PG_ACTIVE:-}" ] ;;
  "restart pyn") [ -z "${FAKE_SYSTEMCTL_FAIL:-}" ] || { echo "boom: unit failed" >&2; exit 5; } ;;
esac
EOF
cat >"$fix/stub-su" <<'EOF'
#!/bin/bash
echo "su $*" >>"$LOG"
sql=$(cat)
printf '%s\n' "$sql" >>"$LOG.sql"
case $sql in
  *pg_roles*) [ -z "${FAKE_PG_ROLE_EXISTS:-}" ] || echo 1 ;;
esac
EOF
cat >"$fix/stub-journalctl" <<'EOF'
#!/bin/bash
echo "journalctl $*" >>"$LOG"
bash "$FIX/token.sh"
EOF
cat >"$fix/stub-id" <<'EOF'
#!/bin/bash
case "$*" in
  -u) echo "${FAKE_UID:-0}" ;;
  pyn) [ -n "${FAKE_PYN_EXISTS:-}" ] ;;
esac
EOF
cat >"$fix/stub-uname" <<'EOF'
#!/bin/bash
case "$1" in -s) echo "${FAKE_UNAME_S:-Linux}" ;; -m) echo "${FAKE_UNAME_M:-x86_64}" ;; esac
EOF
printf '#!/bin/bash\n[ "$1" = -I ] && echo "10.0.0.5 " || echo testhost\n' >"$fix/stub-hostname"
for n in useradd chown sleep; do printf '#!/bin/bash\necho "%s $*" >>"$LOG"\n' "$n" >"$fix/stub-$n"; done
chmod +x "$fix"/stub-*

real_tools="diff gzip awk sed grep tar sha256sum openssl mktemp mv cp cat install mkdir rm head tail tr sort dirname basename chmod wc cut ln touch cmp date ls stat bash sh env"

# mkbin DIR [omit...]: a PATH of real basics plus the fakes, minus the named tools.
mkbin() {
  local b=$1 t o skip; shift
  rm -rf "$b"; mkdir -p "$b"
  for t in $real_tools; do ln -s "$(command -v "$t")" "$b/$t"; done
  for t in curl docker apt-get systemctl su journalctl id uname hostname useradd chown sleep psql; do
    skip=0; for o in "$@"; do [ "$o" != "$t" ] || skip=1; done
    [ "$skip" -eq 1 ] || { cp "$fix/stub-$t" "$b/$t"; chmod +x "$b/$t"; }
  done
  for o in "$@"; do rm -f "$b/$o"; done
}

# case_start NAME [omit...]: fresh root, log and PATH for one scenario.
case_start() {
  c="$work/$1"; shift
  rm -rf "$c"; mkdir -p "$c/root" "$c/home"
  mkbin "$c/bin" "$@"
  : >"$c/log"
  tty_file=""
  run_cwd=""
  piped=""
}
# run_install [flags...]: environment is cleared; FAKE_* in extra_env pass through. Sets out, err, rc.
extra_env=()
run_install() {
  out="$c/out"; err="$c/err"
  local ttyenv=()
  [ -z "$tty_file" ] || ttyenv=(PYN_INSTALL_TTY="$tty_file")
  rc=0
  local cmd=("$src/scripts/install.sh") stdin=/dev/null
  if [ -n "$piped" ]; then cmd=(-s --); stdin=$src/scripts/install.sh; fi
  mkdir -p "$c/cwd" "${run_cwd:-$c/cwd}"
  cd "${run_cwd:-$c/cwd}"
  env -i PATH="$c/bin" HOME="$c/home" LOG="$c/log" FIX="$fix" BIN="$c/bin" REAL_OPENSSL="$(command -v openssl)" \
    PYN_INSTALL_ROOT="$c/root" PYN_INSTALL_OS_RELEASE="$fix/os-debian" PYN_INSTALL_POLL=0 PYN_INSTALL_HEALTH_TRIES=3 \
    ${ttyenv[@]+"${ttyenv[@]}"} ${extra_env[@]+"${extra_env[@]}"} \
    "$real_bash" "${cmd[@]}" "$@" <"$stdin" >"$out" 2>"$err" || rc=$?
}
ok_rc() { [ "$rc" -eq 0 ]; }
bad_rc() { [ "$rc" -ne 0 ]; }
mode_of() { stat -c %a "$1"; }

# Tool detection
case_start t1 docker
extra_env=()
run_install --shape full --method docker --no-install
expect "--no-install reports missing tools and exits non-zero" bad_rc
expect "--no-install lists docker" has "$err" "docker"
expect "--no-install says why" has "$err" "--no-install"
expect "--no-install installs nothing" lacks "$c/log" "apt-get"

case_start t2 docker openssl
run_install --dir "$c/pyn" --shape full --method docker --yes
expect "--yes installs missing tools and finishes" ok_rc
expect "apt-get installs openssl" has "$c/log" "apt-get install -y -qq openssl"
expect "Docker comes from get.docker.com" has "$c/log" "docker-installer"
expect "the stack is started after the install" has "$c/log" "compose up --detach --wait"

case_start t3 docker
extra_env=(PYN_INSTALL_OS_RELEASE="$fix/os-fedora")
run_install --shape full --method docker --yes
extra_env=()
expect "non-Debian host reports instead of installing" bad_rc
expect "non-Debian message" has "$c/err" "not Ubuntu or Debian"
expect "non-Debian runs no installer" lacks "$c/log" "get.docker.com"

case_start t4 docker
run_install --shape full --method docker
expect "no terminal and no --yes does not install, and does not hang" bad_rc
expect "asks for --yes" has "$err" "pass --yes"

case_start t5 systemctl
run_install --shape server --method native --yes --database-url postgres://u:p@h:5432/d?sslmode=verify-full
expect "native without systemd stops" bad_rc
expect "native without systemd says so" has "$err" "systemd"

# Versions
case_start v1
run_install --dir "$c/pyn" --shape full --yes
expect "default version is the newest release" ok_rc
expect "newest: image tag drops the title suffix" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.2"
expect "newest: Compose file comes from the newest tag" has "$c/log" "raw.githubusercontent.com/avalon-initiative/pyn/v0.1.2-alpha/deploy/docker-compose.yml"
expect "newest: the web image is its own latest release, not the server's" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.3.0"
expect "newest: asks the pyn-web release list" has "$c/log" "repos/avalon-initiative/pyn-web/releases?per_page=100"
expect "newest: asks the latest-release endpoint" has "$c/log" "releases/latest"
expect "default web pick: the plan names the web release next to the server's" has "$c/out" "plan: full via docker, release v0.1.2-alpha (image v0.1.2), pyn-web v0.3.0"
expect "default web pick: says why" has "$c/out" "pyn-web v0.3.0 (the newest web release that works with server 0.1.2)"
plan_line=$(grep -n 'plan:' "$c/out" | head -n1 | cut -d: -f1); web_line=$(grep -n 'newest web release' "$c/out" | head -n1 | cut -d: -f1)
expect "default web pick: resolved before the plan" test "$web_line" -lt "$plan_line"

# Docker writes under --dir, so give every Docker case its own directory.
dock() { # dock NAME flags...: run a Docker install into $c/pyn
  local n=$1; shift
  case_start "$n"
  run_install --dir "$c/pyn" --yes "$@"
}

dock v2 --shape full --version v0.1.1-alpha
expect "full tag is accepted" ok_rc
expect "full tag: image tag" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"
expect "full tag: file from that tag" has "$c/log" "/v0.1.1-alpha/deploy/docker-compose.yml"
dock vw --shape full --version v0.1.1-alpha --web-version 0.2.5
expect "--web-version sets the web image tag on its own" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.2.5"
expect "--web-version leaves the server tag alone" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"
dock vw2 --shape full --web-version v0.2.6-alpha
expect "--web-version accepts a full tag and drops the suffix" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.2.6"
dock vw3 --shape full --web-version nonsense
expect "a bad --web-version fails" bad_rc
dock vw4 --shape server
expect "a server-only install writes no web version" lacks "$c/pyn/.env" "PYN_WEB_VERSION=v"
dock vw5 --shape web --api-url https://pyn.example.com
expect "a web-only install writes only the web version" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.3.0"
dock wc1 --shape full --version v0.1.1-alpha
expect "an older server picks the older web release" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.2.0"
expect "older server: says why" has "$c/out" "pyn-web v0.2.0 (the newest web release that works with server 0.1.1)"
expect "older server: no warning" lacks "$c/out" "may not work"
dock wc2 --shape full --version v0.1.0-alpha
expect "a server older than every declared minimum picks the release with none" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.1.0"
dock wc3 --shape full --version v0.1.1-alpha --web-version 0.3.0
expect "below the declared minimum: --yes accepts" ok_rc
expect "below the declared minimum: warns" has "$c/out" "needs a server at 0.1.2 or newer, and this is server 0.1.1"
expect "below the declared minimum: the chosen release is used" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.3.0"
dock wc4 --shape full --version v0.1.2-alpha --web-version v0.2.0-alpha
expect "an override inside the minimum has no warning" lacks "$c/out" "may not work"
expect "an override inside the minimum is used" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.2.0"
case_start wc5; extra_env=(FAKE_WEBMIN_DOWN=1); run_install --dir "$c/pyn" --yes --shape full
expect "unreadable metadata falls back to the latest release" ok_rc
expect "fallback: uses the latest" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.3.0"
expect "fallback: says so" has "$c/out" "the compatibility information could not be read"
case_start wc6; extra_env=(FAKE_WEBLIST_DOWN=1); run_install --dir "$c/pyn" --yes --shape full
expect "an unreadable release list falls back to the latest release" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.3.0"
expect "list fallback: says so" has "$c/out" "the compatibility information could not be read"
case_start wc7; extra_env=(); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\ntag\n0.3.0\nn\n' "$c/pyn" >"$tty_file"
run_install --version v0.1.1-alpha
expect "interactive: the menu offers the latest compatible release" has "$c/out" "Latest compatible release (v0.2.0-alpha)"
expect "interactive: below the minimum asks, and no stops the install" bad_rc
expect "interactive: declined, nothing is written" test ! -e "$c/pyn/.env"
case_start wc8; extra_env=(); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install --version v0.1.1-alpha
expect "interactive: Enter takes the latest compatible release" has "$c/pyn/.env" "PYN_WEB_VERSION=v0.2.0"
dock wc9 --shape web --api-url https://pyn.example.com
expect "web only: names the minimum server instead of comparing" has "$c/out" "needs a server at 0.1.2 or newer"
dock v3 --shape full --version 0.1.1
expect "bare version is accepted" ok_rc
expect "bare version maps to the release tag" has "$c/log" "/v0.1.1-alpha/deploy/docker-compose.yml"
dock v3b --shape full --version v0.1.1
expect "v-prefixed bare version maps to the release tag" has "$c/log" "/v0.1.1-alpha/deploy/docker-compose.yml"
dock v4 --shape full --version 9.9.9
expect "unknown version fails" bad_rc
expect "unknown version says so" has "$c/err" "no release matches"
expect "unknown version starts nothing" lacks "$c/log" "compose up"
dock v5 --shape full --version latest
expect "a non-version is rejected" bad_rc
expect "a non-version says so" has "$c/err" "not a version"
case_start v6; extra_env=(FAKE_API_CODE=403); run_install --dir "$c/pyn" --yes --shape full
expect "rate limit is reported" has "$c/err" "rate limit"
case_start v7; extra_env=(FAKE_NET_DOWN=1); run_install --dir "$c/pyn" --yes --shape full
expect "no network is reported" has "$c/err" "could not reach"
extra_env=()

# Prompts through PYN_INSTALL_TTY
case_start p1
tty_file="$c/answers"
printf '2\n1\n%s\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "prompted run (server, docker, defaults) succeeds" ok_rc
expect "shape menu is shown" has "$out" "What do you want to install?"
expect "method menu is shown" has "$out" "How do you want to run it?"
expect "release menu defaults to the latest release" has "$out" "Latest release (v0.1.2-alpha) (default)"
expect "the resolved tag is shown" has "$out" "resolved release: v0.1.2-alpha"
expect "public URL default is this host on 7878 for a server" has "$c/pyn/.env" "PYN_PUBLIC_URL=http://10.0.0.5:7878"
expect "shape answer 2 selected the server file" has "$c/pyn/docker-compose.yml" "docker-compose.server.yml"
expect "server publish is opened for a non-local address" has "$c/pyn/.env" "PYN_SERVER_PUBLISH=0.0.0.0:7878"

case_start p2
tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n2\n0.1.1\n\n\nhttps://pyn.example.com\ny\n' "$c/pyn" >"$tty_file"
run_install
expect "typed names, bare version and URL are taken" has "$c/pyn/.env" "PYN_PUBLIC_URL=https://pyn.example.com"
expect "typed bare version selects its tag" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"
expect "an https address keeps the port on loopback" lacks "$c/pyn/.env" "PYN_WEB_PUBLISH=0.0.0.0"

case_start p3
tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n2\nv9.9.9\n' "$c/pyn" >"$tty_file"
run_install
expect "an unknown version typed at the prompt fails" bad_rc

case_start p4
tty_file="$c/answers"
printf 'full\n'  >"$tty_file"
run_install --dir "$c/pyn"
expect "input ending mid-prompt fails instead of hanging" bad_rc

# Docker files
dock d1 --shape full
expect "Docker install succeeds" ok_rc
expect ".env is mode 600" test "$(mode_of "$c/pyn/.env")" = 600
pw=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$c/pyn/.env"); sk=$(sed -n 's/^PYN_SECRET_KEY=//p' "$c/pyn/.env")
expect "POSTGRES_PASSWORD generated (48 hex)" test "${#pw}" -eq 48
expect "PYN_SECRET_KEY generated (64 hex)" test "${#sk}" -eq 64
expect "no empty setting is left" bash -c '! grep -qE "^[A-Z_]+=$" "$0"' "$c/pyn/.env"
expect "web publish uncommented for a LAN address" has "$c/pyn/.env" "PYN_WEB_PUBLISH=0.0.0.0:8080"
expect "pull then up with --wait, in the install dir" has "$c/log" "docker[$c/pyn] compose up --detach --wait"
expect "setup token printed" has "$c/out" "TOKEN-ABC-123"
expect "secrets are not printed" bash -c '! grep -qF -e "$1" -e "$2" "$3" "$4"' _ "$pw" "$sk" "$c/out" "$c/err"

dock d2 --shape server
expect "server shape uses the server Compose file" has "$c/pyn/docker-compose.yml" "docker-compose.server.yml"
expect "env example missing at the tag falls back to main" has "$c/log" "raw.githubusercontent.com/avalon-initiative/pyn/main/deploy/.env.server.example"
expect "fallback is announced" has "$c/out" "using the one from main"

dock d3 --shape web --api-url https://pyn.example.com/
expect "web shape succeeds" ok_rc
expect "web shape sets PYN_API_URL without the trailing slash" has "$c/pyn/.env" "PYN_API_URL=https://pyn.example.com"
expect "web shape makes no secrets" lacks "$c/pyn/.env" "PYN_SECRET_KEY"
expect "web shape names PYN_ALLOWED_ORIGINS" has "$c/out" "PYN_ALLOWED_ORIGINS"
expect "web shape prints no setup token" lacks "$c/out" "TOKEN-ABC-123"
expect "web shape with https gives no plaintext warning" lacks "$c/out" "unencrypted"
dock d3h --shape web --api-url http://pyn.example.com:7878
expect "web shape over remote http still installs" ok_rc
expect "and warns" has "$c/out" "warning: http://pyn.example.com:7878 is http:// to another machine"
dock d3n --shape web --api-url http://pyn.example.com:7878 --no-check
expect "the installer warns without the check too" has "$c/out" "unencrypted"
dock d3l --shape web --api-url http://127.0.0.1:7878
expect "web shape over loopback http gives no warning" lacks "$c/out" "unencrypted"

dock d4 --shape web
expect "--yes without a required answer fails" bad_rc
expect "and names the flag" has "$c/err" "--api-url"
dock d5 --shape web --api-url "https://x.example.com/path"
expect "an API address with a path is rejected" bad_rc

# Re-run
dock r1 --shape full --version v0.1.1-alpha
echo "PYN_REGISTRATION=closed" >>"$c/pyn/.env"
pw1=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$c/pyn/.env"); sk1=$(sed -n 's/^PYN_SECRET_KEY=//p' "$c/pyn/.env")
: >"$c/log"
run_install --dir "$c/pyn" --yes --shape full --version v0.1.2-alpha
expect "re-run succeeds" ok_rc
expect "re-run moves only the version" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.2"
expect "re-run keeps the password" has "$c/pyn/.env" "POSTGRES_PASSWORD=$pw1"
expect "re-run keeps the secret key" has "$c/pyn/.env" "PYN_SECRET_KEY=$sk1"
expect "re-run keeps custom settings" has "$c/pyn/.env" "PYN_REGISTRATION=closed"
expect "re-run says what changed" has "$c/out" "PYN_SERVER_VERSION v0.1.1 -> v0.1.2"
expect "re-run does not print the setup token again" lacks "$c/out" "TOKEN-ABC-123"
expect "re-run does not refetch the env example" lacks "$c/log" ".env.example"
expect "re-run keeps mode 600" test "$(mode_of "$c/pyn/.env")" = 600

# Native
nat() { # nat NAME flags...: native server into $c/root
  local n=$1; shift
  case_start "$n"
  extra_env=(FAKE_PG_ACTIVE=1)
  run_install --yes --shape server --method native "$@"
}
nat n1
expect "native install succeeds" ok_rc
unit="$c/root/etc/systemd/system/pyn.service"
for line in User=pyn NoNewPrivileges=true ProtectSystem=strict StateDirectory=pyn EnvironmentFile=/etc/pyn/pyn.env \
  ExecStart=/usr/local/bin/pyn-server CapabilityBoundingSet= PrivateTmp=true ProtectHome=true; do
  expect "unit has $line" has "$unit" "$line"
done
envp="$c/root/etc/pyn/pyn.env"
expect "pyn.env is mode 600" test "$(mode_of "$envp")" = 600
for k in PYN_ADDR PYN_DATABASE_URL PYN_SECRET_KEY PYN_PUBLIC_URL PYN_DATA_DIR; do
  expect "pyn.env sets $k" bash -c 'grep -qE "^$1=.+" "$2"' _ "$k" "$envp"
done
expect "pyn.env database URL has a generated password" bash -c 'grep -qE "^PYN_DATABASE_URL=postgres://pyn:[0-9a-f]{48}@127.0.0.1:5432/pyn$" "$1"' _ "$envp"
expect "binary installed and executable" test -x "$c/root/usr/local/bin/pyn-server"
expect "system user created" has "$c/log" "useradd --system"
expect "role and database created through su postgres" has "$c/log.sql" "create role pyn login password"
expect "the password is not on a command line" bash -c '! grep -E "^(su|psql)" "$0" | grep -qE "[0-9a-f]{48}"' "$c/log"
expect "service enabled and restarted" has "$c/log" "systemctl restart pyn"
expect "health checked" has "$c/log" "127.0.0.1:7878/healthz"
expect "setup token read from the journal" has "$c/out" "TOKEN-ABC-123"
expect "native checksum verified" has "$c/err" "checksum verified"
expect "default native URL uses :7878" has "$envp" "PYN_PUBLIC_URL=http://10.0.0.5:7878"
dbpw=$(sed -n 's/^PYN_DATABASE_URL=postgres:\/\/pyn:\([0-9a-f]*\)@.*/\1/p' "$envp")
expect "native secrets are not printed" bash -c '! grep -qF -e "$1" "$2" "$3"' _ "$dbpw" "$c/out" "$c/err"

nat n2 --database-url "postgres://u:p@db.example.com:5432/pyn?sslmode=verify-full"
expect "external database URL is used" has "$c/root/etc/pyn/pyn.env" "PYN_DATABASE_URL=postgres://u:p@db.example.com:5432/pyn?sslmode=verify-full"
expect "external database creates no role" bash -c '[ ! -f "$0" ]' "$c/log.sql"
nat n3 --database-url mysql://x
expect "a non-postgres URL is rejected" bad_rc
new_release=(FAKE_PG_ACTIVE=1 FAKE_LATEST_V1=1)
natv() { # natv NAME flags...: nat with v1.0.0, a release after 0.4.7, as the latest
  local n=$1; shift
  case_start "$n"; extra_env=("${new_release[@]}")
  run_install --yes --shape server --method native "$@"
}
not_installed() { [ ! -e "$c/root/usr/local/bin/pyn-server" ] && [ ! -f "$c/root/etc/systemd/system/pyn.service" ]; }
natv n3a --database-url postgres://u:p@db.example.com:5432/pyn
expect "a remote database with no verified certificate is refused" bad_rc
expect "and the setting and the fix are named" has "$err" "PYN_DATABASE_ALLOW_UNVERIFIED"
expect "and the flag is named" has "$err" "--database-url"
expect "and nothing was installed" not_installed
expect "and no env file was written" bash -c '[ ! -f "$0" ]' "$c/root/etc/pyn/pyn.env"
nat n3a2 --database-url postgres://u:p@db.example.com:5432/pyn
expect "a release up to v0.4.7 takes a remote database with no verified certificate" ok_rc
run_install --yes --shape server --method native --reuse refresh --version v0.1.2-alpha
expect "and so does a re-run of it" ok_rc
extra_env=("${new_release[@]}")
run_install --yes --shape server --method native --reuse use
expect "and using the installed release as it is, whatever the latest one is" ok_rc
cp "$c/root/usr/local/bin/pyn-server" "$c/before"
run_install --yes --shape server --method native --reuse refresh --database-url postgres://u:p@127.0.0.1/pyn
expect "an upgrade is refused for the URL in the env file, which wins over the flag" bad_rc
expect "and the env file is named" has "$err" "PYN_DATABASE_URL in /etc/pyn/pyn.env"
expect "and the installed release stays" cmp "$c/before" "$c/root/usr/local/bin/pyn-server"
natv n3b --database-url postgres://u:p@127.0.0.1:5432/pyn
expect "a loopback database needs no certificate check" ok_rc
with_env() { # with_env NAME LINE...: a case whose /srv/pyn.env exists with these lines
  case_start "$1"; shift
  extra_env=("${new_release[@]}")
  mkdir -p "$c/root/srv"
  printf '%s\n' "$@" >"$c/root/srv/pyn.env"
  chmod 600 "$c/root/srv/pyn.env"
}
with_env n3c PYN_DATABASE_ALLOW_UNVERIFIED=true
run_install --yes --shape server --method native --env-file /srv/pyn.env --database-url "postgres://u:p@db.example.com:5432/pyn?sslmode=require"
expect "the opt-out in the env file lets an unverified database through" ok_rc
with_env n3d 'PYN_DATABASE_URL="postgres://u:p@db.example.com/pyn?sslmode=verify-full"'
run_install --yes --shape server --method native --env-file /srv/pyn.env --database-url postgres://u:p@db.example.com/other
expect "a verified URL in the env file wins over an unverified flag" ok_rc
expect "and stays" has "$c/root/srv/pyn.env" "/pyn?sslmode=verify-full"
with_env n3e PGSSLMODE=verify-full
run_install --yes --shape server --method native --env-file /srv/pyn.env --database-url postgres://u:p@db.example.com/pyn
expect "PGSSLMODE in the env file verifies a URL that names no mode" ok_rc

# The rule itself, against the table the server's own test reads
urls=$src/crates/pyn-server/tests/fixtures/database_urls.txt
for f in get_env is_loopback_host url_decode db_unverified; do
  eval "$(sed -n "/^$f() {/,/^}/p" "$src/scripts/install.sh")"
done
while read -r answer settings url; do
  [ "$answer" != "#" ] || continue
  printf '%s\n' "$settings" | tr ',' '\n' >"$work/db.env"
  got=ok
  if db_unverified "$url" "$work/db.env"; then got=unverified; fi
  expect "database URL table: $settings $url is $answer" test "$got" = "$answer"
done <"$urls"

case_start n4 psql
extra_env=(); run_install --yes --shape server --method native
expect "missing PostgreSQL is installed with --yes" has "$c/log" "apt-get install -y -qq postgresql"
expect "and then the database is created" has "$c/log.sql" "create database pyn owner pyn"
case_start n5; extra_env=(FAKE_PG_ACTIVE=1 FAKE_PG_ROLE_EXISTS=1)
run_install --yes --shape server --method native
expect "an existing role is never dropped or reused silently" bad_rc
expect "and the error points at --database-url" has "$c/err" "--database-url"

# Native re-run
nat u1
cp "$c/root/etc/pyn/pyn.env" "$c/env.before"
: >"$c/log"
extra_env=(FAKE_PG_ACTIVE=1 FAKE_PYN_EXISTS=1)
run_install --yes --shape server --method native --version v0.1.1-alpha
expect "native re-run succeeds" ok_rc
expect "native re-run keeps pyn.env byte for byte" cmp -s "$c/env.before" "$c/root/etc/pyn/pyn.env"
expect "native re-run records the new version" has "$c/root/etc/pyn/version" "v0.1.1-alpha"
expect "native re-run says what changed" has "$c/out" "v0.1.2-alpha -> v0.1.1-alpha"
expect "native re-run restarts the service" has "$c/log" "systemctl restart pyn"
expect "native re-run creates no user or role" bash -c '! grep -qE "useradd|^su" "$0"' "$c/log"
expect "native re-run does not print the setup token" lacks "$c/out" "TOKEN-ABC-123"

# Checksums and platforms
case_start s1; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --version v0.1.0-alpha --database-url postgres://u:p@h/d?sslmode=verify-full
expect "checksum mismatch aborts" bad_rc
expect "mismatch is named" has "$c/err" "checksum mismatch"
expect "mismatch installs no binary" bash -c '[ ! -e "$0" ]' "$c/root/usr/local/bin/pyn-server"
expect "mismatch touches no service" lacks "$c/log" "systemctl daemon-reload"
expect "mismatch creates no user" lacks "$c/log" "useradd"

plat() { # plat NAME UNAME_S UNAME_M
  case_start "$1"; extra_env=(FAKE_PG_ACTIVE=1 "FAKE_UNAME_S=$2" "FAKE_UNAME_M=$3")
  run_install --yes --shape server --method native --database-url postgres://u:p@h/d?sslmode=verify-full
}
plat a1 Linux x86_64
expect "x86_64 maps to linux-x86_64" has "$c/log" "pyn-server-v0.1.2-alpha-linux-x86_64.tar.gz"
plat a2 Linux aarch64
expect "aarch64 maps to linux-arm64" has "$c/log" "pyn-server-v0.1.2-alpha-linux-arm64.tar.gz"
plat a3 Linux riscv64
expect "an unsupported architecture fails" bad_rc
expect "and says so" has "$c/err" "no release binaries"
plat a4 Darwin arm64
expect "the native server is refused on macOS" has "$c/err" "not supported on macOS"

# Web with native
case_start w1; extra_env=()
run_install --yes --shape web --method native
expect "web with native fails under --yes" bad_rc
expect "and explains Docker-only" has "$out" "Docker-only"
case_start w2; tty_file="$c/answers"
printf 'full\nnative\nserver\n\nlocal\n\n\n\n' >"$tty_file"
extra_env=(FAKE_PG_ACTIVE=1); run_install
expect "full with native offers server-only, interactively" ok_rc
expect "full with native explains Docker-only" has "$out" "Docker-only"
expect "and installs the native server" test -x "$c/root/usr/local/bin/pyn-server"
case_start w3; tty_file="$c/answers"
printf 'web\nnative\n\n%s\n\n\n\n\nhttps://pyn.example.com\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "web with native can switch to Docker interactively" has "$c/pyn/.env" "PYN_API_URL=https://pyn.example.com"

# CLI
case_start c1; extra_env=()
run_install --yes --shape cli --api-url http://pyn.example.com:7878
expect "CLI install as root succeeds" ok_rc
expect "CLI goes to /usr/local/bin for root" test -x "$c/root/usr/local/bin/pyn"
expect "CLI checksum verified" has "$c/err" "checksum verified"
expect "CLI prints the config step" has "$c/out" "pyn config set --global server http://pyn.example.com:7878"
expect "CLI names the plain HTTP opt-out" has "$c/out" "pyn config set --global allow_plaintext true"
expect "CLI prints the login step" has "$c/out" "pyn login"
case_start c2; extra_env=(FAKE_UID=1000 FAKE_UNAME_S=Darwin FAKE_UNAME_M=arm64)
run_install --yes --shape cli
expect "CLI on macOS arm64 succeeds" ok_rc
expect "CLI uses the macos-arm64 archive" has "$c/log" "pyn-cli-v0.1.2-alpha-macos-arm64.tar.gz"
expect "CLI as non-root goes to ~/.local/bin" test -x "$c/home/.local/bin/pyn"
case_start c3; extra_env=()
run_install --yes --shape cli --version v0.1.0-alpha
expect "CLI checksum mismatch aborts" bad_rc

# Host detection
mac() { # mac NAME ARCH [omit...]: a macOS host
  local n=$1 a=$2; shift 2
  case_start "$n" "$@"
  extra_env=(FAKE_UNAME_S=Darwin "FAKE_UNAME_M=$a")
}
mac m1 arm64
tty_file="$c/answers"; printf 'cli\n\n\n' >"$tty_file"
run_install
expect "macOS: CLI install through the menu succeeds" ok_rc
expect "macOS: says native hosting is not supported" has "$out" "Hosting a server natively is not supported"
expect "macOS: offers Docker shapes when docker compose works" has "$out" "Server and web app (Docker)"
expect "macOS: offers the CLI on Apple silicon" has "$out" "The pyn command only"
expect "macOS: no native/Docker method menu" lacks "$out" "How do you want to run it?"
expect "macOS: uses the macos-arm64 archive" has "$c/log" "pyn-cli-v0.1.2-alpha-macos-arm64.tar.gz"
expect "macOS: never touches apt or systemd" bash -c '! grep -qE "apt-get|systemctl|get.docker.com" "$0"' "$c/log"
mac m2 arm64 docker
tty_file="$c/answers"; printf '\n\n\n' >"$tty_file"
run_install
expect "macOS without Docker: CLI only is offered and installed" ok_rc
expect "macOS without Docker: tells to install Docker Desktop first" has "$out" "install Docker Desktop first"
expect "macOS without Docker: the menu does not offer a server" lacks "$out" "Server and web app"
mac m3 x86_64
tty_file="$c/answers"; printf '1\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "Intel Mac: Docker shapes still work" ok_rc
expect "Intel Mac: says there is no CLI build" has "$out" "no pyn command build for Intel Macs"
expect "Intel Mac: the menu does not offer the CLI" lacks "$out" "The pyn command only"
mac m4 x86_64
run_install --yes --shape cli
expect "Intel Mac: --shape cli is refused clearly" bad_rc
expect "Intel Mac: the reason is stated" has "$err" "Intel Macs"
mac m5 x86_64 docker
run_install --yes
expect "Intel Mac without Docker has nothing to install" bad_rc
expect "Intel Mac without Docker says so" has "$err" "nothing can be installed"
mac m6 arm64
run_install --yes --shape server --method native
expect "macOS: --method native is refused" bad_rc
expect "macOS: native refusal says why" has "$err" "not supported on macOS"
mac m7 arm64 docker
run_install --yes --shape server
expect "macOS: a server without Docker is refused" bad_rc
expect "macOS: asks for Docker Desktop" has "$err" "Docker Desktop"
mac m8 arm64
run_install --yes --shape full --dir "$c/pyn"
expect "macOS: a Docker deployment works" ok_rc
expect "macOS: Docker deployment runs compose up" has "$c/log" "compose up --detach --wait"
expect "macOS: no installer ran" lacks "$c/log" "get.docker.com"
case_start o1; extra_env=(FAKE_UNAME_S=FreeBSD)
run_install --yes
expect "FreeBSD is named and refused" has "$err" "FreeBSD is not supported"
case_start o2; extra_env=(FAKE_UNAME_S=MINGW64_NT-10.0)
run_install --yes
expect "a Windows shell is named and refused" has "$err" "Windows shells"
case_start o3; extra_env=(PYN_INSTALL_OS_RELEASE="$fix/os-fedora")
run_install --yes --shape full --dir "$c/pyn"
expect "other Linux works when the tools exist" ok_rc
expect "other Linux says nothing is installed for you" has "$out" "host: Linux (fedora)"
case_start o4 systemctl; tty_file="$c/answers"
printf 'full\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "Linux without systemd skips the method menu" ok_rc
expect "and says why" has "$out" "native needs systemd"
case_start o5 systemctl; extra_env=()
run_install --yes --shape server --method native
expect "an explicit native choice without systemd still stops" bad_rc

# Latest release
chan() { case_start "$1"; extra_env=(); }
chan h1; extra_env=(FAKE_LATEST_V1=1); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "the latest release is the menu default" has "$out" "Latest release (v1.0.0) (default)"
expect "the latest release's tag is resolved" has "$out" "resolved release: v1.0.0"
expect "the latest release's image tag" has "$c/pyn/.env" "PYN_SERVER_VERSION=v1.0.0"
chan h2; tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n2\n0.1.1\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "menu choice 2 asks for a tag" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"
chan h4; extra_env=(FAKE_LATEST_V1=1)
run_install --yes --dir "$c/pyn"
expect "--yes takes the latest release" has "$c/pyn/.env" "PYN_SERVER_VERSION=v1.0.0"
chan h5; extra_env=(FAKE_NO_RELEASES=1)
run_install --yes --dir "$c/pyn"
expect "no release at all fails" bad_rc
expect "and says so" has "$err" "lists no releases"
chan h9
run_install --yes --channel stable
expect "--channel is no longer an option" bad_rc
chan h10; extra_env=(FAKE_LATEST_V1=1)
run_install --yes --version 0.1.1 --dir "$c/pyn"
expect "--version wins over the latest release" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"

# Existing folder: use / refresh / fresh
seed() { # seed NAME: a Docker install of v0.1.1 with a local Compose edit and a custom setting
  case_start "$1"; extra_env=()
  run_install --dir "$c/pyn" --yes --shape full --version v0.1.1-alpha
  echo "# local edit" >>"$c/pyn/docker-compose.yml"
  echo "PYN_REGISTRATION=closed" >>"$c/pyn/.env"
  cp "$c/pyn/.env" "$c/env.before"
  : >"$c/log"
}
baks() { compgen -G "$1.bak.*" >/dev/null; }
seed e1
run_install --dir "$c/pyn" --yes --shape full --reuse use
expect "use: succeeds" ok_rc
expect "use: leaves .env byte for byte" cmp -s "$c/env.before" "$c/pyn/.env"
expect "use: keeps the local Compose edit" has "$c/pyn/docker-compose.yml" "# local edit"
expect "use: makes no backups" bash -c '! compgen -G "$0/*.bak.*"' "$c/pyn"
expect "use: still starts the stack" has "$c/log" "compose up --detach --wait"
seed e2
run_install --dir "$c/pyn" --yes --shape full --reuse refresh --version v0.1.2-alpha
expect "refresh: replaces the Compose file" lacks "$c/pyn/docker-compose.yml" "# local edit"
expect "refresh: backs the old Compose file up" baks "$c/pyn/docker-compose.yml"
expect "refresh: the backup holds the local edit" bash -c 'grep -qF "# local edit" "$0"/docker-compose.yml.bak.*' "$c/pyn"
expect "refresh: keeps custom env settings" has "$c/pyn/.env" "PYN_REGISTRATION=closed"
expect "refresh: moves the version" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.2"
expect "refresh: shows the Compose diff" has "$c/out" "differs from the one in v0.1.2-alpha"
expect "refresh: the diff is a unified diff" has "$c/out" "+++"
seed e3
pw0=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$c/pyn/.env")
run_install --dir "$c/pyn" --yes --shape full --reuse fresh
expect "fresh: succeeds" ok_rc
expect "fresh: backs up .env" baks "$c/pyn/.env"
expect "fresh: the backup is the old env" bash -c 'cmp -s "$0" "$1"/.env.bak.*' "$c/env.before" "$c/pyn"
expect "fresh: the backup is owner-only" bash -c '[ "$(stat -c %a "$1"/.env.bak.*)" = 600 ]' _ "$c/pyn"
expect "fresh: backs up the Compose file" baks "$c/pyn/docker-compose.yml"
expect "fresh: writes a new env without the custom setting" lacks "$c/pyn/.env" "PYN_REGISTRATION"
expect "fresh: generates new secrets" bash -c '! grep -qF "POSTGRES_PASSWORD=$0" "$1"' "$pw0" "$c/pyn/.env"
expect "fresh: warns about the database volume" has "$c/out" "keeps the old password"
seed e4
tty_file="$c/answers"; printf 'full\ndocker\n%s\n\n\n\n1\n\n' "$c/pyn" >"$tty_file"
run_install
expect "prompted: asks what to do with the existing folder" has "$out" "An install already exists in $c/pyn"
expect "prompted: offers all three answers" has "$out" "3) Start fresh"
expect "prompted: use leaves the env untouched" cmp -s "$c/env.before" "$c/pyn/.env"
expect "prompted: the address is taken from the existing env" lacks "$out" "Address people will use"
seed e5
tty_file="$c/answers"; printf 'full\ndocker\n%s\n\n\n\n2\n\nn\n' "$c/pyn" >"$tty_file"
run_install
expect "prompted: refresh asks before moving PYN_SERVER_VERSION" has "$out" "Move PYN_SERVER_VERSION in $c/pyn/.env from v0.1.1 to v0.1.2"
expect "prompted: declining keeps the old version" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.1"
expect "prompted: declining is stated" has "$out" "PYN_SERVER_VERSION stays v0.1.1"
seed e6
tty_file="$c/answers"; printf 'full\ndocker\n%s\n\n\n\n2\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "prompted: accepting moves PYN_SERVER_VERSION" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.2"
expect "prompted: the env is still the user's" has "$c/pyn/.env" "PYN_REGISTRATION=closed"
expect "prompted: the secrets are unchanged" has "$c/pyn/.env" "POSTGRES_PASSWORD=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$c/env.before")"

# An env file elsewhere
cat >"$work/ext.env" <<'EOF'
PYN_SERVER_VERSION=v0.1.0
POSTGRES_PASSWORD=keep-this-password
PYN_SECRET_KEY=
PYN_PUBLIC_URL=http://envhost:8080
MY_CUSTOM=1
EOF
case_start x1; extra_env=()
mkdir -p "$c/pyn"; printf 'OLD_ENV=1\n' >"$c/pyn/.env"
cp "$work/ext.env" "$c/ext.env"
run_install --dir "$c/pyn" --yes --shape full --env-file "$c/ext.env"
expect "Docker env file: succeeds" ok_rc
expect "Docker env file: existing .env is backed up first" bash -c 'grep -qF OLD_ENV=1 "$0"/.env.bak.*' "$c/pyn"
expect "Docker env file: copied into place with mode 600" test "$(mode_of "$c/pyn/.env")" = 600
expect "Docker env file: existing password kept" has "$c/pyn/.env" "POSTGRES_PASSWORD=keep-this-password"
expect "Docker env file: missing secret generated" bash -c 'grep -qE "^PYN_SECRET_KEY=[0-9a-f]{64}$" "$0"' "$c/pyn/.env"
expect "Docker env file: custom setting kept" has "$c/pyn/.env" "MY_CUSTOM=1"
expect "Docker env file: address taken from it, not prompted" has "$c/pyn/.env" "PYN_PUBLIC_URL=http://envhost:8080"
expect "Docker env file: version moved to the release" has "$c/pyn/.env" "PYN_SERVER_VERSION=v0.1.2"
expect "Docker env file: the source is untouched" cmp -s "$work/ext.env" "$c/ext.env"
chan x2
run_install --dir "$c/pyn" --yes --shape full --env-file "$c/nope.env"
expect "a missing --env-file fails" bad_rc
expect "and names it" has "$err" "nope.env does not exist"
case_start x3; extra_env=()
cp "$work/ext.env" "$c/ext.env"; chmod 644 "$c/ext.env"
run_install --dir "$c/pyn" --yes --shape full --env-file "$c/ext.env"
expect "a world-readable env file is warned about" has "$out" "readable by everyone"
case_start x4; extra_env=(); tty_file="$c/answers"; cp "$work/ext.env" "$c/ext.env"
printf 'full\ndocker\n%s\n%s\n\n\n' "$c/pyn" "$c/ext.env" >"$tty_file"
run_install
expect "prompted: an env file elsewhere can be named" has "$c/pyn/.env" "MY_CUSTOM=1"

# Required keys
case_start k1; extra_env=()
rm -f "$c/bin/openssl"; printf '#!/bin/sh\n' >"$c/bin/openssl"; chmod +x "$c/bin/openssl"
run_install --dir "$c/pyn" --yes --shape full
expect "required keys still missing stop before starting" bad_rc
expect "and are named" has "$err" "PYN_SECRET_KEY"
expect "nothing was started" lacks "$c/log" "compose up"

# Native with an env file elsewhere
case_start y1; extra_env=(FAKE_PG_ACTIVE=1)
mkdir -p "$c/root/srv"
printf 'PYN_DATABASE_URL=postgres://u:p@db.example.com:5432/pyn\nPYN_SECRET_KEY=orig-secret\nPYN_PUBLIC_URL=http://nat.example.com:7878\nMY_CUSTOM=1\n' >"$c/root/srv/pyn.env"
chmod 644 "$c/root/srv/pyn.env"
run_install --yes --shape server --method native --env-file /srv/pyn.env
expect "native env file: succeeds" ok_rc
expect "native env file: the unit references it" has "$c/root/etc/systemd/system/pyn.service" "EnvironmentFile=/srv/pyn.env"
expect "native env file: nothing is written to /etc/pyn/pyn.env" bash -c '[ ! -e "$0" ]' "$c/root/etc/pyn/pyn.env"
expect "native env file: the secret is kept" has "$c/root/srv/pyn.env" "PYN_SECRET_KEY=orig-secret"
expect "native env file: custom settings kept" has "$c/root/srv/pyn.env" "MY_CUSTOM=1"
expect "native env file: missing settings filled" has "$c/root/srv/pyn.env" "PYN_DATA_DIR=/var/lib/pyn"
expect "native env file: the database URL is kept" has "$c/root/srv/pyn.env" "PYN_DATABASE_URL=postgres://u:p@db.example.com:5432/pyn"
expect "native env file: no local database is created" bash -c '[ ! -f "$0" ]' "$c/log.sql"
expect "native env file: world-readable is warned about" has "$out" "readable by everyone"
expect "native env file: an owned file is tightened to 600" test "$(mode_of "$c/root/srv/pyn.env")" = 600
case_start y2; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --env-file /srv/new.env
expect "native: a path that does not exist yet is created there" test "$(mode_of "$c/root/srv/new.env")" = 600
expect "native: and referenced by the unit" has "$c/root/etc/systemd/system/pyn.service" "EnvironmentFile=/srv/new.env"
run_install --yes --shape server --method native --env-file /srv/other.env --database-url postgres://u:p@h/d?sslmode=verify-full
expect "native: a changed env path rewrites the unit" has "$c/root/etc/systemd/system/pyn.service" "EnvironmentFile=/srv/other.env"
expect "native: the old unit is backed up" baks "$c/root/etc/systemd/system/pyn.service"
case_start y3; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native
cp "$c/root/etc/pyn/pyn.env" "$c/env.before"; : >"$c/log"
extra_env=(FAKE_PG_ACTIVE=1 FAKE_PYN_EXISTS=1)
run_install --yes --shape server --method native --reuse use
expect "native use: leaves the env alone" cmp -s "$c/env.before" "$c/root/etc/pyn/pyn.env"
expect "native use: downloads no binary" lacks "$c/log" "releases/download"
expect "native use: restarts the service" has "$c/log" "systemctl restart pyn"
run_install --yes --shape server --method native --reuse fresh
expect "native fresh: backs up the env file" baks "$c/root/etc/pyn/pyn.env"
expect "native fresh: the backup is the old env" bash -c 'cmp -s "$0" "$1"/pyn.env.bak.*' "$c/env.before" "$c/root/etc/pyn"
expect "native fresh: writes a new secret" bash -c '! cmp -s "$0" "$1"' "$c/env.before" "$c/root/etc/pyn/pyn.env"
case_start y4; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --version v0.1.1-alpha
: >"$c/log"; extra_env=(FAKE_PG_ACTIVE=1 FAKE_PYN_EXISTS=1)
tty_file="$c/answers"; printf 'server\nnative\n\n2\n\n\nn\n' >"$tty_file"
run_install
expect "native prompted: asks about the existing install" has "$out" "An install already exists (env file /etc/pyn/pyn.env)"
expect "native prompted: declining the replace keeps the old binary" has "$out" "keeping pyn-server v0.1.1-alpha"
expect "native prompted: the recorded version is unchanged" has "$c/root/etc/pyn/version" "v0.1.1-alpha"


# The current folder is the default
case_start w_cwd1; extra_env=()
run_install --yes --shape full
expect "default folder is the current directory" ok_rc
expect "Compose file lands in the current directory" test -f "$c/cwd/docker-compose.yml"
expect ".env lands in the current directory" test -f "$c/cwd/.env"
case_start w_cwd2; extra_env=(); tty_file="$c/answers"
printf 'full\ndocker\n\n\n\n\n\n\n' >"$tty_file"
run_install
expect "the prompt shows the current directory as the default" has "$out" "Where should the deployment live (Compose and env files)? [$c/cwd]:"
expect "accepting the default installs there" test -f "$c/cwd/.env"
case_start w_cwd3; extra_env=()
run_install --yes --shape full --version v0.1.1-alpha
echo "PYN_REGISTRATION=closed" >>"$c/cwd/.env"; echo "# local edit" >>"$c/cwd/docker-compose.yml"
cp "$c/cwd/.env" "$c/env.before"
run_install --yes --shape full --reuse use
expect "cwd install, use: env untouched" cmp -s "$c/env.before" "$c/cwd/.env"
run_install --yes --shape full --reuse refresh
expect "cwd install, refresh: Compose file refreshed" lacks "$c/cwd/docker-compose.yml" "# local edit"
expect "cwd install, refresh: env kept" has "$c/cwd/.env" "PYN_REGISTRATION=closed"
run_install --yes --shape full --reuse fresh
expect "cwd install, fresh: env backed up" baks "$c/cwd/.env"
case_start w_cwd4; extra_env=()
run_install --yes --shape full --version v0.1.1-alpha
echo "PYN_REGISTRATION=closed" >>"$c/cwd/.env"
tty_file="$c/answers"; printf '\n\n\n\n\n\n\n\n' >"$tty_file"
run_install
expect "cwd install: all default answers refresh it" ok_rc
expect "cwd install: the existing install is found without being told" has "$out" "An install already exists in $c/cwd"
expect "cwd install: shape is inferred from the Compose file" has "$out" "plan: full via docker"
expect "cwd install: env kept, version moved" bash -c 'grep -q PYN_REGISTRATION=closed "$0" && grep -q PYN_SERVER_VERSION=v0.1.2 "$0"' "$c/cwd/.env"
case_start w_home; extra_env=(); run_cwd="$c/home"
run_install --yes --shape full
expect "cwd = home falls back to ./pyn" test -f "$c/home/pyn/.env"
expect "cwd = home warns and says why" has "$out" "itself, not a place to put a deployment"
expect "cwd = home installs nothing in home itself" bash -c '[ ! -e "$0/.env" ]' "$c/home"
case_start w_co; extra_env=(); run_cwd="$c/checkout"; mkdir -p "$run_cwd"; : >"$run_cwd/Cargo.toml"
run_install --yes --shape full
expect "cwd = source checkout (Cargo.toml) falls back to ./pyn" test -f "$c/checkout/pyn/.env"
expect "cwd = source checkout warns" has "$out" "looks like a source checkout"
case_start w_git; extra_env=(); run_cwd="$c/repo"; mkdir -p "$run_cwd/.git"
run_install --yes --shape full
expect "cwd with .git falls back to ./pyn" test -f "$c/repo/pyn/.env"
case_start w_ov; extra_env=(); run_cwd="$c/repo"; mkdir -p "$run_cwd/.git"
run_install --yes --shape full --dir "$c/elsewhere"
expect "explicit --dir beats the current directory" test -f "$c/elsewhere/.env"
expect "explicit --dir beats the checkout guard" lacks "$c/out" "source checkout"
expect "explicit --dir leaves the current directory alone" bash -c '[ ! -e "$0/pyn" ]' "$c/repo"
case_start w_env1; extra_env=(); tty_file="$c/answers"
printf 'MY_CUSTOM=from-cwd\nPYN_PUBLIC_URL=http://cwd.example:8080\n' >"$work/cwd-env"
mkdir -p "$c/cwd"; cp "$work/cwd-env" "$c/cwd/.env"
printf 'full\ndocker\n%s\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "a .env in the current folder is the default env file" has "$out" "Existing env file to reuse [$c/cwd/.env] (type none to skip)"
expect "and is reused" has "$c/pyn/.env" "MY_CUSTOM=from-cwd"
case_start w_env2; extra_env=(); tty_file="$c/answers"
mkdir -p "$c/cwd"; cp "$work/cwd-env" "$c/cwd/.env"
printf 'full\ndocker\n%s\nnone\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "typing none skips the offered env file" lacks "$c/pyn/.env" "MY_CUSTOM=from-cwd"
case_start w_env3; extra_env=(); tty_file="$c/answers"
mkdir -p "$c/cwd"; cp "$work/cwd-env" "$c/cwd/.env"
printf 'full\ndocker\n%s\n\n\n\n' "$c/pyn" >"$tty_file"
run_install --env-file "$work/ext.env"
expect "--env-file wins over the offered one" has "$c/pyn/.env" "MY_CUSTOM=1"
case_start w_env4; extra_env=(FAKE_PG_ACTIVE=1); tty_file="$c/answers"
mkdir -p "$c/cwd"; printf 'PYN_SECRET_KEY=abc\n' >"$c/cwd/.env"
printf 'server\nnative\n\n' >"$tty_file"
run_install
expect "native offers a current-folder .env that holds a server secret" has "$out" "[$c/cwd/.env]"
case_start w_env5; extra_env=(FAKE_PG_ACTIVE=1); tty_file="$c/answers"
mkdir -p "$c/cwd"; printf 'MY_CUSTOM=1\n' >"$c/cwd/.env"
printf 'server\nnative\n\n' >"$tty_file"
run_install
expect "native keeps /etc/pyn/pyn.env when the current .env has no server settings" has "$out" "[/etc/pyn/pyn.env]"

# Typed paths: ~, relative, messy
pth() { # pth NAME flags...: Docker install from $c/cwd with HOME=$c/home
  case_start "$1"; extra_env=(); shift
  run_install --yes --shape full "$@"
}
pth q1 --dir '~/a/b/c'
expect "--dir ~/a/b/c lives under HOME" test -f "$c/home/a/b/c/.env"
expect "--dir ~/a/b/c creates no folder named ~" bash -c '[ ! -e "$0/~" ] && [ ! -e "$1/~" ]' "$c/cwd" "$c/home"
expect "the plan echoes the resolved folder" has "$out" "deployment folder: $c/home/a/b/c"
pth q2 --dir '~'
expect "--dir ~ is HOME, which the guard moves to ~/pyn" test -f "$c/home/pyn/.env"
expect "--dir ~ warns after resolving" has "$out" "itself, not a place to put a deployment"
pth q3 --dir .
expect "--dir . is the current folder" test -f "$c/cwd/.env"
pth q4 --dir ./
expect "--dir ./ is the current folder" test -f "$c/cwd/.env"
pth q5 --dir ./sub
expect "--dir ./sub is under the current folder" test -f "$c/cwd/sub/.env"
pth q6 --dir ../sibling
expect "--dir ../sibling is beside the current folder" test -f "$c/sibling/.env"
pth q7 --dir a/b
expect "--dir a/b is relative to the current folder" test -f "$c/cwd/a/b/.env"
pth q8 --dir "$work/q8/x/"
expect "a trailing slash is dropped" test -f "$c/x/.env"
pth q9 --dir "$work/q9//x//y/./z/../w/"
expect "double slashes, ./ and ../ collapse" test -f "$c/x/y/w/.env"
pth q10 "--dir=~/eq"
expect "--dir=~/x is expanded too" test -f "$c/home/eq/.env"
pth q11 "--dir=$work/q11/eq2"
expect "--dir=VALUE works" test -f "$c/eq2/.env"
pth q12 --dir "$work/q12/with space/dep"
expect "a Docker folder with spaces works" test -f "$c/with space/dep/.env"
case_start q13; extra_env=(); run_cwd="$c/checkout"; mkdir -p "$run_cwd"; : >"$run_cwd/Cargo.toml"
run_install --yes --shape full --dir .
expect "--dir . inside a checkout is guarded after resolving" test -f "$c/checkout/pyn/.env"
expect "the guard says so" has "$out" "using $c/checkout/pyn instead"
case_start q14; extra_env=(); tty_file="$c/answers"
printf 'full\ndocker\n~/typed/dir\n\n\n\n\n\n' >"$tty_file"
run_install
expect "~ typed at the folder prompt is expanded" test -f "$c/home/typed/dir/.env"
expect "~ typed at the prompt creates no folder named ~" bash -c '[ ! -e "$0/~" ]' "$c/cwd"
case_start q15; extra_env=(); tty_file="$c/answers"; cp "$work/ext.env" "$c/home/e.env"
printf 'full\ndocker\n./d\n~/e.env\n\n\n' >"$tty_file"
run_install
expect "~ and ./ typed at the prompts work together" has "$c/cwd/d/.env" "MY_CUSTOM=1"
case_start q16; extra_env=()
cp "$work/ext.env" "$c/home/e2.env"
run_install --yes --shape full --dir "$c/d" --env-file '~/e2.env'
expect "--env-file ~/x is expanded" has "$c/d/.env" "MY_CUSTOM=1"
cp "$work/ext.env" "$c/cwd/rel.env"
run_install --yes --shape full --dir "$c/d2" --env-file ./rel.env
expect "--env-file ./x is relative to the current folder" has "$c/d2/.env" "MY_CUSTOM=1"
run_install --yes --shape full --dir "$c/d3" "--env-file=~/e2.env"
expect "--env-file=~/x is expanded too" has "$c/d3/.env" "MY_CUSTOM=1"
case_start q17; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --env-file ./pyn.env
expect "native: ./pyn.env is resolved against the current folder" test -f "$c/root$c/cwd/pyn.env"
expect "native: the unit gets the absolute path" has "$c/root/etc/systemd/system/pyn.service" "EnvironmentFile=$c/cwd/pyn.env"
case_start q18; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --env-file '~/n.env'
expect "native: ~/n.env is expanded" has "$c/root/etc/systemd/system/pyn.service" "EnvironmentFile=$c/home/n.env"
case_start q19; extra_env=(FAKE_PG_ACTIVE=1)
run_install --yes --shape server --method native --env-file "$c/with space/pyn.env"
expect "native: a path with spaces is rejected" bad_rc
expect "native: and the message says why" has "$err" "must not contain spaces"
case_start q20; extra_env=()
run_install --yes --shape full --dir '~nosuchuser_x/a'
expect "~user for an unknown user is refused" bad_rc
expect "~user refusal is clear" has "$err" "cannot expand"
expect "nothing is created outside the resolved folder" bash -c '[ -z "$(ls -A "$0")" ]' "$c/cwd"

# Colour
esc=$'\033'
case_start z1; extra_env=()
run_install --yes --shape full --dir "$c/pyn"
expect "piped output carries no escapes" bash -c '! grep -q "$1" "$2" "$3"' _ "$esc" "$c/out" "$c/err"
case_start z2; extra_env=()
run_install --color --yes --shape full --dir "$c/pyn"
expect "--color forces escapes into the output" bash -c 'grep -q "$1" "$2"' _ "$esc" "$c/out"
expect "--color: step headers are bold" has "$c/out" "${esc}[1m==> Resolving the release"
expect "--color: success lines are green" has "$c/out" "${esc}[32mdone"
expect "--color: the checklist marks ok in green" has "$c/out" "${esc}[32mok${esc}[0m"
case_start z3; extra_env=(PYN_INSTALL_COLOR=always NO_COLOR=1)
run_install --yes --shape full --dir "$c/pyn"
expect "NO_COLOR beats PYN_INSTALL_COLOR=always" bash -c '! grep -q "$1" "$2" "$3"' _ "$esc" "$c/out" "$c/err"
case_start z4; extra_env=(PYN_INSTALL_COLOR=always)
run_install --no-color --yes --shape full --dir "$c/pyn"
expect "--no-color beats PYN_INSTALL_COLOR=always" bash -c '! grep -q "$1" "$2" "$3"' _ "$esc" "$c/out" "$c/err"
case_start z5; extra_env=(PYN_INSTALL_COLOR=always)
run_install --yes --shape full --dir "$c/pyn"
expect "PYN_INSTALL_COLOR=always colours" bash -c 'grep -q "$1" "$2"' _ "$esc" "$c/out"
case_start z6; extra_env=(PYN_INSTALL_COLOR=never)
run_install --yes --shape full --dir "$c/pyn"
expect "PYN_INSTALL_COLOR=never stays plain" bash -c '! grep -q "$1" "$2"' _ "$esc" "$c/out"
case_start z7; extra_env=(NO_COLOR=1)
run_install --color --yes --shape full --dir "$c/pyn"
expect "an explicit --color overrides NO_COLOR" bash -c 'grep -q "$1" "$2"' _ "$esc" "$c/out"
case_start z8; extra_env=()
run_install --color --yes --shape full --version 9.9.9
expect "errors are red on stderr" has "$c/err" "${esc}[31mpyn-install:"
run_install --yes --shape full --version 9.9.9
expect "errors are plain when piped" lacks "$c/err" "$esc"
case_start z9; extra_env=(); tty_file="$c/answers"; printf 'full\ndocker\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install --color
expect "--color: questions are cyan" has "$c/out" "${esc}[36mWhere should the deployment live"
expect "--color: the default answer is green" has "$c/out" "[${esc}[32m$c/cwd${esc}[0m]"
expect "--color: the menu default marker is green" has "$c/out" "${esc}[32m(default)${esc}[0m"

# Quiet commands
case_start n_q1; extra_env=(FAKE_CURL_NOISE=1)
run_install --yes --shape server --dir "$c/pyn"
expect "noisy curl on the 404 and success paths: the run succeeds" ok_rc
expect "no curl stdout reaches the terminal output" lacks "$c/out" "NOISE-OUT"
expect "no curl stderr reaches the terminal output" lacks "$c/out" "NOISE-ERR"
expect "no curl stdout reaches the error output" lacks "$c/err" "NOISE-OUT"
expect "no curl stderr reaches the error output" lacks "$c/err" "NOISE-ERR"
expect "the expected 404 and the main fallback happened" has "$c/out" "using the one from main"
case_start n_q2; extra_env=(FAKE_CURL_NOISE=1)
run_install --yes --version 0.1.1 --shape full --dir "$c/pyn"
expect "noisy curl with a typed version stays quiet" lacks "$c/out" "NOISE"
expect "noisy curl with a typed version succeeds" ok_rc
case_start n_q3; extra_env=(FAKE_CURL_NOISE=1 FAKE_LATEST_V1=1)
run_install --yes --shape full --dir "$c/pyn"
expect "noisy curl on the latest-release path stays quiet" lacks "$c/out" "NOISE"
case_start n_q4; extra_env=(FAKE_CURL_NOISE=1 FAKE_CURL_FAIL=docker-compose.yml)
run_install --yes --shape full --dir "$c/pyn"
expect "a failing download fails the install" bad_rc
expect "the failure block names the step" has "$c/err" "failed: downloading"
expect "the failure block shows the command" has "$c/err" "command: curl"
expect "the failure block shows the exit status" has "$c/err" "exit status: 22"
expect "the captured output is shown on failure" has "$c/err" "NOISE-ERR"
expect "nothing was started after the failure" lacks "$c/log" "compose up"
case_start n_q5; extra_env=()
run_install --yes --shape full --dir "$c/pyn"
expect "docker compose pull streams as an indented block" has "$c/out" "    PULL-PROGRESS"
expect "under its step header" has "$c/out" "==> Pulling the images"
case_start n_q6; extra_env=(FAKE_DOCKER_EXIT=3)
run_install --yes --shape full --dir "$c/pyn"
expect "a failing pull fails the install" bad_rc
expect "and reports the status" has "$c/err" "exit status: 3"
case_start n_q7; extra_env=(FAKE_PG_ACTIVE=1 FAKE_SYSTEMCTL_FAIL=1)
run_install --yes --shape server --method native --database-url postgres://u:p@h/d?sslmode=verify-full
expect "a failing systemctl fails the install" bad_rc
expect "its captured output is shown" has "$c/err" "boom: unit failed"
expect "its status is shown" has "$c/err" "exit status: 5"
case_start n_q8; extra_env=(FAKE_PG_ACTIVE=1 FAKE_CURL_NOISE=1)
run_install --yes --shape server --method native --database-url postgres://u:p@h/d?sslmode=verify-full
expect "a native install with noisy curl succeeds" ok_rc
expect "a native install prints no raw curl output" bash -c '! grep -q NOISE "$0" "$1"' "$c/out" "$c/err"
case_start n_p1; extra_env=(); tty_file="$c/answers"; piped=1
printf 'full\ndocker\n%s\n\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install
expect "piping the script into bash still reads prompts from the terminal file" ok_rc
expect "and completes the install" test -f "$c/pyn/.env"
expect "a piped install downloads the check script and runs it" has "$c/out" "pyn-check: ok"

# Caddy: --caddy, --no-caddy, --site
# Nothing listens on ports 1 and 2; a released port could be taken by another process.
probe=(PYN_INSTALL_PROBE_PORTS="1 2")

case_start s_auto; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --caddy --site Pyn.Example.com
expect "--caddy --site with a public name succeeds" ok_rc
expect "--site: PYN_SITE is written" has "$c/pyn/.env" "PYN_SITE=Pyn.Example.com"
expect "the caddy profile is switched on in .env" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"
expect "the address is derived from PYN_SITE, so no PYN_PUBLIC_URL is written" lacks "$c/pyn/.env" "PYN_PUBLIC_URL="
expect "the proxies are trusted by the Compose default, so no key is written" lacks "$c/pyn/.env" "PYN_TRUSTED_PROXY"
expect "PYN_CADDY_IMAGE is left as a comment" has "$c/pyn/.env" "# PYN_CADDY_IMAGE="
expect "a public name: one plain sentence says why" has "$c/out" "Pyn.Example.com is a public name, so Caddy gets them from Let's Encrypt"
expect "a public name: says the ports must be reachable from the internet" has "$c/out" "must be reachable from the internet"
expect "the pre-check reports the ports as free" has "$c/out" "ports 80 and 443 are free"
expect "Caddyfile: the site block" has "$c/pyn/Caddyfile" "Pyn.Example.com {"
expect "Caddyfile: reverse proxy to the web service" has "$c/pyn/Caddyfile" "reverse_proxy web:8080 {"
expect "Caddyfile: streaming" has "$c/pyn/Caddyfile" "flush_interval -1"
expect "Caddyfile: TLS 1.3 is the inbound minimum" has "$c/pyn/Caddyfile" "protocols tls1.3"
expect "Caddyfile: no compression or timeout overrides" lacks "$c/pyn/Caddyfile" "encode"
expect "Caddyfile: the site is the default server name" has "$c/pyn/Caddyfile" "default_sni Pyn.Example.com"
expect "Caddyfile: a public name keeps automatic certificates" lacks "$c/pyn/Caddyfile" "tls internal"
expect "Caddyfile is readable by the container's root without DAC override" test "$(mode_of "$c/pyn/Caddyfile")" = 644
expect "https keeps the plain port on loopback" lacks "$c/pyn/.env" "PYN_WEB_PUBLISH=0.0.0.0"
expect "automatic: no root certificate talk" lacks "$c/out" "pyn-root.crt"
expect ".env stays mode 600 with Caddy" test "$(mode_of "$c/pyn/.env")" = 600
expect "says where to look when https does not answer" has "$c/out" "docker compose logs caddy"
expect "the stack is started once, with the profile from .env" has "$c/log" "compose up --detach --wait"

case_start s_webtls; printf 'PYN_INTERNAL_WEB_TLS=true\n' >"$c/web-tls.env"; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --caddy --site Pyn.Example.com --env-file "$c/web-tls.env"
expect "web TLS: the Caddyfile reaches the web service over https" has "$c/pyn/Caddyfile" "reverse_proxy https://web:8443 {"
expect "web TLS: it trusts the internal authority and names the service" has "$c/pyn/Caddyfile" "tls_trust_pool file /run/pyn-tls/ca.crt"
expect "web TLS: the server name is checked" has "$c/pyn/Caddyfile" "tls_server_name web"

case_start s_ip; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --caddy --site 192.168.1.5
expect "an IP address: the https address is derived, not written" lacks "$c/pyn/.env" "PYN_PUBLIC_URL="
expect "an IP address: PYN_SITE is the address" has "$c/pyn/.env" "PYN_SITE=192.168.1.5"
expect "an IP address: one plain sentence says why" has "$c/out" "192.168.1.5 is an address or a private name, so Caddy signs them with its own local authority"
expect "an IP address: tls internal in the Caddyfile" has "$c/pyn/Caddyfile" "tls internal"
expect "an IP address: default_sni is the address" has "$c/pyn/Caddyfile" "default_sni 192.168.1.5"
expect "an IP address says passkeys need a host name over https" has "$c/out" "passkeys need a host name over https"
expect "internal: the root is copied out of the caddy container" has "$c/log" "compose cp caddy:/data/caddy/pki/authorities/local/root.crt $c/pyn/pyn-root.crt"
expect "internal: the root file exists" test -s "$c/pyn/pyn-root.crt"
expect "internal: how to trust it is printed" has "$c/out" "trust it once on each device"
expect "internal: ports are not needed from the internet" lacks "$c/out" "must be reachable from the internet"

case_start s_cpfail; extra_env=("${probe[@]}" FAKE_CP_FAIL=1); run_install --dir "$c/pyn" --yes --shape full --caddy --site 192.168.1.5
expect "internal: a failed copy still succeeds and prints the command" ok_rc
expect "internal: the command to fetch the root is printed" has "$c/out" "docker compose cp caddy:/data/caddy/pki/authorities/local/root.crt ./pyn-root.crt"

case_start s_lan; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --caddy --site pyn.lan
expect "a private name: tls internal" has "$c/pyn/Caddyfile" "tls internal"
expect "a private name does not mention passkeys limits" lacks "$c/out" "passkeys need a host name"
case_start s_lan2; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --site pynbox
expect "a single-label name is private; --site alone implies Caddy" has "$c/pyn/Caddyfile" "tls internal"
expect "--site alone sets the profile" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"
case_start s_v6; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --caddy --site "[fd00::5]"
expect "an IPv6 address: the site block keeps the brackets" has "$c/pyn/Caddyfile" "[fd00::5] {"
expect "an IPv6 address: default_sni has none" has "$c/pyn/Caddyfile" "default_sni fd00::5"

case_start s_tty; extra_env=("${probe[@]}"); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\ny\npyn.example.com\n\n' "$c/pyn" >"$tty_file"
run_install --version v0.1.2-alpha --web-version 0.2.0
expect "prompted: yes to Caddy, a site and Proceed" ok_rc
expect "prompted: asks the Caddy question in plain words" has "$c/out" "Put Caddy in front for HTTPS? (adds a caddy container on the official image)"
expect "prompted: asks only for the name or address" has "$c/out" "Domain name or address people use"
expect "prompted: does not ask for the public address again" lacks "$c/out" "Address people will use (PYN_PUBLIC_URL)"
expect "prompted: Caddy is set up" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"
expect "prompted: https public address is derived from PYN_SITE" has "$c/pyn/.env" "PYN_SITE=pyn.example.com"

case_start s_tty2; extra_env=("${probe[@]}"); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\n\n\n\n' "$c/pyn" >"$tty_file"
run_install --version v0.1.2-alpha --web-version 0.2.0
expect "prompted: Enter on the Caddy question keeps plain HTTP" ok_rc
expect "plain HTTP: no PYN_SITE" lacks "$c/pyn/.env" "PYN_SITE="
expect "plain HTTP: no caddy profile" lacks "$c/pyn/.env" "COMPOSE_PROFILES"
expect "plain HTTP: no Caddyfile" test ! -e "$c/pyn/Caddyfile"
expect "plain HTTP: the address is asked as before" has "$c/out" "Address people will use (PYN_PUBLIC_URL)"
case_start s_tty3; extra_env=("${probe[@]}"); tty_file="$c/answers"
printf 'full\ndocker\n%s\n\nn\n\n\n' "$c/pyn" >"$tty_file"
run_install --version v0.1.2-alpha --web-version 0.2.0
expect "prompted: an explicit no keeps plain HTTP" lacks "$c/pyn/.env" "COMPOSE_PROFILES"

dock s_plain --shape full
expect "unattended without --caddy keeps plain HTTP" lacks "$c/pyn/.env" "PYN_SITE="
expect "unattended plain: no caddy profile" lacks "$c/pyn/.env" "COMPOSE_PROFILES"
expect "unattended plain: no Caddyfile" test ! -e "$c/pyn/Caddyfile"
expect "unattended plain: no https talk" lacks "$c/out" "https: "
expect "unattended plain: no TRUSTED_PROXIES" lacks "$c/pyn/.env" "PYN_TRUSTED_PROXY"
dock s_plain2 --shape full --public-url https://pyn.example.com
expect "--public-url alone does not turn Caddy on" lacks "$c/pyn/.env" "COMPOSE_PROFILES"
expect "--public-url alone keeps the address" has "$c/pyn/.env" "PYN_PUBLIC_URL=https://pyn.example.com"
dock s_plain3 --shape full --no-caddy
expect "--no-caddy is plain HTTP" lacks "$c/pyn/.env" "COMPOSE_PROFILES"

case_start s_pu; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com --public-url https://pyn.example.com/
expect "--public-url equal to the site is accepted quietly" lacks "$c/out" "differs from"
case_start s_pu2; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com --public-url https://other.example.com
expect "--public-url that differs is kept" has "$c/pyn/.env" "PYN_PUBLIC_URL=https://other.example.com"
expect "--public-url that differs warns" has "$c/out" "differs from https://pyn.example.com"

case_start s_web; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape web --api-url https://api.example.com --caddy --site pyn.example.com
expect "the web-only shape takes --site too" has "$c/pyn/.env" "PYN_SITE=pyn.example.com"
expect "web-only: the Caddyfile is written" has "$c/pyn/Caddyfile" "reverse_proxy web:8080 {"
expect "web-only: the web address is named for PYN_ALLOWED_ORIGINS" has "$c/out" "https://pyn.example.com"
expect "web-only: the server is told which proxies to list" has "$c/out" "PYN_TRUSTED_PROXY_ADDRESSES"
expect "web-only: its own .env does not carry the server's settings" lacks "$c/pyn/.env" "PYN_TRUSTED_PROXY"

case_start s_e1; run_install --dir "$c/pyn" --yes --shape full --site "https://x.example.com"
expect "--site with a scheme fails" bad_rc
case_start s_e2; run_install --dir "$c/pyn" --yes --shape full --site "x.example.com:8443"
expect "--site with a port fails" bad_rc
case_start s_e3; run_install --dir "$c/pyn" --yes --shape full --caddy
expect "--caddy without a site fails unattended and names --site" has "$c/err" "--site"
case_start s_e4; run_install --dir "$c/pyn" --yes --shape server --site pyn.example.com
expect "--site with a server-only install fails" bad_rc
case_start s_e5; run_install --yes --shape full --method native --caddy --site pyn.example.com --database-url postgres://u:p@h:5432/d?sslmode=verify-full
expect "--caddy with a native install fails" bad_rc
case_start s_e6; run_install --dir "$c/pyn" --yes --shape full --no-caddy --site pyn.example.com
expect "--no-caddy with --site fails" bad_rc
case_start s_e7; run_install --dir "$c/pyn" --yes --shape full --tls internal
expect "--tls is gone" bad_rc
case_start s_e8; run_install --dir "$c/pyn" --yes --shape full --cf-token-file "$work/x"
expect "--cf-token-file is gone" bad_rc

# A busy port, a stale Compose file, and a re-run that holds the ports itself
python3 -c 'import socket,time; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(16); print(s.getsockname()[1],flush=True); time.sleep(60)' >"$work/busy-port" &
listener=$!
for _ in $(seq 1 100); do [ ! -s "$work/busy-port" ] || break; sleep 0.1; done
p1=$(cat "$work/busy-port")
case_start s_busy; extra_env=(PYN_INSTALL_PROBE_PORTS="$p1 1"); run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
expect "a busy port stops an unattended install" bad_rc
expect "a busy port is named" has "$out" "port $p1 already in use"
expect "a busy port: nothing was started" lacks "$c/log" "compose up"
expect "a busy port: nothing was written" test ! -e "$c/pyn/.env"
expect "a busy port points at running without Caddy" has "$out" "run without Caddy"
case_start s_busy2; extra_env=(PYN_INSTALL_PROBE_PORTS="$p1 1"); run_install --dir "$c/pyn" --yes --shape full --no-caddy
expect "no Caddy ignores busy ports" ok_rc
case_start s_busy3; extra_env=(PYN_INSTALL_PROBE_PORTS="$p1 1"); tty_file="$c/answers"; printf 'docker\n\nn\n' >"$tty_file"
run_install --dir "$c/pyn" --shape full --site pyn.example.com --version v0.1.2-alpha --web-version 0.2.0
expect "prompted: declining at a busy port stops" bad_rc
expect "prompted: declining at a busy port asks first" has "$c/out" "Continue anyway"
case_start s_busy4; extra_env=(PYN_INSTALL_PROBE_PORTS="$p1 1"); tty_file="$c/answers"; printf 'docker\n\ny\ny\n' >"$tty_file"
run_install --dir "$c/pyn" --shape full --site pyn.example.com --version v0.1.2-alpha --web-version 0.2.0
expect "prompted: continuing anyway is possible" ok_rc
expect "prompted: continuing at a busy port asks first" has "$c/out" "Continue anyway"
case_start s_busy5; extra_env=("${probe[@]}"); run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
extra_env=(PYN_INSTALL_PROBE_PORTS="$p1 1"); run_install --dir "$c/pyn" --yes --shape full
expect "a re-run does not trip over the ports its own install holds" ok_rc
expect "a re-run says so" has "$out" "already used by this install"
kill "$listener" 2>/dev/null || true
wait "$listener" 2>/dev/null || true

case_start s_vol; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf '# old\nservices:\n  web:\n    image: ghcr.io/avalon-initiative/pyn-web:x\n' >"$c/pyn/docker-compose.yml"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=x\nPYN_SECRET_KEY=y\nPYN_PUBLIC_URL=http://h:8080\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --reuse use --site pyn.example.com
expect "a Compose file without the caddy volume is refused for Caddy" bad_rc
expect "the refusal explains the lost certificates" has "$c/err" "no caddy service with a persistent caddy-data volume"
expect "the refusal starts nothing" lacks "$c/log" "compose up"
expect "the refusal writes no Caddyfile" test ! -e "$c/pyn/Caddyfile"
run_install --dir "$c/pyn" --yes --shape full --reuse use
expect "the same stale file is fine while Caddy is off" ok_rc

# Existing installs: unchanged without Caddy, kept with it
case_start s_up; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://10.0.0.5:8080\nPYN_WEB_PUBLISH=0.0.0.0:8080\nPYN_REGISTRATION=closed\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
cp "$c/pyn/.env" "$work/before.env"
run_install --dir "$c/pyn" --yes --shape full
expect "an existing .env without the new keys stays plain" lacks "$c/pyn/.env" "PYN_SITE="
expect "an existing .env gets no caddy profile" lacks "$c/pyn/.env" "COMPOSE_PROFILES"
expect "an existing .env gets no proxy list" lacks "$c/pyn/.env" "PYN_TRUSTED_PROXY"
expect "an existing .env gets no Caddyfile" test ! -e "$c/pyn/Caddyfile"
expect "an existing .env keeps its public address" has "$c/pyn/.env" "PYN_PUBLIC_URL=http://10.0.0.5:8080"
expect "an existing .env keeps its web publish" has "$c/pyn/.env" "PYN_WEB_PUBLISH=0.0.0.0:8080"
run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
expect "adding --site to an existing install turns Caddy on" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"
expect "adding --site drops the old explicit address (it is derived now)" lacks "$c/pyn/.env" "PYN_PUBLIC_URL="
expect "adding --site says the address is derived" has "$c/out" "which Compose derives from PYN_SITE"
expect "adding --site keeps the other settings" has "$c/pyn/.env" "PYN_REGISTRATION=closed"
expect "adding --site keeps the secrets" has "$c/pyn/.env" "POSTGRES_PASSWORD=pw"
run_install --dir "$c/pyn" --yes --shape full
expect "a re-run of a Caddy install keeps the site" has "$c/pyn/.env" "PYN_SITE=pyn.example.com"
expect "a re-run of a Caddy install keeps the profile" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"
expect "a re-run of a Caddy install adds no explicit address" lacks "$c/pyn/.env" "PYN_PUBLIC_URL="
expect "a re-run keeps the Caddyfile" has "$c/out" "keeping the existing Caddyfile"
expect "a re-run does not repeat the profile" bash -c '[ "$(grep -c "^COMPOSE_PROFILES=" "$0")" = 1 ]' "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --no-caddy
expect "--no-caddy on a Caddy install leaves it as it is and says so" has "$c/out" "already runs Caddy"
expect "--no-caddy keeps the profile" has "$c/pyn/.env" "COMPOSE_PROFILES=caddy"

case_start s_hand; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf 'pyn.example.com {\n\ttls {\n\t\tdns cloudflare {env.CF_API_TOKEN}\n\t}\n\treverse_proxy web:8080\n}\n' >"$c/pyn/Caddyfile"
run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
expect "a hand-edited Caddyfile for the same site is kept" has "$c/pyn/Caddyfile" "dns cloudflare"
printf 'old.example.com {\n\treverse_proxy web:8080\n}\n' >"$c/pyn/Caddyfile"
run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
expect "a Caddyfile for another site is replaced" has "$c/pyn/Caddyfile" "pyn.example.com {"
expect "and backed up first" bash -c 'ls "$0"/Caddyfile.bak.* >/dev/null' "$c/pyn"

case_start s_pr; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://h:8080\nCOMPOSE_PROFILES=web\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --site pyn.example.com
expect "an existing profile list gains caddy" has "$c/pyn/.env" "COMPOSE_PROFILES=web,caddy"
# Smaller .env with Caddy, and the configuration check
case_start d_old; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf '# old compose\nservices:\n  server:\n    image: ghcr.io/avalon-initiative/pyn-core:x\n  web:\n    image: x\n  caddy:\n    profiles: [caddy]\n    volumes:\n      - caddy-data:/data\nvolumes:\n  caddy-data:\n' >"$c/pyn/docker-compose.yml"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://h:8080\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --reuse use --site pyn.example.com
expect "a Compose file that cannot derive the address still gets it written" has "$c/pyn/.env" "PYN_PUBLIC_URL=https://pyn.example.com"

case_start d_keep; extra_env=("${probe[@]}"); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=https://pyn.example.com\nPYN_TRUSTED_PROXY_ADDRESSES=192.0.2.1\nCOMPOSE_PROFILES=caddy\nPYN_SITE=pyn.example.com\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --reuse refresh
expect "an .env with the explicit keys keeps them" has "$c/pyn/.env" "PYN_PUBLIC_URL=https://pyn.example.com"
expect "and keeps the explicit proxy list" has "$c/pyn/.env" "PYN_TRUSTED_PROXY_ADDRESSES=192.0.2.1"

case_start c_run; extra_env=("${probe[@]}")
run_install --dir "$c/pyn" --yes --shape full --caddy --site pyn.example.com
expect "the written .env is checked before the stack starts" has "$c/out" "Checking the configuration"
expect "a clean check ends with ok" has "$c/out" "pyn-check: ok"
expect "the check runs before the images are pulled" bash -c 'grep -n "Checking the configuration" "$0" >/dev/null && ! grep -q "problem:" "$0"' "$c/out"
expect "the port probe is left to the installer's own step" lacks "$c/out" "already in use"

case_start c_bad; extra_env=(); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://h:8080\nPYN_TRUSTED_PROXY_ADDRESSES=proxy\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --reuse use
expect "a problem in .env stops the install" bad_rc
expect "the problem says what to change" has "$c/out" "entry proxy is not an IP address"
expect "the stop says nothing was started" has "$c/err" "nothing was started"
expect "nothing is pulled or started" lacks "$c/log" "compose pull"
run_install --dir "$c/pyn" --yes --shape full --reuse use --no-check
expect "--no-check skips the check" ok_rc
expect "--no-check prints no check" lacks "$c/out" "Checking the configuration"
expect "--no-check goes on to start the stack" has "$c/log" "compose up --detach --wait"

case_start c_warn; extra_env=(); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://h:8080\nPYN_TLS=auto\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
run_install --dir "$c/pyn" --yes --shape full --reuse use
expect "warnings alone do not stop the install" ok_rc
expect "the warning is shown" has "$c/out" "PYN_TLS was never part of a release"

case_start c_only; extra_env=(); mkdir -p "$c/pyn"
printf 'PYN_SERVER_VERSION=v0.1.2\nPYN_WEB_VERSION=v0.2.0\nPOSTGRES_PASSWORD=pw\nPYN_SECRET_KEY=sk\nPYN_PUBLIC_URL=http://h:8080\n' >"$c/pyn/.env"; chmod 600 "$c/pyn/.env"
cp "$fix/raw/main/docker-compose.yml" "$c/pyn/docker-compose.yml"
run_install --check --dir "$c/pyn"
expect "--check on a good install exits 0" ok_rc
expect "--check reports ok" has "$c/out" "pyn-check: ok"
expect "--check starts and pulls nothing" lacks "$c/log" "compose pull"
expect "--check asks no questions and installs nothing" lacks "$c/log" "apt-get"
printf 'PYN_SERVER_VERSION=v0.1.2\nPOSTGRES_PASSWORD=pw\n' >"$c/pyn/.env"
run_install --check --dir "$c/pyn"
expect "--check on a bad install exits 1" bad_rc
expect "--check names what is missing" has "$c/out" "PYN_SECRET_KEY is missing or empty"
run_cwd="$c/pyn"; run_install --check
expect "--check defaults to the current folder" has "$c/out" "problem:"

# Flags
case_start f1
run_install --help
expect "--help prints usage" has "$out" "Usage: install.sh"
run_install --bogus
expect "an unknown flag fails" bad_rc
case_start f2
run_install --yes --shape nonsense
expect "an invalid shape fails" bad_rc
run_install --yes --method nonsense --shape full
expect "an invalid method fails" bad_rc

bash -n "$src/scripts/install.sh" && pass "install.sh parses" || fail "install.sh parses"
if [ "$fails" -ne 0 ]; then echo "$fails test(s) failed" >&2; exit 1; fi
echo "install tests passed"
