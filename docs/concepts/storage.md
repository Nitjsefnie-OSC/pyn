---
title: "Content storage"
description: "How file content is stored: the layout by owner and repository, streaming, byte ranges and the chunked format."
audience: operator
---

# Content storage

How pyn stores file content. Provisional where marked.

## Model

Content is stored as objects addressed by their git blob id: the hash of `blob <len>\0` followed by the uncompressed
bytes. A pyn server repository is always SHA-256, so an id is 64 hex digits; the algorithm is part of
the id type (`ObjectId`, in `pyn-object`) and a SHA-1 id is never stored. Chunks are the exception: they keep the raw
SHA-256 of their bytes as their internal key, so the physical layout below is unchanged. Storage knows nothing about
whether a path is `shared` or `exclusive`, so a path that changes mode needs no data movement
([modes over time](pyn-toml.md)).

## Layout

One server uses one store, a data directory or one bucket, and lays content out per owner and repository
(decision #1393). Keys carry ids, never names, so renaming a repository or an account moves nothing; the owner is the
account id (`u...` for a user, `o...` for an organization) and the repository is its repository id. File paths are never
part of a key. Inside a repository, content stays addressed by hash:

| Key (under `PYN_S3_PREFIX` or the data directory) | Holds |
| --- | --- |
| `<owner>/<repo>/chunks/<hash>` | File content: whole objects up to 1 MiB and the chunks of larger ones, and repository icons |
| `<owner>/<repo>/manifests/<hash>` | The chunk manifest of a larger file, under the file's blob id |
| `<owner>/<repo>/lfs/<hash>` | [Git LFS](lfs.md) objects, with their manifests at `<hash>.cm` |
| `<owner>/<repo>/uploads/<id>/<hash>` | The parts of one unfinished [resumable upload](lfs.md#the-tus-transfer-adapter), under a random id the server draws; never content, never shared between uploads, removed when the upload finishes, is cancelled or lapses |
| `<owner>/avatars/<hash>` | The owner's avatars |
| `.pyn-layout` | The [layout marker](#layout-marker), at the root |
| `.pyn-hash` | The [hash record](#hash-record), at the root |

The filesystem store adds a two-character directory under each kind (`chunks/ab/cdef...`) so no directory grows without
bound; a bucket has no such directory. An id that is not plain letters, digits, `_` or `-` is written with `%XX`
escapes, so a key never leaves its prefix.

What this means:

- **Deduplication is within one repository.** The same bytes in two repositories are two objects. Per-repository records
  of the ids a repository may reference stay the isolation guarantee; the layout adds a physical separation under them.
- **A fork is a full copy.** Forking copies the objects the fork's records name from the source's prefix to the fork's,
  on the store's side (S3 `CopyObject`, a file copy on disk), and the space counts for the forker ([limits](limits.md)). A
  default-branch fork copies only what that branch reaches, the files of its trees and revisions with their pieces. The copy runs in a task that outlives the request, and an
  object the fork's records name that the source no longer holds fails the fork, which is then removed again. A server
  that stops in the middle of the copy cannot do that cleanup and leaves a fork with missing objects, which
  `check-objects` reports.
- **A transfer** is a storage primitive a future repository transfer will use (the server has no transfer operation yet,
  #1613): `ObjectBackend::move_repo` copies the keys under the new owner's id, then deletes the old ones. It is
  copy-then-delete, not atomic.
- **Deleting a repository removes its prefix**, content and LFS objects included. Its audit log stays. The removal runs in
  a task that outlives the request and is best-effort: if it fails, or the server stops in the middle, the objects that
  remain are unreachable (`check-objects` checks what the database names, so it does not list them) and garbage
  collection (#207) will remove them.
- **Usage per owner and per repository** is a prefix.

The code has two traits. `ObjectStore` is the store over one space (one repository's content, its LFS objects, or one
owner's avatars) and does what it always did. `ObjectBackend` is the whole store: it hands out the `ObjectStore` of a
space (`store(&Space)`), lists every key of every space (`list_all`, for `migrate-objects`, the backup commands and
`check-objects`), copies and deletes whole prefixes, and keeps the layout marker and the hash record. The filesystem, S3 and memory backends
pass one contract suite ([tests](#tests)).

### Layout marker

The first time a server uses an empty store it writes the object `.pyn-layout` (`pyn-object-layout 1`) at the store's
root, under `PYN_S3_PREFIX` on a bucket. A store that holds objects but no marker is a store of an earlier release, whose
keys were the content hash alone, and the server refuses to start with
`flat-layout store from an earlier release; use a new bucket or data directory`, so such a store is never half used.
`migrate-objects`, `backup-objects`, `restore-objects` and `check-objects` apply the same rule to every store they read
or write, and mark an empty destination. Several copies starting at once on an empty store may each write the marker;
the content is the same. A marker this release does not know (a newer layout) is refused too.

**The layout is not compatible with the earlier flat layout, and there is no converter.** Start a new data directory or
a new bucket (or a new `PYN_S3_PREFIX`); a flat store is refused, never converted. A backup taken before this layout
cannot be restored into a server of this release for the same reason.

### Hash record

Beside the marker, `.pyn-hash` (`pyn-object-hash sha256`) records the hash the store's keys are derived with. The server,
and the commands that write a store, add it to an empty store and to a marked store that has none; a store without it
holds SHA-256 keys. Commands that only read a store write nothing. A record naming anything else is refused. Releases up
to v0.4.0 ignore the object, so they keep working on a store that has it. It records what is already used: no key or hash
changes.

Each repository also records its object format in the database (`sha256`, the only one; what
[adding another](../hash-algorithms.md) takes). A fork keeps its source's, and a
value the server does not know is refused.

## Streaming

The `ObjectStore` trait (one space, see [layout](#layout)) works on streams: `put_stream` writes from a reader while hashing (the caller declares the length up front, so the blob header can be hashed
as the bytes stream; a body of any other length is refused as `length_mismatch`) and enforces a size limit,
`read` returns the object or a byte range as a stream, `delete` removes an object and `delete_manifest` removes a chunk manifest, each without the other key of the same id. Whole-buffer `put` and `get` remain
as conveniences. The server streams uploads (`PUT /v1/repos/{owner}/{name}/objects`, up to 16 GiB per object, then
`413 object_too_large`; the `Content-Length` is the declared length, and a request without one is refused) and downloads, and `GET .../content` honours a single `Range: bytes=` header (`206`, or
`416` outside the content). The CLI streams uploads and `pyn get --output` downloads.

## Compression

The filesystem store compresses with zstd (level 3) when a probe of the object's first 64 KiB saves at least 5%;
objects under 512 bytes and already-compressed content stay raw. The per-blob marker is the file name: a compressed
object is `<id>.zst` beside where `<id>` would be, so existing raw objects keep working and content that happens to
look like a compressed frame is never misread. The key is always derived from the uncompressed bytes, `size` reports the
uncompressed length, and a damaged compressed object is an error, not a short read. The memory store keeps raw bytes.

## Chunking

Objects over 1 MiB are split by content-defined chunking (a gear-hash cut with normalised masks: 256 KiB minimum,
1 MiB average, 4 MiB maximum) into chunks stored as ordinary blobs, so each is compressed and deduplicated on its own.
A small manifest, stored under the whole content's blob id (in `manifests/`, see [layout](#layout)), lists the chunks' raw SHA-256 digests and lengths. Reads,
sizes and byte ranges work on the whole object; an insertion near the start of a large file changes only the chunks around
it. `ChunkedStore` wraps any store that can keep manifests (`ChunkedBackend` does so for every space of a backend), and the server uses it over the filesystem, S3 or memory backend.
Chunks are not removed when an object is deleted: reclaiming them is garbage collection.

## Chunked transfer

Over HTTP a client can send a large file as chunks (decision #76: plain HTTP, no new format):

1. Cut the file with the shared algorithm (`pyn-chunk`; the CLI and server use the same one) and take the raw SHA-256 of
   each chunk.
2. `POST /v1/repos/{owner}/{name}/objects/missing` with the digests (at most 10000 per call) returns the ones the
   repository cannot reference yet (see [per-repository visibility](#per-repository-visibility)); a client uploads those.
3. `PUT .../objects/chunk` each missing chunk (at most 4 MiB); the response is its raw SHA-256 key. Whole objects go to
   `PUT .../objects` instead and get their blob id.
4. `POST .../objects/assemble` with the ordered chunk digests, each of which the repository must know (else
   `400 object_missing`); an empty list is `400 invalid_request` (an empty file is uploaded as a blob with `PUT .../objects`). The server sums the chunk lengths for the blob header,
   reads the chunks, computes the blob id of their concatenation (the client cannot claim one), stores the manifest, and
   returns that id to use in a commit. The CLI also hashes the file itself while cutting it and checks the two agree.

Repeating the sequence after a failure uploads only what is still missing. `GET .../content` sends `X-Pyn-Content` (the
content's blob id) and honours `Range`, so the CLI downloads through a `.pyn-part-<hash>` file beside it, continues a partial one with a `Range`
request, verifies the blob id, and only then moves the file into place. Files at or under 1 MiB use the single `PUT`; every
larger upload the CLI makes (check-in, commit, push, merge resolution, conversion) goes up as chunks, so no request for a
file's content carries more than 4 MiB, under the request body limits of the proxies and tunnels a server is often behind
([request body limits](../deployment/operations.md#request-body-limits)). The CLI uploads the missing chunks of a file four at a time,
sends a chunk, a small object or a `missing` or `assemble` call again (three tries in all) when it fails without an answer or
with a 5xx, 408 or 429, and a clone downloads the files over 1 MiB four at a time. With
[packed transfer](commits.md#packed-transfer) files at or under 1 MiB travel inside the pack instead, and a large file's
assembly is a frame of the packed push rather than its own request; its chunks still go up through `PUT .../objects/chunk`.

A refused upload names the file and its size, and says who refused it: the server (`413` with its `object_too_large` body) or
something in front of it (a `413` without the server's error body, which the server never saw).

## The object record

The database keeps one row for every piece of content a repository stores: each whole file, and each
[chunk](#chunking) of a larger one. A larger file's row carries the list of its chunks and counts nothing itself, so
every piece is [counted](limits.md#what-can-be-limited) once. LFS objects have the same record of their own. Totals per
repository are kept as rows change.

A commit marks what it names. After an upgrade from a release without the record, the running server fills it in the
background: first the rows, from the revisions, then the chunk lists, from the manifests in the store, one file at a
time. It can be stopped at any point and continues at the next start. A repository whose manifests cannot all be read
stays unread and is tried again at the next start. `pyn-server check-objects` compares the record with the store
([the commands](../deployment/backups.md#the-commands)).

## Per-repository visibility

Each repository keeps its objects under its own [prefix](#layout), deduplicated by id inside it, and a record of the object
ids it may reference. An id enters the record when it is uploaded through that repository
(`PUT .../objects`, `PUT .../objects/chunk`, `POST .../objects/assemble`, or a frame of a packed push or of
`POST .../objects/packed`), and any content named by one of the
repository's commits counts as recorded, as do the pieces of a large file. Check-in, changesets, pushed trees, restore and merge resolutions accept a
content id only if the repository may reference it, and answer `400 object_missing` otherwise. `objects/missing` answers
relative to the repository, so an id another repository uploaded is reported missing; the client uploads it and the bytes
land under this repository's prefix. The answer is the same whether or not the store holds the id. Reading a blob by id
(`GET .../objects/{id}`) requires a commit of the repository to name it, so neither an upload not yet committed nor a
single piece of a file can be read. Existing repositories are seeded from
their revisions by the migration; the chunks of content from before the record existed are uploaded again on first use.

An upload that no revision names yet is counted against the repository's unreferenced-upload ceiling (32 GiB by default; [`PYN_MAX_UNREFERENCED_UPLOAD_BYTES`](../configuration.md)). Past it,
an upload is refused with `409 storage_limit_reached`, naming the repository. The bytes stop counting when a commit
names them. An assembled object counts through its chunks, each once, and pieces the repository already keeps do not
count again. Blobs an [LFS object](lfs.md) of the repository names
do not count either. These unreferenced records are also the input
a future garbage collection works from.

An upload that fails or is dropped after storing bytes deletes nothing: the bytes stay in the store, unrecorded, and
garbage collection (#207) reclaims them after a grace period. Deleting inline could remove a chunk or blob that a second
upload of the same bytes in the same repository had meanwhile recorded. The same holds for superseded avatars and for
the pieces of a resumable LFS upload that was open before the upgrade that gave uploads their own folder. What is
still deleted inline is content already unreachable by design: a deleted repository's or owner's prefix,
`prune-orphans`, and the folder of a finished, cancelled or lapsed resumable upload, which no other upload or commit
can name (see [upload folders](#upload-folders)).

### Upload folders

Each resumable upload keeps its parts under `<owner>/<repo>/uploads/<id>/`, where the id is 128 random bits the server
draws when the upload opens. The id is recorded on the upload's session, never taken from a client, and the parts
are never recorded as content. The whole folder is removed once the upload finishes (after the object is joined and
verified), is cancelled or lapses, and removing the repository removes it with the rest of its prefix.

The removal runs after the transaction that ended the session has committed and never fails the request. The same
transaction records the folder, with its size, as pending removal, so a server that stops in between, or a removal the
store refused, is finished by the sweep of lapsed uploads (ten minutes). Each pending row carries a time before which
the sweep leaves it alone: a finished upload's folder is held for ten minutes, and the server joining it renews that
every two minutes while it works, so a long join of a large file is never cut from under it, while a stopped server's
row simply runs out. A removal the store refused is held for ten minutes before the next try, so one that keeps
failing never blocks the others. Opening an upload does not remove other uploads' folders; only the background sweep
does. Removing a folder leaves the shared `uploads/` directory alone, so it cannot race another upload creating its
own. Parts count toward no storage limit; the check before a new LFS upload counts those of open uploads, and of
cancelled or lapsed ones until their folder is gone. A finished upload counts as the object it became.

An upload open before the upgrade keeps its parts among the LFS objects and finishes as before; what a cancelled or
lapsed one of those leaves counts as `failed_bytes` until it is reclaimed.

`migrate-objects` and the backup and restore commands skip these folders, and `check-objects` never names them: an
unfinished upload is not content. `prune-orphaned-objects` lists and removes the upload folders of existing
repositories that no open upload and no pending removal owns.

Until then the bytes of a failed upload (and of a lapsed or cancelled resumable one opened before the upgrade) are recorded per repository as `failed_bytes`, which have a ceiling of their own and count against no storage
limit ([limits](limits.md#failed-uploads)); reclaiming them lowers the count. They are recorded in the
metadata store, so the count survives a restart and is the same for every server copy.

A chunk manifest is create-only on every store: a second put under the same id keeps the first and succeeds, because the
id is the hash of the content. Assembling content that is already stored from another set of chunks therefore never
swaps the manifest under a published object. The filesystem store links the manifest into place without replacing it;
S3 checks for the key before the put, so two assemblies of the same content at the same instant can still both write.

While an upload streams in, the server writes it to a temp file named `.tmp-` and a random 128-bit suffix in the root of the data
directory, created exclusively, and links it into place without replacing an object that exists. The temp file is
removed on every outcome, including a dropped connection. Temp files older than an hour, left by a process that died,
are removed at start and every 15 minutes.

## S3-compatible store

`pyn-s3` implements the object backend for any S3-compatible service (AWS S3, DigitalOcean Spaces, Cloudflare R2, MinIO), so
several server copies can share one bucket instead of a shared volume. It is provisional. An existing filesystem store
moves into a bucket (and back) with [`pyn-server migrate-objects`](#moving-between-stores).

### Choosing the store

The server picks its content store from the environment at start: `PYN_S3_BUCKET` selects the S3 store, otherwise
`PYN_DATA_DIR` the filesystem store. With neither, the server does not start unless `PYN_DATA_ALLOW_IN_MEMORY=true` asks for
memory (lost at restart). The two are exclusive: both set stops the server,
because the data directory holds only objects, so there is nothing to keep there beside a bucket. An empty `PYN_DATA_DIR`
counts as unset beside a bucket and stops the server without one, whether or not memory was asked for. The settings are in
[configuration](../configuration.md#s3-compatible-object-store). A versioned bucket needs a lifecycle rule that
expires noncurrent versions, or deleted content stays ([bucket versioning](../deployment/backups.md#bucket-versioning)).
Before serving, the server writes, reads back and deletes
a marker object under the prefix and stops with the failed operation and its HTTP status if that fails (a wrong key, a
missing bucket, an unreachable endpoint). While running it repeats the check every 30 seconds without stopping anything;
`GET /v1/admin/settings` returns `storage: {kind, bucket, status}` with `status` `degraded` while it fails, and never the
endpoint or credentials. `GET /healthz` stays a liveness check and does not depend on the store.

The client is written in house on `reqwest` (rustls) with AWS Signature Version 4: no AWS SDK and no new runtime
dependency. It sends only the headers it chooses: `Authorization`, `x-amz-date` and the plain full-payload
`x-amz-content-sha256`, never `aws-chunked`, `x-amz-checksum-*` or `Expect: 100-continue`, which several S3-compatible
services mishandle. Requests are virtual-host style (`https://<bucket>.<host>/<key>`) by default and path style
(`https://<host>/<bucket>/<key>`) by option; `http://` is accepted for a server on this machine, and elsewhere only with
`PYN_S3_ALLOW_PLAINTEXT`. Redirects are not followed. The secret key is never logged, and the settings' `Debug` output redacts it.

Operations used: PutObject, GetObject (with `Range`), HeadObject, DeleteObject, CopyObject (inside the bucket, for a
fork), and for a spooled put over 5 GiB the multipart calls (create, upload part, complete, abort). The running server
lists the bucket (ListObjectsV2) only to check the [layout marker](#layout-marker) at start and to remove a repository's
prefix; [`migrate-objects`](#moving-between-stores) and the backup commands list it throughout. All of them need list
permission on the bucket they read or write. A repository deletion deletes the keys of its prefix one by one (16 at a time),
without the bulk-delete call, which providers handle differently. The store sits behind `ChunkedStore`, so it only sees
whole objects up to 1 MiB, chunks up to 4 MiB and manifests.

### Keys

A bucket holds the [layout](#layout) under the optional `PYN_S3_PREFIX`, which lets one bucket serve several
installations: `<prefix><owner>/<repo>/chunks/<hash>` and the other keys of the table above, and the marker at
`<prefix>.pyn-layout`. Compression is not applied: the bytes stored are the bytes of the object.

### Moving between stores

`ObjectStore::list_keys(after, limit)` pages through every key of one space: an object (a blob or a chunk, by its id) or a
chunk manifest (by the id of the whole object it describes). `ObjectBackend::list_all(after, limit)` does so for the whole
store and names each key's space. The cursors are opaque. The memory, filesystem and S3 backends implement both (S3 with
ListObjectsV2 and continuation tokens, under the configured prefix, ignoring anything that is not a key of the layout, such
as the marker) and the shared contract suite checks them. `ChunkedStore` passes the listing through, so it is of the layer
beneath it: whole objects up to 1 MiB, chunks, and manifests.

`pyn-server migrate-objects` uses `list_all` to copy one store into another at that layer, space by space, which is what
keeps chunks and manifests exactly as they are and every object in its repository's prefix. For each object it reads the
source, rehashes it to find how its id derives from the bytes (a git blob id for a whole object, the raw SHA-256 for a
chunk; bytes that match neither are a failure, never copied), and skips it when the destination already holds the same
size and rehashes to the same id. Otherwise it streams the object through `put_stream`, which hashes again at the
destination. Objects go first and manifests last, so a manifest never lands before its chunks and an interrupted run leaves
nothing pointing at a missing chunk.

A manifest is written only where the destination has none, and only when it decodes, none of its chunks failed in the run,
and the chunks at the destination hash to the manifest's key (one missed by the listing of a live source is copied first).
A destination manifest that differs from the source's is never overwritten: when its own chunks hash to the key it stays
and is counted as `kept` (the same content chunked another way), otherwise it is a reported failure. A manifest identical
on both sides is skipped without reading its chunks. The backup and restore commands use the same copy. An object already present under the same id is never rewritten and an existing
destination object with different content is a reported failure, not an overwrite (both stores ignore a put of an id they
hold, and the command deletes nothing on either side). A source or destination of the flat layout is refused, and an empty
destination gets the layout marker. The full usage is in [deployment](../deployment/several-copies.md#moving-the-object-store).

### Why a put is hash-then-PUT

The key is the content hash and S3 can neither rename nor create an object only if its key matches its bytes, so a put
cannot stream into a temporary key and move it. The store reads the stream while hashing (the same hashing as the
filesystem store) into memory up to a threshold (8 MiB by default), and past it into a temporary spool file
(`.s3spool-` and a random 128-bit suffix in the configured directory). The declared length and the size limit are checked
before any request, so a refused put sends nothing. Then one HeadObject on the final key: when the object exists nothing
is uploaded and the put reports nothing created; otherwise one PutObject of the final key, from memory or from the spool
file. Content over 5 GiB (the single-PUT limit) goes up by multipart upload from the spool file at the final key, in
parts of 64 MiB or more, never more than 10000; a failed multipart upload is aborted. The spool file is removed on every
exit, including a dropped connection. Spool files older than an hour, left by a process that died, are removed at start and
every 15 minutes after; a file in use is locked and is never removed.
Two servers putting the same new content at once both upload it and both report it created; the bytes are identical, so
the object is the same.

Reads use one GetObject with a `Range` header, clamped as the trait says; an object that does not exist is `None`.
`exists` and `size` are one HeadObject (`exists` also looks for the manifest when the object is absent), and `delete`
removes the object only and `delete_manifest` the manifest; `ChunkedStore` removes both. Chunks are not removed when an object is deleted, as with every store
([garbage collection](#chunking)).

### Failure behaviour

Every request has a connect timeout and an idle timeout, and calls without a large body a total timeout. Connection
errors, timeouts, `429` and `500`, `502`, `503` (including `SlowDown`) and `504` are retried with exponential backoff
and jitter, five attempts by default. A put of identical content, a HEAD, a GET, a DELETE, an upload part and an abort are
safe to repeat and are retried; creating and completing a multipart upload are not repeated blindly. Anything else is not
retried. An unreachable or refusing store is a `storage_error` that names the operation, the HTTP status and the S3 error
code, for example `S3 PutObject failed: HTTP 403 AccessDenied: Access Denied`. A failure while a read body is already
streaming surfaces to the reader and is not retried.

### Provider notes

- A bucket's access policy decides what a HEAD of a missing key answers: without `s3:ListBucket` AWS answers `403`
  rather than `404`, which this store reports as an error. Grant list permission on the bucket, or the store cannot tell
  absent from forbidden.
- DigitalOcean Spaces is the first hosted target. Spaces documents `x-amz-content-sha256` and ranged reads like S3; this
  client avoids the behaviours the documentation is silent on (`aws-chunked`, `x-amz-checksum-*`,
  `Expect: 100-continue`, conditional PUT, `UploadPartCopy`). Region for signing is the Space's region (`nyc3`, `ams3`);
  the endpoint is `https://<region>.digitaloceanspaces.com`. Not yet confirmed against a real Space: run the opt-in suite
  below with a throwaway Space.
- Parts must be at least 5 MiB except the last, and a multipart upload holds provider storage until completed or aborted;
  set a lifecycle rule that aborts incomplete uploads if a server can die mid-upload.

### Tests

`FsObjectStore`, `MemoryObjectStore` and `S3ObjectStore` (the backends) all run one shared suite
(`object_store_contract_tests!` in `pyn-core`, behind its `contract` feature): the per-store cases on one space, and
cases for isolation between spaces, listing every space, server-side copy, deletion and transfer of a prefix, and the
layout marker, ids that need escaping or share a prefix, and copies starting together. The S3 store runs it every time against an in-process S3 server (`s3s` with
its filesystem backend, a dev dependency; no Docker), and against any real endpoint on request:

```
PYN_S3_TEST_ENDPOINT=https://nyc3.digitaloceanspaces.com PYN_S3_TEST_BUCKET=... \
PYN_S3_TEST_ACCESS_KEY_ID=... PYN_S3_TEST_SECRET_ACCESS_KEY=... \
cargo test -p pyn-s3 --features real-endpoint --test it -- --ignored real_endpoint::
```

`PYN_S3_TEST_REGION` (default `us-east-1`) and `PYN_S3_TEST_PATH_STYLE` (`true` for MinIO) are optional. Each test writes
under its own random `pyn-s3-test/` prefix and leaves its objects there; delete that prefix when done. The signing code is checked against the
published Signature Version 4 examples for S3.

## Migration from SHA-256 content hashes

Before decision #245 content was keyed by the plain SHA-256 of its bytes. The server no longer re-keys such content at
start: it lived in the flat layout, which a server now refuses (see the [layout marker](#layout-marker)), so a store that
old starts fresh like any other flat store. Revision hashes keep covering the old content hash: see
[tamper-evident history](integrity.md#existing-data). The CLI converts its `.pyn/local_only/state/files.toml` when it
next reads it.

## Trees and commits

Alongside the content, PostgreSQL keeps each commit's git tree objects (`trees`, keyed by repository and tree id, holding
git's tree encoding) and the commit records (`commits`). A commit's tree reuses its parent's unchanged subtrees. Blobs stay
in the object store; a tree names them by blob id and file mode. The server migrates existing history into commits once (see [tamper-evident history](integrity.md#existing-data)); the memory store keeps the same
records in process.

## Planned (provisional)

- Mark-and-sweep garbage collection with a retention window. The window must outlast the longest backup run, so an object
  a running backup's dump names is never collected before the object copy reaches it (the
  [ordering rule](../deployment/backups.md#a-deployment-on-a-bucket)).

See epic #196.
