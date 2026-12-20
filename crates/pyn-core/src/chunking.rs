//! Content-defined chunking for large objects (decision #194): objects over `SMALL_OBJECT` bytes are split into
//! chunks stored as ordinary blobs, plus a manifest keyed by the whole content's hash.

use std::future::Future;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use pyn_object::ObjectId;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::error::{PynError, Result};
use crate::object::{
    KeyHasher, Keying, ObjectRead, ObjectReader, ObjectStore, REPO_ALGORITHM, Stored, StoredKey,
    clamp_range,
};
use crate::object_space::{ObjectBackend, Space, SpacePage};

pub use pyn_chunk::{MAX_CHUNK, MIN_CHUNK, SMALL_OBJECT, cut_point};

/// The ordered chunks that make up one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub total: u64,
    pub chunks: Vec<(ObjectId, u64)>,
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        let mut text = format!("pyn-manifest 1\n{}\n", self.total);
        for (hash, len) in &self.chunks {
            text.push_str(&format!("{hash} {len}\n"));
        }
        text.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let bad = || PynError::Storage("unreadable chunk manifest".into());
        let text = std::str::from_utf8(bytes).map_err(|_| bad())?;
        let mut lines = text.lines();
        if lines.next() != Some("pyn-manifest 1") {
            return Err(bad());
        }
        let total: u64 = lines.next().and_then(|l| l.parse().ok()).ok_or_else(bad)?;
        let mut chunks = Vec::new();
        for line in lines {
            let (hash, len) = line.split_once(' ').ok_or_else(bad)?;
            let id = ObjectId::from_hex(REPO_ALGORITHM, hash).map_err(|_| bad())?;
            chunks.push((id, len.parse().map_err(|_| bad())?));
        }
        if chunks.iter().map(|(_, len)| len).sum::<u64>() != total {
            return Err(bad());
        }
        Ok(Self { total, chunks })
    }

    /// The chunks overlapping `range`, each with the part of it to read.
    fn pieces(&self, range: &Range<u64>) -> Vec<(ObjectId, Range<u64>)> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        for (hash, len) in &self.chunks {
            let (start, end) = (offset, offset + len);
            offset = end;
            if end <= range.start || start >= range.end {
                continue;
            }
            out.push((
                *hash,
                range.start.max(start) - start..range.end.min(end) - start,
            ));
        }
        out
    }
}

type Opening = Pin<Box<dyn Future<Output = Result<Option<ObjectRead>>> + Send>>;

/// Reads a list of chunk pieces in order, opening one at a time.
pub(crate) struct ChainReader {
    store: Arc<dyn ObjectStore>,
    pieces: std::vec::IntoIter<(ObjectId, Range<u64>)>,
    opening: Option<Opening>,
    current: Option<ObjectReader>,
}

impl ChainReader {
    pub(crate) fn new(store: Arc<dyn ObjectStore>, pieces: Vec<(ObjectId, Range<u64>)>) -> Self {
        Self {
            store,
            pieces: pieces.into_iter(),
            opening: None,
            current: None,
        }
    }
}

impl AsyncRead for ChainReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if let Some(reader) = self.current.as_mut() {
                let before = buf.filled().len();
                match reader.as_mut().poll_read(cx, buf) {
                    Poll::Ready(Ok(())) if buf.filled().len() == before => self.current = None,
                    other => return other,
                }
            } else if let Some(opening) = self.opening.as_mut() {
                match opening.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(Some(found))) => {
                        self.opening = None;
                        self.current = Some(found.reader);
                    }
                    Poll::Ready(Ok(None)) => {
                        self.opening = None;
                        return Poll::Ready(Err(io::Error::other(
                            "a chunk of the object is missing",
                        )));
                    }
                    Poll::Ready(Err(e)) => {
                        self.opening = None;
                        return Poll::Ready(Err(io::Error::other(e.to_string())));
                    }
                }
            } else if let Some((hash, range)) = self.pieces.next() {
                let store = self.store.clone();
                self.opening = Some(Box::pin(
                    async move { store.read(&hash, Some(range)).await },
                ));
            } else {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

/// An object backend whose stores split large objects into chunks (`ChunkedStore`); everything else is the inner
/// backend's.
pub struct ChunkedBackend {
    inner: Arc<dyn ObjectBackend>,
}

impl ChunkedBackend {
    pub fn new(inner: Arc<dyn ObjectBackend>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl ObjectBackend for ChunkedBackend {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        Arc::new(ChunkedStore::new(self.inner.store(space)))
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        self.inner.list_all(after, limit).await
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        self.inner.copy_keys(from, to, keys).await
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        self.inner.delete_root(space).await
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_marker().await
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.inner.write_marker(body).await
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        self.inner.read_hash_record().await
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.inner.write_hash_record(body).await
    }

    async fn holds_objects(&self) -> Result<bool> {
        self.inner.holds_objects().await
    }

    async fn copy_repo(
        &self,
        from: &crate::object_space::RepoScope,
        to: &crate::object_space::RepoScope,
    ) -> Result<()> {
        self.inner.copy_repo(from, to).await
    }

    async fn move_repo(
        &self,
        from: &crate::object_space::RepoScope,
        to: &crate::object_space::RepoScope,
    ) -> Result<()> {
        self.inner.move_repo(from, to).await
    }
}

/// Splits large objects into deduplicated chunks over any store that can keep manifests.
pub struct ChunkedStore {
    inner: Arc<dyn ObjectStore>,
}

impl ChunkedStore {
    pub fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self { inner }
    }

    async fn put_piece(
        &self,
        whole: &mut KeyHasher,
        chunk: Vec<u8>,
        total: u64,
        max: Option<u64>,
    ) -> Result<Stored> {
        if let Some(limit) = max
            && total > limit
        {
            return Err(PynError::ObjectTooLarge { limit });
        }
        whole.update(&chunk)?;
        self.inner
            .put_stream_tracked(Box::pin(std::io::Cursor::new(chunk)), Keying::Raw, None)
            .await
    }

    async fn manifest(&self, hash: &ObjectId) -> Result<Option<Manifest>> {
        self.inner
            .get_manifest(hash)
            .await?
            .map(|b| Manifest::decode(&b))
            .transpose()
    }
}

fn io_err(e: io::Error) -> PynError {
    PynError::Storage(e.to_string())
}

fn overran() -> PynError {
    PynError::Storage("a reader returned more bytes than its buffer holds".into())
}

/// Reads into `buf` until it holds `want` bytes or the stream ends.
async fn fill(reader: &mut ObjectReader, buf: &mut Vec<u8>, want: usize) -> Result<()> {
    let mut chunk = vec![0u8; 256 << 10];
    while buf.len() < want {
        let n = reader.read(&mut chunk).await.map_err(io_err)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(chunk.get(..n).ok_or_else(overran)?);
    }
    Ok(())
}

#[async_trait]
impl ObjectStore for ChunkedStore {
    async fn put_stream(
        &self,
        reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<ObjectId> {
        Ok(self.put_stream_tracked(reader, keying, max).await?.id)
    }

    async fn put_stream_tracked(
        &self,
        mut reader: ObjectReader,
        keying: Keying,
        max: Option<u64>,
    ) -> Result<Stored> {
        if keying == Keying::Raw {
            return self.inner.put_stream_tracked(reader, keying, max).await;
        }
        if let Keying::Blob { len } = keying
            && let Some(limit) = max
            && len > limit
        {
            return Err(PynError::ObjectTooLarge { limit });
        }
        let mut buf = Vec::new();
        fill(&mut reader, &mut buf, SMALL_OBJECT + 1).await?;
        if buf.len() <= SMALL_OBJECT {
            if let Some(limit) = max
                && buf.len() as u64 > limit
            {
                return Err(PynError::ObjectTooLarge { limit });
            }
            return self
                .inner
                .put_stream_tracked(Box::pin(std::io::Cursor::new(buf)), keying, max)
                .await;
        }
        let mut whole = KeyHasher::new(keying);
        let mut total = 0u64;
        let mut chunks = Vec::new();
        let mut created = Vec::new();
        loop {
            fill(&mut reader, &mut buf, MAX_CHUNK).await?;
            if buf.is_empty() {
                break;
            }
            let cut = cut_point(&buf);
            let rest = buf.split_off(cut);
            let chunk = std::mem::replace(&mut buf, rest);
            total += chunk.len() as u64;
            let len = chunk.len() as u64;
            let stored = self.put_piece(&mut whole, chunk, total, max).await?;
            chunks.push((stored.id, len));
            created.extend(stored.created);
        }
        let hash = whole.finish()?;
        let fresh = !self.inner.exists(&hash).await?;
        let manifest = Manifest { total, chunks };
        self.inner.put_manifest(&hash, manifest.encode()).await?;
        if fresh {
            created.push(hash);
        }
        Ok(Stored { id: hash, created })
    }

    async fn read(&self, hash: &ObjectId, range: Option<Range<u64>>) -> Result<Option<ObjectRead>> {
        let Some(manifest) = self.manifest(hash).await? else {
            return self.inner.read(hash, range).await;
        };
        let range = clamp_range(range, manifest.total);
        let reader = ChainReader {
            store: self.inner.clone(),
            pieces: manifest.pieces(&range).into_iter(),
            opening: None,
            current: None,
        };
        Ok(Some(ObjectRead {
            reader: Box::pin(reader),
            total: manifest.total,
            range,
        }))
    }

    async fn exists(&self, hash: &ObjectId) -> Result<bool> {
        self.inner.exists(hash).await
    }

    async fn list_keys(&self, after: Option<&str>, limit: usize) -> Result<crate::KeyPage> {
        self.inner.list_keys(after, limit).await
    }

    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>> {
        match self.manifest(hash).await? {
            Some(m) => Ok(Some(m.total)),
            None => self.inner.size(hash).await,
        }
    }

    async fn delete(&self, hash: &ObjectId) -> Result<bool> {
        let object = self.inner.delete(hash).await?;
        let manifest = self.inner.delete_manifest(hash).await?;
        Ok(object || manifest)
    }

    async fn assemble(&self, chunks: &[ObjectId], max: Option<u64>) -> Result<ObjectId> {
        let mut listed = Vec::with_capacity(chunks.len());
        let mut total = 0u64;
        for hash in chunks {
            let Some(len) = self.inner.size(hash).await? else {
                return Err(PynError::ObjectMissing(hash.to_string()));
            };
            if len > MAX_CHUNK as u64 {
                return Err(PynError::InvalidRequest(format!(
                    "chunk {hash} is larger than {MAX_CHUNK} bytes"
                )));
            }
            total += len;
            if let Some(limit) = max
                && total > limit
            {
                return Err(PynError::ObjectTooLarge { limit });
            }
            listed.push((*hash, len));
        }
        let mut whole = KeyHasher::new(Keying::Blob { len: total });
        let mut buf = vec![0u8; 256 << 10];
        for hash in chunks {
            let Some(found) = self.inner.read(hash, None).await? else {
                return Err(PynError::ObjectMissing(hash.to_string()));
            };
            let mut reader = found.reader;
            loop {
                let n = reader.read(&mut buf).await.map_err(io_err)?;
                if n == 0 {
                    break;
                }
                whole.update(buf.get(..n).ok_or_else(overran)?)?;
            }
        }
        let key = whole.finish()?;
        let manifest = Manifest {
            total,
            chunks: listed,
        };
        self.inner.put_manifest(&key, manifest.encode()).await?;
        Ok(key)
    }

    async fn pieces_of(&self, hash: &ObjectId) -> Result<Vec<(ObjectId, u64)>> {
        Ok(self
            .manifest(hash)
            .await?
            .map(|m| m.chunks)
            .unwrap_or_default())
    }

    async fn chunks_of(&self, hash: &ObjectId) -> Result<Vec<ObjectId>> {
        Ok(self
            .manifest(hash)
            .await?
            .map(|m| m.chunks.into_iter().map(|(h, _)| h).collect())
            .unwrap_or_default())
    }
}
