#!/usr/bin/env bash
# Restore a backup made by scripts/backup.sh into a compose deployment, replacing its database and objects.
# Both are restored beside the current ones and swapped in only when complete; a failure puts the current ones back.
# Usage: scripts/restore.sh --yes <backup-dir>   (COMPOSE_FILE, BACKUP_VERIFY_KEY)
set -euo pipefail
umask 077

if [ "${1:-}" != "--yes" ] || [ -z "${2:-}" ]; then
	echo "usage: $0 --yes <backup-dir>   (replaces the current database and objects)" >&2
	exit 2
fi
src="$2"
compose=(docker compose)
[ -n "${COMPOSE_FILE:-}" ] || compose+=(-f "$(dirname "$0")/../docker-compose.yml")

# With BACKUP_VERIFY_KEY (a full key fingerprint), SHA256SUMS must carry a good signature made by that key.
signed_by_trusted_key() {
	local want status
	want="$(printf '%s' "$BACKUP_VERIFY_KEY" | tr -d ' ' | tr 'a-f' 'A-F')"
	status="$(gpg --batch --status-fd 1 --verify "$src/SHA256SUMS.sig" "$src/SHA256SUMS" 2>/dev/null)" || return 1
	# Exactly one signature, and a plain good one: an expired or revoked key reports another keyword.
	[ "$(grep -cE '^\[GNUPG:\] (GOODSIG|BADSIG|EXPSIG|EXPKEYSIG|REVKEYSIG|ERRSIG) ' <<<"$status")" = 1 ] &&
		grep -q '^\[GNUPG:\] GOODSIG ' <<<"$status" &&
		awk -v key="$want" '$2 == "VALIDSIG" && ($3 == key || $NF == key) { found = 1 } END { exit !found }' <<<"$status"
}
if [ -n "${BACKUP_VERIFY_KEY:-}" ]; then
	signed_by_trusted_key || {
		echo "$src is not signed by $BACKUP_VERIFY_KEY; nothing was changed" >&2
		exit 1
	}
elif [ -f "$src/SHA256SUMS.sig" ]; then
	echo "warning: this backup is signed but the signature is not checked; set BACKUP_VERIFY_KEY" >&2
fi
( cd "$src" && sha256sum --check --quiet SHA256SUMS )
sealed=""
[ ! -f "$src/db.dump.gpg" ] || sealed=.gpg
# Every file the restore reads must be one SHA256SUMS covers.
for file in "db.dump$sealed" "objects.tar$sealed"; do
	awk -v file="$file" '$2 == file { found = 1 } END { exit !found }' "$src/SHA256SUMS" || {
		echo "$src/SHA256SUMS does not cover $file" >&2
		exit 1
	}
done
unseal() {
	if [ -n "$sealed" ]; then gpg --batch --quiet --decrypt "$1"; else cat "$1"; fi
}
# The backup holds no .env: the server must run with the PYN_SECRET_KEY the dump was made under.

db() { "${compose[@]}" exec -T db "$@"; }
sql() { db psql --username pyn --dbname postgres --no-psqlrc --quiet --tuples-only --no-align --set ON_ERROR_STOP=1 "$@"; }
# Prints 1 when the database exists. Assign the result, never test it inline: a failed query must end the script.
find_database() { sql --command "SELECT 1 FROM pg_database WHERE datname = '$1'"; }
# The server container is stopped meanwhile, so the volume is written through a one-off container, as its own user.
volume() { "${compose[@]}" run -T --rm --no-deps --entrypoint sh server -c "$1"; }

"${compose[@]}" up --detach --wait db
# Read both to the end before anything changes, so a missing key or a damaged file costs nothing.
unseal "$src/db.dump$sealed" | db pg_restore --file /dev/null
unseal "$src/objects.tar$sealed" | volume 'tar --list >/dev/null'

previous="$(find_database pyn_previous)"
leftover="$(volume 'if [ -e /data/.pyn-previous ]; then echo yes; fi')"
if [ -n "$previous$leftover" ]; then
	echo "an earlier restore was interrupted: the database pyn_previous or /data/.pyn-previous still holds the data from before it" >&2
	echo "see docs/deployment/backups.md, \"An interrupted restore\"; nothing was changed" >&2
	exit 1
fi

was_running="$("${compose[@]}" ps --status running --quiet server)"
done_ok=0
# Set just before this run renames anything; only then does undo rename it back.
db_swap=0
data_swap=0
undo() {
	[ "$done_ok" = 0 ] || return 0
	set +e
	echo "restore failed; keeping the database and objects as they were" >&2
	local ok=1 previous
	"${compose[@]}" stop server
	# .pyn-moved marks that everything now in /data came from the backup.
	if [ "$data_swap" = 1 ]; then
		volume 'set -e; cd /data
			if [ -d .pyn-previous ]; then
				if [ -e .pyn-moved ]; then
					find . -mindepth 1 -maxdepth 1 ! -name .pyn-previous ! -name .pyn-restore ! -name .pyn-moved -exec rm -rf {} +
					rm .pyn-moved
				fi
				find .pyn-previous -mindepth 1 -maxdepth 1 -exec mv -t . {} +
				rmdir .pyn-previous
			fi' || ok=0
	fi
	volume 'rm -rf /data/.pyn-restore' || ok=0
	if [ "$db_swap" = 1 ]; then
		# An unanswered query must not pass for "nothing was swapped".
		if previous="$(find_database pyn_previous)"; then
			if [ -n "$previous" ]; then
				sql <<<'BEGIN; ALTER DATABASE pyn RENAME TO pyn_restore; ALTER DATABASE pyn_previous RENAME TO pyn; COMMIT;' || ok=0
			fi
		else
			ok=0
		fi
	fi
	[ "$ok" = 0 ] || db dropdb --username pyn --if-exists --force pyn_restore || ok=0
	if [ "$ok" = 0 ]; then
		echo "could not put everything back; do not start the server before reading docs/deployment/backups.md, \"An interrupted restore\"" >&2
	elif [ -n "$was_running" ]; then
		"${compose[@]}" up --detach --wait server
	fi
}
trap undo EXIT

"${compose[@]}" stop server
sessions="$(sql --command "SELECT count(*) FROM pg_stat_activity WHERE datname = 'pyn' AND backend_type = 'client backend'")"
if [ "${sessions:-0}" != 0 ]; then
	echo "$sessions connection(s) to the database are still open; stop every server and client that uses it" >&2
	exit 1
fi

db dropdb --username pyn --if-exists --force pyn_restore
db createdb --username pyn pyn_restore
unseal "$src/db.dump$sealed" | db pg_restore --username pyn --dbname pyn_restore --no-owner --exit-on-error --single-transaction
unseal "$src/objects.tar$sealed" | volume 'rm -rf /data/.pyn-restore && mkdir /data/.pyn-restore && tar --extract --directory /data/.pyn-restore'

current="$(find_database pyn)"
[ -n "$current" ] || db createdb --username pyn pyn
db_swap=1
sql <<<'BEGIN; ALTER DATABASE pyn RENAME TO pyn_previous; ALTER DATABASE pyn_restore RENAME TO pyn; COMMIT;'
data_swap=1
volume 'set -e; cd /data
	rm -f .pyn-moved
	mkdir .pyn-previous
	find . -mindepth 1 -maxdepth 1 ! -name .pyn-previous ! -name .pyn-restore -exec mv -t .pyn-previous {} +
	touch .pyn-moved
	find .pyn-restore -mindepth 1 -maxdepth 1 -exec mv -t . {} +
	rmdir .pyn-restore'

# The dump may predate the marker that shows a restore; numbers given since it must not be given again.
server_run() { "${compose[@]}" run -T --rm --no-deps server "$@" </dev/null; }
help="$(server_run --help)"
if grep -q skip-revision-numbers <<<"$help"; then
	server_run skip-revision-numbers
else
	echo "warning: this server image cannot skip revision numbers; after upgrading run pyn-server skip-revision-numbers" >&2
fi

"${compose[@]}" up --detach --wait server
# The dump may name content the archive lacks (deleted while the backup ran). A failure keeps the previous data.
server_cmd() { "${compose[@]}" exec -T server pyn-server "$@" </dev/null; }
# Status 2 is a fault in the object record only: every object is there, so the restore stands.
checked=0
server_cmd check-objects || checked=$?
if [ "$checked" = 2 ]; then
	echo "warning: check-objects reports faults in the object record; report them, the restored data is complete" >&2
elif [ "$checked" != 0 ]; then
	done_ok=1
	cat >&2 <<'MSG'
the restored objects do not match the restored database; the previous database (pyn_previous) and objects (/data/.pyn-previous) are kept
to go back, follow docs/deployment/backups.md, "An interrupted restore" (Compose); drop them only once the restored data is accepted
MSG
	exit 1
fi
done_ok=1
# The archive still holds what was deleted shortly before the dump; the restored database records it.
server_cmd prune-deleted-objects ||
	echo "warning: deleted content may still be in the store; run pyn-server prune-deleted-objects again" >&2

db dropdb --username pyn --if-exists --force pyn_previous ||
	echo "warning: the previous database is still there as pyn_previous; drop it before the next restore" >&2
volume 'rm -rf /data/.pyn-previous /data/.pyn-moved' ||
	echo "warning: remove /data/.pyn-previous and /data/.pyn-moved before the next restore" >&2
echo "restored from $src"
echo "the restored server delivers pending webhooks unless PYN_WEBHOOK_WORKER=false, and access revoked since the dump works again" >&2
