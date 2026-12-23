---
title: "Git LFS API"
description: "Use stock Git LFS locks and large-file transfers against a pyn server."
audience: user
---

# Git LFS API

A pyn server speaks the Git LFS Locks API and the Batch API with the `basic` and `tus` transfer adapters. Stock
`git lfs lock`, `unlock` and `locks` work against it, and the locks taken that way are the same locks the pyn CLI and web app
see. Stock `git lfs push` and `fetch` store and retrieve large files through it, and so does the pyn CLI's own client on a git
home (see [Git LFS](git/lfs.md), whose `pyn lfs status` lists staged and unstaged pointers). The client transfers up to `lfs.concurrenttransfers` objects at once (default 8, #919).

The routes are not in the generated OpenAPI document: LFS clients send and expect `application/vnd.git-lfs+json`, which the
generated client contract does not model. This page is their contract.

## Endpoint

The routes live under the repository's LFS base:

```
/v1/repos/{owner}/{name}/info/lfs
```

A repository name may also be written `name.git`, which is what git-lfs derives from a remote URL: with a remote of
`https://pyn.example/v1/repos/acme/game`, git-lfs looks for `https://pyn.example/v1/repos/acme/game.git/info/lfs`, and
that works. To be explicit, set the URL in the repository:

```bash
git config lfs.url https://pyn.example/v1/repos/acme/game/info/lfs
```

pyn does not serve ssh, so an `ssh` remote pointing at a pyn repository has no `git-lfs-authenticate` to ask: set `lfs.url` as
above. For an ssh remote on a third-party git host, the pyn CLI derives the endpoint the way git-lfs does, see
[the endpoint](git/lfs.md).

## Authentication

The same credentials as the rest of the API: a pyn token as `Authorization: Bearer <token>`, or HTTP Basic with the token as
the password (what git-lfs sends; the user name is ignored). A request with none, or a bad one, gets `401` with
`WWW-Authenticate: Basic realm="pyn"` so git prompts or asks its credential helper. Roles apply as for pyn locks: creating and
releasing a lock needs the `lock` permission, listing and `verify` need `read`. Transferring large files needs `read` to download and
`checkin`, the permission that lets a pyn client upload content, to upload.

Only downloading is open to a signed-out caller, and only from a public repository on a `public` [server](access/joining.md#server-access-mode): `POST .../objects/batch`
with `"operation": "download"` and `GET .../objects/{oid}` then need no credential, as on GitHub, and the batch hands back plain download
links that need none either. Uploads (an `upload` batch, `PUT` of an object, `verify`, tus) and every lock route need a credential, even
for a public repository, and a signed-out request for them is `401` as above. On a `private` server every LFS route needs a sign-in. A
credential that is sent must be valid (an `Authorization` header that does not decode to a token is `401`, never an anonymous
request), and a private repository the caller has no part in is `404`, signed out or not.

## Locks: mapping to pyn locks

A path's mode comes only from `.pyn/pyn.toml`; LFS tracking (`filter=lfs`) is about how content is stored and moved, and
`lockable` about which files a git client keeps read-only. See
[exclusive is not large-file storage](shared-and-exclusive.md#exclusive-is-not-large-file-storage) for the mapping in one table.

- An LFS lock is the pyn lock on the path. A lock taken with `git lfs lock` shows in `pyn locks` and the web app, and the
  reverse.
- A path that is `exclusive` in `.pyn/pyn.toml` is enforced: only the holder can check in. It is locked at its current head
  as `pyn lock` does.
- Any other path gets an advisory lock: the same record, but a check-in of a shared path never consults it. `pyn.toml` is the
  authority, so `lockable` in `.gitattributes` does not weaken an exclusive path. `pyn policy lint` on a git repository lists the
  paths where the two disagree (a `lockable` path that is shared, an exclusive path without the attribute). The CLI
  computes it from the work tree's `.gitattributes` and `.pyn/pyn.toml`; the server's policy preview returns the same two kinds
  (`disagreements`) for the proposed policy, evaluated against the `.gitattributes` files at the default branch tip, so it also
  works for repositories that are not git homes. Both use one implementation (`pyn-gitattr`).
- Leases are a pyn extension that LFS clients do not see. An LFS lock carries the repository's lease (8 hours by default) and
  lapses with it; `pyn lock --renew` renews it ([leases and renewal](README.md#leases-and-renewal)).
- With an [agent token](access/tokens.md#agent-tokens) as the password, a lock is that agent's own ([agents and locks](README.md#agents-and-locks)):
  `verify` puts it under `ours` for that agent and under `theirs` for everyone else, the account's person and other agents
  included. The person unlocks it without `force`. `owner.name` is always the account.
- The lock `id` is a stable opaque string derived from the path: the same path always has the same id.
- Listing and `verify` by an account with no role in a public repository answer each lock as `{id, path}`, without `owner`
  or `locked_at` ([visibility](repositories.md#visibility)).
- The pyn CLI on a git repository is a client of these routes: `pyn lock`, `unlock` and `locks`, `lockable` files and the pre-push check are described under [Git LFS in git compatibility](git/lfs.md).
- `ref` in requests is accepted and ignored (pyn has a single locking line per repository).
- Every create and unlock is audited and queues the lock events exactly as `pyn lock` and `pyn unlock` do. A force unlock needs
  the `force_unlock` permission, as a pyn force unlock does, and its audit entry reads "forced through the LFS API".

## Lock routes

Bodies and responses are `application/vnd.git-lfs+json`. A write (`POST`) must declare `application/vnd.git-lfs+json` or `application/json`, otherwise it is refused with `415`, so a cross-site form post cannot act on a cached Basic credential.

### `POST .../locks`

Request `{"path": "Content/a.umap", "ref": {"name": "refs/heads/main"}}`.

- `201` `{"lock": {"id", "path", "locked_at", "owner": {"name"}}}`
- `409` `{"lock": {...}, "message"}`: the path is already locked (by anyone, the caller included); `lock` is the holder's.
  Also returned without `lock` when the user's lock limit is reached.
- `403` the caller lacks the `lock` permission; `400` the path is invalid.

### `GET .../locks?path=&id=&cursor=&limit=&refspec=`

`200` `{"locks": [...], "next_cursor"}`. Locks are ordered by path. `path` and `id` filter; `limit` defaults to 100 and is capped
at 1000; `next_cursor` is absent on the last page and is passed back as `cursor`. A malformed cursor is `400`.

### `POST .../locks/verify`

Request `{"ref": {...}, "cursor": "", "limit": 100}`, all optional. `200` `{"ours": [...], "theirs": [...], "next_cursor"}`:
the locks the caller holds and the locks others hold, paged together in path order.

### `POST .../locks/{id}/unlock`

Request `{"force": false, "ref": {...}}`. `200` `{"lock": {...}}` with the removed lock.

- `403` the lock is someone else's (not the caller's, nor one of their agents') and `force` is not set, or `force` is set and the caller lacks `force_unlock`.
- `404` no lock has that id.

## Lock errors

`{"message": "...", "request_id"?, "documentation_url"?}` with the status above; `request_id` and `documentation_url` are
not sent. Locking a folder (a path with files under it, in any letter case) is `400` with a message saying locks are per file, unless the caller already holds the lock on that path or a file exists at exactly that spelling. A token without contents read is not told: it gets what it would for a missing path. A body that is not valid JSON is `422`. An unknown repository, or a private one the caller has no part in, is `404`.

## Large files: the Batch API

Large files are stored once per repository, by the sha256 `oid` and length of their content, and moved with the `basic`
transfer adapter, or for uploads the resumable [`tus`](#the-tus-transfer-adapter) one. Only objects uploaded through this API are served through it. A file checked in the pyn way is not an LFS
object and is not found by `oid`, so the server never hashes native content on demand, and a native repository gains no pointer
files: pointers exist only at this boundary.

Set the endpoint in the git repository the way it is shown under [Endpoint](#endpoint); git-lfs also derives it from a remote
named `https://pyn.example/v1/repos/acme/game`.

### `POST .../objects/batch`

Request `{"operation": "download" | "upload", "transfers": ["tus", "basic"], "ref": {...}, "objects": [{"oid", "size"}], "hash_algo": "sha256"}`.
`transfers` and `hash_algo` may be left out; `ref` is accepted and ignored. A batch names at most 1000 objects.

`200` `{"transfer": "basic" | "tus", "objects": [...], "hash_algo": "sha256"}`, one entry per requested object in order. An entry that has
something to do carries `actions`, each `{"href"}` with an absolute URL. `authenticated` is never sent (git-lfs would then
transfer without credentials, which the object routes refuse), so the client sends the same credentials to each href and no
`header` is returned.

| Operation | The server has the object | The server does not |
| --- | --- | --- |
| `download` | `actions.download` | `error` `{"code": 404}` |
| `upload` | no `actions`: nothing to do | `actions.upload` and `actions.verify` |

A problem with one object is reported in that object's `error` `{"code", "message"}` and does not fail the batch:

- `422`: the `oid` is not 64 lowercase hex digits, the `size` is negative, or the `oid` is known with another size.
- `404`: a download of an object this repository does not have.
- `413`: an upload of more than 16 GiB, or one that would take the owner or the repository past its [storage cap](limits.md#per-repository-storage-cap), counting revisions and LFS objects, the owner's across all of its repositories.

The server answers `"transfer": "tus"` for an upload when `transfers` lists `tus`, and `basic` otherwise (also when `transfers` is
left out). A download is always `basic`. Refusals of the whole request: `422` for an unknown `operation`, a body that is not valid JSON, `transfers` with neither `basic` nor `tus`, or a download whose `transfers` lacks `basic`;
`409` for a `hash_algo` other than `sha256`; `403` for an upload by a caller without `checkin`, or while the owner is
[frozen](limits.md); `415` for a content type that is neither `application/vnd.git-lfs+json` nor `application/json`.

The `href` URLs use the scheme and host of the request. When the request comes from a trusted proxy
(`PYN_TRUSTED_PROXY_ADDRESSES`), `X-Forwarded-Host` and `X-Forwarded-Proto` take precedence, so a proxy must pass them. Without a `Host`
header the configured public URL is used.

### `PUT .../objects/{oid}`

Uploads the content as the request body. A `Content-Length` is required (`400` without) and is the declared size. The body
streams to the object store, chunked and deduplicated as other content is (see [storage](storage.md)), while its sha256 is
computed. The server stores the object only if the digest equals `oid` and the body is exactly `Content-Length` bytes;
otherwise it answers `422` (`digest_mismatch`, `length_mismatch`) and stores no object; the chunks of a large body stay until garbage collection. `200` with no body on success.

- Uploading an object the repository already has is a `200` that changes nothing, as long as the length agrees (`422` otherwise).
- `403` without `checkin` or while the owner is frozen (`owner_frozen`); `413` past the 16 GiB object limit
  (`object_too_large`) or the storage caps (`storage_limit_reached`, `repo_storage_limit_reached`); `429` when too many
  uploads run at once.
- Uploads count against the same per-user upload concurrency as `PUT .../objects`. No audit entry is written, as for
  `PUT .../objects`.

### `GET .../objects/{oid}`

Streams the content with `Content-Length`, `Accept-Ranges: bytes`, `Content-Type: application/octet-stream`, and the
`X-Content-Type-Options` and `Content-Security-Policy` headers of [file content](browsing.md#file-content). A single
`Range: bytes=` header is honoured (`206` with `Content-Range`, `416` outside the content). `404` for an `oid` this repository
has no LFS object for (an object another repository holds is not visible), `422` for a malformed `oid`. Needs `read`.

### `POST .../objects/verify`

Request `{"oid", "size"}`; `200` when the repository has that object, `404` when it has not, `422` when the size differs. Needs
`checkin`, like the upload it follows; the batch response names this action after every upload.

### The tus transfer adapter

When a batch upload offers `tus`, each entry's `actions.upload.href` is `.../objects/{oid}/tus` and the server speaks tus 1.0.0
(core, with the `creation` and `termination` extensions) there, so an interrupted upload continues instead of restarting. A
request carries `Tus-Resumable: 1.0.0` (`412` with `Tus-Version` otherwise, except for `HEAD` and `OPTIONS`) and needs `checkin`.
There is one upload per oid and repository.

| Request | Answer |
| --- | --- |
| `OPTIONS` | `204` with `Tus-Version` and `Tus-Extension: creation,termination` |
| `POST` with `Upload-Length` | `201` with `Location` (the same URL), `Upload-Offset: 0` and `Upload-Expires`; the open upload when one exists with that length. `413` past 16 GiB or a [storage cap](limits.md#per-repository-storage-cap), `422` without `Upload-Length` or with another length than the open upload |
| `HEAD` | `200` with `Upload-Offset`, `Upload-Length`, `Upload-Expires`; `404` when none is open (never started, finished, expired or terminated) |
| `PATCH` with `Content-Type: application/offset+octet-stream`, `Upload-Offset`, `Content-Length` | `204` with the new `Upload-Offset`. `409` when the offset is not the upload's (or another request is appending), `413` when the body runs past `Upload-Length`, `415` for another content type, `404` for an upload that is not open or is another user's |
| `DELETE` | `204`; the parts it stored are removed |

- The body of a `PATCH` is kept as it arrives. When the connection breaks, the bytes received so far count and `HEAD` reports the
  new offset, so a client sends the rest from there.
- The last byte completes the upload: the server joins the parts and stores the object as `PUT` does, checking the length and the
  sha256 against the `oid` and the storage caps. A mismatch is `422` (`digest_mismatch`, `length_mismatch`) on that `PATCH`, stores
  no object and closes the upload (its parts are removed), so the client starts over. The batch's `verify` action applies as for `basic`.
- An upload expires 24 hours after its last request; `HEAD` and the next `PATCH` then answer `404`. The server sweeps lapsed uploads
  every ten minutes (and on each `POST`) and removes the parts they stored.
- A user may hold 32 open uploads (`429`, `uploads_busy`); a `PATCH` takes the same per-user upload slot as a `PUT`.
- Upload sessions (oid, length, offset, owner, expiry, part list) are recorded in the metadata store, so they survive a restart
  and work with more than one server process. An append holds its upload for at most an hour; after a crash another request can
  take over once that lease lapses. The parts are stored as chunks in a folder of the upload's own under the repository's
  `uploads/` prefix of the object store, removed when the upload ends (see [upload folders](storage.md#upload-folders)).
- The bytes an open upload has stored count against the [storage caps](limits.md#per-repository-storage-cap) when a new upload is
  admitted (a `POST`, a batch, a `PUT`), next to revisions and finished LFS objects. Usage reports still show finished objects only.
  The tus `checksum` extension is not implemented; the sha256 `oid` is checked on completion.

The client (`pyn lfs push`, a push on a git home) offers `["tus", "basic"]` for uploads, asks `HEAD` where the server stands
(creating the upload on `404`) and sends the rest in `PATCH`es of at most `upload_part_size` (32 MiB by default,
[request body limits](../deployment/operations.md#request-body-limits)), each following the last without another `HEAD`. After
an interruption it asks again, and gives up after four passes in a row that bring the server no further. With
`lfs.tustransfers = false` it offers `basic` only. Stock git-lfs offers `tus` only when `lfs.tustransfers` is true.

### Limits and accounting

- An LFS upload needs an owner that is not frozen. LFS objects are not part of the unreferenced-upload ceiling
  (`PYN_MAX_UNREFERENCED_UPLOAD_BYTES`): only the storage caps limit them.
- The storage caps count revision content plus LFS objects: the owner's across all of its repositories, the repository's
  across its own. An object cut into pieces counts each piece once, however many objects share it
  ([limits](limits.md)). The batch response and the start of an upload refuse, before any body is sent, when a cap
  is already reached or cannot take the least the upload is taken to add: for a file of up to 1 MiB, the declared size less
  everything the repository counts; for a larger one, 256 KiB (its smallest piece), since a file that repeats itself keeps
  each piece once;
  the upload checks again in the same atomic step that records the object,
  and a check-in checks them in its own step, so concurrent uploads and check-ins cannot pass a cap together.
- Usage reports (`pyn usage`, `pyn repo usage`, the usage routes) show `lfs_bytes` next to `stored_bytes`.
- Objects are not removed when a repository's other state changes. Deleting the repository removes its LFS records and its
  `lfs/` prefix in the object store ([layout](storage.md#layout)).
- A failed upload leaves no record. Chunks of a large body that were already stored stay until garbage collection, and are
  reused if the upload is retried.
