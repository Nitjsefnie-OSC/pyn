#!/usr/bin/env bash
# Restore a backup made by scripts/backup-bucket.sh: the objects into the store PYN_S3_* names, then the database
# PYN_DATABASE_URL names, then check that the store holds every object the database names. Stop the server first.
# Both must be empty unless --replace, which adds to the store and replaces the database's public schema, keeping the
# old one aside until the restore has passed. RESTORE_IGNORE_SESSIONS=1 skips the check for other connections.
# Usage: scripts/restore-bucket.sh [--replace] <backup-dir>/pyn-<timestamp>   (SERVER_BIN, PSQL, PG_RESTORE, BACKUP_VERIFY_KEY)
set -euo pipefail
umask 077

usage() {
	echo "usage: $0 [--replace] <backup-dir>/pyn-<timestamp>   (--replace restores over a database and store in use)" >&2
	exit 2
}

replace=0
if [ "${1:-}" = "--replace" ]; then
	replace=1
	shift
fi
[ "$#" -eq 1 ] && [ -n "$1" ] || usage
src="${1%/}"
read -ra server <<<"${SERVER_BIN:-pyn-server}"
read -ra psql <<<"${PSQL:-psql}"
read -ra pg_restore <<<"${PG_RESTORE:-pg_restore}"
: "${PYN_DATABASE_URL:?set PYN_DATABASE_URL to the database to restore into}"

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
(cd "$src" && sha256sum --check --quiet SHA256SUMS)
sealed=""
[ ! -f "$src/db.dump.gpg" ] || sealed=.gpg
# Every file the restore reads must be one SHA256SUMS covers.
for file in "db.dump$sealed" OBJECTS; do
	awk -v file="$file" '$2 == file { found = 1 } END { exit !found }' "$src/SHA256SUMS" || {
		echo "$src/SHA256SUMS does not cover $file" >&2
		exit 1
	}
done
unseal() {
	if [ -n "$sealed" ]; then gpg --batch --quiet --decrypt "$1"; else cat "$1"; fi
}
# Read the dump to the end before anything changes, so a missing key or a damaged file costs nothing.
unseal "$src/db.dump$sealed" | "${pg_restore[@]}" --file /dev/null
read -r kind where <"$src/OBJECTS"
case "$kind" in
directory) from=(--from-dir "$src/$where") ;;
bucket)
	if [ "${PYN_BACKUP_S3_BUCKET:-}" != "$where" ]; then
		echo "the objects of this backup are in bucket $where; set PYN_BACKUP_S3_* to reach it" >&2
		exit 2
	fi
	from=(--from-backup-s3)
	;;
*)
	echo "$src/OBJECTS names no object copy" >&2
	exit 2
	;;
esac

query=(--dbname "$PYN_DATABASE_URL" --no-psqlrc --quiet --set ON_ERROR_STOP=1)
ask() { "${psql[@]}" "${query[@]}" --tuples-only --no-align --command "$1"; }

# An unprivileged caller sees no backend_type for another role's session. Autovacuum workers have no usesysid.
sessions=$(ask "SELECT count(*) || coalesce(' (' || string_agg(DISTINCT coalesce(usename::text, 'dropped role ' || usesysid::text), ', ') || ')', '')
	FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()
	AND usesysid IS NOT NULL AND coalesce(backend_type, 'client backend') = 'client backend'")
if [ "$sessions" != 0 ] && [ "${RESTORE_IGNORE_SESSIONS:-}" != 1 ]; then
	echo "other connections to the database are open: $sessions; stop every copy of the server (RESTORE_IGNORE_SESSIONS=1 runs anyway)" >&2
	exit 1
fi
# Assigned, so that a failed query ends the script instead of reading as an answer.
earlier="$(ask "SELECT count(*) FROM pg_namespace WHERE nspname = 'pyn_before_restore'")"
if [ "$earlier" != 0 ]; then
	echo "an earlier restore was interrupted: the schema pyn_before_restore still holds the data from before it" >&2
	echo "see docs/deployment/backups.md, \"An interrupted restore\"; nothing was changed" >&2
	exit 1
fi
tables=$(ask "SELECT count(*) FROM pg_catalog.pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema')")
into=()
if [ "$replace" = 1 ]; then
	into=(--into-non-empty)
elif [ "$tables" != 0 ]; then
	echo "the database already holds $tables table(s); restore into an empty one, or pass --replace to empty it first" >&2
	exit 1
fi

# Objects before rows: an interrupted restore leaves objects nothing names, never rows without their content.
"${server[@]}" restore-objects "${from[@]}" "${into[@]}"

aside=0
undo() {
	[ "$aside" = 1 ] || return 0
	echo "restore failed; putting the previous database back" >&2
	ask 'DROP SCHEMA IF EXISTS public CASCADE; ALTER SCHEMA pyn_before_restore RENAME TO public;' ||
		echo "could not put it back: it is the schema pyn_before_restore; see docs/deployment/backups.md" >&2
}
trap undo EXIT
if [ "$replace" = 1 ]; then
	ask 'ALTER SCHEMA public RENAME TO pyn_before_restore; CREATE SCHEMA public;'
	aside=1
fi
unseal "$src/db.dump$sealed" | "${pg_restore[@]}" --dbname "$PYN_DATABASE_URL" --no-owner --exit-on-error --single-transaction
started="a started server delivers pending webhooks unless PYN_WEBHOOK_WORKER=false, and access revoked since the dump works again"
# Status 2 is a fault in the object record only: every object is there, so the restore stands.
checked=0
"${server[@]}" check-objects || checked=$?
if [ "$checked" = 2 ]; then
	echo "warning: check-objects reports faults in the object record; report them, the restored data is complete" >&2
elif [ "$checked" != 0 ]; then
	echo "check-objects failed; what to do depends on its output above:" >&2
	if [ "$replace" = 1 ]; then
		cat >&2 <<'MSG'
- lines ending in ": missing": the copy lacks content this dump names; restore another backup
- a migration is not applied: the dump is of an older release; run this command again with SERVER_BIN set to that release's pyn-server
- anything else: fix the cause and run this command again
MSG
	else
		cat >&2 <<MSG
- lines ending in ": missing": the copy lacks content this dump names; restore another backup with --replace
- a migration is not applied: the dump is of an older release; run check-objects and, once it passes, prune-deleted-objects with that release's pyn-server, or start a server of this release once and then run both
- anything else: fix the cause, then run pyn-server check-objects and, once it passes, prune-deleted-objects
before any push to the loaded database, run this release's pyn-server skip-revision-numbers
the loaded rows stay in the database; $started
MSG
	fi
	exit "$checked"
fi
# The dump may predate the marker that shows a restore; numbers given since it must not be given again.
help="$("${server[@]}" --help)"
if grep -q skip-revision-numbers <<<"$help"; then
	"${server[@]}" skip-revision-numbers
else
	echo "warning: this pyn-server cannot skip revision numbers; after upgrading run pyn-server skip-revision-numbers" >&2
fi
if [ "$replace" = 1 ]; then
	aside=0
	ask 'DROP SCHEMA pyn_before_restore CASCADE;' ||
		echo "warning: drop the schema pyn_before_restore before the next restore" >&2
fi
# The copy still holds what was deleted shortly before the dump; the restored database records it.
"${server[@]}" prune-deleted-objects ||
	echo "warning: deleted content may still be in the store; run pyn-server prune-deleted-objects again" >&2
echo "restored from $src; start the server, then run pyn verify on each repository"
echo "$started" >&2
