---
title: "Back up and restore a server"
description: "Take a backup of a Compose deployment, and restore it on the same host or a new one."
audience: operator
---

# Back up and restore a server

Goal: a backup you have proven you can restore, holding the database, the stored file content and, kept apart, the secret key.

## Before you start

- A Docker Compose deployment ([getting started](../getting-started.md), [quickstart](../quickstart.md)) and a shell on its
  host, in the folder that holds `docker-compose.yml` and `.env`. For a native install, see the note at the end.
- A copy of `.env` in a password manager or secret store. It holds `PYN_SECRET_KEY`, which the backup deliberately leaves out.

## Get the scripts

The scripts expect to sit in a `scripts/` folder next to `docker-compose.yml` (or set `COMPOSE_FILE`). Take them from the
same release as the server:

```bash
mkdir -p scripts
for s in backup.sh restore.sh; do
  curl -fsSL https://raw.githubusercontent.com/avalon-initiative/pyn/$TAG/scripts/$s -o scripts/$s
done
chmod +x scripts/backup.sh scripts/restore.sh
```

`$TAG` is the release tag, as in the [quickstart](../quickstart.md#1-start-a-server).

## Back up

1. Run a backup; the server can keep running:

   ```bash
   scripts/backup.sh /srv/pyn-backups
   ```

   You see `backup written to /srv/pyn-backups/pyn-<UTC timestamp>`, a folder holding `db.dump`, `objects.tar` and
   `SHA256SUMS`, and a reminder that `.env` and `PYN_SECRET_KEY` are not included. Backups older than 14 days are removed
   (`RETENTION_DAYS=30 scripts/backup.sh ...` keeps more).

2. Schedule it, for example a daily cron entry:

   ```text
   0 4 * * * cd /srv/pyn && scripts/backup.sh /srv/pyn-backups
   ```

3. Copy the backup folder off the host. Keep it apart from `.env`. The folder is readable only by its owner; to encrypt it as well, see
   [permissions and encryption](../deployment/backups.md#permissions-and-encryption), and to let a restore check who made it, see
   [signing](../deployment/backups.md#signing).

## Restore

1. On a new host only: put the original `.env` in place (the same `PYN_SECRET_KEY`; a new `POSTGRES_PASSWORD` is fine), with
   `docker-compose.yml` and the scripts, and start the database:

   ```bash
   docker compose up --detach --wait db
   ```

2. Restore. This replaces the deployment's database and stored content:

   ```bash
   scripts/restore.sh --yes /srv/pyn-backups/pyn-20260101T040000Z
   ```

   The script checks `SHA256SUMS` first and stops if a file is damaged. Then it stops the server, restores the database
   and objects beside the current ones, swaps them in, starts the server, and prints `restored from <folder>`. If any step
   fails, the current data is kept ([restore](../deployment/backups.md#restore)). New revision numbers then start at the
   current time ([why](../deployment/backups.md#revision-numbers-after-a-restore)); after a disk snapshot or a
   point-in-time recovery, run `docker compose run --rm server skip-revision-numbers` yourself.

3. Before letting anyone in, end every session and token. A restore brings back access revoked since the dump
   ([what a restored server does](../deployment/backups.md#what-a-restored-server-does)):

   ```bash
   docker compose run --rm server revoke-all-sessions --include-tokens
   ```

   Everyone signs in again, and tokens and service credentials have to be created anew. Passwords and SSH keys are not
   touched: repeat any password change, key removal, role change, disable or deletion made since the dump.

4. Start the rest of the stack (the script starts only the database and the server, so on a new host the web app is not
   running yet), then sign in again and check the server and the history:

   ```bash
   docker compose up --detach --wait
   curl -fsS http://localhost:8080/healthz
   pyn login alice
   pyn verify -v --repo alice/game
   ```

   `pyn verify` prints nothing for intact history, and with `-v` ends `... : ok`; a break is printed as a row and exits 1.

5. Restore into a throwaway deployment now and then: a backup that has not been restored is not yet a backup. Give that
   deployment its own `.env` with `PYN_WEBHOOK_WORKER=false`: a restored server otherwise sends pending webhooks to the
   real receivers, and credentials revoked since the dump work on it again
   ([restore drills](../deployment/backups.md#restore-drills)).

A native (systemd) install has no Compose services for the scripts to use; the same two parts apply by hand:
`pg_dump --format custom` of the database, then an archive of `PYN_DATA_DIR`, in that order.

A deployment that keeps file content in an S3 bucket uses `scripts/backup-bucket.sh` and `scripts/restore-bucket.sh`
instead, with the same order: the dump first, then the objects. See [a deployment on a bucket](../deployment/backups.md#a-deployment-on-a-bucket).

## Related

- [Deployment: backups](../deployment/backups.md#backups) and [restore](../deployment/backups.md#restore): what is in a backup and why the
  dump comes first.
- [Recovery](../deployment/recovery.md#recovery): a lost administrator, [secret key](../deployment/recovery.md#lost-secret-key), database password or `.env`.
- [Tamper-evident history](../concepts/integrity.md): what `pyn verify` checks.
- [Content storage](../concepts/storage.md) and [moving the object store](../deployment/several-copies.md#moving-the-object-store).
