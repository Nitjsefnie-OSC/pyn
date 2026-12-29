---
title: "Backups and restore"
description: "Back up and restore the database and the object store, on a volume or on a bucket."
audience: operator
---

# Backups and restore

Part of [Deployment](../deployment.md). Backing up and restoring a deployment, on a volume or on a bucket.

## Backups

State is the PostgreSQL database plus the object store directory (which holds its [layout marker](../concepts/storage.md#layout-marker) and
one folder per owner and repository), and `PYN_SECRET_KEY`. Back up all three; the database
alone is not enough, since file content lives only in the object store. Keep the `.env` file (or `/etc/pyn/pyn.env` on a
native install) too, in a secret store: it holds the secret key and the database password, and `scripts/backup.sh` never
copies it, on purpose, so it does not sit next to the dump. See [Recovery](recovery.md#recovery) for what each loss costs.

[`scripts/backup.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/backup.sh) writes `pyn-<UTC timestamp>/` containing `db.dump` (`pg_dump --format custom`),
`objects.tar` and `SHA256SUMS`, then removes backups older than `RETENTION_DAYS` (default 14).

Neither the installer nor the Compose downloads put the backup scripts in a deployment. Download `scripts/backup.sh` and
`scripts/restore.sh` from the server's release into a `scripts/` folder next to `docker-compose.yml`, as the
[backup guide](../guides/back-up-and-restore.md#get-the-scripts) shows: the scripts use the Compose file one folder above
their own (`scripts/../docker-compose.yml`) unless `COMPOSE_FILE` names another. The commands below run in the folder that
holds `docker-compose.yml`.

```bash
scripts/backup.sh /srv/pyn-backups           # or BACKUP_DIR=... RETENTION_DAYS=30 scripts/backup.sh
```

It works on a running server. The dump is taken first and the objects after: content is uploaded before the revision that
names it, and objects are never changed once written, so the object copy always holds everything the dump refers to (it
may hold a few unreferenced uploads, which nothing removes yet: the server sweeps only temporary files and lapsed upload
sessions, and general cleanup is [garbage collection](https://github.com/avalon-initiative/pyn/issues/207)). Taking them in
the other order could leave a revision without its content.

Schedule it (for example a daily cron entry or systemd timer), copy the backup directory off the host, and keep
`PYN_SECRET_KEY` and the `.env` file in a password manager or secret store, never next to the dump. A backup that has not been restored is not
a backup: restore into a throwaway deployment now and then, as a [restore drill](#restore-drills).

### Permissions and encryption

The scripts run with `umask 077`: a backup is readable only by the account that made it. `pyn-server backup-objects`
sets the same itself (directories 0700, files 0600), so a containerised `SERVER_BIN` or a run by hand is covered too.
Backups made by earlier releases, and directories that already exist, keep their old modes; tighten them with `chmod -R go= /srv/pyn-backups`.

To encrypt, import a GnuPG public key on the backup host and name it in `BACKUP_RECIPIENT`:

```bash
gpg --import ops-public.asc
BACKUP_RECIPIENT=ops@example.org scripts/backup.sh /srv/pyn-backups   # db.dump.gpg and objects.tar.gpg
```

Keep the private key off the backup host. Restoring needs it in the restoring account's keyring, with an agent able to
unlock it; both restore scripts open the backup before replacing anything. For a [bucket deployment](#a-deployment-on-a-bucket)
only the database dump is encrypted by `BACKUP_RECIPIENT`.

#### Encrypting the object copy

The object copy holds all repository content, and PYN does not encrypt it: encryption of the disk or the bucket it lives
in is the supported way.

- A directory copy (`<backup-dir>/objects`): put the backup directory on an encrypted volume, for example LUKS, or the
  encrypted volumes of your provider. Copy it off the host only over an encrypted connection and onto storage that is
  encrypted too, since the files themselves are plain.
- A backup bucket (`--to-bucket`): turn on the bucket's default encryption at rest, or confirm your provider always
  encrypts, and use an `https` endpoint.

Disk and bucket encryption protect lost media and the provider's storage; whoever can read the mounted directory or holds
the bucket credentials still reads everything, so restrict both.

### Signing

`SHA256SUMS` catches damage, not tampering: whoever can write to backup storage can replace a dump and rewrite the sums,
and encryption to a public key does not say who encrypted. To authenticate backups, sign them with a GnuPG key whose
secret half the backup host holds, and name the key to trust when restoring:

```bash
BACKUP_SIGNING_KEY=backups@example.org scripts/backup.sh /srv/pyn-backups           # writes SHA256SUMS.sig too
BACKUP_VERIFY_KEY=<full fingerprint of that key> scripts/restore.sh --yes /srv/pyn-backups/pyn-20260101T040000Z
```

Both backup scripts and both restore scripts take them. Signing is optional; a signing failure fails the backup, and the
signing key must be usable unattended (an agent, or a key without a passphrase) for a scheduled one. With
`BACKUP_VERIFY_KEY` set, a restore refuses, before changing anything, a backup without a good signature by exactly that
key; without it nothing is verified, so set it from your own records, not from the backup storage. Keep the public key in
the restoring account's keyring. The signature covers `SHA256SUMS` and through it the dump, `objects.tar` and `OBJECTS`.
A bucket backup's object copy is not signed: each object is stored under the hash of its content and the copy command
refuses bytes that do not match, but check restored history with `pyn verify`. A signature also does not date a backup:
an older, genuinely signed backup put in a newer one's place is accepted, so check the folder's timestamp is the one you
mean. Whoever controls the backup host can sign anything.

A restore accepts one signature only, from a key that is neither expired nor revoked in the restoring keyring. So once the
signing key expires or is revoked, every backup it signed is refused, including those made while it was valid. Extend the
expiry before it passes and import the updated public key where restores run. After a revocation, or if the expiry
cannot be extended, a restore needs `BACKUP_VERIFY_KEY` unset, which verifies nothing: decide from other evidence that
the backup is genuine, and take a new backup with a new key.

### Restore

[`scripts/restore.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/restore.sh) replaces the database and objects of the Compose deployment with a backup:

```bash
scripts/restore.sh --yes /srv/pyn-backups/pyn-20260101T040000Z
```

It verifies `SHA256SUMS` and reads the dump and the archive to the end, then stops the server, restores the dump into a
new database `pyn_restore` and the archive into `/data/.pyn-restore`, and only when both are complete swaps them in and
starts the server. It then runs `pyn-server check-objects` in the container, because a repository deleted while the backup
ran leaves a dump that names content the archive lacks. The previous database and objects are removed once the new server
is healthy and the check passes (deleted content is then pruned with `prune-deleted-objects`); a failure at any step,
including an unhealthy start, puts them back and starts the server again if it was running. If only the check fails, the
restored server stays up, the previous data is kept as `pyn_previous` and `/data/.pyn-previous`, the script exits non-zero
and says how to go back ([an interrupted restore](#an-interrupted-restore)). Until then the host needs
room for two copies of both. It refuses to run while something else is connected to the database. On a new host, first create `.env` with the original `PYN_SECRET_KEY` and a new
`POSTGRES_PASSWORD` (and the image tag lines the Compose file needs), run `docker compose up --detach --wait db`, then run
the script. It starts the database and the server only, so on a new host finish with `docker compose up --detach --wait`
to start the web app and anything else. Afterwards run `pyn verify` against
a repository to check history integrity ([integrity](../concepts/integrity.md)).

The scripts target the Compose deployment; for another setup the same two parts apply: `pg_dump --format custom` of the
database and an archive of `PYN_DATA_DIR`, dump first. A deployment whose content is in a bucket has scripts of its own,
below.

### What a restored server does

A restored server is the server as it was when the dump was taken, and it acts on that the moment it starts.

- **Webhooks are sent again.** Deliveries pending in the dump go to the real receivers, validly signed, and so do new
  events: [`PYN_WEBHOOK_WORKER`](../configuration.md) defaults to on. Set `PYN_WEBHOOK_WORKER=false` before a restore
  whose server must not deliver.
- **Revoked access returns.** Tokens, sessions and SSH keys removed after the dump work again, accounts disabled or
  deleted since are active, and so are earlier passwords, roles and memberships. Restoring ends none of them. Before
  opening the restored server to users, [end every session and token](recovery.md#after-a-suspected-compromise)
  (`docker compose run --rm server revoke-all-sessions --include-tokens`, or `pyn-server revoke-all-sessions
  --include-tokens` with the restored `PYN_DATABASE_URL`), which does not touch passwords or SSH keys, and repeat every
  password change, key removal, role change, disable and deletion made since the dump.

### Revision numbers after a restore

A restore takes the database back in time, but clients remember the exclusive revision numbers they have seen. So a
restored server never gives one out again: the first write after a restore numbers new versions above the current Unix
time (`r1798000001`, say), new paths included. Nothing needs to be done for this; `pyn verify` accepts the skipped numbers.

The server notices a restore by itself, also while it stays running, when the dump was loaded with `pg_restore` (or any
other copy of the tables) into any database or cluster, any number of times, or the database was copied with
`CREATE DATABASE ... TEMPLATE`. It cannot notice:

- a restore of a **dump taken by an earlier release**, which holds nothing to tell by;
- a **disk or volume snapshot**, a physical backup (`pg_basebackup`) or point-in-time recovery, which bring back the very
  same database.

In those cases run this once before anyone pushes, with the restored `PYN_DATABASE_URL`
(`docker compose run --rm server skip-revision-numbers` with Compose):

```bash
pyn-server skip-revision-numbers
```

`restore.sh` and `restore-bucket.sh` run it themselves. Running it when nothing was restored only skips numbers. It
applies pending migrations, like a server start.

If you roll the server back to v0.4.8 after a restore, only `pyn verify` notices the skipped numbers: it reports a false
`broken_link` for the files numbered since. History, locks, push and merge work, and upgrading again clears it.

### Restore drills

Run a drill on a copy that cannot be mistaken for production, with its own `.env`:

- set `PYN_WEBHOOK_WORKER=false`, and remove the SMTP settings so it sends no mail;
- keep it unreachable for users, since revoked credentials work on it;
- for a Compose drill, use another host, or another project name (`COMPOSE_PROJECT_NAME`) and ports: `restore.sh`
  replaces whatever deployment its Compose file and project name point at;
- for a bucket deployment, point `PYN_DATABASE_URL` at a throwaway database and `PYN_S3_*` at a throwaway bucket or
  prefix, never at the live ones.

Afterwards remove the drill's database and objects: they are a full copy of the data.

### A deployment on a bucket

A deployment that keeps file content in an S3 bucket (`PYN_S3_*`, see [several copies on a bucket](several-copies.md#several-copies-on-a-bucket))
and its metadata in any PostgreSQL, Compose or external, is backed up with
[`scripts/backup-bucket.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/backup-bucket.sh) and restored with
[`scripts/restore-bucket.sh`](https://github.com/avalon-initiative/pyn/blob/main/scripts/restore-bucket.sh). Provisional:
the commands they run are tested against an in-process S3 server, not yet against RustFS or Spaces.

Objects are stored per owner and repository (`<owner>/<repo>/chunks/<hash>` and the other
[keys](../concepts/storage.md#layout)), and the copy keeps that layout, so one repository's objects are one folder of it.
The commands read and write only stores of this layout and refuse a flat store of an earlier release
(`flat-layout store from an earlier release; use a new bucket or data directory`); a backup of such a store, a dump with
its `objects` copy or an `objects.tar` from before this layout, cannot be restored into a server of this release. A restore
target that is empty gets the marker; a target that already holds objects is refused as before.

A backup directory holds one dump per run and one copy of the objects that every dump shares:

```text
/srv/pyn-backups/
  objects/                  the object copy, in the data directory layout (absent with --to-bucket), with its own layout marker
  pyn-20260101T040000Z/
    db.dump                 pg_dump --format custom
    OBJECTS                 where this dump's objects went: "directory ../objects" or "bucket <name>"
    SHA256SUMS
```

```bash
set -a; . /etc/pyn/pyn.env; set +a                     # PYN_DATABASE_URL and PYN_S3_*, as the server has them
scripts/backup-bucket.sh /srv/pyn-backups              # objects into /srv/pyn-backups/objects
scripts/backup-bucket.sh --to-bucket /srv/pyn-backups  # objects into the bucket named by PYN_BACKUP_S3_*
```

It runs on a live server. Each run dumps the database, then copies only the objects the copy lacks: an object already
there at the same size is skipped without being read, since its key is the hash of its content. Dumps older than
`RETENTION_DAYS` (default 14) are removed; the object copy then loses what was
[deleted](#deleted-content-and-retention) before the oldest dump still there. With `--to-bucket` the dumps
still land in the backup directory: copy them off the host. The scripts need `pyn-server` from the server's release
(`SERVER_BIN`, which may be a command that runs the release image with the backup directory mounted) and
the PostgreSQL client tools of the server's major version or newer (`PG_DUMP`, `PG_RESTORE`, `PSQL`). `pg_dump` and `psql`
receive `PYN_DATABASE_URL` on their command line; on a host other users can inspect, keep the password in a `~/.pgpass`
file instead of the URL.

The release image sets `PYN_DATA_DIR=/data`, which is refused beside a bucket, so a containerised `SERVER_BIN` for a
bucket deployment needs the empty line `PYN_DATA_DIR=` in its environment file, next to `PYN_S3_*`, for example
`SERVER_BIN="docker run --rm --env-file /etc/pyn/backup.env -v /srv/pyn-backups:/srv/pyn-backups <image>"`. The images of
v0.4.7 and earlier refuse the empty value too: for them, end the command with
`--entrypoint env <image> -u PYN_DATA_DIR pyn-server` instead of `<image>`. The container writes as uid 10001, so that
user needs write access to a directory copy.

A containerised `SERVER_BIN` also connects to the database: `prune-backup-objects` at the end of each backup,
`check-objects` and `prune-deleted-objects` during a restore. Give the container `PYN_DATABASE_URL`, any
`PYN_DATABASE_ALLOW_*` setting the server uses, the certificate file if the URL names one (`sslrootcert=`), a network
route to the database (`localhost` inside a container is the container itself, unless it shares the host's network) and an
access rule on the database for the address it connects from. Without them a backup is written in full and the script then
exits 1, so a command chained after it does not run.

On the bucket side the commands use only listing, `GET`, `HEAD`, single-key `DELETE` (pruning) and `PUT` (multipart above the multipart threshold, as the
server writes), plus the start-up check the server also runs on a bucket it writes to (write, read back and delete a marker
object). No versioning, replication, lifecycle or batch feature is involved, so RustFS, Spaces and other S3-compatible
services behave the same.

**Consistency rule: the dump first, then the objects.** Content reaches the store before the row that names it is
committed, and an object is never changed once written (its key is its hash), so every object the dump names exists before
the copy starts and the copy, taken after, includes it. The copy may also include objects written after the dump; nothing in
that dump names them. An object that disappears from the bucket during the copy is counted as `vanished` and is not an
error: the server deletes uploads that nothing recorded and content its owner deleted. Keep a backup run shorter than 24 hours, and take a new backup if a repository, account or organization
was deleted while one ran, since its dump may name content the copy lacks.

**Garbage collection must keep that true.** Once garbage collection (#207) deletes unreferenced objects, an object that a
running backup's dump still names could become unreferenced after the dump and be collected before the copy reaches it,
leaving that backup without it. The rule for collection: an object may be deleted only when it was already unreferenced
before the dump of every backup still running started. In practice a grace period longer than the longest backup run (dump
plus copy), counted from the moment the object stopped being referenced, or never collecting while a backup runs. The
backup removes from the copy only what its owner deleted, so an object collected later stays in every copy that holds it.

#### Restore a bucket backup

Stop every copy of the server, then point `PYN_DATABASE_URL` at an empty database and `PYN_S3_*` at an empty bucket (or a
new `PYN_S3_PREFIX`), with `PYN_BACKUP_S3_*` set if the objects went to a backup bucket:

```bash
scripts/restore-bucket.sh /srv/pyn-backups/pyn-20260101T040000Z
```

It checks `SHA256SUMS`, reads the dump to the end, refuses while any other connection to the database is open, whichever
role it belongs to, and names the roles (`RESTORE_IGNORE_SESSIONS=1` skips that check, for example behind a connection
pooler or when only a provider's monitoring role is listed), refuses a database that holds
tables or a store that holds objects, copies the objects first, restores the dump in one transaction, and runs
`pyn-server check-objects`. Objects go first so that an interrupted restore leaves objects nothing names rather than rows
without their content. With `--replace` it adds to the store, overwriting nothing, and renames the database's `public`
schema to `pyn_before_restore` before loading the dump: it is dropped only after the check passes, and renamed back if
loading or checking fails. Into an empty database a failed check leaves the loaded rows in place.

When the check fails, the script exits with an error, and what to do depends on what the check printed:

- **`migration N is not applied`**: the dump is of an older release than `SERVER_BIN`. The check never migrates the
  database, so the dump stays usable by the release that wrote it. With `--replace`, run the same command again with
  `SERVER_BIN` set to that release's `pyn-server`. Into an empty database, run `check-objects` and, once it passes,
  `prune-deleted-objects` with that release's `pyn-server`, or start a server of the newer release once, which migrates
  the database, and then run both. Read [what a restored server does](#what-a-restored-server-does) before starting it:
  it delivers pending webhooks, and access revoked since the dump works again.
- **Lines ending in `: missing`**: the copy lacks content this dump names. Restore another backup, with `--replace` when
  the rows of this one are loaded.
- **Anything else**, such as a bucket or database that did not answer: the backup may be good. `missing: K` also counts
  objects the check could not read, listed with the reason. Fix the cause. With `--replace`, run the same command again;
  into an empty database, where the loaded rows make a second run refuse, run `pyn-server check-objects` and, once it
  passes, `pyn-server prune-deleted-objects`.

Whenever the script stopped before passing and the loaded rows are used all the same, run
[`pyn-server skip-revision-numbers`](#revision-numbers-after-a-restore) with this release before anyone pushes.

After a restore that passed, start the server and run `pyn verify` on each repository ([integrity](../concepts/integrity.md)):
`check-objects` proves the content is there, `pyn verify` that the history is intact. A [restore drill](#restore-drills) is
the same run into a throwaway database and bucket.

#### With the bundled database

Provisional: not yet run against a Docker deployment. The Compose files' database publishes no port, so the dump and the
server commands run inside the Compose project. From the folder that holds the Compose file and `.env`, with the
[bucket settings](several-copies.md#several-copies-on-a-bucket) in `.env`, the empty `PYN_DATA_DIR=` included (or the
override that page gives for v0.4.7 and earlier, which these commands use too):

```bash
export PYN_DATABASE_URL="postgres://pyn:$(sed -n 's/^POSTGRES_PASSWORD=//p' .env)@db:5432/pyn?sslmode=verify-full&sslrootcert=/run/pyn-db-ca/ca.crt"
export PG_DUMP="docker compose exec -T db pg_dump"
export SERVER_BIN="docker compose run --rm --no-deps -T --user $(id -u):$(id -g) -v /srv/pyn-backups:/srv/pyn-backups server"
mkdir -p /srv/pyn-backups
/path/to/pyn/scripts/backup-bucket.sh /srv/pyn-backups
```

The address names `db` because both containers that use it reach the database by that name. The backup directory is
mounted at the same path inside the server container, which runs as your user so that it can write there. With
`--to-bucket`, also `export PYN_BACKUP_S3_BUCKET=<the backup bucket>`: the script records the name beside the dump, and the
server container reads the rest of `PYN_BACKUP_S3_*` from `.env`.

To restore a backup made this way, stop `server` and `web` and leave `db` running, then set the same variables and these
two before [`restore-bucket.sh`](#restore-a-bucket-backup):

```bash
export PSQL="docker compose exec -T db psql"
export PG_RESTORE="docker compose exec -T db pg_restore"
```

#### The commands

```text
pyn-server backup-objects (--to-dir PATH | --to-backup-s3) [--verify] [--jobs N]
pyn-server restore-objects (--from-dir PATH | --from-backup-s3) [--into-non-empty] [--verify] [--jobs N] [--force]
pyn-server check-objects [--jobs N]
pyn-server prune-backup-objects (--in-dir PATH | --in-backup-s3) --oldest-dump STAMP
pyn-server prune-deleted-objects
pyn-server prune-orphaned-objects [--in-dir PATH | --in-backup-s3] [--yes [--remove-most]]
```

- The live store is the one the server uses: the bucket of `PYN_S3_*`, or `PYN_DATA_DIR`. The copy is a directory or the
  bucket of `PYN_BACKUP_S3_*` ([configuration](../configuration.md#s3-compatible-object-store)); the same bucket and prefix as
  the live one, or a directory inside the data directory, is refused.
- The two prune commands read the deletions `PYN_DATABASE_URL` records and remove only those from the backup copy or,
  `prune-deleted-objects`, from the live store; `STAMP` is the UTC time in a backup folder's name, `20260101T040000Z`.
  See [deleted content](#deleted-content-and-retention). They never migrate the database: on one whose schema has no
  deletion records yet (`SERVER_BIN` newer than the server that uses it) they remove nothing and exit with an error.
  `backup-bucket.sh` then reports that the backup itself is complete and exits 1; start a server of the new release once.
- `prune-orphaned-objects` lists, and with `--yes` removes, what no row of the database accounts for: see
  [removing earlier deletions](#removing-earlier-deletions).
- `backup-objects` runs beside a live server and never deletes. It creates directories 0700 and files 0600. `--verify` re-reads each object it copied from the copy
  and compares hashes; `--jobs N` (1 to 64, default 4) is the number of objects handled at once.
- `restore-objects` refuses while a server answers on `PYN_ADDR` (`--force` runs anyway) and refuses a store that already
  holds objects unless `--into-non-empty`. It compares an object already there by size and hash before skipping it, and
  never overwrites one that differs.
- No copy command overwrites a [chunk manifest](../concepts/storage.md#moving-between-stores) either. One is written only
  where there is none, after the chunks it names are at the destination and hash to its key; otherwise it is listed under
  `failed`. A differing manifest already there is counted as `kept` when it is intact, and is a failure when it is not:
  remove that file or key there and run again.
- `check-objects` reads `PYN_DATABASE_URL` and never migrates that database: while a migration of its own release is not
  applied it checks nothing and exits with status 1. Use the `pyn-server` of the release that wrote the database or its
  dump, or start a server of this release on it once. Migrations of a newer release do not stop it. It lists every object
  the database names: revision content, recorded uploads, LFS objects, repository icons and account and organization
  avatars. It checks that the store has each one in the repository's (or owner's) own prefix, and every chunk its manifest
  names, with `HEAD` and the manifest `GET` only, without reading content. An object that only another repository holds
  counts as missing. A missing object is listed as `<owner id>/<repository id> content <id>` (or `lfs`, or `<owner id> avatar <id>`). The summary on standard output is `checked: N objects, M chunks` and `missing: K`, followed
  by the first 20 missing ids; the exit status is 1 when anything is missing.
- It also checks the [object record](../concepts/storage.md#the-object-record) and reports, under `record faults: N`: a
  blob a commit names without a row, a list of pieces that differs from its manifest or names a piece without a row, an
  unknown size, and totals that differ from a full sum. Totals are checked for every repository, the rest only where the
  piece lists are read; the others are counted in a `not checked` line. With only record faults the exit status is 2:
  no content is missing, so the restore scripts warn and carry on.
- The copy commands print progress on standard error and `copied`, `skipped`, `vanished` (when any), `verified` (with
  `--verify`), `kept` (when any) and `failed` on standard output, exiting 1 when anything failed; a re-run continues where one stopped.

### Deleted content and retention

Content leaves backups because its owner deleted it (a repository, an account or an organization), never because it is
old or unused.

| Backup | How long deleted content stays in it |
| --- | --- |
| `backup.sh` | each folder is a whole copy, removed after `RETENTION_DAYS` (default 14) |
| `backup-bucket.sh` | the database dumps for `RETENTION_DAYS`; the shared object copy until the first run after every dump taken before the deletion has been removed |

Both remove expired folders only when a backup succeeds, so the bound is about `RETENTION_DAYS` plus two days with a daily
backup, and nothing expires while backups are not running or are failing. The bucket copy is pruned by
`pyn-server prune-backup-objects`: it removes a deleted repository's prefix, under every owner it had, and a deleted
account's or organization's avatars, only on the database's own record of the deletion and only when it happened at least
an hour before the oldest dump in the backup folder was started. A replaced avatar or icon, and files or history removed
inside a repository that still exists, are not pruned from the copy.

**Deleted branches and rewritten history keep their content.** Deleting a branch or a tag, forcing a deletion, squashing
or rebasing removes the names, not the content: the files, chunks and LFS objects stay in the live store and in backups
until the repository is deleted. [Garbage collection](https://github.com/avalon-initiative/pyn/issues/207) will remove
what nothing reaches; PYN does not have it yet. Until then there is no way to erase one file's content, such as a
committed secret, short of deleting the repository, so change the secret.

**Earlier deletions are not covered.** The retention periods above do not hold for the object copy of a bucket backup, nor
for the live store, for these:

- Repositories deleted before v0.3.3 have no deletion record. Pruning never removes them, however old the dumps are.
- Accounts and organizations deleted before the first release after v0.3.3 have no record either; their avatars stay.
- Repositories deleted under v0.3.3 do have a record, dated at the upgrade to the release after it.

`backup.sh` folders are not affected: each expires as a whole. [Removing earlier deletions](#removing-earlier-deletions)
clears the rest.

- Use one backup folder per object copy, above all per backup bucket: pruning sees only the dumps in the folder it runs
  on. A dump kept elsewhere for longer needs its own object copy kept with it, or its restore reports the pruned objects
  as missing.
- Restoring a dump brings back whatever was deleted after it was taken. The restored database does not know of those
  deletions: repeat them. `restore-bucket.sh` removes from the restored store what the dump records as already deleted.

What deletion removes from the live store, and what it leaves:

| Removed | Kept |
| --- | --- |
| at once: a deleted repository's content, chunks, manifests, LFS objects and icon | until [garbage collection](https://github.com/avalon-initiative/pyn/issues/207): files, history and LFS objects dropped inside a repository (deleted branches and tags, force deletes, rewritten history) |
| at once: a purged account's or deleted organization's avatars | until the repository is deleted: replaced or removed repository icons |
| | until garbage collection: replaced or removed avatars, the parts of a lapsed, cancelled or failed upload, and uploads that were stored and recorded but never committed |

The server records the removal of a deleted repository's or owner's content, and tries every ten
minutes until the store accepts it, logging `object removals are still pending` while one is refused. A deleted repository, account or
organization is cleared a second time at least an hour later. That catches uploads that stored their content before the
second pass; one still storing after it, and not rolled back, leaves content until `prune-orphaned-objects` removes it.

Nothing else keeps a readable copy:

- **Caches.** The server caches no file content. Avatars and icons are served with `Cache-Control: no-cache`, so a
  browser must ask again and is told they are gone. Copies already downloaded (clones, workspaces, archives) are outside
  the server's reach, as is anything a proxy you add is configured to keep.
- **Archives** are built as they are downloaded and not kept.
- **Search.** PYN has no content or code search and builds no index of file content.
- **Presigned URLs.** PYN issues none. Every download, Git LFS included, goes through the server, which checks access on
  each request.
- **Multipart uploads.** An upload to a bucket that fails is aborted. One cut off by a crash leaves parts that no
  listing shows: the lifecycle rule under [bucket versioning](#bucket-versioning) removes them.

#### Removing earlier deletions

Content deleted before PYN recorded deletions is removed with
`pyn-server prune-orphaned-objects`, run with the server's `PYN_DATABASE_URL` and `PYN_S3_*` or `PYN_DATA_DIR`. It
lists one line for each prefix whose repository or owner the database no longer has. Replaced avatars are not listed;
they stay until garbage collection. Nothing is removed without `--yes`.

```bash
pyn-server prune-orphaned-objects                                  # list the live store
pyn-server prune-orphaned-objects --yes                            # remove what it lists
pyn-server prune-orphaned-objects --in-dir /srv/pyn-backups/objects   # or --in-backup-s3
```

Read the list before adding `--yes`; the removal cannot be undone.

- `PYN_DATABASE_URL` must be the database this store belongs to. The command refuses when the store holds nothing that
  database knows, but cannot tell a recent copy of the database from the current one: after restoring an older dump,
  repositories created since look orphaned.
- **Do not run it with `--yes` after restoring an older dump while newer dumps are kept**: the database then lacks
  repositories and accounts those dumps name, and their content would be removed.
- It prints how many prefixes the database knows and how many it does not. One known prefix is enough to get a list, so
  compare the two. When more would be removed than kept, `--yes` also needs `--remove-most`.
- Run it while no backup is running.
- On a backup copy it lists only deletions that have no record (recorded ones are pruned by date, above) and keeps
  replaced avatars. A dump taken before such a deletion may still name the content, so wait until every dump from before
  the upgrade to the release that records it has expired: v0.3.3 for repositories, the release after it for accounts and
  organizations.

### Bucket versioning

Applies to every bucket that holds content: the one of `PYN_S3_*` and the backup bucket of `PYN_BACKUP_S3_*`. PYN deletes
objects by key, without a version id. On a bucket with versioning on (or once on, then suspended) that only adds a delete
marker, and the deleted bytes stay as a noncurrent version. Such a bucket **must** have a lifecycle rule that expires
noncurrent versions; without one, a deleted repository's content is kept forever.

- The rule acts only on noncurrent versions. Objects are named by the hash of their content and never overwritten with
  other bytes, so live content does not expire. Add no rule that expires current objects: age or inactivity is never a
  reason to remove content.
- Its number of days is added to every retention period on this page.
- Also let it remove expired delete markers, and abort incomplete multipart uploads after a few days: an upload cut off by
  a crash leaves parts that are not listed as objects.
- Leave object lock and legal holds off: they keep versions that the deletion promise requires to go.

With the AWS CLI, which also speaks to other S3-compatible services through `--endpoint-url` (check your provider
supports these actions):

```bash
aws s3api put-bucket-lifecycle-configuration --bucket my-pyn-content --lifecycle-configuration '{"Rules":[{
  "ID":"pyn-deleted-content","Status":"Enabled","Filter":{"Prefix":""},
  "NoncurrentVersionExpiration":{"NoncurrentDays":7},
  "Expiration":{"ExpiredObjectDeleteMarker":true},
  "AbortIncompleteMultipartUpload":{"DaysAfterInitiation":7}}]}'
```

This call replaces the bucket's whole lifecycle configuration. Provisional: PYN does not set or check these rules, and
they are not tested against RustFS or Spaces.

### An interrupted restore

A restore that fails puts the previous data back by itself. One that is killed outright (power loss, `kill -9`) cannot;
the next run then refuses and nothing is lost.

- **Bucket deployment**, schema `pyn_before_restore` present: it holds the previous data. To go back, run
  `DROP SCHEMA public CASCADE; ALTER SCHEMA pyn_before_restore RENAME TO public;` and start the server, or run the
  restore again afterwards.
- **Compose**, database `pyn_previous` or `/data/.pyn-previous` present: stop the server (`docker compose run --rm
  --no-deps --entrypoint sh server` then gives a shell on `/data`). If `pyn_previous` exists, it is
  the previous database: connected to the `postgres` database, rename `pyn` to `pyn_restore` and `pyn_previous` to `pyn`,
  then drop `pyn_restore`. If `/data/.pyn-previous` exists, it holds the previous objects: when `/data/.pyn-moved` also
  exists, delete everything else in `/data` except `.pyn-previous` and `.pyn-restore`; then move the contents of
  `.pyn-previous` back into `/data` and remove `.pyn-previous`, `.pyn-restore` and `.pyn-moved`. Run the restore again.
- If the server had already started healthy on the restored data and only the cleanup was interrupted, or the restore only
  failed its object check and you accept the restored data, keep what is in
  use instead: drop `pyn_previous` and remove `/data/.pyn-previous` and `/data/.pyn-moved`.
