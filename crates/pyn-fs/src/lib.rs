//! Content-addressed object storage on the local filesystem, laid out by owner and repository (decision #1393).
//! Compressible objects are stored zstd-compressed.

mod zstd_blob;

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use pyn_core::object::clamp_range;
use pyn_core::{
    Area, HASH_RECORD, KeyHasher, KeyPage, Keying, LAYOUT_MARKER, ObjectBackend, ObjectId,
    ObjectRead, ObjectReader, ObjectStore, PynError, REPO_ALGORITHM, Result, Space, SpacePage,
    Stored, StoredKey, StoredKind,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const TEMP_PREFIX: &str = ".tmp-";

/// Temp files older than this are left by a process that died mid-write.
pub const STALE_TEMP_AGE: Duration = Duration::from_secs(3600);

/// The backend: each space's keys live at `<root>/<owner>/<repo>/<kind>/<first two hex chars>/<rest>` (avatars at
/// `<root>/<owner>/avatars/...`); writes go through a temp file and a link.
#[derive(Debug, Clone)]
pub struct FsObjectStore {
    root: PathBuf,
}

/// The `ObjectStore` over one space of an `FsObjectStore`.
#[derive(Debug, Clone)]
pub struct FsSpaceStore {
    root: PathBuf,
    space: Space,
}

type Chunk = std::io::Result<bytes::Bytes>;

/// Sends what a blocking decoder writes to an async reader, so a decode error reaches the reader.
struct ChannelWriter(tokio::sync::mpsc::Sender<Chunk>);

impl std::io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .blocking_send(Ok(bytes::Bytes::copy_from_slice(buf)))
            .map_err(|_| std::io::Error::other("reader gone"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn tokio_stream_from(
    mut rx: tokio::sync::mpsc::Receiver<Chunk>,
) -> impl futures_core::Stream<Item = Chunk> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

fn packed_path(raw: &Path) -> PathBuf {
    raw.with_added_extension("zst")
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| storage(format!("{} has no parent", path.display())))
}

/// A uniquely named temp file path in the store root, with its staged sibling; both are removed on drop.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    fn new(root: &Path) -> Result<Self> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| storage(format!("no randomness: {e}")))?;
        Ok(Self {
            path: root.join(format!("{TEMP_PREFIX}{}", hex::encode(id))),
        })
    }

    fn staged(&self) -> PathBuf {
        self.path.with_extension("zst")
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.staged());
    }
}

async fn create_temp(path: &Path) -> Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(storage)
}

fn storage(e: impl std::fmt::Display) -> PynError {
    PynError::Storage(e.to_string())
}

/// Flushes a directory's entries to disk (Unix; a no-op elsewhere).
async fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    tokio::fs::File::open(dir)
        .await
        .map_err(storage)?
        .sync_all()
        .await
        .map_err(storage)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Creates `dir`; when that made new directories, syncs them and their parents up to `root`.
async fn create_dir_synced(dir: &Path, root: &Path) -> Result<()> {
    if tokio::fs::try_exists(dir).await.map_err(storage)? {
        return Ok(());
    }
    tokio::fs::create_dir_all(dir).await.map_err(storage)?;
    for d in dir.ancestors() {
        sync_dir(d).await?;
        if d == root || !d.starts_with(root) {
            break;
        }
    }
    Ok(())
}

/// Removes the file; `false` if it was not there.
async fn remove_if_there(path: &Path) -> Result<bool> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(storage(e)),
    }
}

/// Hard-links `from` at `to` without replacing it, then syncs the directory; `false` if `to` already exists.
async fn link_new(from: &Path, to: &Path) -> Result<bool> {
    match tokio::fs::hard_link(from, to).await {
        Ok(()) => {
            sync_dir(parent(to)?).await?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(storage(e)),
    }
}

/// `<root>/<dir>/<first two chars of the name>/<rest>`: the name's shard directory keeps directories small.
fn shard_path(root: &Path, at: &pyn_core::Location) -> PathBuf {
    let (shard, rest) = at.name.split_at(2.min(at.name.len()));
    root.join(&at.dir).join(shard).join(rest)
}

/// What `walk` found: file paths under the walked directory in name order, and the cursor to continue from.
struct Walked {
    paths: Vec<String>,
    next: Option<String>,
}

/// Up to `limit` files under `dir` after the path `after` (relative, `/`-separated), in name order. A `.zst` suffix is
/// dropped, dot names are skipped, and `top` limits the first level to the names it lists.
fn walk(
    dir: &Path,
    after: Option<&str>,
    limit: usize,
    top: Option<&[&str]>,
) -> std::io::Result<Walked> {
    let after: Vec<&str> = after.map(|a| a.split('/').collect()).unwrap_or_default();
    let mut paths = Vec::new();
    walk_into(dir, "", &after, limit, top, &mut paths)?;
    let next = (paths.len() >= limit)
        .then(|| paths.last().cloned())
        .flatten();
    Ok(Walked { paths, next })
}

fn walk_into(
    dir: &Path,
    prefix: &str,
    after: &[&str],
    limit: usize,
    top: Option<&[&str]>,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    let mut names = std::collections::BTreeMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || top.is_some_and(|t| !t.contains(&name.as_str())) {
            continue;
        }
        let is_dir = entry.file_type()?.is_dir();
        let name = match name.strip_suffix(".zst") {
            Some(plain) if !is_dir => plain.to_string(),
            _ => name,
        };
        names.insert(name, is_dir);
    }
    for (name, is_dir) in names {
        if out.len() >= limit {
            return Ok(());
        }
        let (skip, deeper) = match after.split_first() {
            Some((first, _)) if name.as_str() < *first => (true, &[][..]),
            Some((first, rest)) if name == *first => (!is_dir, rest),
            _ => (false, &[][..]),
        };
        if skip {
            continue;
        }
        let path = format!("{prefix}{name}");
        if is_dir {
            walk_into(
                &dir.join(&name),
                &format!("{path}/"),
                deeper,
                limit,
                None,
                out,
            )?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

impl FsObjectStore {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await.map_err(storage)?;
        let store = Self { root };
        store.sweep_stale_temp(STALE_TEMP_AGE).await?;
        Ok(store)
    }

    /// Opens an existing store for reading: creates nothing and sweeps nothing.
    pub async fn open_existing(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if !tokio::fs::metadata(&root).await.map_err(storage)?.is_dir() {
            return Err(storage(format!("{} is not a directory", root.display())));
        }
        Ok(Self { root })
    }

    /// Removes temp files in the root last modified more than `age` ago; returns how many.
    pub async fn sweep_stale_temp(&self, age: Duration) -> Result<usize> {
        let mut entries = tokio::fs::read_dir(&self.root).await.map_err(storage)?;
        let mut removed = 0;
        while let Some(entry) = entries.next_entry().await.map_err(storage)? {
            if !entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let old = meta
                .modified()
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|d| d > age);
            if meta.is_file() && old && tokio::fs::remove_file(entry.path()).await.is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Sweeps stale temp files every `every` until the returned task is aborted.
    pub fn spawn_sweeper(&self, every: Duration) -> tokio::task::JoinHandle<()> {
        let store = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let _ = store.sweep_stale_temp(STALE_TEMP_AGE).await;
            }
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn space_store(&self, space: &Space) -> FsSpaceStore {
        FsSpaceStore {
            root: self.root.clone(),
            space: space.clone(),
        }
    }

    /// Copies `key` between two spaces' paths through a temp file; an existing destination is left alone.
    async fn copy_key(&self, src: &FsSpaceStore, dst: &FsSpaceStore, key: StoredKey) -> Result<()> {
        let missing = || storage(format!("{} is not stored", key.name()));
        let (Some(from), Some(to)) = (src.locate(key)?, dst.locate(key)?) else {
            return Err(missing());
        };
        let pairs = match key.kind {
            StoredKind::Object => vec![
                (from.clone(), to.clone()),
                (packed_path(&from), packed_path(&to)),
            ],
            StoredKind::Manifest => vec![(from, to)],
        };
        for (_, to) in &pairs {
            if tokio::fs::try_exists(to).await.map_err(storage)? {
                return Ok(());
            }
        }
        for (from, to) in pairs {
            if !tokio::fs::try_exists(&from).await.map_err(storage)? {
                continue;
            }
            let tmp = TempPath::new(&self.root)?;
            tokio::fs::copy(&from, &tmp.path).await.map_err(storage)?;
            create_dir_synced(parent(&to)?, &self.root).await?;
            link_new(&tmp.path, &to).await?;
            return Ok(());
        }
        Err(missing())
    }
}

impl FsSpaceStore {
    async fn write_temp(
        &self,
        reader: &mut ObjectReader,
        keying: Keying,
        max: Option<u64>,
        tmp: &Path,
    ) -> Result<ObjectId> {
        let mut file = create_temp(tmp).await?;
        let mut hasher = KeyHasher::new(keying);
        let mut total = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).await.map_err(storage)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if max.is_some_and(|limit| total > limit) {
                return Err(PynError::ObjectTooLarge {
                    limit: max.unwrap_or_default(),
                });
            }
            let chunk = buf
                .get(..n)
                .ok_or_else(|| storage("read past the buffer"))?;
            hasher.update(chunk)?;
            file.write_all(chunk).await.map_err(storage)?;
        }
        file.sync_all().await.map_err(storage)?;
        hasher.finish()
    }

    /// Links the finished temp file into the store, compressed when that pays; an existing object is never replaced.
    /// Returns whether this call wrote it. The caller removes `tmp`.
    async fn place(&self, hash: &ObjectId, tmp: &Path) -> Result<bool> {
        let raw = self.path_for(hash)?;
        let packed = packed_path(&raw);
        if tokio::fs::try_exists(&raw).await.map_err(storage)?
            || tokio::fs::try_exists(&packed).await.map_err(storage)?
        {
            return Ok(false);
        }
        create_dir_synced(parent(&raw)?, &self.root).await?;
        let len = tokio::fs::metadata(tmp).await.map_err(storage)?.len();
        let tmp_owned = tmp.to_path_buf();
        let compress = tokio::task::spawn_blocking(move || {
            zstd_blob::worthwhile(&tmp_owned, len).map_err(storage)
        })
        .await
        .map_err(storage)??;
        if !compress {
            return link_new(tmp, &raw).await;
        }
        let staged = tmp.with_extension("zst");
        let (src, dst) = (tmp.to_path_buf(), staged.clone());
        let done = tokio::task::spawn_blocking(move || zstd_blob::compress_file(&src, &dst, len))
            .await
            .map_err(storage)?;
        if let Err(e) = done {
            let _ = tokio::fs::remove_file(&staged).await;
            return Err(storage(e));
        }
        link_new(&staged, &packed).await
    }

    /// Only SHA-256 ids are stored; the located path stays under the root.
    fn path_for(&self, hash: &ObjectId) -> Result<PathBuf> {
        let h = hash.to_hex();
        if hash.algorithm() != REPO_ALGORITHM {
            return Err(PynError::ObjectMissing(h));
        }
        self.locate(StoredKey::object(*hash))?
            .ok_or(PynError::ObjectMissing(h))
    }

    /// The manifest's path; `None` in a space that keeps no manifests.
    fn manifest_path(&self, key: &ObjectId) -> Result<Option<PathBuf>> {
        if key.algorithm() != REPO_ALGORITHM {
            return Err(PynError::ObjectMissing(key.to_hex()));
        }
        self.locate(StoredKey::manifest(*key))
    }

    /// The directory under the root to walk for this space's keys, and the first-level names that belong to it.
    fn walk_target(&self) -> (String, Option<&'static [&'static str]>) {
        let dir = self.space.folder().trim_end_matches('/').to_string();
        match &self.space {
            Space::Repo(_, Area::Upload(_)) => (dir, None),
            Space::Repo(_, Area::Content) => (dir, Some(&["chunks", "manifests"])),
            Space::Repo(_, Area::Lfs) => (dir, Some(&["lfs"])),
            Space::Avatars(_) => (dir, None),
        }
    }

    fn locate(&self, key: StoredKey) -> Result<Option<PathBuf>> {
        Ok(self
            .space
            .locate(&key)
            .map(|at| shard_path(&self.root, &at)))
    }
}

#[async_trait]
impl ObjectStore for FsSpaceStore {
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
        let tmp = TempPath::new(&self.root)?;
        let id = self.write_temp(&mut reader, keying, max, &tmp.path).await?;
        let fresh = self.place(&id, &tmp.path).await?;
        Ok(Stored {
            id,
            created: if fresh { vec![id] } else { Vec::new() },
        })
    }

    async fn read(&self, hash: &ObjectId, range: Option<Range<u64>>) -> Result<Option<ObjectRead>> {
        let path = self.path_for(hash)?;
        match tokio::fs::File::open(&path).await {
            Ok(mut file) => {
                let total = file.metadata().await.map_err(storage)?.len();
                let range = clamp_range(range, total);
                file.seek(std::io::SeekFrom::Start(range.start))
                    .await
                    .map_err(storage)?;
                return Ok(Some(ObjectRead {
                    reader: Box::pin(file.take(range.end - range.start)),
                    total,
                    range,
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
        }
        let packed = packed_path(&path);
        let probe = packed.clone();
        let total = match tokio::task::spawn_blocking(move || zstd_blob::content_size(&probe))
            .await
            .map_err(storage)?
        {
            Ok(total) => total,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage(e)),
        };
        let range = clamp_range(range, total);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let (skip, take) = (range.start, range.end - range.start);
        tokio::task::spawn_blocking(move || {
            let mut out = ChannelWriter(tx.clone());
            if let Err(e) = zstd_blob::decode_range(&packed, skip, take, &mut out) {
                let _ = tx.blocking_send(Err(e));
            }
        });
        let stream = tokio_stream_from(rx);
        Ok(Some(ObjectRead {
            reader: Box::pin(tokio_util::io::StreamReader::new(stream)),
            total,
            range,
        }))
    }

    async fn put_manifest(&self, key: &ObjectId, bytes: Vec<u8>) -> Result<()> {
        let dest = self
            .manifest_path(key)?
            .ok_or_else(|| storage("this space keeps no chunk manifests"))?;
        create_dir_synced(parent(&dest)?, &self.root).await?;
        let tmp = TempPath::new(&self.root)?;
        let mut file = create_temp(&tmp.path).await?;
        file.write_all(&bytes).await.map_err(storage)?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        link_new(&tmp.path, &dest).await?;
        Ok(())
    }

    async fn get_manifest(&self, key: &ObjectId) -> Result<Option<Vec<u8>>> {
        let Some(path) = self.manifest_path(key)? else {
            return Ok(None);
        };
        match tokio::fs::read(path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(storage(e)),
        }
    }

    async fn delete(&self, hash: &ObjectId) -> Result<bool> {
        let path = self.path_for(hash)?;
        let mut removed = false;
        for target in [path.clone(), packed_path(&path)] {
            removed |= remove_if_there(&target).await?;
        }
        Ok(removed)
    }

    async fn delete_manifest(&self, key: &ObjectId) -> Result<bool> {
        match self.manifest_path(key)? {
            Some(path) => remove_if_there(&path).await,
            None => Ok(false),
        }
    }

    async fn list_keys(&self, after: Option<&str>, limit: usize) -> Result<KeyPage> {
        let limit = limit.max(1);
        let (dir, top) = self.walk_target();
        let after = after.map(str::to_owned);
        let walked = {
            let root = self.root.join(dir);
            tokio::task::spawn_blocking(move || walk(&root, after.as_deref(), limit, top))
                .await
                .map_err(storage)?
                .map_err(storage)?
        };
        let root = self.space.folder();
        let keys = walked
            .paths
            .iter()
            .filter_map(|rel| Space::parse(&format!("{root}{rel}")))
            .filter(|(space, _)| *space == self.space)
            .map(|(_, key)| key)
            .collect();
        Ok(KeyPage {
            keys,
            next: walked.next,
        })
    }

    async fn exists(&self, hash: &ObjectId) -> Result<bool> {
        let path = self.path_for(hash)?;
        let mut candidates = vec![path.clone(), packed_path(&path)];
        candidates.extend(self.manifest_path(hash)?);
        for candidate in candidates {
            if tokio::fs::try_exists(candidate).await.map_err(storage)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn size(&self, hash: &ObjectId) -> Result<Option<u64>> {
        let path = self.path_for(hash)?;
        match tokio::fs::metadata(&path).await {
            Ok(meta) => return Ok(Some(meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
        }
        let packed = packed_path(&path);
        match tokio::task::spawn_blocking(move || zstd_blob::content_size(&packed))
            .await
            .map_err(storage)?
        {
            Ok(size) => Ok(Some(size)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(storage(e)),
        }
    }
}

impl FsObjectStore {
    async fn read_root(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match tokio::fs::read(self.root.join(name)).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(storage(e)),
        }
    }

    async fn write_root_once(&self, name: &str, body: &[u8]) -> Result<()> {
        let tmp = TempPath::new(&self.root)?;
        let mut file = create_temp(&tmp.path).await?;
        file.write_all(body).await.map_err(storage)?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        link_new(&tmp.path, &self.root.join(name)).await?;
        Ok(())
    }
}

#[async_trait]
impl ObjectBackend for FsObjectStore {
    fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
        Arc::new(self.space_store(space))
    }

    async fn list_all(&self, after: Option<&str>, limit: usize) -> Result<SpacePage> {
        let limit = limit.max(1);
        let after = after.map(str::to_owned);
        let root = self.root.clone();
        let walked =
            tokio::task::spawn_blocking(move || walk(&root, after.as_deref(), limit, None))
                .await
                .map_err(storage)?
                .map_err(storage)?;
        Ok(SpacePage {
            keys: walked
                .paths
                .iter()
                .filter_map(|p| Space::parse(p))
                .collect(),
            next: walked.next,
        })
    }

    async fn copy_keys(&self, from: &Space, to: &Space, keys: &[StoredKey]) -> Result<()> {
        let (src, dst) = (self.space_store(from), self.space_store(to));
        for key in keys {
            self.copy_key(&src, &dst, *key).await?;
        }
        Ok(())
    }

    async fn delete_root(&self, space: &Space) -> Result<()> {
        let dir = self.root.join(space.folder().trim_end_matches('/'));
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
        }
        if !matches!(space, Space::Repo(_, Area::Upload(_)))
            && let Some(owner) = dir.parent()
        {
            let _ = tokio::fs::remove_dir(owner).await;
        }
        Ok(())
    }

    async fn read_marker(&self) -> Result<Option<Vec<u8>>> {
        self.read_root(LAYOUT_MARKER).await
    }

    async fn write_marker(&self, body: &[u8]) -> Result<()> {
        self.write_root_once(LAYOUT_MARKER, body).await
    }

    async fn read_hash_record(&self) -> Result<Option<Vec<u8>>> {
        self.read_root(HASH_RECORD).await
    }

    async fn write_hash_record(&self, body: &[u8]) -> Result<()> {
        self.write_root_once(HASH_RECORD, body).await
    }

    async fn holds_objects(&self) -> Result<bool> {
        let root = self.root.clone();
        let walked = tokio::task::spawn_blocking(move || walk(&root, None, 1, None))
            .await
            .map_err(storage)?
            .map_err(storage)?;
        Ok(!walked.paths.is_empty())
    }
}

#[cfg(all(test, unix))]
mod sync_tests {
    use super::*;

    #[tokio::test]
    async fn dir_helpers_create_and_link() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("bc");
        create_dir_synced(&dir, root.path()).await.unwrap();
        let src = root.path().join("src");
        tokio::fs::write(&src, b"x").await.unwrap();
        let dst = dir.join("obj");
        assert!(link_new(&src, &dst).await.unwrap());
        assert!(!link_new(&src, &dst).await.unwrap());
    }
}
