---
title: "Adding a hash algorithm"
description: "Where PYN assumes SHA-256, what extends with a new object hash, and what needs a larger change first."
audience: maintainer
---

# Adding a hash algorithm

A server repository's object ids are SHA-256, and nothing else is offered. This page is for adding another one for new
repositories, with existing repositories keeping theirs. Decision #1987 applies: an algorithm is recorded, unknown values
are refused, and the cryptography comes from a maintained library.

## What is recorded today

| Record | Where | Value |
| --- | --- | --- |
| Repository object format | `repositories.object_format`, `ObjectFormat` in `pyn-core` | `sha256`; a fork copies its source's |
| Object store hash | `.pyn-hash` at the store root ([hash record](concepts/storage.md#hash-record)) | `sha256`, one per store |
| Revision ids | `blob_algorithm` and `commit_algorithm` inside the [revision hash](concepts/integrity.md) | the id's algorithm name |

No database column limits an id's length. Ids are `text` and carry no algorithm name, so the repository's format is what
says how to read them.

## Places the compiler finds

A new `pyn_object::Algorithm` variant fails the build until each of these has an arm:

| Crate | Place |
| --- | --- |
| `pyn-object` | `digest_len`, `name` (`id.rs`); `ObjectHasher` (`hasher.rs`); `signed_payload` (`commit.rs`) |
| `pyn-git` | `digest` and `Hasher` (`util.rs`); `init` (`init.rs`); the multi-pack-index hash number (`pack.rs`) |
| `pyn-core` | `signature_header` (`signing.rs`) |
| `pyn-server` | the id refusal message (`parse_object_id`) |
| `pyn-vcs` | the signature header (`git_home/signing.rs`); the bundle version (`git_home/bundle.rs`) |

## Places it does not

These compile unchanged and have to be edited by hand:

- `Algorithm::from_name`, and `ObjectFormat` (its variant, `algorithm` and `from_str`) in `pyn-core`.
- `ObjectId::parse` picks the algorithm from the length of the hex (40 or 64).
- `ObjectId` holds at most `MAX_DIGEST_LEN` bytes. A longer digest raises it, and `ObjectId::sha256` then has to pad.
- `pyn init-git --object-format` lists the accepted names.

## Steps

1. Add the variant to `Algorithm` with a maintained implementation, and test vectors for blob, tree and commit ids.
2. Fill in both lists above.
3. Make the [larger changes](#larger-changes) the new hash needs.
4. Add `ObjectFormat`'s variant and run the store contract suites with it.
5. Release a server that reads the new format one release before any server can create it: an earlier release refuses a
   `repositories` row or a `.pyn-hash` record it does not know, and two releases share one database during an upgrade
   (decision #1821). Leave the existing `.pyn-hash` as it is.

## Larger changes

Each of these assumes one hash for the whole server, or a 32-byte digest. None is done.

| Area | Assumption | Change needed |
| --- | --- | --- |
| Object store (`pyn-core`, `pyn-fs`, `pyn-s3`) | `REPO_ALGORITHM` keys every space; `StoredKey::from_name`, `Space::parse` and chunk manifests read that width; the backends refuse any other | A hash per space, found for repositories and for listings of the whole store (`migrate-objects`, backups, `check-objects`); a choice for avatars, which belong to no repository |
| Chunk keys | The raw SHA-256 of the bytes, in `KeyHasher`, `pyn-pack` and the CLI's `transfer.rs` | Decide whether chunks follow the repository's hash or stay SHA-256 |
| Pack format (`pyn-pack`) | A frame's id and each assembled chunk digest are 32 bytes, hashed with SHA-256 | A new pack version carrying the format, negotiated with older clients |
| Postgres store | Rows are read with `REPO_ALGORITHM`, without the repository's record, including the all-zero commit id | Pass the repository's format to the row readers |
| Tree building (`TreeEdit`) | An empty tree with no entries to copy the algorithm from is SHA-256 | Take the format from the caller |
| API (`pyn-proto`) | No response says which format a repository uses, and descriptions say SHA-256 | Add the field, so clients stop guessing from the length |
| `pyn` command, pyn home | `local_store::ALGORITHM` for the local store, uploads and conversion; `workspace::hash_of` and `pyn-pack` are SHA-256 | Read the format from the server and keep it in the workspace |
| Ids parsed by length | `pyn verify`, the verify cursor, commit formatting and the local store call `ObjectId::parse` | Use `from_hex` with the repository's format; required for a second 32-byte hash, which length cannot tell apart |
| Git | `pyn convert --home git` writes the pyn home's format into a git repository | Refuse it for a hash git does not support; git compatibility is not required for such a hash |

## Not the repository's hash

These use SHA-256 (or another hash) for their own purpose and do not change with a new object format:

- Revision and audit chain hashes (`pyn-hash`): frozen encodings with their own `hash_version`. A different hash there is a
  new encoding version.
- Credential and recovery code digests: tagged with their own [scheme](security.md).
- Git LFS oids: SHA-256 by the LFS protocol. The stored object's key still follows the store's hash.
- Request signing for S3, webhook signatures, WebAuthn, OIDC and internal digests such as cursors and rate limit keys.
