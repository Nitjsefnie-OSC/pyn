#!/usr/bin/env bash
# Tests backup-bucket.sh and restore-bucket.sh against stub pyn-server, pg_dump, psql and pg_restore. No database,
# no bucket, no network.
set -euo pipefail

src=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fails=0
pass() { echo "ok   $1"; }
fail() { echo "FAIL $1" >&2; fails=$((fails + 1)); }
expect() { # expect <name> <condition-command...>
	local name=$1
	shift
	if "$@" >/dev/null 2>&1; then pass "$name"; else fail "$name"; fi
}
has() { grep -qF -- "$2" "$1"; }
lacks() { ! grep -qF -- "$2" "$1"; }
# before FILE A B: the first line holding A comes before the first holding B
before() { [ "$(grep -nF -- "$2" "$1" | head -1 | cut -d: -f1)" -lt "$(grep -nF -- "$3" "$1" | head -1 | cut -d: -f1)" ]; }

fake="$work/fake"
mkdir -p "$fake"
for tool in pyn-server pg_dump psql pg_restore; do
	cat >"$fake/$tool" <<STUB
#!/bin/bash
echo "$tool \$*" >>"\$LOG"
[ "\${FAIL_ON:-}" != "$tool \${1:-}" ] || exit 1
case "$tool" in
pyn-server) [ "\${1:-}" != --help ] || [ -n "\${OLD_SERVER:-}" ] || echo "pyn-server skip-revision-numbers" ;;
pg_dump) echo "dump bytes" ;;
psql) [ -z "\${FAIL_QUERY:-}" ] || case "\$*" in *"\$FAIL_QUERY"*) exit 1 ;; esac
	case "\$*" in
	*pg_stat_activity*) echo "\${SESSIONS:-0}" ;;
	*pg_namespace*) echo "\${ASIDE:-0}" ;;
	*"SELECT count(*)"*) echo "\${TABLES:-0}" ;;
	esac ;;
pg_restore)
	cat >/dev/null
	case "\$*" in *"--file /dev/null"*) [ -z "\${BAD_DUMP:-}" ] || exit 1 ;; *) [ -z "\${BAD_LOAD:-}" ] || exit 1 ;; esac ;;
esac
STUB
	chmod +x "$fake/$tool"
done
export PATH="$fake:$PATH" LOG="$work/log"
export PYN_DATABASE_URL=postgres://pyn@db.example/pyn

backup() { : >"$LOG"; rc=0; "$src/scripts/backup-bucket.sh" "$@" >"$work/out" 2>"$work/err" || rc=$?; }
restore() { : >"$LOG"; rc=0; "$src/scripts/restore-bucket.sh" "$@" >"$work/out" 2>"$work/err" || rc=$?; }
ok_rc() { [ "$rc" -eq 0 ]; }
bad_rc() { [ "$rc" -ne 0 ]; }
one_backup() { find "$1" -maxdepth 1 -type d -name 'pyn-*' | head -1; }

b="$work/b1"
backup "$b"
expect "backup: succeeds" ok_rc
expect "backup: the dump is taken before the objects are copied" before "$LOG" "pg_dump" "pyn-server backup-objects"
expect "backup: the dump is custom format from PYN_DATABASE_URL" has "$LOG" "pg_dump --format custom --dbname $PYN_DATABASE_URL"
expect "backup: objects go to the shared directory" has "$LOG" "pyn-server backup-objects --to-dir $b/objects"
dump=$(one_backup "$b")
expect "backup: the dump is written" test -s "$dump/db.dump"
expect "backup: the object copy is recorded" has "$dump/OBJECTS" "directory ../objects"
expect "backup: checksums verify" bash -c 'cd "$0" && sha256sum --check --quiet SHA256SUMS' "$dump"
expect "backup: prints where it went" has "$work/out" "backup written to $dump"
expect "backup: warns the secret key is not included" has "$work/err" "PYN_SECRET_KEY"

b="$work/b2"
PYN_BACKUP_S3_BUCKET=copies backup --to-bucket "$b"
expect "to bucket: succeeds" ok_rc
expect "to bucket: objects go to the backup bucket" has "$LOG" "pyn-server backup-objects --to-backup-s3"
expect "to bucket: the backup bucket is pruned" has "$LOG" "pyn-server prune-backup-objects --in-backup-s3 --oldest-dump"
expect "to bucket: the bucket is recorded" has "$(one_backup "$b")/OBJECTS" "bucket copies"

b="$work/b3"
FAIL_ON="pyn-server backup-objects" backup "$b"
expect "failed copy: fails" bad_rc
expect "failed copy: leaves no partial backup" test -z "$(one_backup "$b")"
FAIL_ON="pg_dump --format" backup "$b"
expect "failed dump: fails" bad_rc
expect "failed dump: copies no objects" lacks "$LOG" "backup-objects"

b="$work/b4"
mkdir -p "$b/pyn-20200101T000000Z" "$b/objects/keep"
touch -d '2020-01-02' "$b/pyn-20200101T000000Z" "$b/objects"
RETENTION_DAYS=14 backup "$b"
expect "retention: an old dump is removed" test ! -e "$b/pyn-20200101T000000Z"
expect "retention: the shared object copy is kept" test -d "$b/objects/keep"
now=$(one_backup "$b")
expect "retention: the copy is pruned against the oldest kept dump" has "$LOG" "pyn-server prune-backup-objects --in-dir $b/objects --oldest-dump ${now##*/pyn-}"
mkdir -p "$b/pyn-20250101T000000Z"
RETENTION_DAYS=14 backup "$b"
expect "retention: an older dump still kept holds pruning back" has "$LOG" "--oldest-dump 20250101T000000Z"
FAIL_ON="pyn-server backup-objects" backup "$b"
expect "failed copy: prunes nothing" lacks "$LOG" "prune-backup-objects"
b="$work/b6"
FAIL_ON="pyn-server prune-backup-objects" backup "$b"
expect "failed prune: fails" bad_rc
expect "failed prune: keeps the finished backup" test -s "$(one_backup "$b")/SHA256SUMS"
expect "failed prune: says the backup is complete" has "$work/err" "is complete, but"
expect "failed prune: says SERVER_BIN needs the database" has "$work/err" "SERVER_BIN needs PYN_DATABASE_URL"

rc=0
env -u PYN_DATABASE_URL "$src/scripts/backup-bucket.sh" "$work/b5" >/dev/null 2>"$work/err" || rc=$?
expect "no database url: refuses" bad_rc
expect "no database url: says so" has "$work/err" "PYN_DATABASE_URL"

backup "$work/r"
from=$(one_backup "$work/r")

restore "$from"
expect "restore: succeeds into an empty database" ok_rc
expect "restore: objects come from the shared directory" has "$LOG" "pyn-server restore-objects --from-dir $from/../objects"
expect "restore: objects before the database" before "$LOG" "pyn-server restore-objects" "pg_restore --dbname"
expect "restore: the database before the check" before "$LOG" "pg_restore --dbname" "pyn-server check-objects"
expect "restore: refuses a non-empty store by default" lacks "$LOG" "--into-non-empty"
expect "restore: leaves the schema alone" lacks "$LOG" "ALTER SCHEMA"
expect "restore: deleted content is removed again after the check" before "$LOG" "pyn-server check-objects" "pyn-server prune-deleted-objects"
expect "restore: points at pyn verify" has "$work/out" "pyn verify"
expect "restore: skips revision numbers after the check" before "$LOG" "pyn-server check-objects" "pyn-server skip-revision-numbers"
OLD_SERVER=1 restore "$from"
expect "older server: the restore stands" ok_rc
expect "older server: the command is not run" lacks "$LOG" "pyn-server skip-revision-numbers"
expect "older server: says what to run" has "$work/err" "after upgrading run pyn-server skip-revision-numbers"
FAIL_ON="pyn-server skip-revision-numbers" TABLES=42 restore --replace "$from"
expect "failed skip: the restore fails" bad_rc
expect "failed skip: puts the old schema back" has "$LOG" "ALTER SCHEMA pyn_before_restore RENAME TO public"

TABLES=42 restore "$from"
expect "non-empty database: refuses" bad_rc
expect "non-empty database: names --replace" has "$work/err" "--replace"
expect "non-empty database: writes nothing" lacks "$LOG" "restore-objects"

TABLES=42 restore --replace "$from"
expect "replace: succeeds" ok_rc
expect "replace: adds to a store in use" has "$LOG" "--into-non-empty"
expect "replace: sets the old schema aside before the restore" before "$LOG" "ALTER SCHEMA public RENAME" "pg_restore --dbname"
expect "replace: loads with the same flags" has "$LOG" "--no-owner --exit-on-error --single-transaction"
expect "replace: drops the old schema only after the check" before "$LOG" "pyn-server check-objects" "DROP SCHEMA pyn_before_restore"

BAD_LOAD=1 TABLES=42 restore --replace "$from"
expect "failed load: fails" bad_rc
expect "failed load: puts the old schema back" has "$LOG" "ALTER SCHEMA pyn_before_restore RENAME TO public"
expect "failed load: keeps the old schema" lacks "$LOG" "DROP SCHEMA pyn_before_restore"
FAIL_ON="pyn-server check-objects" TABLES=42 restore --replace "$from"
expect "replace with missing objects: puts the old schema back" has "$LOG" "ALTER SCHEMA pyn_before_restore RENAME TO public"
expect "replace with a failed check: names the retry for an older dump" has "$work/err" "is not applied: the dump is of an older release; run this command again with SERVER_BIN"
expect "replace with a failed check: another backup only for lines that say missing" has "$work/err" "lines ending in \": missing\": the copy lacks content this dump names; restore another backup"
expect "replace with a failed check: any other cause is fixed and the command run again" has "$work/err" "anything else: fix the cause and run this command again"
expect "replace with a failed check: claims no rows are left" lacks "$work/err" "the loaded rows stay"

BAD_DUMP=1 restore --replace "$from"
expect "unreadable dump: fails" bad_rc
expect "unreadable dump: writes nothing" lacks "$LOG" "restore-objects"
SESSIONS="3 (monitoring, pyn)" restore --replace "$from"
expect "server connected: refuses" bad_rc
expect "server connected: writes nothing" lacks "$LOG" "restore-objects"
expect "server connected: names the roles" has "$work/err" "are open: 3 (monitoring, pyn);"
expect "server connected: counts every role's sessions" lacks "$LOG" "usename = current_user"
SESSIONS="3 (monitoring, pyn)" RESTORE_IGNORE_SESSIONS=1 restore "$from"
expect "sessions ignored: succeeds" ok_rc
ASIDE=1 restore --replace "$from"
expect "interrupted restore: refuses" bad_rc
expect "interrupted restore: writes nothing" lacks "$LOG" "restore-objects"
FAIL_QUERY=pg_namespace restore --replace "$from"
expect "failed guard query: fails" bad_rc
expect "failed guard query: writes nothing" lacks "$LOG" "restore-objects"
expect "failed guard query: does not claim an interrupted restore" lacks "$work/err" "interrupted"

FAIL_ON="pyn-server check-objects" restore "$from"
expect "missing objects: the restore fails" bad_rc
expect "failed check: says the loaded rows stay" has "$work/err" "the loaded rows stay"
expect "failed check: names both ways on for an older dump" has "$work/err" "with that release's pyn-server, or start a server of this release once"
expect "failed check: warns what a started server does" has "$work/err" "delivers pending webhooks unless PYN_WEBHOOK_WORKER=false, and access revoked"
expect "failed check: another backup only for lines that say missing" has "$work/err" "lines ending in \": missing\": the copy lacks content this dump names; restore another backup with --replace"
expect "failed check: any other cause is fixed and only the check and the pruning run again" has "$work/err" "anything else: fix the cause, then run pyn-server check-objects and, once it passes, prune-deleted-objects"
expect "failed check: does not send the operator into the refused second run" lacks "$work/err" "run this command again"
expect "failed check: prunes nothing" lacks "$LOG" "prune-deleted-objects"

FAIL_ON="pyn-server restore-objects" restore "$from"
expect "failed object restore: fails" bad_rc
expect "failed object restore: leaves the database alone" lacks "$LOG" "pg_restore --dbname"

cp -r "$from" "$work/damaged"
echo tampered >>"$work/damaged/db.dump"
restore "$work/damaged"
expect "damaged dump: refuses" bad_rc
expect "damaged dump: touches nothing" test ! -s "$LOG"

bucket_from=$(one_backup "$work/b2")
PYN_BACKUP_S3_BUCKET=elsewhere restore "$bucket_from"
expect "bucket backup: refuses another backup bucket" bad_rc
expect "bucket backup: names the bucket it needs" has "$work/err" "copies"
PYN_BACKUP_S3_BUCKET=copies restore "$bucket_from"
expect "bucket backup: restores from the backup bucket" has "$LOG" "pyn-server restore-objects --from-backup-s3"

restore
expect "no argument: usage" bash -c '[ "$0" -eq 2 ]' "$rc"

# Signing, with a real gpg and throwaway keys.
export GNUPGHOME="$work/gnupg"
mkdir -m 700 "$GNUPGHOME"
fingerprint() { # fingerprint <user id>: makes the key and prints its fingerprint
	gpg --batch --quiet --passphrase '' --quick-generate-key "$1" ed25519 sign never 2>/dev/null
	gpg --batch --with-colons --list-keys "$1" | awk -F: '$1 == "fpr" { print $10; exit }'
}
ops=$(fingerprint ops@example.org)
other=$(fingerprint other@example.org)

BACKUP_SIGNING_KEY=$ops backup "$work/s1"
signed=$(one_backup "$work/s1")
expect "signed: succeeds" ok_rc
expect "signed: the signature verifies" gpg --batch --verify "$signed/SHA256SUMS.sig" "$signed/SHA256SUMS"
BACKUP_VERIFY_KEY=$ops restore "$signed"
expect "signed restore: succeeds" ok_rc
BACKUP_VERIFY_KEY=$other restore "$signed"
expect "another signer: refuses" bad_rc
expect "another signer: touches nothing" test ! -s "$LOG"

cp -r "$signed" "$work/forged"
echo tampered >>"$work/forged/db.dump"
(cd "$work/forged" && sha256sum db.dump OBJECTS >SHA256SUMS)
BACKUP_VERIFY_KEY=$ops restore "$work/forged"
expect "rewritten sums: refuses" bad_rc
expect "rewritten sums: touches nothing" test ! -s "$LOG"
rm "$work/forged/SHA256SUMS.sig"
BACKUP_VERIFY_KEY=$ops restore "$work/forged"
expect "signature removed: refuses" bad_rc

cp -r "$signed" "$work/planted"
echo planted >"$work/planted/db.dump.gpg"
BACKUP_VERIFY_KEY=$ops restore "$work/planted"
expect "unlisted file: refuses" bad_rc
expect "unlisted file: touches nothing" test ! -s "$LOG"

cp -r "$signed" "$work/twice"
rm "$work/twice/SHA256SUMS.sig"
gpg --batch --quiet --local-user "$ops" --local-user "$other" --output "$work/twice/SHA256SUMS.sig" \
	--detach-sign "$work/twice/SHA256SUMS"
BACKUP_VERIFY_KEY=$ops restore "$work/twice"
expect "two signatures: refuses" bad_rc
expect "two signatures: touches nothing" test ! -s "$LOG"

past=(--faked-system-time 20200101T000000)
gpg "${past[@]}" --batch --quiet --passphrase '' --quick-generate-key expired@example.org ed25519 sign 1d 2>/dev/null
expired=$(gpg --batch --with-colons --list-keys expired@example.org | awk -F: '$1 == "fpr" { print $10; exit }')
cp -r "$signed" "$work/expired"
rm "$work/expired/SHA256SUMS.sig"
gpg "${past[@]}" --batch --quiet --local-user "$expired" --output "$work/expired/SHA256SUMS.sig" \
	--detach-sign "$work/expired/SHA256SUMS"
BACKUP_VERIFY_KEY=$expired restore "$work/expired"
expect "expired key: refuses" bad_rc
expect "expired key: touches nothing" test ! -s "$LOG"

sed 's/^:---/---/' "$GNUPGHOME/openpgp-revocs.d/$ops.rev" | gpg --batch --quiet --import 2>/dev/null
BACKUP_VERIFY_KEY=$ops restore "$signed"
expect "revoked key: refuses" bad_rc
expect "revoked key: touches nothing" test ! -s "$LOG"

BACKUP_SIGNING_KEY=nobody@example.org backup "$work/s2"
expect "no signing key: the backup fails" bad_rc
expect "no signing key: leaves no partial backup" test -z "$(one_backup "$work/s2")"
gpgconf --kill all 2>/dev/null || true
unset GNUPGHOME

# Permissions and encryption, for the Compose scripts as well; docker and gpg are stubs.
cat >"$fake/docker" <<'STUB'
#!/bin/bash
echo "docker $*" >>"$LOG"
[ -z "${DOCKER_FAIL:-}" ] || case "$*" in *"$DOCKER_FAIL"*) exit 1 ;; esac
case "$*" in
*"server --help"*) echo "pyn-server skip-revision-numbers" ;;
*pg_dump*) echo "dump bytes" ;;
*"tar --create"*) echo "tar bytes"; exit "${TAR_RC:-0}" ;;
*pg_restore* | *"tar --list"* | *"tar --extract"*) cat >>"$LOG" ;;
*pg_stat_activity*) echo 0 ;;
*"datname = 'pyn'"*) echo 1 ;;
*"datname = 'pyn_previous'"*) [ -n "${LATE_PREVIOUS:-}" ] && grep -q "stop server" "$LOG" && echo 1 && exit
	[ -z "${PREVIOUS:-}" ] && ! grep -q "RENAME TO pyn_previous" "$LOG.sql" 2>/dev/null || echo 1 ;;
*"ps --status running"*) echo abc123 ;;
*"--dbname postgres"*) tee -a "$LOG.sql" >>"$LOG" ;;
esac
STUB
cat >"$fake/gpg" <<'STUB'
#!/bin/bash
echo "gpg $*" >>"$LOG"
[ -z "${GPG_FAIL:-}" ] || exit 2
case "$*" in
*--encrypt*) echo "SEALED"; cat ;;
*--decrypt*) sed 1d "${!#}" ;;
esac
STUB
chmod +x "$fake/docker" "$fake/gpg"
private() { [ -z "$(find "$1" -perm /077)" ]; }
compose_backup() { : >"$LOG"; rc=0; (umask 022; COMPOSE_FILE=x "$src/scripts/backup.sh" "$@") >"$work/out" 2>"$work/err" || rc=$?; }
compose_restore() { : >"$LOG"; : >"$LOG.sql"; rc=0; COMPOSE_FILE=x "$src/scripts/restore.sh" --yes "$@" >"$work/out" 2>"$work/err" || rc=$?; }

compose_backup "$work/p1"
expect "compose backup: succeeds" ok_rc
expect "compose backup: only the owner can read it" private "$work/p1"
(umask 022; "$src/scripts/backup-bucket.sh" "$work/p2" >/dev/null 2>&1)
expect "bucket backup: only the owner can read it" private "$work/p2"

BACKUP_RECIPIENT=ops@example.org TAR_RC=1 compose_backup "$work/p3"
sealed=$(one_backup "$work/p3")
expect "encrypted: succeeds although tar saw a file change" ok_rc
expect "encrypted: to the recipient" has "$LOG" "--recipient ops@example.org"
expect "encrypted: no plain dump or archive" test ! -e "$sealed/db.dump" -a ! -e "$sealed/objects.tar"
expect "encrypted: checksums cover the sealed files" bash -c 'cd "$0" && grep -q objects.tar.gpg SHA256SUMS && sha256sum --check --quiet SHA256SUMS' "$sealed"
compose_restore "$sealed"
expect "encrypted restore: succeeds" ok_rc
expect "encrypted restore: feeds the opened dump" has "$LOG" "dump bytes"
expect "encrypted restore: opens before touching the server" before "$LOG" "--decrypt" "stop server"
expect "compose restore: loads a new database with the strict flags" has "$LOG" "--dbname pyn_restore --no-owner --exit-on-error --single-transaction"
expect "compose restore: swaps only after the objects are extracted" before "$LOG" "tar --extract" "RENAME TO pyn_previous"
expect "compose restore: clears a stale marker before the swap" before "$LOG" "rm -f .pyn-moved" "mkdir .pyn-previous"
expect "compose restore: drops the old database only after the server is up" before "$LOG" "up --detach --wait server" "--force pyn_previous"
expect "compose restore: skips revision numbers before the server starts" before "$LOG" "server skip-revision-numbers" "up --detach --wait server"
GPG_FAIL=1 compose_restore "$sealed"
expect "no key: the restore fails" bad_rc
expect "no key: nothing is stopped or dropped" lacks "$LOG" "stop server"

for step in "--file /dev/null" "tar --list"; do
	DOCKER_FAIL="$step" compose_restore "$sealed"
	expect "unreadable backup ($step): fails" bad_rc
	expect "unreadable backup ($step): the server is left running" lacks "$LOG" "stop server"
done
for step in "--dbname pyn_restore" "tar --extract"; do
	DOCKER_FAIL="$step" compose_restore "$sealed"
	expect "failed $step: fails" bad_rc
	expect "failed $step: nothing is swapped" lacks "$LOG" "RENAME TO"
	expect "failed $step: the old database is not dropped" lacks "$LOG" "--force pyn_previous"
	expect "failed $step: the server is started again" has "$LOG" "up --detach --wait server"
done
for step in "touch .pyn-moved" "server skip-revision-numbers" "up --detach --wait server"; do
	DOCKER_FAIL="$step" compose_restore "$sealed"
	expect "failed $step: fails" bad_rc
	expect "failed $step: the database is swapped back" has "$LOG" "ALTER DATABASE pyn_previous RENAME TO pyn;"
	expect "failed $step: the objects are moved back" has "$LOG" "find .pyn-previous"
	expect "failed $step: the old database is not dropped" lacks "$LOG" "--force pyn_previous"
done
PREVIOUS=1 compose_restore "$sealed"
expect "interrupted compose restore: refuses" bad_rc
expect "interrupted compose restore: stops nothing" lacks "$LOG" "stop server"
expect "stale pyn_previous: renames and drops nothing" bash -c '! grep -qE "RENAME TO|dropdb" "$0"' "$LOG"
DOCKER_FAIL="datname = 'pyn_previous'" PREVIOUS=1 compose_restore "$sealed"
expect "failed guard query: fails" bad_rc
expect "failed guard query: stops nothing" lacks "$LOG" "stop server"
expect "failed guard query: renames and drops nothing" bash -c '! grep -qE "RENAME TO|dropdb" "$0"' "$LOG"
DOCKER_FAIL="if [ -e /data/.pyn-previous ]" compose_restore "$sealed"
expect "failed volume check: fails" bad_rc
expect "failed volume check: stops nothing" lacks "$LOG" "stop server"
for step in "--dbname pyn_restore" "tar --extract"; do
	LATE_PREVIOUS=1 DOCKER_FAIL="$step" compose_restore "$sealed"
	expect "foreign pyn_previous, failed $step: no database is renamed" lacks "$LOG" "RENAME TO"
	expect "foreign pyn_previous, failed $step: no objects are moved" lacks "$LOG" "find .pyn-previous"
done
GPG_FAIL=1 BACKUP_RECIPIENT=ops@example.org compose_backup "$work/p4"
expect "failed encryption: fails" bad_rc
expect "failed encryption: leaves no partial backup" test -z "$(one_backup "$work/p4")"
TAR_RC=2 BACKUP_RECIPIENT=ops@example.org compose_backup "$work/p5"
expect "failed archive: fails when encrypting too" bad_rc

BACKUP_RECIPIENT=ops@example.org backup "$work/p6"
sealed=$(one_backup "$work/p6")
expect "encrypted bucket dump: sealed" test -s "$sealed/db.dump.gpg" -a ! -e "$sealed/db.dump"
restore "$sealed"
expect "encrypted bucket restore: succeeds" ok_rc
GPG_FAIL=1 restore "$sealed"
expect "encrypted bucket restore: no key, nothing is written" lacks "$LOG" "restore-objects"

if [ "$fails" -gt 0 ]; then
	echo "$fails failed" >&2
	exit 1
fi
echo "backup and restore scripts: all passed"
