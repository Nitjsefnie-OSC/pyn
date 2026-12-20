use std::io::Cursor;
use std::ops::Range;
use std::pin::Pin;

use async_trait::async_trait;
use pyn_object::{Algorithm, Kind, ObjectHasher, ObjectId};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::{PynError, Result};

/// The hash object store keys are derived with; the store records it at its root.
pub const REPO_ALGORITHM: Algorithm = Algorithm::Sha256;

pub type ObjectReader = Pin<Box<dyn AsyncRead + Send>>;

/// A stored object's bytes, whole or a range, with the object's full length.
pub struct ObjectRead {
    pub reader: ObjectReader,
    pub total: u64,
    pub range: Range<u64>,
}

/// How a stored object's key derives from its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keying {
    /// The git blob id; the declared length is hashed in the header, so the bytes must match it.
    Blob { len: u64 },
    /// The raw SHA-256 of the bytes: a chunk's internal key (decision #194).
    Raw,
}

/// Hashes a stream as it is stored, per `Keying`.
pub enum KeyHasher {
    Blob(ObjectHasher),
    Raw(Sha256),
}

impl KeyHasher {
    pub fn new(keying: Keying) -> Self {
        match keying {
            Keying::Blob { len } => Self::Blob(ObjectHasher::new(REPO_ALGORITHM, Kind::Blob, len)),
            Keying::Raw => Self::Raw(Sha256::new()),
        }
    }

    /// `LengthMismatch` as soon as more than the declared length arrives.
    pub fn update(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Self::Blob(h) => h.update(data).map_err(object_error),
            Self::Raw(h) => {
                h.update(data);
                Ok(())
            }
        }
    }

    /// `LengthMismatch` if fewer bytes than declared arrived.
    pub fn finish(self) -> Result<ObjectId> {
        match self {
            Self::Blob(h) => h.finish().map_err(object_error),
            Self::Raw(h) => {
                ObjectId::from_bytes(REPO_ALGORITHM, &h.finalize()).map_err(object_error)
            }
        }
    }
}

fn object_error(e: pyn_object::Error) -> PynError {
    match e {
        pyn_object::Error::LengthMismatch { declared, actual } => {
            PynError::LengthMismatch { declared, actual }
        }
        other => PynError::Storage(other.to_string()),
    }
}

/// What a store call wrote: the id, and the ids of the objects this call newly created (not already stored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub id: ObjectId,
    pub created: Vec<ObjectId>,
}

/// What a store keeps under an id: the object's bytes, or the chunk manifest of a whole object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoredKind {
    Object,
    Manifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StoredKey {
    pub id: ObjectId,
    pub kind: StoredKind,
}

impl StoredKey {
    pub fn object(id: ObjectId) -> Self {
        Self {
            id,
            kind: StoredKind::Object,
        }
    }

    pub fn manifest(id: ObjectId) -> Self {
        Self {
            id,
            kind: StoredKind::Manifest,
        }
    }

    /// The key's sortable name: the id's hex, plus `.cm` for a manifest.
    pub fn name(&self) -> String {
        match self.kind {
            StoredKind::Object => self.id.to_hex(),
            StoredKind::Manifest => format!("{}.cm", self.id.to_hex()),
        }
    }

    /// The key a name from `name` stands for; `None` for any other text.
    pub fn from_name(name: &str) -> Option<Self> {
        let (hex, kind) = match name.strip_suffix(".cm") {
            Some(hex) => (hex, StoredKind::Manifest),
            None => (name, StoredKind::Object),
        };
        if hex.len() != REPO_ALGORITHM.digest_len() * 2
            || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        let id = ObjectId::from_hex(REPO_ALGORITHM, hex).ok()?;
        Some(Self { id, kind })
    }
}

/// A page of `keys` in name order, starting after the name `after`; for stores that hold their keys in memory.
pub fn page_of_keys(mut keys: Vec<StoredKey>, after: Option<&str>, limit: usize) -> KeyPage {
    keys.sort_by_cached_key(StoredKey::name);
    let start = after.map_or(0, |a| keys.partition_point(|k| k.name().as_str() <= a));
    let limit = limit.max(1);
    let page: Vec<StoredKey> = keys.into_iter().skip(start).take(limit).collect();
    let next = (page.len() == limit)
        .then(|| page.last().map(StoredKey::name))
        .flatten();
    KeyPage { keys: page, next }
}

/// One page of `list_keys`; `next` is the cursor for the following page, `None` after the last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPage {
    pub keys: Vec<StoredKey>,
    pub next: Option<String>,
}

/// Content-addressed storage, so `put` is idempotent. A whole object is keyed by its blob id, a chunk by the raw
/// SHA-256 of its bytes (`Keying`).
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Stores what `reader` yields, hashing as it goes; `ObjectTooLarge` if it yields more than `max` bytes.
    async fn put_stream(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<ObjectId>;
    /// Like `put_stream`, also reporting what it newly created. A store that cannot tell reports nothing created.
    async fn put_stream_tracked(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<Stored> {
        let id = self.put_stream(reader, keying, max).await?;
        Ok(Stored {
            id,
            created: Vec::new(),
        })
    }
    /// The object, or the part inside `range` (clamped to its length); `None` if it is not stored.
    async fn read(&self, hash: &ObjectId, range: Option<Range<u64>>) -> Result<Option<ObjectRead>>;
    async fn exists(&self, hash: &ObjectId) -> Result<bool>;
    /// The object's length in bytes, `None` if it is not stored.
    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>>;
    /// Removes the stored object at `hash`, not a chunk manifest under the same id; `false` if it was not stored.
    async fn delete(&self, hash: &ObjectId) -> Result<bool>;

    /// Removes the chunk manifest under `key`, not an object under the same id; `false` if there was none.
    async fn delete_manifest(&self, _key: &ObjectId) -> Result<bool> {
        Ok(false)
    }

    /// Keeps a chunk manifest under the whole object's `key` (see `chunking`); create-only: a second put of the
    /// same key keeps the first and succeeds. Stores that cannot keep manifests refuse.
    async fn put_manifest(&self, _key: &ObjectId, _bytes: Vec<u8>) -> Result<()> {
        Err(PynError::Storage(
            "this store cannot keep chunk manifests".into(),
        ))
    }

    async fn get_manifest(&self, _key: &ObjectId) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Makes one object of already stored chunks, in order, and returns the blob id of their concatenation. The
    /// store reads the chunks to compute it, so the caller cannot claim an id.
    async fn assemble(&self, _chunks: &[ObjectId], _max: Option<u64>) -> Result<ObjectId> {
        Err(PynError::Storage(
            "this store cannot assemble chunks".into(),
        ))
    }

    /// The chunk blobs an object is made of; empty for a whole object.
    async fn chunks_of(&self, _hash: &ObjectId) -> Result<Vec<ObjectId>> {
        Ok(Vec::new())
    }

    /// `chunks_of` with each chunk's length.
    async fn pieces_of(&self, _hash: &ObjectId) -> Result<Vec<(ObjectId, u64)>> {
        Ok(Vec::new())
    }

    /// Up to `limit` (at least 1) stored keys after the opaque cursor `after` (`None` to start). Walking every page
    /// yields each key once, in no promised order; keys written during a walk may or may not appear.
    async fn list_keys(&self, _after: Option<&str>, _limit: usize) -> Result<KeyPage> {
        Err(PynError::Storage("this store cannot list its keys".into()))
    }

    async fn put(&self, bytes: Vec<u8>) -> Result<ObjectId> {
        let len = bytes.len() as u64;
        self.put_stream(Box::pin(Cursor::new(bytes)), Keying::Blob { len }, None)
            .await
    }

    /// Stores a chunk under the raw SHA-256 of its bytes.
    async fn put_chunk(&self, bytes: Vec<u8>) -> Result<ObjectId> {
        self.put_stream(Box::pin(Cursor::new(bytes)), Keying::Raw, None)
            .await
    }

    /// The whole object, checked against its blob id.
    async fn get(&self, hash: &ObjectId) -> Result<Option<Vec<u8>>> {
        let Some(found) = self.read(hash, None).await? else {
            return Ok(None);
        };
        let mut bytes = Vec::with_capacity(usize::try_from(found.total).unwrap_or(0).min(1 << 26));
        let mut reader = found.reader;
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| PynError::Storage(e.to_string()))?;
        verify_blob(hash, bytes).map(Some)
    }

    /// Like `get`, but `ObjectTooLarge` without reading when the object is longer than `max` bytes.
    async fn get_limited(&self, hash: &ObjectId, max: u64) -> Result<Option<Vec<u8>>> {
        let Some(found) = self.read(hash, None).await? else {
            return Ok(None);
        };
        if found.total > max {
            return Err(PynError::ObjectTooLarge { limit: max });
        }
        let bytes = read_limited(found.reader, Some(max)).await?;
        verify_blob(hash, bytes).map(Some)
    }
}

fn verify_blob(hash: &ObjectId, bytes: Vec<u8>) -> Result<Vec<u8>> {
    let actual =
        pyn_object::hash_object(hash.algorithm(), Kind::Blob, &bytes).map_err(object_error)?;
    if actual != *hash {
        return Err(PynError::Storage(format!("object {hash} is corrupt")));
    }
    Ok(bytes)
}

/// Clamps a requested range to an object of `total` bytes.
pub fn clamp_range(range: Option<Range<u64>>, total: u64) -> Range<u64> {
    match range {
        Some(r) => r.start.min(total)..r.end.min(total).max(r.start.min(total)),
        None => 0..total,
    }
}

/// Reads at most `max` bytes (all when `None`) into memory; `ObjectTooLarge` beyond it.
pub async fn read_limited(mut reader: ObjectReader, max: Option<u64>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match max {
        Some(limit) => {
            (&mut reader)
                .take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| PynError::Storage(e.to_string()))?;
            if bytes.len() as u64 > limit {
                return Err(PynError::ObjectTooLarge { limit });
            }
        }
        None => {
            reader
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| PynError::Storage(e.to_string()))?;
        }
    }
    Ok(bytes)
}
