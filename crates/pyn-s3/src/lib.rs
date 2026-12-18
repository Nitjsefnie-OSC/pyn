//! Object storage on any S3-compatible service, over a hand-written SigV4 client.
//!
//! Keys are laid out by owner and repository (decision #1393). A put hashes the stream into memory (or a spool file
//! past a threshold), checks it, then sends one PutObject at the final content-addressed key. The store sits behind
//! `ChunkedStore`, so it sees whole objects up to 1 MiB, chunks up to 4 MiB and manifests.

mod client;
mod settings;
mod sigv4;
mod spool;
mod xml;

#[cfg(feature = "test-support")]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    reason = "test support behind a feature, never in a runtime build"
)]
pub mod testing;

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use pyn_core::object::clamp_range;
use pyn_core::{
    HASH_RECORD, KeyHasher, KeyPage, Keying, LAYOUT_MARKER, ObjectBackend, ObjectId, ObjectRead,
    ObjectReader, ObjectStore, PynError, REPO_ALGORITHM, Result, Space, SpacePage, Stored,
    StoredKey,
};
use reqwest::Method;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use client::{Body, Call, Client};
use spool::{Content, Spool};

pub use settings::{MAX_SINGLE_PUT, S3Settings};

/// Unlocked spool files older than this are left by a process that died mid-put.
pub const STALE_SPOOL_AGE: Duration = Duration::from_secs(3600);

const MAX_PARTS: u64 = 10_000;

/// The shared parts of a backend and the stores it hands out.
struct Inner {
    client: Client,
    prefix: String,
    spool_dir: std::path::PathBuf,
    spool_threshold: usize,
    multipart_threshold: u64,
    part_size: u64,
}

/// The backend: a space's keys live at `<prefix><owner>/<repo>/chunks|manifests|lfs/<hash>` (avatars at
/// `<prefix><owner>/avatars/<hash>`), the layout marker at `<prefix>.pyn-layout` and the hash record at `<prefix>.pyn-hash`.
pub struct S3ObjectStore {
    inner: Arc<Inner>,
}

/// The `ObjectStore` over one space of an `S3ObjectStore`.
pub struct S3SpaceStore {
    inner: Arc<Inner>,
    space: Space,
}

fn storage(e: impl std::fmt::Display) -> PynError {
    PynError::Storage(e.to_string())
}

impl S3ObjectStore {
    /// Validates the settings, creates the spool directory and sweeps stale spool files. Makes no request.
    pub async fn open(settings: S3Settings) -> Result<Self> {
        let client = Client::new(&settings)?;
        tokio::fs::create_dir_all(&settings.spool_dir)
            .await
            .map_err(|e| storage(format!("spool directory: {e}")))?;
        let mut prefix = settings.prefix.trim_start_matches('/').to_owned();
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        let store = Self {
            inner: Arc::new(Inner {
                client,
                prefix,
                spool_dir: settings.spool_dir,
                spool_threshold: settings.spool_threshold,
                multipart_threshold: settings.multipart_threshold.min(MAX_SINGLE_PUT),
                part_size: settings.part_size,
            }),
        };
        store.sweep_stale_spool(STALE_SPOOL_AGE).await?;
        Ok(store)
    }

    /// Removes spool files last modified more than `age` ago; returns how many.
    pub async fn sweep_stale_spool(&self, age: Duration) -> Result<usize> {
        spool::sweep(&self.inner.spool_dir, age).await
    }

    /// Sweeps stale spool files every `every` until the returned task is aborted.
    pub fn spawn_sweeper(&self, every: Duration) -> tokio::task::JoinHandle<()> {
        let dir = self.inner.spool_dir.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Err(e) = spool::sweep(&dir, STALE_SPOOL_AGE).await {
                    tracing::warn!(error = %e, "spool sweep failed");
                }
            }
        })
    }

    /// The `ObjectStore` over one space.
    pub fn space(&self, space: &Space) -> S3SpaceStore {
        self.space_store(space)
    }

    /// Writes, reads back and deletes a marker object under the prefix; an error names the failing operation.
    pub async fn probe(&self) -> Result<()> {
        let mut id = [0u8; 8];
        getrandom::fill(&mut id).map_err(|e| storage(format!("no randomness: {e}")))?;
        let key = format!("{}.pyn-probe/{}", self.inner.prefix, hex::encode(id));
        let marker = b"pyn-probe".to_vec();
        let sha256 = sigv4::sha256_hex(&marker);
        self.inner
            .client
            .put(&key, Body::Bytes(Bytes::from(marker.clone())), sha256)
            .await?;
        let read = async {
            let resp = self
                .inner
                .client
                .send(&Call::new("GetObject", Method::GET, &key))
                .await?;
            if !resp.status().is_success() {
                return Err(self.inner.client.refused("GetObject", resp).await);
            }
            let got = resp
                .bytes()
                .await
                .map_err(|e| storage(format!("S3 GetObject failed: {}", e.without_url())))?;
            if got[..] != marker[..] {
                return Err(storage("S3 GetObject failed: the marker read back differs"));
            }
            Ok(())
        }
        .await;
        let deleted = self.inner.client.delete(&key).await;
        read.and(deleted)
    }

    /// The host requests go to, for messages.
    pub fn endpoint_host(&self) -> &str {
        self.inner.client.endpoint_host()
    }
}

impl S3SpaceStore {
    /// The S3 key of an object; only SHA-256 ids are stored.
    fn key(&self, hash: &ObjectId) -> Result<String> {
        if hash.algorithm() != REPO_ALGORITHM {
            return Err(PynError::ObjectMissing(hash.to_hex()));
        }
        self.locate(StoredKey::object(*hash))?
            .ok_or_else(|| PynError::ObjectMissing(hash.to_hex()))
    }

    /// The S3 key of a manifest; `None` in a space that keeps none.
    fn manifest_key(&self, hash: &ObjectId) -> Result<Option<String>> {
        if hash.algorithm() != REPO_ALGORITHM {
            return Err(PynError::ObjectMissing(hash.to_hex()));
        }
        self.locate(StoredKey::manifest(*hash))
    }

    fn locate(&self, key: StoredKey) -> Result<Option<String>> {
        Ok(self
            .space
            .locate(&key)
            .map(|at| format!("{}{}", self.inner.prefix, at.flat())))
    }

    /// The stored key an S3 key names in this space; `None` for anything else under the prefix.
    fn stored_key(&self, s3_key: &str) -> Option<StoredKey> {
        let rest = s3_key.strip_prefix(&self.inner.prefix)?;
        let (space, key) = Space::parse(rest)?;
        (space == self.space).then_some(key)
    }

    async fn upload(&self, key: &str, content: Content, len: u64, sha256: String) -> Result<()> {
        match content {
            Content::Memory(bytes) => self.inner.client.put(key, Body::Bytes(bytes), sha256).await,
            Content::File(temp) if len <= self.inner.multipart_threshold => {
                let body = Body::File {
                    path: temp.path().to_owned(),
                    offset: 0,
                    len,
                };
                self.inner.client.put(key, body, sha256).await
            }
            Content::File(temp) => self.multipart(key, temp.path(), len).await,
        }
    }

    async fn multipart(&self, key: &str, path: &std::path::Path, len: u64) -> Result<()> {
        let part_size = self.inner.part_size.max(len.div_ceil(MAX_PARTS - 1));
        let id = self.inner.client.create_multipart(key).await?;
        let sent = async {
            let mut etags = Vec::new();
            let mut offset = 0;
            while offset < len {
                let n = part_size.min(len - offset);
                let number = u32::try_from(etags.len() + 1).map_err(storage)?;
                etags.push(
                    self.inner
                        .client
                        .upload_part(key, &id, number, path, offset, n)
                        .await?,
                );
                offset += n;
            }
            self.inner.client.complete_multipart(key, &id, &etags).await
        }
        .await;
        if sent.is_err() {
            self.inner.client.abort_multipart(key, &id).await;
        }
        sent
    }
}

fn reader_of(resp: reqwest::Response) -> ObjectReader {
    let stream = futures_util::stream::unfold(resp, |mut resp| async move {
        match resp.chunk().await {
            Ok(Some(bytes)) => Some((Ok::<Bytes, std::io::Error>(bytes), resp)),
            Ok(None) => None,
            Err(e) => Some((Err(std::io::Error::other(e.without_url())), resp)),
        }
    });
    Box::pin(tokio_util::io::StreamReader::new(Box::pin(stream)))
}

fn content_range_total(resp: &reqwest::Response) -> Option<u64> {
    let v = resp.headers().get("content-range")?.to_str().ok()?;
    v.rsplit('/').next()?.parse().ok()
}

fn empty_read(total: u64, range: Range<u64>) -> ObjectRead {
    ObjectRead {
        reader: Box::pin(std::io::Cursor::new(Vec::new())),
        total,
        range,
    }
}

#[async_trait]
impl ObjectStore for S3SpaceStore {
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
        if let (Keying::Blob { len }, Some(limit)) = (keying, max)
            && len > limit
        {
            return Err(PynError::ObjectTooLarge { limit });
        }
        let mut hasher = KeyHasher::new(keying);
        let mut payload = Sha256::new();
        let mut spool = Spool::new(&self.inner.spool_dir, self.inner.spool_threshold);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).await.map_err(storage)?;
            if n == 0 {
                break;
            }
            if let Some(limit) = max
                && spool.len() + n as u64 > limit
            {
                return Err(PynError::ObjectTooLarge { limit });
            }
            let chunk = buf
                .get(..n)
                .ok_or_else(|| storage("read past the buffer"))?;
            hasher.update(chunk)?;
            payload.update(chunk);
            spool.write(chunk).await?;
        }
        let id = hasher.finish()?;
        let key = self.key(&id)?;
        if self.inner.client.head(&key).await?.is_some() {
            return Ok(Stored {
                id,
                created: Vec::new(),
            });
        }
        let len = spool.len();
        let content = spool.finish().await?;
        self.upload(&key, content, len, hex::encode(payload.finalize()))
            .await?;
        Ok(Stored {
            id,
            created: vec![id],
        })
    }

    async fn read(&self, hash: &ObjectId, range: Option<Range<u64>>) -> Result<Option<ObjectRead>> {
        let key = self.key(hash)?;
        let wanted = range.clone().filter(|r| r.start < r.end);
        if range.is_some() && wanted.is_none() {
            let Some(total) = self.inner.client.head(&key).await? else {
                return Ok(None);
            };
            let clamped = clamp_range(range, total);
            return Ok(Some(empty_read(total, clamped)));
        }
        let mut call = Call::new("GetObject", Method::GET, &key);
        call.bounded = false;
        call.range = wanted
            .as_ref()
            .map(|r| format!("bytes={}-{}", r.start, r.end - 1));
        let resp = self.inner.client.send(&call).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            let Some(total) = self.inner.client.head(&key).await? else {
                return Ok(None);
            };
            let clamped = clamp_range(range, total);
            return Ok(Some(empty_read(total, clamped)));
        }
        if !status.is_success() {
            return Err(self.inner.client.refused("GetObject", resp).await);
        }
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let Some(total) = content_range_total(&resp) else {
                return Err(storage("S3 GetObject failed: no usable Content-Range"));
            };
            let range = clamp_range(range, total);
            return Ok(Some(ObjectRead {
                reader: reader_of(resp),
                total,
                range,
            }));
        }
        let Some(total) = resp.content_length() else {
            return Err(storage("S3 GetObject failed: no Content-Length"));
        };
        let range = clamp_range(range, total);
        let mut reader = reader_of(resp);
        if range.start > 0 {
            // The service ignored Range and sent the whole object.
            tokio::io::copy(&mut (&mut reader).take(range.start), &mut tokio::io::sink())
                .await
                .map_err(storage)?;
        }
        Ok(Some(ObjectRead {
            reader: Box::pin(reader.take(range.end - range.start)),
            total,
            range,
        }))
    }

    async fn list_keys(&self, after: Option<&str>, limit: usize) -> Result<KeyPage> {
        let limit = limit.clamp(1, 1000);
        let prefix = format!("{}{}", self.inner.prefix, self.space.folder());
        let mut token = after.map(str::to_owned);
        let mut keys = Vec::new();
        loop {
            let (names, next) = self
                .inner
                .client
                .list(&prefix, token.as_deref(), limit - keys.len())
                .await?;
            keys.extend(names.iter().filter_map(|n| self.stored_key(n)));
            token = next;
            if token.is_none() || keys.len() >= limit {
                return Ok(KeyPage { keys, next: token });
            }
        }
    }

    async fn exists(&self, hash: &ObjectId) -> Result<bool> {
        if self.inner.client.head(&self.key(hash)?).await?.is_some() {
            return Ok(true);
        }
        match self.manifest_key(hash)? {
            Some(key) => Ok(self.inner.client.head(&key).await?.is_some()),
            None => Ok(false),
        }
    }

    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>> {
        self.inner.client.head(&self.key(hash)?).await
    }

    async fn delete(&self, hash: &ObjectId) -> Result<bool> {
        let key = self.key(hash)?;
        if self.inner.client.head(&key).await?.is_none() {
            return Ok(false);
        }
        self.inner.client.delete(&key).await?;
        Ok(true)
    }

    async fn delete_manifest(&self, key: &ObjectId) -> Result<bool> {
        let Some(at) = self.manifest_key(key)? else {
            return Ok(false);
        };
        if self.inner.client.head(&at).await?.is_none() {
            return Ok(false);
        }
        self.inner.client.delete(&at).await?;
        Ok(true)
    }

    async fn put_manifest(&self, key: &ObjectId, bytes: Vec<u8>) -> Result<()> {
        let at = self
            .manifest_key(key)?
            .ok_or_else(|| storage("this space keeps no chunk manifests"))?;
        // Same id means same content, so a manifest already there stays.
        if self.inner.client.head(&at).await?.is_some() {
            return Ok(());
        }
        let sha256 = sigv4::sha256_hex(&bytes);
        self.inner
            .client
            .put(&at, Body::Bytes(Bytes::from(bytes)), sha256)
            .await
    }

    async fn get_manifest(&self, key: &ObjectId) -> Result<Option<Vec<u8>>> {
        let Some(at) = self.manifest_key(key)? else {
            return Ok(None);
        };
        get_bytes(&self.inner.client, &at).await
    }
}

/// The whole object at `key`, `None` if there is none.
async fn get_bytes(client: &Client, key: &str) -> Result<Option<Vec<u8>>> {
    let mut call = Call::new("GetObject", Method::GET, key);
    call.bounded = false;
    let resp = client.send(&call).await?;
    match resp.status() {
        s if s.is_success() => resp
            .bytes()
            .await
            .map(|b| Some(b.to_vec()))
            .map_err(|e| storage(format!("S3 GetObject failed: {}", e.without_url()))),
        reqwest::StatusCode::NOT_FOUND => Ok(None),
        _ => Err(client.refused("GetObject", resp).await),
    }
}

/// Deletes in parallel up to this many keys.
const DELETE_JOBS: usize = 16;

impl S3ObjectStore {
    fn root_key(&self, name: &str) -> String {
        format!("{}{name}", self.inner.prefix)
    }

    async fn write_root_once(&self, name: &str, body: &[u8]) -> Result<()> {
        let key = self.root_key(name);
        if self.inner.client.head(&key).await?.is_some() {
            return Ok(());
        }
        let sha256 = sigv4::sha256_hex(body);
        self.inner
            .client
            .put(&key, Body::Bytes(Bytes::from(body.to_vec())), sha256)
            .await
    }

    fn space_store(&self, space: &Space) -> S3SpaceStore {
        S3SpaceStore {
            inner: self.inner.clone(),
            space: space.clone(),
        }
    }
}

#[async_trait]
impl ObjectBackend for S3ObjectStore {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        Arc::new(self.space_store(space))
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        let limit = limit.clamp(1, 1000);
        let mut token = after.map(str::to_owned);
        let mut keys = Vec::new();
        loop {
            let (names, next) = self
                .inner
                .client
                .list(&self.inner.prefix, token.as_deref(), limit - keys.len())
                .await?;
            keys.extend(names.iter().filter_map(|n| {
                let rest = n.strip_prefix(&self.inner.prefix)?;
                Space::parse(rest)
            }));
            token = next;
            if token.is_none() || keys.len() >= limit {
                return Ok(SpacePage { keys, next: token });
            }
        }
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        let (src, dst) = (self.space_store(from), self.space_store(to));
        for key in keys {
            let missing = || storage(format!("{} is not stored", key.name()));
            let (Some(a), Some(b)) = (src.locate(*key)?, dst.locate(*key)?) else {
                return Err(missing());
            };
            if self.inner.client.head(&b).await?.is_some() {
                continue;
            }
            if !self.inner.client.copy(&a, &b).await? {
                return Err(missing());
            }
        }
        Ok(())
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        use futures_util::TryStreamExt as _;
        let prefix = format!("{}{}", self.inner.prefix, space.folder());
        loop {
            let (names, _) = self.inner.client.list(&prefix, None, 1000).await?;
            if names.is_empty() {
                return Ok(());
            }
            futures_util::stream::iter(names.into_iter().map(Ok::<_, PynError>))
                .try_for_each_concurrent(DELETE_JOBS, |key| async move {
                    self.inner.client.delete(&key).await
                })
                .await?;
        }
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        get_bytes(&self.inner.client, &self.root_key(LAYOUT_MARKER)).await
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.write_root_once(LAYOUT_MARKER, body).await
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        get_bytes(&self.inner.client, &self.root_key(HASH_RECORD)).await
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.write_root_once(HASH_RECORD, body).await
    }

    async fn holds_objects(&self) -> Result<bool> {
        let mut token: Option<String> = None;
        loop {
            let (names, next) = self
                .inner
                .client
                .list(&self.inner.prefix, token.as_deref(), 100)
                .await?;
            let marker = self.root_key(LAYOUT_MARKER);
            let record = self.root_key(HASH_RECORD);
            let probe = format!("{}.pyn-probe/", self.inner.prefix);
            if names
                .iter()
                .any(|n| *n != marker && *n != record && !n.starts_with(&probe))
            {
                return Ok(true);
            }
            match next {
                Some(t) => token = Some(t),
                None => return Ok(false),
            }
        }
    }
}
