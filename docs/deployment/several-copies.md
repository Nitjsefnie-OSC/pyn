---
title: "Running several copies"
description: "Several server copies on one database, on a bucket, and moving the object store."
audience: operator
---

# Running several copies

Part of [Deployment](../deployment.md). More than one server copy: sharing a database and a bucket, and moving the object store.

## Several server copies

Setting `PYN_INSTANCES` above 1 declares that several server processes share one database; the server then refuses to
start without `PYN_DATABASE_URL` and shared content storage (a bucket, below, or `PYN_DATA_DIR` on a shared volume). What is and is not safe is listed in
[scale-out](../concepts/scale-out.md). In practice:

- All copies use the same PostgreSQL database and the same content storage: one S3 bucket ([below](#several-copies-on-a-bucket)),
  or the same `PYN_DATA_DIR` on shared storage (a network file system that supports atomic rename and hard links). They also
  share the same `PYN_SECRET_KEY` and the same `PYN_SETUP_TOKEN` until set up.
- Put a load balancer in front; sessions and CSRF live in the database, so any copy can answer any request. [Load balancing](../load-balancing.md) covers the layouts, health checks, draining, timeouts and client addresses.
- Keep clocks in sync (NTP). Set `PYN_WEBHOOK_WORKER=false` on copies that should not deliver webhooks, but leave at least
  one delivering.
- The caps on concurrent uploads, expensive requests and merges are per process on purpose: each bounds one copy's memory and CPU, so N copies allow N times the cap ([scale-out](../concepts/scale-out.md)).

The Compose file is single node; for several copies run the same image as separate services or hosts, with a bucket or
with the shared volume mounted at `/data`.

### Several copies on a bucket

With `PYN_S3_BUCKET` the copies need no shared volume: file content lives in an S3-compatible bucket and metadata in
PostgreSQL. The example is DigitalOcean Spaces; another provider changes only the endpoint, region and keys.

1. Create a Space in a region, for example `nyc3`, with file listing restricted (a private bucket: pyn never serves objects
   publicly), and a key pair (Spaces access key and secret) scoped to that Space if the
   provider allows it.
2. Put the settings in the environment of every copy:

   ```
   PYN_INSTANCES=2
   PYN_DATABASE_URL=postgres://...?sslmode=verify-full&sslrootcert=/path/ca.crt
   PYN_S3_ENDPOINT=https://nyc3.digitaloceanspaces.com
   PYN_S3_REGION=nyc3
   PYN_S3_BUCKET=my-pyn-space
   PYN_S3_ACCESS_KEY_ID_FILE=/run/secrets/spaces_key_id
   PYN_S3_SECRET_ACCESS_KEY_FILE=/run/secrets/spaces_secret
   PYN_DATA_DIR=
   ```

   The empty `PYN_DATA_DIR=` is needed in every container: the image sets it to `/data`, which the server refuses beside
   a bucket, and an empty value counts as unset there. With the shipped Compose files these lines go in `.env`; in your
   own service definitions set it the same way (the [Helm chart](kubernetes.md) takes care of it). The images of
   v0.4.7 and earlier refuse the empty value and their Compose files ignore it: they need
   `entrypoint: [env, -u, PYN_DATA_DIR, pyn-server]` under `server` in a `docker-compose.override.yml` next to the Compose
   file, which keeps working with later releases.

   The shipped files also set `PYN_DATABASE_URL` to their bundled database, and a value in `.env` does not replace it: to
   use another database, set it under `environment:` of `server` in a `docker-compose.override.yml`.

   Use `https://<region>.digitaloceanspaces.com` as the endpoint (without the Space's name: with the default
   virtual-host addressing the server puts the bucket in front of the host itself). Keep `PYN_S3_PATH_STYLE` unset for
   Spaces; set it to `true` for MinIO and other servers that cannot resolve `<bucket>.<host>`. `PYN_S3_PREFIX` lets
   several installations share one Space. Content is laid out per owner and repository under the prefix
   ([layout](../concepts/storage.md#layout)); use an empty Space or a new prefix, because a bucket that holds objects of
   the earlier flat layout is refused.
3. Start the copies. Each one writes, reads back and deletes a marker object before it serves, so a wrong key, an
   unreachable endpoint or a missing Space stops it at start with the failed operation and status in the message
   (`S3 PutObject failed: HTTP 403 ...`). The first copy to start on an empty bucket writes the layout marker
   (`.pyn-layout` under the prefix); copies starting together may each write it, with the same content. A bucket with
   objects and no marker stops the copy with `flat-layout store from an earlier release; use a new bucket or data
   directory`. `GET /v1/admin/settings` (as an administrator) shows `storage` with the kind,
   the bucket and `ok` or `degraded`; `GET /healthz` stays a plain liveness check so a store outage does not make a load
   balancer drop every copy.

What the provider's behaviour means for you (details in [provider notes](../concepts/storage.md#provider-notes)):

- Spaces is the first hosted target but has not yet been confirmed against a real Space; run the opt-in suite described
  in [storage](../concepts/storage.md#tests) with a throwaway Space before relying on it.
- Throttling (`429`, `SlowDown`) and `5xx` answers are retried with backoff (`PYN_S3_MAX_RETRIES`), so a provider's
  request-rate limits show up as slower pushes until the retries run out, then as a `storage_error`.
- Content over 5 GiB goes up by multipart, whose parts must be at least 5 MiB; an upload cut off by a crash leaves parts
  that count against your quota until aborted, so add a lifecycle rule that aborts incomplete multipart uploads.
- A bucket policy that hides missing keys behind `403` (no list permission, as on AWS S3) makes the store report errors;
  grant list permission on the bucket.
- The spool directory (`PYN_S3_SPOOL_DIR`) must hold the largest object being uploaded; in the container image `/tmp` is
  memory-backed, so point it at a volume when large files are expected.

### Moving the object store

`pyn-server migrate-objects` copies every stored object and chunk manifest from a data directory into a bucket, or from a
bucket back into a directory, so an existing install can change store without losing history. It runs on the host, next to
`recover-admin`, and exits.

```
pyn-server migrate-objects (--from-data-dir PATH | --from-s3) (--to-data-dir PATH | --to-s3)
                           [--dry-run] [--verify] [--jobs N] [--force]
```

- A side is either a data directory (`--from-data-dir` / `--to-data-dir`, the path given explicitly; `PYN_DATA_DIR` is not
  read) or the bucket (`--from-s3` / `--to-s3`) described by the `PYN_S3_*` variables, with the same `_FILE` variants as the
  server. Exactly one side is the bucket for a move between a directory and a bucket; two directories also work. Both sides
  the bucket is refused, as is the same directory (or one inside the other).
- `--dry-run` reads and compares but writes nothing (no directory is created, no marker is written to the bucket) and
  prints what would be copied.
- `--verify` re-reads every object and manifest it copied from the destination and compares hashes, failing the run on any
  difference. Objects already present are always compared by size and hash before being skipped, so a run with or without
  `--verify` never trusts what is there.
- `--jobs N` (1 to 64, default 4) is the number of objects handled at once.
- `--force` runs although a server answers on `PYN_ADDR` (default `127.0.0.1:7878`). Without it the command refuses, because
  chunk and manifest writes from a live server would interleave with the copy. That check only sees a server reachable on
  that address from this host; stopping every copy, on every host, is up to the operator.
- Progress lines (counts and bytes, never credentials) go to standard error. The summary goes to standard output:
  `copied` (or `would copy`), `skipped`, `verified` with `--verify`, `kept` when any, and `failed`, followed by the failing keys (the first
  20, then a count). The exit status is 0 when nothing failed and 1 otherwise, including a failure to reach either store.
- The folders of open resumable uploads are not copied: an upload that is open during a move starts again on the new store.
- The command never deletes from either side. Run again after any failure: what is already in the destination is skipped,
  so a run can be interrupted and resumed, and a run right after a clean one copies nothing. An object that exists in the
  destination with different content is reported, not overwritten; remove it there by hand and run again. A chunk manifest
  is [checked before it is written](../concepts/storage.md#moving-between-stores) and never overwrites one: a differing
  intact one is counted as `kept`, a differing damaged one is a failure.

Cutover from a data directory to a bucket:

1. Stop every copy of the server, so nothing writes during the copy. Back up first (`scripts/backup.sh`).
2. Set `PYN_S3_*` in the shell, then check the plan:
   `pyn-server migrate-objects --from-data-dir /data --to-s3 --dry-run`.
3. Copy with verification: `pyn-server migrate-objects --from-data-dir /data --to-s3 --verify`. In the container image,
   `docker compose run --rm -e PYN_S3_ENDPOINT=... server migrate-objects --from-data-dir /data --to-s3 --verify`
   with the data volume mounted.
4. Run it once more: it should report `copied: 0` and `failed: 0`.
5. Switch the configuration: set `PYN_S3_*` and unset `PYN_DATA_DIR`, or in a container set it empty
   ([above](#several-copies-on-a-bucket)), since the server refuses a data directory beside a bucket. Then start the server. Check `GET /v1/admin/settings` shows `storage` kind `s3` and clone a repository.
6. Keep the old directory until you have used the new store for a while; it is untouched and the way back
   (`--from-s3 --to-data-dir /data`) works the same way.

Moving to a bucket needs list permission on it (the command lists keys), and a bucket whose objects were also written by
something else is copied as it is: only keys in pyn's layout are listed. Both sides must use the
[layout by owner and repository](../concepts/storage.md#layout): a flat store of an earlier release is refused on either
side (`flat-layout store from an earlier release; use a new bucket or data directory`), nothing converts it, and an empty
destination is marked with the layout marker.
