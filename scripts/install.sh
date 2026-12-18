#!/usr/bin/env bash
# Interactive installer for a pyn release: server, web app or CLI, with Docker or as a native systemd service.
# Run it from a checkout, copy it to a host, or pipe it: curl -fsSL <raw url> | bash   (prompts read from the terminal).
set -euo pipefail

repo=avalon-initiative/pyn
shape="" method="" version_in="" web_version_in="" web_ver="" dir="" public_url="" api_url="" database_url="" env_file="" reuse=""
site="" caddy="" cert="" public_url_flag=""
os_kind="" os_id="" arch="" native_env="" start_dir="" dir_default="" dir_warn=""
yes=0 no_install=0 interactive=0 tmp="" check_only=0 no_check=0 derive_url=0 check_script=""
root=${PYN_INSTALL_ROOT:-}
bin_dir="$root/usr/local/bin" etc_dir="$root/etc/pyn" unit_dir="$root/etc/systemd/system" state_dir="$root/var/lib/pyn"

usage() {
  cat <<'EOF'
Usage: install.sh [options]

Asks what to install, how to run it and which release, checks the host, offers to install missing tools and starts it.
Every answer has a flag; with --yes (or no terminal) a missing answer takes its default or the script stops.

  --shape full|server|web|cli   full: server and web app (default); server; web: web app only; cli: the pyn command only
  --method docker|native        docker (default); native runs the release pyn-server binary under systemd (server and cli only)
  --version TAG                 a full tag such as v0.1.2-alpha, or a bare version such as 0.1.2 (default: the latest release)
  --web-version TAG             the pyn-web release for the web app image, as a tag or a bare version (default: the newest pyn-web
                                release that supports the chosen server; below its declared minimum it warns and asks)
  --dir DIR                     (paths may start with ~ or be relative to the current folder) where the Docker files live (default: the current folder; a subfolder pyn when that is / , your
                                home or a source checkout)
  --env-file PATH               an existing env file to reuse: copied to DIR/.env for Docker, used in place as the service's
                                EnvironmentFile for native (a native path that does not exist yet is where one is created)
  --reuse use|refresh|fresh     when DIR (or the native env file) already holds an install: use it as it is, refresh the
                                Compose file or binary from the release and keep the env (default), or start fresh (backs up)
  --public-url URL              the address people type in the browser (default http://<this host>:8080, or :7878 for a server;
                                https://<site> when Caddy is used); alone it means plain HTTP at that address
  --caddy, --no-caddy           web app (Docker): put a caddy container (the official image) in front for HTTPS, or not (default: ask,
                                and no without a terminal); needs --site
  --site NAME                   with Caddy: the domain name or address people use, without scheme or port (implies --caddy). A public
                                name gets Let's Encrypt certificates, an address or a private name gets Caddy's own local authority
  --api-url URL                 web: the pyn server the web app talks to (PYN_API_URL); cli: the server to point the command at
  --database-url URL            native: use this PostgreSQL (postgres://...) instead of creating a local database
  --check                       only check the .env and Compose file in DIR (default: the current folder) and exit; the command to run
                                before an upgrade (see scripts/check-env.sh)
  --no-check                    skip the check of the written .env that otherwise runs before the stack starts
  --yes                         never ask: take defaults, and install missing tools without asking
  --no-install                  never install anything; only report what is missing
  --color, --no-color           force colour on, or off (default: on only for a terminal, off with NO_COLOR or TERM=dumb)
  -h, --help                    this text

Re-running on an existing install upgrades it: settings and secrets are kept and only the version moves, after confirming.
Nothing is deleted: files that are replaced are copied to NAME.bak.<timestamp> first.
macOS can run Docker deployments (Docker Desktop needed) and the CLI; native hosting needs Linux with systemd.
EOF
}

c_bold="" c_dim="" c_red="" c_green="" c_yellow="" c_cyan="" c_reset="" e_red="" e_reset="" color_flag=""

# Colour only for a terminal (stdout and stderr judged separately), never with NO_COLOR or TERM=dumb; --color forces it
setup_color() {
  local mode=${PYN_INSTALL_COLOR:-auto} esc=$'\033' on=0 eon=0
  case $color_flag in always | never) mode=$color_flag ;; esac
  case $mode in
    always)
      on=1 eon=1
      if [ -n "${NO_COLOR:-}" ] && [ "$color_flag" != always ]; then on=0 eon=0; fi
      ;;
    never) ;;
    *)
      if [ -z "${NO_COLOR:-}" ] && [ "${TERM:-}" != dumb ]; then
        [ ! -t 1 ] || on=1
        [ ! -t 2 ] || eon=1
      fi
      ;;
  esac
  if [ "$on" -eq 1 ]; then
    c_bold="${esc}[1m" c_dim="${esc}[2m" c_red="${esc}[31m" c_green="${esc}[32m" c_yellow="${esc}[33m" c_cyan="${esc}[36m" c_reset="${esc}[0m"
  fi
  if [ "$eon" -eq 1 ]; then e_red="${esc}[31m" e_reset="${esc}[0m"; fi
}

say() { echo "${c_dim}pyn-install:${c_reset} $*"; }
ok() { echo "${c_dim}pyn-install:${c_reset} ${c_green}$*${c_reset}"; }
warn() { echo "${c_dim}pyn-install:${c_reset} ${c_yellow}warning: $*${c_reset}"; }
step() { echo "${c_bold}==> $*${c_reset}"; }
die() { echo "${e_red}pyn-install: $*${e_reset}" >&2; exit 1; }

# Prints the failure block for a step: what ran, its exit status and the captured output
step_failed() { # step_failed LABEL STATUS LOGFILE cmd...
  local label=$1 rc=$2 log=$3
  shift 3
  {
    echo "${e_red}pyn-install: failed: $label${e_reset}"
    echo "  command: $*"
    echo "  exit status: $rc"
    if [ -s "$log" ]; then
      echo "  output (last 40 lines):"
      tail -n 40 "$log" | sed 's/^/    /'
    fi
  } >&2
}

# run_step LABEL cmd...: output is captured and shown only when the command fails
run_step() {
  local label=$1 log rc=0
  shift
  log=$(mktemp "$tmp/step.XXXXXX")
  "$@" >"$log" 2>&1 </dev/null || rc=$?
  [ "$rc" -eq 0 ] || { step_failed "$label" "$rc" "$log" "$@"; return 1; }
}

# run_val LABEL cmd...: like run_step, but standard output is the result and only standard error is captured
run_val() {
  local label=$1 log rc=0
  shift
  log=$(mktemp "$tmp/step.XXXXXX")
  "$@" 2>"$log" </dev/null || rc=$?
  [ "$rc" -eq 0 ] || { step_failed "$label" "$rc" "$log" "$@"; return 1; }
}

# run_stream LABEL cmd...: live output as an indented dim block under a step header
run_stream() {
  local label=$1 rc=0
  shift
  step "$label"
  if "$@" 2>&1 </dev/null | sed "s/^/    ${c_dim}/; s/\$/${c_reset}/"; then :; else rc=${PIPESTATUS[0]}; fi
  [ "$rc" -eq 0 ] || {
    { echo "${e_red}pyn-install: failed: $label${e_reset}"; echo "  command: $*"; echo "  exit status: $rc"; } >&2
    return 1
  }
}

# try_quiet cmd...: for failures the script expects and handles itself; prints nothing
try_quiet() { "$@" >/dev/null 2>&1 </dev/null; }

cleanup() { [ -z "$tmp" ] || rm -rf "$tmp"; }
trap cleanup EXIT
tmp=$(mktemp -d)

while [ $# -gt 0 ]; do
  case $1 in
    --shape) shape=${2:?--shape needs a value}; shift 2 ;;
    --method) method=${2:?--method needs a value}; shift 2 ;;
    --env-file) env_file=${2:?--env-file needs a value}; shift 2 ;;
    --reuse) reuse=${2:?--reuse needs a value}; shift 2 ;;
    --version) version_in=${2:?--version needs a value}; shift 2 ;;
    --web-version) web_version_in=${2:?--web-version needs a value}; shift 2 ;;
    --dir) dir=${2:?--dir needs a value}; shift 2 ;;
    --dir=*) dir=${1#--dir=}; [ -n "$dir" ] || die "--dir needs a value"; shift ;;
    --env-file=*) env_file=${1#--env-file=}; [ -n "$env_file" ] || die "--env-file needs a value"; shift ;;
    --public-url) public_url=${2:?--public-url needs a value}; shift 2 ;;
    --site) site=${2:?--site needs a value}; shift 2 ;;
    --caddy) caddy=yes; shift ;;
    --no-caddy) caddy=no; shift ;;
    --api-url) api_url=${2:?--api-url needs a value}; shift 2 ;;
    --database-url) database_url=${2:?--database-url needs a value}; shift 2 ;;
    --check) check_only=1; shift ;;
    --no-check) no_check=1; shift ;;
    --yes | -y) yes=1; shift ;;
    --no-install) no_install=1; shift ;;
    --color) color_flag=always; shift ;;
    --no-color) color_flag=never; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
  esac
done

public_url_flag=$public_url

# Prompts

open_terminal() {
  local src=${PYN_INSTALL_TTY:-/dev/tty}
  [ "$yes" -eq 0 ] || return 0
  if ( : <"$src" ) 2>/dev/null; then
    exec 3<"$src"
    interactive=1
  fi
}

read_answer() {
  local line
  IFS= read -r -u 3 line || die "input ended while waiting for: $1"
  printf '%s' "$line" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//'
}

# ask VAR label default flag: keeps a value already given by flag
ask() {
  local var=$1 label=$2 def=${3:-} flag=${4:-} ans
  [ -z "${!var}" ] || return 0
  if [ "$interactive" -eq 0 ]; then
    [ -n "$def" ] || die "$label is required: pass $flag"
    printf -v "$var" '%s' "$def"
    return 0
  fi
  while :; do
    if [ -n "$def" ]; then printf '%s [%s]: ' "${c_cyan}$label${c_reset}" "${c_green}$def${c_reset}"; else printf '%s: ' "${c_cyan}$label${c_reset}"; fi
    ans=$(read_answer "$label")
    [ -n "$ans" ] || ans=$def
    if [ -n "$ans" ]; then printf -v "$var" '%s' "$ans"; return 0; fi
  done
}

# menu VAR title default flag "value|text"...
menu() {
  local var=$1 title=$2 def=$3 flag=$4 opt i ans v
  shift 4
  [ -z "${!var}" ] || return 0
  if [ "$interactive" -eq 0 ]; then
    [ -n "$def" ] || die "$title is required: pass $flag"
    printf -v "$var" '%s' "$def"
    return 0
  fi
  echo "${c_bold}${c_cyan}$title${c_reset}"
  i=1
  for opt in "$@"; do
    v=${opt%%|*}
    if [ "$v" = "$def" ]; then echo "  $i) ${opt#*|} ${c_green}(default)${c_reset}"; else echo "  $i) ${opt#*|}"; fi
    i=$((i + 1))
  done
  while :; do
    printf '%s ' "${c_cyan}Choice:${c_reset}"
    ans=$(read_answer "$title")
    [ -n "$ans" ] || ans=$def
    i=1
    for opt in "$@"; do
      v=${opt%%|*}
      if [ "$ans" = "$v" ] || [ "$ans" = "$i" ]; then printf -v "$var" '%s' "$v"; return 0; fi
      i=$((i + 1))
    done
    echo "${c_yellow}Enter a number or one of the names above.${c_reset}"
  done
}

# confirm question default(y|n): --yes accepts the default, no terminal takes it too
confirm() {
  local ans
  [ "$interactive" -eq 1 ] || { [ "$2" = y ]; return; }
  while :; do
    printf '%s [%s]: ' "${c_cyan}$1${c_reset}" "${c_green}$([ "$2" = y ] && echo Y/n || echo y/N)${c_reset}"
    ans=$(read_answer "$1")
    case $ans in
      "") [ "$2" = y ]; return ;;
      y | Y | yes | YES) return 0 ;;
      n | N | no | NO) return 1 ;;
    esac
  done
}

# Files and settings

ask_optional() { # ask_optional VAR label flag [default]: Enter takes the default, or none when there is none; "none" skips
  local var=$1 label=$2 def=${4:-} ans
  [ -z "${!var}" ] || return 0
  [ "$interactive" -eq 1 ] || return 0
  if [ -n "$def" ]; then printf '%s [%s] (type none to skip): ' "${c_cyan}$label${c_reset}" "${c_green}$def${c_reset}"; else printf '%s (Enter for none): ' "${c_cyan}$label${c_reset}"; fi
  ans=$(read_answer "$label")
  [ -n "$ans" ] || ans=$def
  [ "$ans" != none ] || ans=""
  printf -v "$var" '%s' "$ans"
}

# Why a folder is a poor place for a deployment (empty when it is fine)
guard_reason() {
  local home
  home=$(cd "${HOME:-/}" 2>/dev/null && pwd -P) || home=""
  if [ "$1" = / ] || [ "$1" = "$home" ]; then echo "this is $1 itself, not a place to put a deployment"
  elif [ -e "$1/Cargo.toml" ] || [ -e "$1/.git" ]; then echo "$1 looks like a source checkout (Cargo.toml or .git)"
  fi
}

# The folder the script was started in is the default deployment folder, unless it is a place to avoid
pick_default_dir() {
  start_dir=$(pwd -P)
  dir_default=$start_dir
  dir_warn=$(guard_reason "$start_dir")
  if [ -n "$dir_warn" ]; then dir_default="${start_dir%/}/pyn"; fi
}

# normalize_path VALUE LABEL: an absolute path from ~, ~/x, ., ./x, ../x or a bare name; the path need not exist
normalize_path() {
  local p=$1 label=$2 user rest home anc tail="" part IFS
  local -a out=()
  [ -n "$p" ] || die "$label must not be empty"
  case $p in
    "~") p=${HOME:-} ;;
    "~/"*) p=${HOME:-}/${p#"~/"} ;;
    "~"*)
      user=${p#"~"}
      user=${user%%/*}
      rest=${p#"~$user"}
      [[ $user =~ ^[A-Za-z0-9._-]+$ ]] || die "cannot expand '~$user' in $label; use a full path"
      home=$(getent passwd "$user" 2>/dev/null | cut -d: -f6) || home=""
      [ -n "$home" ] || die "cannot expand '~$user' in $label (unknown user, or no getent); use a full path"
      p=$home$rest
      ;;
  esac
  case $p in /*) ;; *) p=$start_dir/$p ;; esac
  IFS=/
  set -f
  for part in $p; do
    case $part in
      "" | .) ;;
      ..) [ "${#out[@]}" -eq 0 ] || unset "out[$((${#out[@]} - 1))]" ;;
      *) out+=("$part") ;;
    esac
  done
  set +f
  p=/
  if [ "${#out[@]}" -gt 0 ]; then p="/${out[*]}"; fi
  IFS=$' \t\n'
  anc=$p
  while [ ! -d "$anc" ]; do
    tail="/${anc##*/}$tail"
    anc=${anc%/*}
    [ -n "$anc" ] || anc=/
  done
  anc=$(cd "$anc" && pwd -P)
  [ "$anc" != / ] || anc=""
  p=$anc$tail
  echo "${p:-/}"
}

timestamp() { date +%Y%m%d%H%M%S; }

backup_file() { # copies FILE to FILE.bak.<timestamp>, owner-only
  local b n=0
  b="$1.bak.$(timestamp)"
  while [ -e "$b" ]; do n=$((n + 1)); b="$1.bak.$(timestamp).$n"; done
  ( umask 077; cp "$1" "$b" )
  say "backed up $1 as $b"
}

file_mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

# Warns about a world-readable env file; fixes it only when owned, or when asked and agreed
check_env_perms() {
  local mode last
  mode=$(file_mode "$1") || return 0
  last=${mode#"${mode%?}"}
  case $last in 4 | 5 | 6 | 7) ;; *) return 0 ;; esac
  warn "$1 is readable by everyone (mode $mode) and holds secrets"
  if [ -O "$1" ]; then
    chmod 600 "$1"
    say "set $1 to mode 600"
  elif confirm "Run chmod 600 on $1 (not owned by you)?" n; then
    chmod 600 "$1"
  else
    say "left $1 as it is; run: chmod 600 $1"
  fi
}

fill_key() { # fill_key FILE KEY VALUE: only when the key is missing or empty
  [ -n "$(get_env "$1" "$2")" ] || [ -z "$3" ] || set_env "$1" "$2" "$3"
}

check_required() { # check_required FILE KEY...: stops, naming the keys still missing
  local f=$1 k missing=""
  shift
  for k in "$@"; do [ -n "$(get_env "$f" "$k")" ] || missing="$missing $k"; done
  [ -z "$missing" ] || die "$f is missing:$missing; set them and re-run (nothing was started)"
}

set_env() { # set_env FILE KEY VALUE: replaces the active line, else the first commented one, else appends
  local f=$1 t="$1.tmp"
  K=$2 V=$3 awk '
    BEGIN { k = ENVIRON["K"]; v = ENVIRON["V"] }
    { line[NR] = $0; if (index($0, k "=") == 1) active = 1 }
    END {
      for (i = 1; i <= NR; i++) {
        l = line[i]
        if (index(l, k "=") == 1) { print k "=" v; continue }
        s = l; sub(/^#[ ]*/, "", s)
        if (!active && !done && index(s, k "=") == 1) { print k "=" v; done = 1; continue }
        print l
      }
      if (!active && !done) print k "=" v
    }' "$f" >"$t"
  cat "$t" >"$f"
  rm -f "$t"
}

get_env() { # last active KEY=value, outer quotes and trailing blanks dropped
  local v
  v=$(sed -n "s/^$2=//p" "$1" 2>/dev/null | tail -n1 | tr -d '\r' | sed "s/[[:space:]]*\$//; s/^\"\(.*\)\"\$/\1/; s/^'\(.*\)'\$/\1/" || true)
  printf '%s' "$v"
}

unset_env() { # unset_env FILE KEY: drops the active line
  local t="$1.tmp"
  grep -v "^$2=" "$1" >"$t" || true
  cat "$t" >"$1"
  rm -f "$t"
}

pin_version() { # pin_version FILE KEY TAG: sets an image tag, asking before it moves an existing one
  local old
  old=$(get_env "$1" "$2")
  if [ -z "$old" ]; then
    set_env "$1" "$2" "$3"
    say "wrote $1 (mode 600); $2 $3"
  elif [ "$old" = "$3" ]; then
    say "keeping $1; $2 is already $3"
  elif [ "$reuse" = use ]; then
    say "keeping $1 as it is; $2 stays $old"
  elif confirm "Move $2 in $1 from $old to $3?" y; then
    set_env "$1" "$2" "$3"
    say "upgrade: keeping $1, $2 $old -> $3"
  else
    say "keeping $1; $2 stays $old"
  fi
}

fill_secret() { # fill_secret FILE KEY BYTES: only when the value is empty
  local v
  [ -n "$(get_env "$1" "$2")" ] || { v=$(rand_hex "$3"); set_env "$1" "$2" "$v"; }
}

rand_hex() { run_val "generating a secret" openssl rand -hex "$1"; }

sha256_of() {
  local sum
  if command -v sha256sum >/dev/null 2>&1; then sum=$(run_val "checksum" sha256sum "$1"); else sum=$(run_val "checksum" shasum -a 256 "$1"); fi
  echo "${sum%% *}"
}

default_host() {
  local h
  h=$(hostname -I 2>/dev/null | awk '{print $1}') || true
  [ -n "$h" ] || h=$(hostname 2>/dev/null) || true
  echo "${h:-localhost}"
}

is_local_url() {
  [[ $1 =~ ^http://(localhost|127(\.[0-9]{1,3}){3}|\[::1\])(:[0-9]+)?(/.*)?$ ]]
}

# Host and tools

detect_os() {
  local kernel f
  kernel=$(uname -s)
  arch=$(uname -m)
  case $kernel in
    Linux)
      f=${PYN_INSTALL_OS_RELEASE:-/etc/os-release}
      os_id=linux
      if [ -r "$f" ]; then os_id=$(sed -n 's/^ID=//p' "$f" | head -n1 | tr -d '"'); fi
      if is_debian; then
        os_kind=debian
        say "host: Linux ($os_id); missing packages and Docker can be installed for you"
      else
        os_kind=linux
        say "host: Linux (${os_id:-unknown}); everything works when the tools are present, nothing is installed for you"
      fi
      ;;
    Darwin)
      os_kind=darwin
      say "host: macOS. Hosting a server natively is not supported here (macOS has no systemd)."
      say "Offered: Docker deployments if 'docker compose' works (Docker Desktop), and the pyn command on Apple silicon."
      ;;
    MINGW* | MSYS* | CYGWIN*) die "Windows shells ($kernel) are not supported; use WSL2 with Ubuntu, or a Linux host (the pyn command alone has a Windows download, pyn-cli-<tag>-windows-x86_64.zip)" ;;
    *) die "$kernel is not supported; releases cover Linux (x86_64, arm64) and macOS (arm64, the pyn command only)" ;;
  esac
}

# On macOS only Docker deployments and the CLI work; says why anything else is refused
darwin_guard() {
  [ "$os_kind" = darwin ] || return 0
  if [ "$shape" = cli ]; then
    [ "$arch" = arm64 ] || die "there is no pyn command build for Intel Macs yet (Apple silicon only)"
    return 0
  fi
  [ "$method" != native ] || die "hosting natively is not supported on macOS (no systemd); use --method docker with Docker Desktop, or --shape cli"
  have_tool compose || die "a server or web app on macOS needs Docker: install Docker Desktop, start it, and re-run (this script does not install it)"
}

is_debian() {
  local f=${PYN_INSTALL_OS_RELEASE:-/etc/os-release}
  [ -r "$f" ] && command -v apt-get >/dev/null 2>&1 && grep -Eq '^(ID|ID_LIKE)=.*(debian|ubuntu)' "$f"
}

as_root() {
  if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi
}

have_postgres() {
  command -v psql >/dev/null 2>&1 || return 1
  systemctl is-active --quiet postgresql 2>/dev/null || { command -v pg_isready >/dev/null 2>&1 && pg_isready -q; }
}

have_tool() {
  case $1 in
    sha256) command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 ;;
    compose) docker compose version >/dev/null 2>&1 ;;
    postgres) have_postgres ;;
    *) command -v "$1" >/dev/null 2>&1 ;;
  esac
}

tool_label() {
  case $1 in
    sha256) echo "sha256sum (or shasum)" ;;
    compose) echo "docker compose plugin" ;;
    postgres) echo "PostgreSQL server and psql, running" ;;
    *) echo "$1" ;;
  esac
}

# A local database is needed when no URL was given and the env file does not already name one
needs_local_db() {
  [ -z "$database_url" ] || return 1
  [ "$reuse" != fresh ] || return 0
  [ -z "$(get_env "$root$native_env" PYN_DATABASE_URL)" ]
}

needed_tools() {
  local t="curl"
  case $method in
    docker)
      [ "$shape" = web ] || t="$t openssl"
      t="$t docker compose"
      ;;
    native)
      t="$t tar sha256"
      if [ "$shape" != cli ]; then
        t="$t openssl systemctl"
        needs_local_db && t="$t postgres"
      fi
      ;;
  esac
  echo "$t"
}

check_tools() {
  local t missing="" label
  echo "${c_bold}Checking this host:${c_reset}"
  for t in $(needed_tools); do
    label=$(tool_label "$t")
    if have_tool "$t"; then
      echo "  ${c_green}ok${c_reset}       $label"
    else
      echo "  ${c_red}missing${c_reset}  $label"
      missing="$missing $t"
    fi
  done
  [ -z "$missing" ] || install_missing "${missing# }"
}

stop_missing() { # stop_missing "<tools>" reason
  local t
  {
    echo "pyn-install: these must be installed first ($2):"
    for t in $1; do echo "  - $(tool_label "$t")"; done
    if [ "$os_kind" = darwin ]; then
      echo "On macOS install Docker Desktop (https://docs.docker.com/desktop/setup/install/mac-install/), start it, then re-run."
    else
      echo "On Ubuntu or Debian: apt-get install curl tar coreutils openssl postgresql; Docker: https://docs.docker.com/engine/install/"
    fi
  } >&2
  exit 1
}

apt_install() {
  as_root apt-get update -qq && as_root apt-get install -y -qq "$@"
}

install_missing() {
  local missing=$1 t pkgs="" docker=0 why=""
  for t in $missing; do
    case $t in
      curl) pkgs="$pkgs curl ca-certificates" ;;
      tar) pkgs="$pkgs tar" ;;
      sha256) pkgs="$pkgs coreutils" ;;
      openssl) pkgs="$pkgs openssl" ;;
      postgres) pkgs="$pkgs postgresql" ;;
      docker | compose) docker=1 ;;
      systemctl) why="systemd is not available, which the native method needs" ;;
    esac
  done
  if [ -n "$why" ]; then stop_missing "$missing" "$why"; fi
  if [ "$no_install" -eq 1 ]; then why="--no-install"
  elif [ "$os_kind" = darwin ]; then why="nothing is installed for you on macOS"
  elif ! is_debian; then why="this host is not Ubuntu or Debian, so nothing is installed for you"
  elif [ "$(id -u)" -ne 0 ] && ! command -v sudo >/dev/null 2>&1; then why="run as root or with sudo so packages can be installed"
  elif [ "$interactive" -eq 0 ] && [ "$yes" -eq 0 ]; then why="no terminal to ask on; pass --yes to install"
  fi
  [ -z "$why" ] || stop_missing "$missing" "$why"
  confirm "Install the missing tools now?" y || stop_missing "$missing" "installation declined"
  if [ -n "$pkgs" ]; then
    # shellcheck disable=SC2086
    run_stream "Installing packages:$pkgs" apt_install $pkgs
  fi
  if [ "$docker" -eq 1 ]; then
    say "in an LXC container, Docker needs security.nesting=true on the container"
    run_step "downloading https://get.docker.com" curl -fsSL https://get.docker.com -o "$tmp/get-docker.sh"
    run_stream "Installing Docker (get.docker.com)" as_root sh "$tmp/get-docker.sh"
  fi
  for t in $missing; do
    have_tool "$t" || die "$(tool_label "$t") is still missing after the install"
  done
}

# Releases

api_get() { # api_get PATH: saves the answer in $tmp/api.json and prints 200 or 404; stops on anything else
  local code
  code=$(curl -sSL -H 'Accept: application/vnd.github+json' -o "$tmp/api.json" -w '%{http_code}' \
    "https://api.github.com/repos/${api_repo:-$repo}/$1" 2>"$tmp/curl.err" </dev/null) || code=000
  code=${code: -3}
  case $code in
    200 | 404) echo "$code" ;;
    403 | 429) die "GitHub's release API refused the request (rate limit: 60 an hour without a token); try again later" ;;
    000) die "could not reach api.github.com; check the network connection" ;;
    *) die "GitHub's release API answered HTTP $code" ;;
  esac
}

api_tags() { # api_tags COUNT: tag names, newest first
  local code
  code=$(api_get "releases?per_page=$1")
  [ "$code" = 200 ] || die "GitHub's release API found no releases"
  grep -o '"tag_name": *"[^"]*"' "$tmp/api.json" | sed 's/.*"\([^"]*\)"$/\1/'
}

latest_release() { # the tag GitHub marks as Latest; empty when there is no release
  local code
  code=$(api_get releases/latest)
  [ "$code" != 200 ] || grep -o '"tag_name": *"[^"]*"' "$tmp/api.json" | head -n1 | sed 's/.*"\([^"]*\)"$/\1/'
}

match_tag() { # match_tag INPUT: a full tag, or a bare version mapped to its release tag
  local want=${1#v} t tags
  [[ $want =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?$ ]] || die "'$1' is not a version: use a tag like v0.1.2-alpha or a version like 0.1.2"
  tags=$(api_tags 100)
  for t in $tags; do
    if [ "${t#v}" = "$want" ]; then echo "$t"; return 0; fi
  done
  for t in $tags; do
    case ${t#v} in "$want"-*) echo "$t"; return 0 ;; esac
  done
  die "no release matches '$1'; see https://github.com/$repo/releases"
}

resolve_version() {
  local latest choice=""
  step "Resolving the release"
  if [ -n "$version_in" ]; then
    tag=$(match_tag "$version_in")
  else
    latest=$(latest_release)
    [ -n "$latest" ] || die "GitHub lists no releases for $repo"
    menu choice "Which release?" latest --version "latest|Latest release ($latest)" "tag|A specific tag or version"
    case $choice in
      latest) tag=$latest ;;
      tag)
        ask version_in "Tag (v0.1.2-alpha) or version (0.1.2)" "" --version
        tag=$(match_tag "$version_in")
        ;;
    esac
  fi
  [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?$ ]] || die "unexpected release tag '$tag'"
  ver=${tag#v}
  ver=${ver%%-*}
  say "resolved release: $tag (image tag v$ver)"
}

ver_lt() { # ver_lt A B: A is older than B (X.Y.Z)
  local IFS=. i x y a b
  read -ra a <<<"$1"
  read -ra b <<<"$2"
  for i in 0 1 2; do
    x=${a[i]:-0} y=${b[i]:-0}
    [ "$x" -eq "$y" ] || { [ "$x" -lt "$y" ]; return; }
  done
  return 1
}

web_tags() { # pyn-web release tags, newest first; empty when the list cannot be read
  local code
  code=$(curl -sSL -H 'Accept: application/vnd.github+json' -o "$tmp/web.json" -w '%{http_code}' \
    "https://api.github.com/repos/avalon-initiative/pyn-web/releases?per_page=100" 2>/dev/null </dev/null) || return 0
  [ "${code: -3}" = 200 ] || return 0
  grep -o '"tag_name": *"[^"]*"' "$tmp/web.json" | sed 's/.*"\([^"]*\)"$/\1/'
}

# The oldest server a pyn-web release needs: X.Y.Z, "none" when it declares none (404), failure when unreadable
web_min() {
  local code m
  code=$(curl -sSL -o "$tmp/min.json" -w '%{http_code}' \
    "https://raw.githubusercontent.com/avalon-initiative/pyn-web/$1/min-server.json" 2>/dev/null </dev/null) || return 1
  case ${code: -3} in
    404) echo none ;;
    200)
      m=$(sed -n 's/.*"min_server"[[:space:]]*:[[:space:]]*"\([0-9][0-9.]*\)".*/\1/p' "$tmp/min.json" | head -n1)
      echo "${m:-none}"
      ;;
    *) return 1 ;;
  esac
}

# Sets web_ver (X.Y.Z): the newest pyn-web release that works with the chosen server, or --web-version, or a prompted choice
resolve_web_version() {
  local tags wtag="" t m pick="" choice="" newest="" known="" unreadable=0 pair=1
  step "Resolving the web app release"
  [ "$shape" != web ] || pair=0
  tags=$(web_tags)
  if [ -z "$web_version_in" ]; then
    if [ -z "$tags" ]; then
      newest=$(api_repo=avalon-initiative/pyn-web latest_release)
      [ -n "$newest" ] || die "GitHub lists no pyn-web releases; pass --web-version"
      pick=$newest unreadable=1
    elif [ "$pair" -eq 0 ]; then
      pick=${tags%%$'\n'*}
    else
      for t in $tags; do
        [ -n "$newest" ] || newest=$t
        if ! m=$(web_min "$t"); then unreadable=1; break; fi
        if [ "$m" = none ] || ! ver_lt "$ver" "$m"; then pick=$t; break; fi
      done
      if [ "$unreadable" -eq 1 ]; then pick=$newest
      elif [ -z "$pick" ]; then pick=$newest known=none
      fi
    fi
    if [ "$pair" -eq 1 ]; then
      menu choice "Which pyn-web release?" compat --web-version "compat|Latest compatible release ($pick)" "tag|A specific tag or version"
    else
      menu choice "Which pyn-web release?" compat --web-version "compat|Latest release ($pick)" "tag|A specific tag or version"
    fi
    case $choice in
      compat) wtag=$pick ;;
      tag) ask web_version_in "pyn-web tag (v0.1.3-alpha) or version (0.1.3)" "" --web-version ;;
    esac
  fi
  if [ -n "$web_version_in" ]; then
    wtag=${web_version_in#v}
    [[ $wtag =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._-]+)?$ ]] || die "'$wtag' is not a pyn-web version: use a tag like v0.1.3-alpha or a version like 0.1.3"
    [ -n "$tags" ] || tags=$(web_tags)
    for t in $tags; do
      if [ "${t#v}" = "$wtag" ]; then wtag=$t; break; fi
      case ${t#v} in "$wtag"-*) wtag=$t; break ;; esac
    done
    [ "${wtag#v}" != "$wtag" ] || wtag=v$wtag
    web_ver=${wtag#v}
    web_ver=${web_ver%%-*}
    say "pyn-web v$web_ver (chosen by you)"
  else
    web_ver=${wtag#v}
    web_ver=${web_ver%%-*}
    if [ "$unreadable" -eq 1 ]; then
      say "pyn-web v$web_ver (the latest web release: the compatibility information could not be read)"
    elif [ "$pair" -eq 0 ]; then
      say "pyn-web v$web_ver (the latest web release, for a server running elsewhere)"
    elif [ "$known" = none ]; then
      say "pyn-web v$web_ver (the latest web release: none declares support for server $ver)"
    else
      say "pyn-web v$web_ver (the newest web release that works with server $ver)"
    fi
  fi
  if m=$(web_min "$wtag") && [ "$m" != none ]; then
    if [ "$pair" -eq 0 ]; then
      say "pyn-web v$web_ver needs a server at $m or newer"
    elif ver_lt "$ver" "$m"; then
      warn "pyn-web v$web_ver needs a server at $m or newer, and this is server $ver: the web app may not work with it"
      [ "$interactive" -eq 0 ] || confirm "Use it anyway?" n || die "stopped; nothing was changed"
    fi
  fi
}

# Downloads and checksums

fetch() { run_step "downloading $1" curl -fsSL -o "$2" "$1"; }

platform_for() { # platform_for shape
  local os arch
  os=$(uname -s) arch=$(uname -m)
  case "$os $arch" in
    "Linux x86_64" | "Linux amd64") echo linux-x86_64 ;;
    "Linux aarch64" | "Linux arm64") echo linux-arm64 ;;
    "Darwin x86_64") die "there is no pyn command build for Intel Macs yet (Apple silicon only)" ;;
    "Darwin arm64")
      [ "$1" = cli ] || die "the native server has no macOS build; use Docker, or run it on Linux"
      echo macos-arm64
      ;;
    *) die "no release binaries for $os $arch (Linux x86_64 and arm64; macOS arm64 for the CLI)" ;;
  esac
}

# fetch_verified KIND: downloads the archive and SHA256SUMS into $tmp, checks the sum, prints the extracted directory
fetch_verified() {
  local kind=$1 name base want got
  name="pyn-$kind-$tag-$platform"
  base="https://github.com/$repo/releases/download/$tag"
  mkdir -p "$tmp/dl"
  say "downloading $name.tar.gz" >&2
  fetch "$base/$name.tar.gz" "$tmp/dl/$name.tar.gz"
  fetch "$base/SHA256SUMS" "$tmp/dl/SHA256SUMS"
  want=$(awk -v f="$name.tar.gz" '$2 == f || $2 == "*" f { print $1 }' "$tmp/dl/SHA256SUMS" | head -n1)
  [ -n "$want" ] || die "SHA256SUMS has no entry for $name.tar.gz; nothing was installed"
  got=$(sha256_of "$tmp/dl/$name.tar.gz")
  [ "$got" = "$want" ] || die "checksum mismatch for $name.tar.gz (expected $want, got $got); nothing was installed"
  ok "checksum verified" >&2
  run_step "unpacking $name.tar.gz" tar -xzf "$tmp/dl/$name.tar.gz" -C "$tmp/dl"
  [ -d "$tmp/dl/$name" ] || die "unexpected archive layout in $name.tar.gz"
  echo "$tmp/dl/$name"
}

install_binary() { # install_binary SRC DEST
  run_step "installing $2" install -m 0755 "$1" "$2.new"
  run_step "installing $2" mv -f "$2.new" "$2"
}

wait_health() {
  local i=0 max=${PYN_INSTALL_HEALTH_TRIES:-60}
  until try_quiet curl -fsS -o /dev/null "http://127.0.0.1:$1/healthz"; do
    i=$((i + 1))
    [ "$i" -lt "$max" ] || return 1
    sleep "${PYN_INSTALL_POLL:-1}"
  done
}

token_block() { grep -A3 "one-time setup token" | tail -n 4 || true; }

# Caddy

# ip, private or public: decides the certificate kind (public names get a public authority, the rest a local one)
site_kind() {
  local n=${1,,}
  n=${n%.}
  case $n in
    \[*\] | *:*) echo ip; return ;;
    *[!0-9.]*) ;;
    *.*.*.*) echo ip; return ;;
  esac
  case $n in
    *.lan | *.local | *.home.arpa | *.internal | *.test | *.localhost) echo private ;;
    *.*) echo public ;;
    *) echo private ;;
  esac
}

valid_site() { [[ $1 =~ ^(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9]([A-Za-z0-9.-]*[A-Za-z0-9])?)$ ]]; }

# Sets caddy (yes or no) from the flags, the answers and an existing install; for yes also site, cert and public_url. Docker web app only.
caddy_flow() {
  local kind="" derived=""
  if [ "$caddy" = no ] && [ -n "$site" ]; then die "--site needs Caddy; drop --no-caddy"; fi
  if [ -z "$caddy" ] && [ -z "$site" ] && [ -z "$public_url" ]; then
    if confirm "Put Caddy in front for HTTPS? (adds a caddy container on the official image)" n; then caddy=yes; else caddy=no; fi
  fi
  if [ -z "$caddy" ] && [ -n "$site" ]; then caddy=yes; fi
  if [ "$caddy" != yes ]; then
    caddy=no
    [ "$reuse" = fresh ] || ! has_caddy_profile "$dir/.env" || say "this install already runs Caddy; it is left as it is (remove COMPOSE_PROFILES=caddy from .env to stop using it)"
    return 0
  fi

  ask site "Domain name or address people use (no scheme or port, for example pyn.example.com)" "" --site
  site=${site%/}
  valid_site "$site" || die "--site is a host name or IP address only, with no scheme, port or path: $site"
  kind=$(site_kind "$site")
  if [ "$kind" = public ]; then
    cert=auto
    say "Certificates: $site is a public name, so Caddy gets them from Let's Encrypt on its own and renews them."
    warn "ports 80 and 443 of this host must be reachable from the internet, and $site must point here; this script cannot check that"
  else
    cert=internal
    say "Certificates: $site is an address or a private name, so Caddy signs them with its own local authority, and each device trusts its root certificate once."
    if [ "$kind" = ip ]; then
      warn "passkeys need a host name over https (the web standard does not allow an IP address), so with $site people sign in with a password; a name such as pyn.lan enables passkeys"
    fi
  fi
  derived=https://$site
  if [ -z "$public_url_flag" ]; then
    public_url=$derived
  elif [ "${public_url%/}" != "$derived" ]; then
    warn "--public-url ${public_url%/} differs from https://$site; sign-in, cookies and passkeys follow --public-url"
  fi
}

port_busy() { ( exec 4<>"/dev/tcp/${PYN_INSTALL_PROBE_HOST:-127.0.0.1}/$1" ) 2>/dev/null; }

has_caddy_profile() { case ",$(get_env "$1" COMPOSE_PROFILES)," in *,caddy,*) return 0 ;; *) return 1 ;; esac; }

# Caddy needs 80 (the redirect and the public challenge) and 443 on this host; an install that already holds them is not a conflict
check_ports() {
  local p busy=""
  [ "$caddy" = yes ] || return 0
  if [ "$reuse" != fresh ] && [ -n "$(get_env "$dir/.env" PYN_SITE)" ] && has_caddy_profile "$dir/.env"; then
    say "ports 80 and 443 are already used by this install"
    return 0
  fi
  for p in ${PYN_INSTALL_PROBE_PORTS:-80 443}; do
    if port_busy "$p"; then busy="$busy $p"; fi
  done
  [ -n "$busy" ] || { say "ports 80 and 443 are free on this host"; return 0; }
  warn "port${busy} already in use on this host, and Caddy needs 80 and 443 (another web server or proxy?)"
  say "stop what uses them, or keep that proxy in front and run without Caddy (docs/deployment/https.md#https)"
  if [ "$interactive" -eq 1 ] && confirm "Continue anyway (the stack will not start until they are free)?" n; then return 0; fi
  die "stopped; nothing was changed"
}

# The certificates and the local root live in caddy-data; without it they would be reissued on every recreate and hit rate limits
check_caddy_volume() {
  [ "$caddy" = yes ] || return 0
  if ! grep -q '^  caddy:' "$1" || ! grep -q 'caddy-data:/data' "$1" || ! grep -q '^  caddy-data:' "$1"; then
    die "$1 has no caddy service with a persistent caddy-data volume, so certificates would be lost on every recreate and renewal limits would bite; refresh it with --reuse refresh (nothing was started)"
  fi
}

write_caddyfile() { # write_caddyfile ENVFILE; tabs, as caddy fmt writes them
  local f="$dir/Caddyfile" sni=${site#[} tlsline upstream="web:8080" transport=""
  if [ -n "$(get_env "$1" PYN_INTERNAL_WEB_TLS)" ]; then
    upstream="https://web:8443"
    transport=$'\n\t\ttransport http {\n\t\t\ttls_trust_pool file /run/pyn-tls/ca.crt\n\t\t\ttls_server_name web\n\t\t}'
  fi
  sni=${sni%]}
  tlsline=$'\n\ttls {\n\t\tprotocols tls1.3\n\t}'
  [ "$cert" != internal ] || tlsline=$'\n\ttls internal {\n\t\tprotocols tls1.3\n\t}'
  if [ -f "$f" ] && [ "$reuse" != fresh ] && grep -qxF "$site {" "$f"; then
    say "keeping the existing Caddyfile (delete it to have it written again)"
    return 0
  fi
  if [ -f "$f" ]; then backup_file "$f"; fi
  cat >"$f" <<CADDY
{
	skip_install_trust
	default_sni $sni
}

$site {$tlsline
	reverse_proxy $upstream {
		flush_interval -1$transport
	}
}
CADDY
  chmod 644 "$f"
  say "wrote $f"
}

write_caddy_env() { # write_caddy_env ENVFILE
  local f=$1 cur
  [ "$caddy" = yes ] || return 0
  write_caddyfile "$f"
  cur=$(get_env "$f" COMPOSE_PROFILES)
  has_caddy_profile "$f" || set_env "$f" COMPOSE_PROFILES "${cur:+$cur,}caddy"
  [ "$(get_env "$f" PYN_SITE)" = "$site" ] || set_env "$f" PYN_SITE "$site"
  cur=$(get_env "$f" PYN_PUBLIC_URL)
  if [ "$derive_url" -eq 1 ]; then
    if [ -n "$cur" ] && [ "$cur" != "$public_url" ]; then unset_env "$f" PYN_PUBLIC_URL; say "PYN_PUBLIC_URL is now https://$site, which Compose derives from PYN_SITE; removed the old line"; fi
  elif [ "$cur" != "$public_url" ]; then
    set_env "$f" PYN_PUBLIC_URL "$public_url"; say "set PYN_PUBLIC_URL $public_url"
  fi
  grep -q '^#* *PYN_CADDY_IMAGE=' "$f" || printf '# PYN_CADDY_IMAGE=\n' >>"$f"
}

# What to do next once the stack is up
caddy_after_up() {
  local root_crt=/data/caddy/pki/authorities/local/root.crt i
  [ "$caddy" = yes ] || return 0
  say "open $public_url (the first request can take a few seconds while a certificate is obtained)"
  say "if https does not answer: cd $dir && docker compose logs caddy"
  if [ "$shape" = web ]; then
    say "the server at $(get_env "$dir/.env" PYN_API_URL) must list this host's address and the caddy container (<PYN_NETWORK_PREFIX, default 10.213.119>.131) in PYN_TRUSTED_PROXY_ADDRESSES; set it there and restart it"
  fi
  if [ "$cert" = internal ]; then
    for i in 1 2 3; do
      if try_quiet compose_in cp "caddy:$root_crt" "$dir/pyn-root.crt" && [ -s "$dir/pyn-root.crt" ]; then break; fi
      sleep 2
    done
    if [ -s "$dir/pyn-root.crt" ]; then
      say "the local authority's root certificate is saved as $dir/pyn-root.crt: trust it once on each device (docs/deployment/https.md#trusting-the-internal-root)"
    else
      say "fetch the local authority's root certificate and trust it once on each device: cd $dir && docker compose cp caddy:$root_crt ./pyn-root.crt"
    fi
  else
    say "renewal is automatic; the certificates live in the caddy-data volume, so never run docker compose down -v"
  fi
}

# Configuration check

# Finds check-env.sh next to this script, else downloads the release's (or main's) copy; sets check_script, empty when unavailable
find_check_script() {
  local here=""
  [ -z "$check_script" ] || return 0
  if [ -f "${BASH_SOURCE[0]:-}" ]; then here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); fi
  if [ -n "$here" ] && [ -f "$here/check-env.sh" ]; then check_script=$here/check-env.sh; return 0; fi
  if try_quiet curl -fsSL -o "$tmp/check-env.sh" "https://raw.githubusercontent.com/$repo/${tag:-main}/scripts/check-env.sh" ||
    try_quiet curl -fsSL -o "$tmp/check-env.sh" "https://raw.githubusercontent.com/$repo/main/scripts/check-env.sh"; then
    check_script=$tmp/check-env.sh
  fi
}

# run_check DIR [options]: stops on problems; a missing script only warns
run_check() {
  local d=$1 color=--no-color
  shift
  [ "$no_check" -eq 0 ] || return 0
  find_check_script
  if [ -z "$check_script" ]; then warn "check-env.sh could not be found or downloaded, so the .env was not checked"; return 0; fi
  [ -z "$c_reset" ] || color=--color
  step "Checking the configuration"
  bash "$check_script" "$color" "$@" "$d" || die "the configuration has problems (above); fix them and re-run (nothing was started), or skip the check with --no-check"
}

# Docker

choose_reuse() { # choose_reuse docker|native: asks what to do with an install that is already there
  if [ "$1" = docker ]; then
    menu reuse "An install already exists in $dir. What now?" refresh --reuse \
      "use|Use the files as they are" \
      "refresh|Refresh the Compose file from the release, keep my env" \
      "fresh|Start fresh (the old files are backed up first, never deleted)"
  else
    menu reuse "An install already exists (env file $native_env). What now?" refresh --reuse \
      "use|Use it as it is (binary, unit and env untouched)" \
      "refresh|Replace the binary with the release, keep my env" \
      "fresh|Start fresh (the env file is backed up first, never deleted)"
  fi
}

# Takes the address answers from an env file that is being reused
preload_from_env() {
  [ -f "$1" ] || return 0
  [ -n "$public_url" ] || public_url=$(get_env "$1" PYN_PUBLIC_URL)
  [ "$shape" != web ] || [ -n "$api_url" ] || api_url=$(get_env "$1" PYN_API_URL)
  if [ -z "$site" ] && [ "$caddy" != no ] && [ "$shape" != server ] && has_caddy_profile "$1"; then site=$(get_env "$1" PYN_SITE); fi
  if [ -z "$public_url" ] && [ -n "$site" ] && [ "$caddy" != no ] && has_caddy_profile "$1"; then public_url=https://$site; fi
}

docker_prepare() {
  local dc="$dir/docker-compose.yml" have=""
  fetch "https://raw.githubusercontent.com/$repo/$tag/deploy/$compose" "$tmp/compose.yml"
  [ ! -f "$dc" ] || have="docker-compose.yml"
  [ ! -f "$dir/.env" ] || have="$have .env"
  if [ -n "$have" ]; then
    say "$dir already holds: $have"
    if [ -f "$dc" ] && ! cmp -s "$dc" "$tmp/compose.yml"; then
      echo "docker-compose.yml differs from the one in $tag (diff -u, first lines):"
      if command -v diff >/dev/null 2>&1; then diff -u "$dc" "$tmp/compose.yml" | head -n 20 || true; fi
    fi
    choose_reuse docker
  else
    reuse=""
  fi
  if [ -n "$env_file" ]; then preload_from_env "$env_file"
  elif [ "$reuse" != fresh ]; then preload_from_env "$dir/.env"
  fi
}

native_prepare() {
  if [ -f "$root$native_env" ]; then choose_reuse native; else reuse=""; fi
  if [ "$reuse" != fresh ]; then preload_from_env "$root$native_env"; fi
}

compose_in() { ( cd "$dir" && docker compose "$@" ); }

docker_flow() {
  local env_path="$dir/.env" dc="$dir/docker-compose.yml" envfile old new_env=1 first_run=1 bind="" base
  case $shape in
    full) envfile=.env.example ;;
    server) envfile=.env.server.example ;;
    web) envfile=.env.web.example ;;
  esac
  mkdir -p "$dir" 2>/dev/null || die "cannot create $dir; run with sudo or pass --dir"
  [ -w "$dir" ] || die "cannot write to $dir; run with sudo or pass --dir"
  base="https://raw.githubusercontent.com/$repo/$tag/deploy"
  [ ! -f "$env_path" ] || first_run=0

  if [ -f "$dc" ] && [ "$reuse" = use ]; then
    say "keeping the existing docker-compose.yml"
  else
    if [ -f "$dc" ] && ! cmp -s "$tmp/compose.yml" "$dc"; then backup_file "$dc"; fi
    cat "$tmp/compose.yml" >"$dc"
  fi
  if [ "$shape" != server ]; then check_caddy_volume "$dc"; fi
  if [ "$caddy" = yes ] && [ "$public_url" = "https://$site" ] && { [ "$shape" = web ] || grep -q 'PYN_SITE:+https' "$dc"; }; then derive_url=1; fi

  if [ -n "$env_file" ]; then
    check_env_perms "$env_file"
    if [ -f "$env_path" ] && ! cmp -s "$env_file" "$env_path"; then backup_file "$env_path"; fi
    ( umask 077; cat "$env_file" >"$env_path" )
    new_env=0
    say "copied $env_file to $env_path"
  elif [ -f "$env_path" ] && [ "$reuse" != fresh ]; then
    new_env=0
    check_env_perms "$env_path"
  else
    if [ -f "$env_path" ]; then
      backup_file "$env_path"
      say "a new .env gets new secrets; an existing database volume keeps the old password, so copy POSTGRES_PASSWORD from the backup if you keep its data"
    fi
    if ! try_quiet curl -fsSL -o "$tmp/env" "$base/$envfile"; then
      say "$envfile is not in release $tag; using the one from main"
      if ! try_quiet curl -fsSL -o "$tmp/env" "https://raw.githubusercontent.com/$repo/main/deploy/$envfile"; then
        say "no $envfile found; starting from an empty .env"
        : >"$tmp/env"
      fi
    fi
    ( umask 077; cat "$tmp/env" >"$env_path" )
  fi
  chmod 600 "$env_path"

  if [ "$shape" != web ]; then
    fill_secret "$env_path" POSTGRES_PASSWORD 24
    fill_secret "$env_path" PYN_SECRET_KEY 32
    [ "$derive_url" -eq 1 ] || fill_key "$env_path" PYN_PUBLIC_URL "$public_url"
  else
    fill_key "$env_path" PYN_API_URL "$api_url"
  fi
  if [ "$new_env" -eq 1 ]; then
    if ! is_local_url "$public_url" && [ "${public_url#https://}" = "$public_url" ]; then bind=0.0.0.0; fi
    case $shape in
      full) [ "$derive_url" -eq 1 ] || set_env "$env_path" PYN_PUBLIC_URL "$public_url"; [ -z "$bind" ] || set_env "$env_path" PYN_WEB_PUBLISH "$bind:8080" ;;
      server) set_env "$env_path" PYN_PUBLIC_URL "$public_url"; [ -z "$bind" ] || set_env "$env_path" PYN_SERVER_PUBLISH "$bind:7878" ;;
      web) set_env "$env_path" PYN_API_URL "$api_url"; [ -z "$bind" ] || set_env "$env_path" PYN_WEB_PUBLISH "$bind:8080" ;;
    esac
  fi

  if [ "$shape" != server ]; then write_caddy_env "$env_path"; fi

  if [ "$shape" != web ]; then pin_version "$env_path" PYN_SERVER_VERSION "v$ver"; fi
  if [ "$shape" != server ]; then
    pin_version "$env_path" PYN_WEB_VERSION "v$web_ver"
  fi

  if [ "$shape" = web ]; then
    check_required "$env_path" PYN_WEB_VERSION PYN_API_URL
  elif [ "$shape" = server ]; then
    check_required "$env_path" PYN_SERVER_VERSION POSTGRES_PASSWORD PYN_SECRET_KEY PYN_PUBLIC_URL
  else
    check_required "$env_path" PYN_SERVER_VERSION PYN_WEB_VERSION POSTGRES_PASSWORD PYN_SECRET_KEY
    [ "$derive_url" -eq 1 ] || check_required "$env_path" PYN_PUBLIC_URL
  fi
  run_check "$dir" --no-ports --shape "$shape"
  run_stream "Pulling the images" compose_in pull || die "the images could not be pulled; see the output above"
  run_stream "Starting the stack" compose_in up --detach --wait ||
    die "the stack did not come up; see: cd $dir && docker compose logs"
  ok "up. Files are in $dir"
  if [ "$shape" != server ]; then caddy_after_up; fi
  if [ "$shape" = web ]; then
    say "add this web address to PYN_ALLOWED_ORIGINS on the server at $(get_env "$env_path" PYN_API_URL), then restart it: $public_url"
  elif [ "$first_run" -eq 1 ]; then
    say "one-time setup token (finish setup in the browser, or run: pyn setup <username>):"
    compose_in logs server 2>&1 | token_block
    say "after setup, add a second administrator (pyn admin grant <user>) so one lost account does not need host recovery"
  fi
}

# Native

native_unit() {
  cat <<EOF
[Unit]
Description=pyn server
After=network-online.target postgresql.service
Wants=network-online.target

[Service]
User=pyn
Group=pyn
EnvironmentFile=$native_env
ExecStart=/usr/local/bin/pyn-server
Restart=on-failure
RestartSec=2
StateDirectory=pyn
StateDirectoryMode=0750
UMask=0077
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
CapabilityBoundingSet=
AmbientCapabilities=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
RestrictNamespaces=true
RestrictSUIDSGID=true
LockPersonality=true
SystemCallArchitectures=native

[Install]
WantedBy=multi-user.target
EOF
}

pg_sql() { printf '%s\n' "$1" | su postgres -c 'psql -v ON_ERROR_STOP=1 -tA'; }

# The password stays in $pg_pw so a failure report never prints it
pg_create_role_and_database() {
  pg_sql "create role pyn login password '$pg_pw'; create database pyn owner pyn;"
}

create_local_database() { # prints the database URL
  local found pg_pw
  found=$(run_val "checking for a pyn role" pg_sql "select 1 from pg_roles where rolname='pyn';")
  [ "$found" != 1 ] || die "a PostgreSQL role named pyn already exists; pass --database-url, or remove it yourself first"
  found=$(run_val "checking for a pyn database" pg_sql "select 1 from pg_database where datname='pyn';")
  [ "$found" != 1 ] || die "a PostgreSQL database named pyn already exists; pass --database-url, or remove it yourself first"
  pg_pw=$(rand_hex 24)
  run_step "creating the pyn role and database" pg_create_role_and_database
  echo "postgres://pyn:$pg_pw@127.0.0.1:5432/pyn"
}

is_loopback_host() {
  local h=${1#[}
  h=${h%]}
  case $h in [Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt] | [Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt]. | ::1 | 0:0:0:0:0:0:0:1) return 0 ;; esac
  [[ ${h#::ffff:} =~ ^127(\.[0-9]{1,3}){3}$ ]]
}

url_decode() { # %XX escapes only
  local v=${1//\\/\\\\}
  printf '%b' "${v//%/\\x}"
}

# Whether the server would not verify the certificate of the database at URL, with the PG* settings in ENV: the rule of
# unverified_remote in crates/pyn-postgres/src/tls.rs, checked against crates/pyn-server/tests/fixtures/database_urls.txt
db_unverified() { # db_unverified URL ENV
  local env=$2 rest=${1#*://} query="" pair val mode host addr socket=0
  mode=$(get_env "$env" PGSSLMODE)
  host=$(get_env "$env" PGHOST)
  addr=$(get_env "$env" PGHOSTADDR)
  case $rest in *\?*) query=${rest#*\?} ;; esac
  rest=${rest%%[/?]*}
  rest=${rest##*@}
  case $rest in \[*) rest=${rest%%]*} ;; *) rest=$(url_decode "${rest%%:*}") ;; esac
  case $rest in "") ;; /*) socket=1 ;; *) host=$rest ;; esac
  while [ -n "$query" ]; do
    pair=${query%%&*}
    case $query in *\&*) query=${query#*&} ;; *) query="" ;; esac
    val=$(url_decode "${pair#*=}")
    case ${pair%%=*} in
      sslmode | ssl-mode) mode=$val ;;
      hostaddr) addr=$val ;;
      host) case $val in /*) socket=1 ;; *) host=$val ;; esac ;;
    esac
  done
  case $host in /*) socket=1 ;; esac
  [ "$socket" -eq 0 ] || return 1
  ! is_loopback_host "${addr:-${host:-localhost}}" || return 1
  case $(printf '%s' "$mode" | tr 'A-Z' 'a-z') in
    verify-ca | verify-full | disable) return 1 ;;
    # Where clear text is allowed, these may fall back to it, so the server does not ask for a certificate
    "" | prefer | allow) [ "$(get_env "$env" PYN_DATABASE_ALLOW_PLAINTEXT)" != true ] ;;
  esac
}

# Releases after 0.4.7 refuse a database on another machine whose certificate is not verified, so say so before installing
check_database_verified() { # check_database_verified TAG: the release that will run
  local env_in="" ver=${1#v} url from="PYN_DATABASE_URL in $native_env"
  [ -n "$ver" ] && ver_lt 0.4.7 "${ver%%-*}" || return 0
  [ "$reuse" = fresh ] || env_in=$root$native_env
  url=$(get_env "$env_in" PYN_DATABASE_URL)
  if [ -z "$url" ]; then url=$database_url from=--database-url; fi
  [ -n "$url" ] && db_unverified "$url" "$env_in" || return 0
  [ "$(get_env "$env_in" PYN_DATABASE_ALLOW_UNVERIFIED)" != true ] || return 0
  die "the database of $from is on another machine and its certificate would not be verified, so pyn-server $1 would refuse to start: use sslmode=verify-full (with sslrootcert for a private authority), or set PYN_DATABASE_ALLOW_UNVERIFIED=true in $native_env; pyn-server was not installed"
}

native_flow() {
  local env_real="$root$native_env" unit="$unit_dir/pyn.service" old="" src="" first_run=1 need_bin=1 addr port
  [ "$(id -u)" -eq 0 ] || die "the native install needs root: re-run with sudo"
  [ ! -f "$env_real" ] || first_run=0
  [ ! -f "$etc_dir/version" ] || old=$(cat "$etc_dir/version")
  if [ -x "$bin_dir/pyn-server" ] && [ "$reuse" = use ]; then
    need_bin=0
    say "using the installed pyn-server ${old:-} as it is"
  elif [ -x "$bin_dir/pyn-server" ] && [ -n "$old" ] && [ "$old" != "$tag" ] && ! confirm "Replace pyn-server $old with $tag?" y; then
    need_bin=0
    tag=$old
    say "keeping pyn-server $old"
  fi
  if [ "$need_bin" -eq 1 ]; then check_database_verified "$tag"; else check_database_verified "$old"; fi
  [ "$need_bin" -eq 0 ] || src=$(fetch_verified server)

  if ! id pyn >/dev/null 2>&1; then
    say "creating the system user pyn"
    run_step "creating the user pyn" useradd --system --user-group --home-dir /var/lib/pyn --no-create-home --shell /usr/sbin/nologin pyn
  fi
  mkdir -p "$bin_dir" "$state_dir" "$etc_dir" "$unit_dir" "$(dirname "$env_real")"
  chmod 0755 "$etc_dir"
  chmod 0750 "$state_dir"
  run_step "setting the owner of $state_dir" chown pyn:pyn "$state_dir"
  [ "$need_bin" -eq 0 ] || install_binary "$src/pyn-server" "$bin_dir/pyn-server"

  if [ -f "$env_real" ] && [ "$reuse" = fresh ]; then
    backup_file "$env_real"
    ( umask 077; : >"$env_real" )
  fi
  if [ -f "$env_real" ]; then
    check_env_perms "$env_real"
    say "keeping the existing $native_env; only missing settings are filled in"
  else
    ( umask 077; : >"$env_real" )
    chmod 600 "$env_real"
  fi
  addr=0.0.0.0:7878
  ! is_local_url "$public_url" || addr=127.0.0.1:7878
  fill_key "$env_real" PYN_ADDR "$addr"
  if [ -z "$(get_env "$env_real" PYN_DATABASE_URL)" ]; then
    [ -n "$database_url" ] || database_url=$(create_local_database)
    set_env "$env_real" PYN_DATABASE_URL "$database_url"
  fi
  fill_secret "$env_real" PYN_SECRET_KEY 32
  fill_key "$env_real" PYN_PUBLIC_URL "$public_url"
  fill_key "$env_real" PYN_DATA_DIR /var/lib/pyn
  check_required "$env_real" PYN_DATABASE_URL PYN_SECRET_KEY PYN_PUBLIC_URL PYN_DATA_DIR
  if [ "$first_run" -eq 1 ]; then say "wrote $env_real (mode 600) with generated secrets"; fi

  if [ ! -f "$unit" ] || ! grep -qxF "EnvironmentFile=$native_env" "$unit"; then
    if [ -f "$unit" ]; then backup_file "$unit"; fi
    native_unit >"$unit"
    say "wrote $unit"
  fi
  [ "$need_bin" -eq 0 ] || echo "$tag" >"$etc_dir/version"
  if [ "$need_bin" -eq 1 ] && [ -n "$old" ] && [ "$old" != "$tag" ]; then say "upgrade: $old -> $tag"; fi

  port=$(get_env "$env_real" PYN_ADDR)
  port=${port##*:}
  run_step "reloading systemd" systemctl daemon-reload
  run_step "enabling the pyn service" systemctl enable pyn
  run_step "starting the pyn service" systemctl restart pyn
  say "waiting for http://127.0.0.1:${port:-7878}/healthz"
  wait_health "${port:-7878}" || die "the server did not become healthy; see: journalctl -u pyn -n 50"
  ok "up (pyn ${tag:-installed}, systemd unit pyn)"
  if [ "$first_run" -eq 1 ]; then
    say "one-time setup token (finish setup with: pyn setup <username>, or in the browser if a web app is attached):"
    journalctl -u pyn --no-pager -o cat 2>&1 | token_block
    say "setup from the pyn command: PYN_SETUP_TOKEN=<token> pyn --server $public_url setup <username> --public-url $public_url"
    say "after setup, add a second administrator (pyn admin grant <user>) so one lost account does not need host recovery"
  fi
}

# CLI

cli_flow() {
  local src dest
  src=$(fetch_verified cli)
  if [ "$(id -u)" -eq 0 ]; then dest=$bin_dir; else dest=$HOME/.local/bin; fi
  mkdir -p "$dest"
  install_binary "$src/pyn" "$dest/pyn"
  ok "installed $dest/pyn ($tag)"
  case ":$PATH:" in *":$dest:"*) ;; *) say "add $dest to your PATH" ;; esac
  say "next: pyn config set --global server ${api_url:-<server-url>}"
  if [[ ${api_url:-} == http://* ]] && ! is_local_url "$api_url"; then
    say "      pyn config set --global allow_plaintext true   (no TLS: only on a network you trust)"
  fi
  say "      pyn login <username>"
}

# Main

explain_web_native() {
  cat <<'EOF'
The web app is Docker-only for now: its proxy configuration ships in the pyn-web image.
Without Docker you could serve the pyn-web build output (npm run build in a pyn-web checkout) with your own web server
that proxies /v1 and /healthz to the server; this script does not set that up.
EOF
}

detect_existing() {
  local c
  if [ -z "$method" ]; then
    if [ -f "$etc_dir/pyn.env" ]; then method_default=native; elif [ -f "${dir:-$dir_default}/.env" ]; then method_default=docker; fi
  fi
  c="${dir:-$dir_default}/docker-compose.yml"
  if [ -z "$shape" ] && [ -f "$c" ]; then
    if grep -q pyn-core "$c" && grep -q pyn-web "$c"; then shape_default=full
    elif grep -q pyn-core "$c"; then shape_default=server
    elif grep -q pyn-web "$c"; then shape_default=web
    fi
  fi
}

choose_database() {
  local choice=""
  needs_local_db || return 0
  menu choice "PostgreSQL for the server: how should the database be set up?" local --database-url \
    "local|Create a role and database on this host, with a generated password" \
    "url|Use an existing PostgreSQL I will give the address of"
  [ "$choice" != url ] || ask database_url "PostgreSQL address (postgres://user:password@host:5432/db)" "" --database-url
}

main() {
  local method_default=docker shape_default=full platform="" tag="" ver="" newshape="" o ok=0 compose="" reason=""
  local shape_opts=() env_default=""
  setup_color
  if [ "$check_only" -eq 1 ]; then
    start_dir=$(pwd -P)
    dir=$(normalize_path "${dir:-.}" "--dir")
    find_check_script
    [ -n "$check_script" ] || die "check-env.sh could not be found or downloaded"
    local color=--no-color
    [ -z "$c_reset" ] || color=--color
    exec bash "$check_script" "$color" "$dir"
  fi
  open_terminal
  pick_default_dir
  [ -z "$dir" ] || dir=$(normalize_path "$dir" "--dir")
  [ -z "$env_file" ] || env_file=$(normalize_path "$env_file" "--env-file")
  detect_os
  case $reuse in "" | use | refresh | fresh) ;; *) die "--reuse must be use, refresh or fresh" ;; esac
  detect_existing

  if [ "$os_kind" = darwin ]; then
    if have_tool compose; then
      shape_opts=("full|Server and web app (Docker)" "server|Server only (Docker)" "web|Web app only (Docker), for a server running elsewhere")
    else
      say "Docker (docker compose) was not found: install Docker Desktop first to run a server or web app."
    fi
    if [ "$arch" = arm64 ]; then shape_opts+=("cli|The pyn command only"); else say "There is no pyn command build for Intel Macs yet."; fi
    [ "${#shape_opts[@]}" -gt 0 ] || die "nothing can be installed on this Mac yet: install Docker Desktop to run a server or web app (the pyn command has no Intel build)"
  else
    shape_opts=("full|Server and web app" "server|Server only" "web|Web app only, for a server running elsewhere" "cli|The pyn command only")
  fi
  for o in "${shape_opts[@]}"; do [ "${o%%|*}" != "$shape_default" ] || ok=1; done
  [ "$ok" -eq 1 ] || shape_default=${shape_opts[0]%%|*}

  menu shape "What do you want to install?" "$shape_default" --shape "${shape_opts[@]}"
  case $shape in full | server | web | cli) ;; *) die "--shape must be full, server, web or cli" ;; esac
  if [ "$shape" = cli ]; then
    method=native
  elif [ "$os_kind" = darwin ]; then
    [ -n "$method" ] || method=docker
  elif [ -z "$method" ] && ! command -v systemctl >/dev/null 2>&1; then
    say "native needs systemd, which this host does not have; using Docker"
    method=docker
  else
    menu method "How do you want to run it?" "$method_default" --method \
      "docker|Docker (release images and Compose files)" \
      "native|Native: the release pyn-server binary as a systemd service, with PostgreSQL"
  fi
  case $method in docker | native) ;; *) die "--method must be docker or native" ;; esac
  darwin_guard

  if [ "$method" = native ] && { [ "$shape" = full ] || [ "$shape" = web ]; }; then
    explain_web_native
    if [ "$interactive" -eq 1 ]; then
      if [ "$shape" = full ]; then
        menu newshape "What now?" docker --method \
          "docker|Run the server and web app with Docker" "server|Install only the server natively"
        if [ "$newshape" = docker ]; then method=docker; else shape=server; fi
      else
        confirm "Run the web app with Docker instead?" y || die "the web app needs Docker; nothing was installed"
        method=docker
      fi
    else
      die "choose --method docker, or --shape server for a native server; nothing was installed"
    fi
  fi

  if { [ -n "$site" ] || [ "$caddy" = yes ]; } && { [ "$method" != docker ] || { [ "$shape" != full ] && [ "$shape" != web ]; }; }; then
    die "--caddy and --site are for the web app in a Docker install (--shape full or web)"
  fi
  if [ -n "$database_url" ] && [[ ! $database_url =~ ^postgres(ql)?://[^[:space:]]+$ ]]; then
    die "--database-url must look like postgres://user:password@host:5432/database"
  fi
  if [ "$method" = native ]; then platform=$(platform_for "$shape"); fi
  case $shape in
    full | server | web)
      case $shape in full) compose=docker-compose.yml ;; server) compose=docker-compose.server.yml ;; web) compose=docker-compose.web.yml ;; esac
      if [ "$method" = docker ]; then
        if [ -z "$dir" ] && [ -n "$dir_warn" ]; then
          warn "$dir_warn; defaulting to $dir_default instead"
        fi
        ask dir "Where should the deployment live (Compose and env files)?" "$dir_default" --dir
        dir=$(normalize_path "$dir" "the deployment folder")
        reason=$(guard_reason "$dir")
        if [ -n "$reason" ]; then
          warn "$reason; using $dir/pyn instead (name another folder to override)"
          dir=${dir%/}/pyn
        fi
        env_default=""
        if [ -f "$dir/.env" ]; then env_default=$dir/.env; elif [ -f "$start_dir/.env" ]; then env_default=$start_dir/.env; fi
        ask_optional env_file "Existing env file to reuse" --env-file "$env_default"
        [ -z "$env_file" ] || env_file=$(normalize_path "$env_file" "the env file")
        [ -z "$env_file" ] || [ -f "$env_file" ] || die "--env-file $env_file does not exist"
        if [ -n "$env_file" ] && [ "$env_file" -ef "$dir/.env" ]; then env_file=""; fi
      else
        if [ -n "$env_file" ]; then native_env=$env_file; else
          env_default=/etc/pyn/pyn.env
          if [ -f "$start_dir/.env" ] && { [ -n "$(get_env "$start_dir/.env" PYN_DATABASE_URL)" ] || [ -n "$(get_env "$start_dir/.env" PYN_SECRET_KEY)" ]; }; then
            env_default=$start_dir/.env
          fi
          ask native_env "Env file for the service (an existing one is reused, else it is created there)" "$env_default" --env-file
        fi
        native_env=$(normalize_path "$native_env" "the env file")
        [[ $native_env =~ ^/[^[:space:]]+$ ]] || die "the env file path must not contain spaces (systemd reads it as EnvironmentFile): $native_env"
        native_prepare
        choose_database
      fi
      ;;
  esac

  echo
  check_tools
  echo
  resolve_version
  case $shape in full | web) resolve_web_version ;; esac
  if [ "$method" = docker ] && [ "$shape" != cli ]; then docker_prepare; fi
  case $shape in full | web) [ "$method" != docker ] || caddy_flow ;; esac

  case $shape in
    web)
      ask api_url "Address of the pyn server (PYN_API_URL)" "" --api-url
      ;;
    cli)
      ask api_url "Address of your pyn server (for the next step, optional)" "<server-url>" --api-url
      [ "$api_url" != "<server-url>" ] || api_url=""
      ;;
  esac
  api_url=${api_url%/}
  if [ -n "$api_url" ] && [ "$shape" != cli ] && [[ ! $api_url =~ ^https?://[^[:space:]/]+(:[0-9]+)?$ ]]; then
    die "--api-url must be an address like https://pyn.example.com with no path"
  fi
  if [ "$shape" = web ] && [[ $api_url == http://* ]] && ! is_local_url "$api_url"; then
    warn "$api_url is http:// to another machine, so passwords, tokens and content cross the network unencrypted; use https:// if the server has it"
  fi
  case $shape in
    full | web | server)
      local port=8080 host
      { [ "$method" = native ] || [ "$shape" = server ]; } && port=7878
      host=$(default_host)
      echo "The browser's address must match PYN_PUBLIC_URL exactly (scheme, host and port); use https://... behind a TLS proxy."
      ask public_url "Address people will use (PYN_PUBLIC_URL)" "http://$host:$port" --public-url
      public_url=${public_url%/}
      [[ $public_url =~ ^https?://[^[:space:]/]+(:[0-9]+)?$ ]] || die "--public-url must look like http://host:port or https://host, with no path"
      ;;
  esac

  case $shape in full | web) [ "$method" != docker ] || check_ports ;; esac
  echo
  say "plan: $shape via $method, release $tag (image v$ver)${web_ver:+, pyn-web v$web_ver}${reuse:+, existing install: $reuse}"
  case $shape in
    cli) ;;
    *) if [ "$method" = docker ]; then say "deployment folder: $dir"; [ "$caddy" != yes ] || say "https: Caddy for $site (certificates: $cert)"; [ -z "$env_file" ] || say "env file to reuse: $env_file"; else say "env file: $native_env"; fi ;;
  esac
  confirm "Proceed?" y || die "stopped; nothing was changed"

  case $shape in
    cli) step "Installing the pyn command"; cli_flow ;;
    *) if [ "$method" = docker ]; then step "Setting up the Docker deployment"; docker_flow; else step "Installing the native pyn server"; native_flow; fi ;;
  esac
  ok "done"
}

main
