#!/usr/bin/env bash
# Restore drill with real docker, for a throwaway machine (CI): backup.sh, then restore.sh with injected failures that
# must roll back real database renames and object moves, then a clean restore. Writes .env and removes its volumes.
# Usage: scripts/drill-restore.sh
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[ ! -e .env ] || { echo "drill: .env exists; run this only in a throwaway checkout" >&2; exit 2; }
work=$(mktemp -d)
export COMPOSE_PROJECT_NAME="pyn-drill-$$"
unset COMPOSE_FILE
# Never rebuild the image a real deployment on this machine runs.
export PYN_IMAGE="pyn-drill:$$"
REAL_DOCKER=$(command -v docker)
export REAL_DOCKER
cleanup() {
	local code=$?
	[ "$code" = 0 ] || "$REAL_DOCKER" compose logs --no-color --tail 100 >&2 || true
	"$REAL_DOCKER" compose down --volumes >&2 || true
	"$REAL_DOCKER" image rm "$PYN_IMAGE" >/dev/null 2>&1 || true
	rm -rf "$work" .env
	exit "$code"
}
trap cleanup EXIT
printf 'POSTGRES_PASSWORD=%s\nPYN_SECRET_KEY=%s\nPYN_WEBHOOK_WORKER=false\nPYN_PUBLISH=127.0.0.1:0\n' \
	"$(openssl rand -hex 24)" "$(openssl rand -hex 32)" >.env

fail() { echo "drill: FAILED: $*" >&2; exit 1; }
step() { echo "drill: $*"; }
sql() { docker compose exec -T db psql --username pyn --dbname "$1" --no-psqlrc -At -v ON_ERROR_STOP=1 -c "$2" </dev/null; }
in_server() { docker compose exec -T server sh -c "$1" </dev/null; }
mark() { # mark <value>: the same value in the database and on the volume
	sql pyn "CREATE TABLE IF NOT EXISTS drill (v text); DELETE FROM drill; INSERT INTO drill VALUES ('$1')" >/dev/null
	in_server "echo $1 >/data/drill.txt"
}
expect_state() { # expect_state <value>: both halves hold it, the server runs and nothing is left over
	local db files left
	db=$(sql pyn 'SELECT v FROM drill')
	files=$(in_server 'cat /data/drill.txt')
	[ "$db" = "$1" ] && [ "$files" = "$1" ] || fail "expected $1, found database=$db objects=$files"
	left=$(sql postgres "SELECT datname FROM pg_database WHERE datname IN ('pyn_previous', 'pyn_restore')")
	[ -z "$left" ] || fail "databases left over: $left"
	left=$(in_server 'cd /data && ls -d .pyn-previous .pyn-restore .pyn-moved 2>/dev/null || true')
	[ -z "$left" ] || fail "left over in /data: $left"
	[ -n "$(docker compose ps --status running --quiet server)" ] || fail "the server is not running"
}

# Fails the first docker call whose arguments hold FAIL_STEP, after recording what the deployment held then.
mkdir "$work/bin"
cat >"$work/bin/docker" <<'SHIM'
#!/usr/bin/env bash
if [ -n "${FAIL_STEP:-}" ] && [ ! -e "$SEEN" ] && [[ "$*" == *"$FAIL_STEP"* ]]; then
	{
		"$REAL_DOCKER" compose exec -T db psql --username pyn --dbname postgres -At -c 'SELECT datname FROM pg_database'
		"$REAL_DOCKER" compose exec -T db psql --username pyn --dbname pyn -At -c "SELECT 'marker=' || v FROM drill"
	} </dev/null >"$SEEN" 2>&1
	echo "drill: injected failure" >&2
	exit 1
fi
exec "$REAL_DOCKER" "$@"
SHIM
chmod +x "$work/bin/docker"
restore_failing() { # restore_failing <step>: the restore must fail at that call
	rm -f "$work/seen"
	if PATH="$work/bin:$PATH" FAIL_STEP="$1" SEEN="$work/seen" scripts/restore.sh --yes "$backup"; then
		fail "the restore succeeded although '$1' failed"
	fi
	[ -e "$work/seen" ] || fail "the restore failed before reaching '$1'"
}

step "starting the deployment"
docker compose up --detach --wait --build db server
mark backed-up
step "backing up"
scripts/backup.sh "$work/backups"
backup=$(find "$work/backups" -maxdepth 1 -type d -name 'pyn-*')
mark current

step "failure while extracting the objects"
restore_failing "tar --extract"
expect_state current

step "failure after both swaps: the restored server does not come up"
restore_failing "up --detach --wait server"
grep -qx pyn_previous "$work/seen" || fail "the database was not renamed before the failure"
grep -qx marker=backed-up "$work/seen" || fail "the restored database was not in place before the failure"
expect_state current

step "a failing guard query changes nothing"
restore_failing "datname = 'pyn_previous'"
expect_state current

step "a stale pyn_previous is refused and the live database kept"
sql postgres 'CREATE DATABASE pyn_previous' >/dev/null
if scripts/restore.sh --yes "$backup"; then fail "a stale pyn_previous was not refused"; fi
[ "$(sql pyn 'SELECT v FROM drill')" = current ] || fail "the live database changed"
sql postgres 'DROP DATABASE pyn_previous' >/dev/null
expect_state current

step "a failing object check keeps the previous data"
restore_failing "check-objects"
[ -n "$(sql postgres "SELECT 1 FROM pg_database WHERE datname = 'pyn_previous'")" ] || fail "pyn_previous was dropped"
[ -n "$(in_server 'ls -d /data/.pyn-previous')" ] || fail "/data/.pyn-previous was removed"
sql postgres 'DROP DATABASE pyn_previous' >/dev/null
in_server 'rm -rf /data/.pyn-previous /data/.pyn-moved'
mark current

step "a clean restore"
scripts/restore.sh --yes "$backup"
expect_state backed-up
step "OK"
