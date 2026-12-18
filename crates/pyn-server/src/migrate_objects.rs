//! `pyn-server migrate-objects`: copies every stored object and chunk manifest from one object store to another,
//! space by space, so an install can move between the data directory and a bucket. It never deletes or overwrites, and
//! a re-run skips what is there. Both stores use the layout by owner and repository; a flat store is refused.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::StreamExt;
use pyn_core::chunking::Manifest;
use pyn_core::{
    Area, KeyHasher, Keying, ObjectBackend, ObjectId, ObjectStore, Space, StoredKey, StoredKind,
};
use pyn_fs::FsObjectStore;
use tokio::io::AsyncReadExt;

use crate::host_admin::USAGE;

const PAGE: usize = 500;
const MAX_JOBS: usize = 64;
/// Failing keys printed in the summary; the rest are only counted.
const FAILURE_LIST_CAP: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Side {
    DataDir(PathBuf),
    /// The bucket named by the `PYN_S3_*` settings.
    S3,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub from: Side,
    pub to: Side,
    pub dry_run: bool,
    pub verify: bool,
    pub jobs: usize,
    pub force: bool,
}

impl Args {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let (mut from, mut to) = (None, None);
        let (mut dry_run, mut verify, mut force, mut jobs) = (false, false, false, 4usize);
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
                _ => (arg.as_str(), None),
            };
            let mut value = |what: &str| -> anyhow::Result<String> {
                inline
                    .clone()
                    .or_else(|| it.next().cloned())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("{name} needs {what}\n{USAGE}"))
            };
            match name {
                "--from-data-dir" => from = Some(Side::DataDir(value("a directory")?.into())),
                "--to-data-dir" => to = Some(Side::DataDir(value("a directory")?.into())),
                "--jobs" => {
                    jobs = value("a number")?
                        .parse()
                        .ok()
                        .filter(|n| (1..=MAX_JOBS).contains(n))
                        .ok_or_else(|| {
                            anyhow::anyhow!("--jobs must be a number from 1 to {MAX_JOBS}")
                        })?;
                }
                "--from-s3" if inline.is_none() => from = Some(Side::S3),
                "--to-s3" if inline.is_none() => to = Some(Side::S3),
                "--dry-run" if inline.is_none() => dry_run = true,
                "--verify" if inline.is_none() => verify = true,
                "--force" if inline.is_none() => force = true,
                other => anyhow::bail!("unknown option {other}\n{USAGE}"),
            }
        }
        let from = from.ok_or_else(|| {
            anyhow::anyhow!("name the source with --from-data-dir PATH or --from-s3\n{USAGE}")
        })?;
        let to = to.ok_or_else(|| {
            anyhow::anyhow!("name the destination with --to-data-dir PATH or --to-s3\n{USAGE}")
        })?;
        anyhow::ensure!(
            !(from == Side::S3 && to == Side::S3),
            "source and destination are both the bucket named by PYN_S3_*; one side must be a data directory"
        );
        Ok(Self {
            from,
            to,
            dry_run,
            verify,
            jobs,
            force,
        })
    }
}

#[derive(Default)]
pub struct Options {
    pub dry_run: bool,
    pub verify: bool,
    pub jobs: usize,
    /// A key that disappears from the source during the run is counted as `vanished` instead of failing it.
    pub vanished_ok: bool,
    /// An object the destination holds at the source's size is skipped unread: keys are content hashes.
    pub skip_by_size: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub key: String,
    pub reason: String,
}

/// What a run did; with `dry_run`, `copied` is what would be copied.
#[derive(Debug, Default)]
pub struct Report {
    pub copied: u64,
    pub copied_bytes: u64,
    pub skipped: u64,
    pub skipped_bytes: u64,
    pub verified: u64,
    pub vanished: u64,
    /// Manifests left as they were: the destination's differs from the source's and is intact too.
    pub kept: u64,
    pub failures: Vec<Failure>,
}

enum Outcome {
    Copied { bytes: u64, verified: bool },
    Skipped { bytes: u64 },
    Vanished,
    Kept,
    Failed(String),
}

/// Where a key lives, for the summary: its path under the store root.
fn path_of(space: &Space, key: &StoredKey) -> String {
    space.locate(key).map_or_else(|| key.name(), |at| at.flat())
}

impl Report {
    fn add(&mut self, key: String, outcome: Outcome) {
        match outcome {
            Outcome::Copied { bytes, verified } => {
                self.copied += 1;
                self.copied_bytes += bytes;
                self.verified += u64::from(verified);
            }
            Outcome::Skipped { bytes } => {
                self.skipped += 1;
                self.skipped_bytes += bytes;
            }
            Outcome::Vanished => self.vanished += 1,
            Outcome::Kept => self.kept += 1,
            Outcome::Failed(reason) => self.failures.push(Failure { key, reason }),
        }
    }

    fn progress(&self) -> String {
        format!(
            "progress: {} copied ({} bytes), {} skipped, {} failed",
            self.copied,
            self.copied_bytes,
            self.skipped,
            self.failures.len()
        )
    }

    /// The summary for standard output.
    pub fn summary(&self, dry_run: bool, verify: bool) -> String {
        let mut text = format!(
            "{}: {} ({} bytes)\nskipped: {} ({} bytes)\n",
            if dry_run { "would copy" } else { "copied" },
            self.copied,
            self.copied_bytes,
            self.skipped,
            self.skipped_bytes
        );
        if verify {
            text.push_str(&format!("verified: {}\n", self.verified));
        }
        if self.vanished > 0 {
            text.push_str(&format!("vanished: {}\n", self.vanished));
        }
        if self.kept > 0 {
            text.push_str(&format!("kept: {} (differing manifests)\n", self.kept));
        }
        text.push_str(&format!("failed: {}\n", self.failures.len()));
        for f in self.failures.iter().take(FAILURE_LIST_CAP) {
            text.push_str(&format!("  {}: {}\n", f.key, f.reason));
        }
        if self.failures.len() > FAILURE_LIST_CAP {
            text.push_str(&format!(
                "  and {} more\n",
                self.failures.len() - FAILURE_LIST_CAP
            ));
        }
        text
    }
}

/// How an object's id derives from its bytes, found by hashing them: a whole object is a git blob id, a chunk the
/// raw SHA-256. `None` if the store no longer has it.
async fn keying_of(
    store: &dyn ObjectStore,
    id: &ObjectId,
) -> Result<Option<(Keying, u64)>, String> {
    let Some(found) = store.read(id, None).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let total = found.total;
    let mut blob = KeyHasher::new(Keying::Blob { len: total });
    let mut raw = KeyHasher::new(Keying::Raw);
    let mut reader = found.reader;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).ok_or("a read past its buffer")?;
        blob.update(chunk).map_err(|e| e.to_string())?;
        raw.update(chunk).map_err(|e| e.to_string())?;
    }
    if blob.finish().is_ok_and(|h| h == *id) {
        return Ok(Some((Keying::Blob { len: total }, total)));
    }
    if raw.finish().is_ok_and(|h| h == *id) {
        return Ok(Some((Keying::Raw, total)));
    }
    Err("the source bytes do not hash to their key".into())
}

/// Whether the object `store` holds under `id` rehashes to `id` under `keying`.
async fn holds_intact(
    store: &dyn ObjectStore,
    id: &ObjectId,
    keying: Keying,
) -> Result<bool, String> {
    let Some(found) = store.read(id, None).await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let mut hasher = KeyHasher::new(keying);
    let mut reader = found.reader;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).ok_or("a read past its buffer")?;
        if hasher.update(chunk).is_err() {
            return Ok(false);
        }
    }
    Ok(hasher.finish().is_ok_and(|h| h == *id))
}

const GONE: &str = "missing from the source (removed during the run?)";
const DIFFERENT: &str = "the destination holds different content under this key; remove that object there and run again";

async fn copy_object(
    src: &dyn ObjectStore,
    dst: &dyn ObjectStore,
    id: ObjectId,
    opts: &Options,
) -> Result<Outcome, String> {
    if opts.skip_by_size
        && let Some(there) = dst.size(&id).await.map_err(|e| e.to_string())?
        && src.size(&id).await.map_err(|e| e.to_string())? == Some(there)
    {
        return Ok(Outcome::Skipped { bytes: there });
    }
    let Some((keying, total)) = keying_of(src, &id).await? else {
        return Err(GONE.into());
    };
    match dst.size(&id).await.map_err(|e| e.to_string())? {
        Some(n) if n == total && holds_intact(dst, &id, keying).await? => {
            return Ok(Outcome::Skipped { bytes: total });
        }
        Some(_) => return Err(DIFFERENT.into()),
        None => {}
    }
    if opts.dry_run {
        return Ok(Outcome::Copied {
            bytes: total,
            verified: false,
        });
    }
    let found = src
        .read(&id, None)
        .await
        .map_err(|e| e.to_string())?
        .ok_or(GONE)?;
    let stored = dst
        .put_stream(found.reader, keying, None)
        .await
        .map_err(|e| e.to_string())?;
    if stored != id {
        return Err("the source changed while it was copied".into());
    }
    if opts.verify && !holds_intact(dst, &id, keying).await? {
        return Err("verification failed: the destination does not hold the same bytes".into());
    }
    Ok(Outcome::Copied {
        bytes: total,
        verified: opts.verify,
    })
}

/// Whether `bytes` is a manifest whose chunks, read from `store` or else `fallback`, hash to `id`.
async fn reassembles(
    id: &ObjectId,
    bytes: &[u8],
    store: &dyn ObjectStore,
    fallback: Option<&dyn ObjectStore>,
) -> Result<bool, String> {
    let Ok(manifest) = Manifest::decode(bytes) else {
        return Ok(false);
    };
    let mut hasher = KeyHasher::new(Keying::Blob {
        len: manifest.total,
    });
    let mut buf = vec![0u8; 64 * 1024];
    for (chunk, len) in &manifest.chunks {
        let mut found = store.read(chunk, None).await.map_err(|e| e.to_string())?;
        if found.is_none()
            && let Some(other) = fallback
        {
            found = other.read(chunk, None).await.map_err(|e| e.to_string())?;
        }
        let Some(found) = found.filter(|f| f.total == *len) else {
            return Ok(false);
        };
        let mut reader = found.reader;
        loop {
            let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let piece = buf.get(..n).ok_or("a read past its buffer")?;
            if hasher.update(piece).is_err() {
                return Ok(false);
            }
        }
    }
    Ok(hasher.finish().is_ok_and(|h| h == *id))
}

/// Writes a manifest only where there is none, once its chunks are at the destination and hash to its key.
/// `failed` holds the objects of this space the run could not copy; chunks copied here are added to `report`.
async fn copy_manifest(
    src: &dyn ObjectStore,
    dst: &dyn ObjectStore,
    id: ObjectId,
    opts: &Options,
    failed: Option<&HashSet<ObjectId>>,
    late: &mut Vec<Outcome>,
) -> Result<Outcome, String> {
    let read_source = || async { src.get_manifest(&id).await.map_err(|e| e.to_string()) };
    let bytes = read_source().await?.ok_or(GONE)?;
    let len = bytes.len() as u64;
    let there = dst.get_manifest(&id).await.map_err(|e| e.to_string())?;
    if there.as_deref() == Some(bytes.as_slice()) {
        return Ok(Outcome::Skipped { bytes: len });
    }
    let manifest = Manifest::decode(&bytes).map_err(|_| "the source manifest is unreadable")?;
    if manifest
        .chunks
        .iter()
        .any(|(chunk, _)| failed.is_some_and(|f| f.contains(chunk)))
    {
        return Err("not copied: a chunk it names failed".into());
    }
    // A live source may gain a manifest whose chunks were written after their part of the listing.
    let mut problem = None;
    if !opts.dry_run {
        for (chunk, _) in &manifest.chunks {
            if dst.size(chunk).await.map_err(|e| e.to_string())?.is_some() {
                continue;
            }
            match copy_object(src, dst, *chunk, opts).await {
                Ok(outcome) => late.push(outcome),
                Err(reason) => {
                    problem = Some(format!("not copied: chunk {chunk}: {reason}"));
                    break;
                }
            }
        }
    }
    let fallback = opts.dry_run.then_some(src);
    if problem.is_none() && !reassembles(&id, &bytes, dst, fallback).await? {
        problem =
            Some("not copied: the source manifest and its chunks do not hash to its key".into());
    }
    if let Some(problem) = problem {
        // A source manifest that has since gone was reclaimed meanwhile.
        return Err(match read_source().await? {
            Some(_) => problem,
            None => GONE.into(),
        });
    }
    if let Some(there) = there {
        return if reassembles(&id, &there, dst, None).await? {
            Ok(Outcome::Kept)
        } else {
            Err(DIFFERENT.into())
        };
    }
    if !opts.dry_run {
        dst.put_manifest(&id, bytes.clone())
            .await
            .map_err(|e| e.to_string())?;
        if opts.verify {
            let back = dst.get_manifest(&id).await.map_err(|e| e.to_string())?;
            if back.as_deref() != Some(bytes.as_slice()) {
                return Err("verification failed: the destination manifest differs".into());
            }
        }
    }
    Ok(Outcome::Copied {
        bytes: len,
        verified: opts.verify && !opts.dry_run,
    })
}

type Failed = HashMap<Space, HashSet<ObjectId>>;

/// Copies `keys`, adding the objects that failed to `failed`.
async fn process(
    src: &Arc<dyn ObjectBackend>,
    dst: &Arc<dyn ObjectBackend>,
    keys: Vec<(Space, StoredKey)>,
    opts: &Options,
    failed: &mut Failed,
    report: &mut Report,
) {
    let known = &*failed;
    let mut newly = Vec::new();
    let mut done = futures_util::stream::iter(keys)
        .map(|(space, key)| async move {
            let (from, to) = (src.store(&space), dst.store(&space));
            let mut late = Vec::new();
            let outcome = match key.kind {
                StoredKind::Object => copy_object(from.as_ref(), to.as_ref(), key.id, opts).await,
                StoredKind::Manifest => {
                    copy_manifest(
                        from.as_ref(),
                        to.as_ref(),
                        key.id,
                        opts,
                        known.get(&space),
                        &mut late,
                    )
                    .await
                }
            };
            let outcome = match outcome {
                Err(reason) if opts.vanished_ok && reason == GONE => Outcome::Vanished,
                other => other.unwrap_or_else(Outcome::Failed),
            };
            (space, key, outcome, late)
        })
        .buffer_unordered(opts.jobs.max(1));
    while let Some((space, key, outcome, late)) = done.next().await {
        let path = path_of(&space, &key);
        for chunk in late {
            report.add(path.clone(), chunk);
        }
        if key.kind == StoredKind::Object && matches!(outcome, Outcome::Failed(_)) {
            newly.push((space, key.id));
        }
        report.add(path, outcome);
    }
    drop(done);
    for (space, id) in newly {
        failed.entry(space).or_default().insert(id);
    }
}

/// Copies every object, then every manifest, so a manifest never lands before the chunks it names.
/// A listing error stops the run; a failure on one key is recorded and the run goes on.
pub async fn migrate(
    src: Arc<dyn ObjectBackend>,
    dst: Arc<dyn ObjectBackend>,
    opts: &Options,
    progress: &(dyn Fn(&str) + Sync),
) -> anyhow::Result<Report> {
    let mut report = Report::default();
    let mut failed = Failed::new();
    let mut manifests = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = src
            .list_all(after.as_deref(), PAGE)
            .await
            .map_err(|e| anyhow::anyhow!("listing the source: {e}"))?;
        let (objects, held): (Vec<_>, Vec<_>) = page
            .keys
            .into_iter()
            .filter(|(space, _)| !matches!(space, Space::Repo(_, Area::Upload(_))))
            .partition(|(_, k)| k.kind == StoredKind::Object);
        manifests.extend(held);
        process(&src, &dst, objects, opts, &mut failed, &mut report).await;
        progress(&report.progress());
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    for batch in manifests.chunks(PAGE) {
        process(&src, &dst, batch.to_vec(), opts, &mut failed, &mut report).await;
        progress(&report.progress());
    }
    Ok(report)
}

/// `write` opens a destination for the copy (creates the directory, probes the bucket, marks an empty store with
/// the layout); otherwise nothing is changed. A store of the flat layout is refused either way.
async fn open_side(side: &Side, write: bool) -> anyhow::Result<(Arc<dyn ObjectBackend>, String)> {
    match side {
        Side::DataDir(dir) => {
            let store = if write {
                FsObjectStore::open(dir).await
            } else {
                FsObjectStore::open_existing(dir).await
            }
            .map_err(|e| anyhow::anyhow!("data directory {}: {e}", dir.display()))?;
            let name = format!("data directory {}", dir.display());
            crate::storage::check_layout(&store, &name, write).await?;
            Ok((Arc::new(store), name))
        }
        Side::S3 => {
            let settings = crate::storage::s3_from_env(
                |name| std::env::var(name).ok(),
                |path| std::fs::read_to_string(path),
            )
            .map_err(anyhow::Error::msg)?;
            let bucket = settings.bucket.clone();
            let store: Arc<pyn_s3::S3ObjectStore> = if write {
                crate::storage::open_s3(settings).await?
            } else {
                Arc::new(
                    pyn_s3::S3ObjectStore::open(settings)
                        .await
                        .map_err(|e| anyhow::anyhow!("PYN_S3_*: {e}"))?,
                )
            };
            let name = format!("bucket {bucket}");
            crate::storage::check_layout(store.as_ref(), &name, write).await?;
            Ok((store, name))
        }
    }
}

/// A directory's absolute form even before it exists, so two spellings of one place compare equal.
fn resolved(dir: &Path) -> PathBuf {
    dir.canonicalize()
        .or_else(|_| std::path::absolute(dir))
        .unwrap_or_else(|_| dir.to_path_buf())
}

/// Refuses two data directories that are the same or inside one another.
pub fn check_distinct(from: &Path, to: &Path) -> anyhow::Result<()> {
    let (a, b) = (resolved(from), resolved(to));
    anyhow::ensure!(
        !a.starts_with(&b) && !b.starts_with(&a),
        "source and destination are the same store (or one is inside the other); nothing to do"
    );
    Ok(())
}

/// Whether anything answers `/healthz` on `addr`, which is then taken to be a server writing to its store.
pub(crate) async fn server_answers(addr: &str) -> bool {
    let Ok(url) = crate::host_admin::healthz_url(addr) else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    client.get(url).send().await.is_ok()
}

pub async fn run(args: Args) -> anyhow::Result<()> {
    if let (Side::DataDir(a), Side::DataDir(b)) = (&args.from, &args.to) {
        check_distinct(a, b)?;
    }
    let addr = std::env::var("PYN_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
    if !args.dry_run && !args.force && server_answers(&addr).await {
        anyhow::bail!(
            "a server answers on {addr}; stop it before migrating, since chunk and manifest writes would interleave with the copy (--force runs anyway)"
        );
    }
    let (src, from_name) = open_side(&args.from, false).await?;
    let absent = matches!(&args.to, Side::DataDir(d) if !d.exists());
    let (dst, to_name) = if args.dry_run && absent {
        let empty: Arc<dyn ObjectBackend> = Arc::new(pyn_core::memory::MemoryObjectStore::new());
        (empty, "a new data directory".to_string())
    } else {
        open_side(&args.to, !args.dry_run).await?
    };
    eprintln!(
        "{} from {from_name} to {to_name}",
        if args.dry_run { "dry run" } else { "migrating" }
    );
    let opts = Options {
        dry_run: args.dry_run,
        verify: args.verify,
        jobs: args.jobs,
        ..Options::default()
    };
    let report = migrate(src, dst, &opts, &|line| eprintln!("{line}")).await?;
    print!("{}", report.summary(args.dry_run, args.verify));
    anyhow::ensure!(
        report.failures.is_empty(),
        "{} object(s) failed; fix the cause and run again (a re-run skips what is already copied)",
        report.failures.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::ops::Range;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use pyn_core::memory::MemoryObjectStore;
    use pyn_core::{
        AccountId, Area, MappedBackend, ObjectRead, ObjectReader, RepoId, RepoScope, SpacePage,
    };

    use super::*;

    type Ids = Arc<Mutex<HashSet<ObjectId>>>;

    /// A store whose reads can be made to lie: some ids read as absent, some as flipped bytes.
    struct Lying {
        inner: Arc<dyn ObjectStore>,
        absent: Ids,
        flipped: Ids,
    }

    #[async_trait]
    impl ObjectStore for Lying {
        async fn put_stream(
            &self,
            reader: ObjectReader,
            keying: Keying,
            max: Option<u64>,
        ) -> pyn_core::Result<ObjectId> {
            self.inner.put_stream(reader, keying, max).await
        }

        async fn read(
            &self,
            hash: &ObjectId,
            range: Option<Range<u64>>,
        ) -> pyn_core::Result<Option<ObjectRead>> {
            if self.absent.lock().unwrap().contains(hash) {
                return Ok(None);
            }
            let Some(mut found) = self.inner.read(hash, range).await? else {
                return Ok(None);
            };
            if self.flipped.lock().unwrap().contains(hash) {
                let mut bytes = Vec::new();
                found.reader.read_to_end(&mut bytes).await.unwrap();
                if let Some(b) = bytes.first_mut() {
                    *b ^= 0xff;
                }
                found.reader = Box::pin(std::io::Cursor::new(bytes));
            }
            Ok(Some(found))
        }

        async fn exists(&self, hash: &ObjectId) -> pyn_core::Result<bool> {
            self.inner.exists(hash).await
        }

        async fn size(&self, hash: &ObjectId) -> pyn_core::Result<Option<u64>> {
            self.inner.size(hash).await
        }

        async fn delete(&self, hash: &ObjectId) -> pyn_core::Result<bool> {
            self.inner.delete(hash).await
        }

        async fn delete_manifest(&self, key: &ObjectId) -> pyn_core::Result<bool> {
            self.inner.delete_manifest(key).await
        }

        async fn put_manifest(&self, key: &ObjectId, bytes: Vec<u8>) -> pyn_core::Result<()> {
            self.inner.put_manifest(key, bytes).await
        }

        async fn get_manifest(&self, key: &ObjectId) -> pyn_core::Result<Option<Vec<u8>>> {
            self.inner.get_manifest(key).await
        }

        async fn list_keys(
            &self,
            after: Option<&str>,
            limit: usize,
        ) -> pyn_core::Result<pyn_core::KeyPage> {
            self.inner.list_keys(after, limit).await
        }
    }

    /// A memory backend whose reads through `backend()` can lie; `store()` is the honest view of the same bytes.
    struct Tamper {
        memory: Arc<MemoryObjectStore>,
        absent: Ids,
        flipped: Ids,
    }

    impl Default for Tamper {
        fn default() -> Self {
            Self {
                memory: Arc::new(MemoryObjectStore::new()),
                absent: Ids::default(),
                flipped: Ids::default(),
            }
        }
    }

    fn space() -> Space {
        let scope = RepoScope::new(AccountId::new("u1"), RepoId::new("r1"));
        Space::repo(&scope, Area::Content)
    }

    impl Tamper {
        fn backend(&self) -> Arc<dyn ObjectBackend> {
            let (absent, flipped) = (self.absent.clone(), self.flipped.clone());
            Arc::new(MappedBackend::new(self.memory.clone(), move |inner| {
                Arc::new(Lying {
                    inner,
                    absent: absent.clone(),
                    flipped: flipped.clone(),
                })
            }))
        }

        fn store(&self) -> Arc<dyn ObjectStore> {
            self.memory.store(&space())
        }
    }

    fn opts(jobs: usize) -> Options {
        Options {
            jobs,
            ..Options::default()
        }
    }

    fn blob_id(bytes: &[u8]) -> ObjectId {
        let mut hasher = KeyHasher::new(Keying::Blob {
            len: bytes.len() as u64,
        });
        hasher.update(bytes).unwrap();
        hasher.finish().unwrap()
    }

    /// The manifest of `parts` as the chunks of one object, and that object's id.
    fn manifest_of(parts: &[&[u8]]) -> (ObjectId, Vec<u8>) {
        let chunks = parts
            .iter()
            .map(|p| {
                let mut raw = KeyHasher::new(Keying::Raw);
                raw.update(p).unwrap();
                (raw.finish().unwrap(), p.len() as u64)
            })
            .collect();
        let whole = parts.concat();
        let manifest = Manifest {
            total: whole.len() as u64,
            chunks,
        };
        (blob_id(&whole), manifest.encode())
    }

    /// Two chunks in `store` and the manifest naming them.
    async fn chunked(store: &Arc<dyn ObjectStore>) -> (ObjectId, Vec<u8>, ObjectId) {
        let first = store.put_chunk(b"first half ".to_vec()).await.unwrap();
        store.put_chunk(b"second half".to_vec()).await.unwrap();
        let (key, bytes) = manifest_of(&[b"first half ", b"second half"]);
        (key, bytes, first)
    }

    async fn manifest_at(store: &Arc<dyn ObjectStore>, key: &ObjectId) -> Option<Vec<u8>> {
        store.get_manifest(key).await.unwrap()
    }

    #[tokio::test]
    async fn a_corrupted_source_manifest_never_replaces_or_creates_one() {
        let (src, dst) = (Arc::new(Tamper::default()), Arc::new(Tamper::default()));
        let (key, good, _) = chunked(&src.store()).await;
        src.store().put_manifest(&key, good.clone()).await.unwrap();
        run(&src, &dst, &opts(2)).await;
        // Well formed, but naming only one of the chunks.
        let wrong = manifest_of(&[b"first half "]).1;
        for corrupt in [b"garbage".to_vec(), wrong] {
            src.store().delete_manifest(&key).await.unwrap();
            src.store().put_manifest(&key, corrupt).await.unwrap();
            let report = run(&src, &dst, &opts(2)).await;
            assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
            assert_eq!(manifest_at(&dst.store(), &key).await.unwrap(), good);
            let empty = Arc::new(Tamper::default());
            let report = run(&src, &empty, &opts(2)).await;
            assert_eq!(report.failures.len(), 1);
            assert!(manifest_at(&empty.store(), &key).await.is_none());
        }
    }

    #[tokio::test]
    async fn a_differing_destination_manifest_is_never_overwritten() {
        let (src, dst) = (Arc::new(Tamper::default()), Arc::new(Tamper::default()));
        let (key, good, _) = chunked(&src.store()).await;
        src.store().put_manifest(&key, good).await.unwrap();
        dst.store()
            .put_manifest(&key, b"damaged".to_vec())
            .await
            .unwrap();
        for dry_run in [true, false] {
            let report = run(&src, &dst, &Options { dry_run, ..opts(2) }).await;
            assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
            assert!(report.failures[0].reason.contains("different content"));
            assert_eq!(manifest_at(&dst.store(), &key).await.unwrap(), b"damaged");
        }

        // Another chunking of the same content is intact, so it stays and is counted.
        let whole = b"first half second half";
        dst.store().put_chunk(whole.to_vec()).await.unwrap();
        let other = manifest_of(&[whole]).1;
        dst.store().delete_manifest(&key).await.unwrap();
        dst.store().put_manifest(&key, other.clone()).await.unwrap();
        let report = run(&src, &dst, &opts(2)).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.kept, 1);
        assert!(report.summary(false, false).contains("kept: 1"));
        assert_eq!(manifest_at(&dst.store(), &key).await.unwrap(), other);
    }

    #[tokio::test]
    async fn a_manifest_whose_chunk_failed_is_not_copied() {
        let (src, dst) = (Arc::new(Tamper::default()), Arc::new(Tamper::default()));
        let (key, good, first) = chunked(&src.store()).await;
        src.store().put_manifest(&key, good).await.unwrap();
        src.flipped.lock().unwrap().insert(first);
        for dry_run in [true, false] {
            let report = run(&src, &dst, &Options { dry_run, ..opts(2) }).await;
            assert_eq!(report.failures.len(), 2, "{:?}", report.failures);
            assert!(
                report
                    .failures
                    .iter()
                    .any(|f| f.reason.contains("a chunk it names failed"))
            );
            assert!(manifest_at(&dst.store(), &key).await.is_none());
        }
    }

    #[tokio::test]
    async fn chunks_the_listing_missed_are_copied_before_their_manifest() {
        let (src, dst) = (Arc::new(Tamper::default()), Arc::new(Tamper::default()));
        let (key, good, _) = chunked(&src.store()).await;
        let mut late = Vec::new();
        let outcome = copy_manifest(
            src.store().as_ref(),
            dst.store().as_ref(),
            key,
            &opts(1),
            None,
            &mut late,
        )
        .await;
        assert_eq!(outcome.err().as_deref(), Some(GONE), "no manifest yet");
        src.store().put_manifest(&key, good.clone()).await.unwrap();
        let outcome = copy_manifest(
            src.store().as_ref(),
            dst.store().as_ref(),
            key,
            &opts(1),
            None,
            &mut late,
        )
        .await;
        assert!(matches!(outcome, Ok(Outcome::Copied { .. })));
        assert_eq!(late.len(), 2);
        assert_eq!(manifest_at(&dst.store(), &key).await.unwrap(), good);
    }

    /// A source with `n` whole objects, a chunk and a manifest, whose key comes last.
    async fn populated(n: usize) -> (Arc<Tamper>, Vec<ObjectId>) {
        let src = Arc::new(Tamper::default());
        let store = src.store();
        let mut ids = Vec::new();
        for i in 0..n {
            ids.push(
                store
                    .put(format!("object number {i}").into_bytes())
                    .await
                    .unwrap(),
            );
        }
        ids.push(store.put_chunk(b"a chunk".to_vec()).await.unwrap());
        let (key, bytes) = manifest_of(&[b"a chunk"]);
        store.put_manifest(&key, bytes).await.unwrap();
        ids.push(key);
        (src, ids)
    }

    async fn run(src: &Arc<Tamper>, dst: &Arc<Tamper>, opts: &Options) -> Report {
        migrate(src.backend(), dst.backend(), opts, &|_| {})
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn everything_is_copied_then_a_second_run_copies_nothing() {
        let (src, ids) = populated(30).await;
        let dst = Arc::new(Tamper::default());
        let first = run(&src, &dst, &opts(4)).await;
        assert_eq!((first.copied, first.skipped), (32, 0));
        assert!(first.failures.is_empty());
        let (key, bytes) = manifest_of(&[b"a chunk"]);
        for id in ids.iter().filter(|id| **id != key) {
            assert_eq!(
                dst.store().size(id).await.unwrap(),
                src.store().size(id).await.unwrap()
            );
        }
        assert_eq!(manifest_at(&dst.store(), &key).await.unwrap(), bytes);
        let second = run(&src, &dst, &opts(4)).await;
        assert_eq!((second.copied, second.skipped), (0, 32));
        assert_eq!(second.skipped_bytes, first.copied_bytes);
    }

    #[tokio::test]
    async fn the_result_does_not_depend_on_the_number_of_jobs() {
        let (src, _) = populated(40).await;
        let (one, many) = (Arc::new(Tamper::default()), Arc::new(Tamper::default()));
        let a = run(&src, &one, &opts(1)).await;
        let b = run(&src, &many, &opts(16)).await;
        assert_eq!(
            (a.copied, a.copied_bytes, a.failures.len()),
            (b.copied, b.copied_bytes, b.failures.len())
        );
        let (ka, kb) = (
            one.store().list_keys(None, 1000).await.unwrap().keys,
            many.store().list_keys(None, 1000).await.unwrap().keys,
        );
        assert_eq!(ka.len(), kb.len());
    }

    #[tokio::test]
    async fn a_dry_run_counts_and_writes_nothing() {
        let (src, _) = populated(5).await;
        let dst = Arc::new(Tamper::default());
        let dry = Options {
            dry_run: true,
            ..opts(4)
        };
        let report = run(&src, &dst, &dry).await;
        assert_eq!(report.copied, 7);
        assert!(report.copied_bytes > 0);
        assert!(
            dst.store()
                .list_keys(None, 1000)
                .await
                .unwrap()
                .keys
                .is_empty()
        );
        assert!(report.summary(true, false).starts_with("would copy: 7"));
    }

    #[tokio::test]
    async fn the_source_is_left_untouched() {
        let (src, _) = populated(5).await;
        let before = src.store().list_keys(None, 1000).await.unwrap().keys.len();
        run(&src, &Arc::new(Tamper::default()), &opts(2)).await;
        assert_eq!(
            src.store().list_keys(None, 1000).await.unwrap().keys.len(),
            before
        );
    }

    #[tokio::test]
    async fn verify_catches_a_destination_that_reads_back_wrong() {
        let (src, ids) = populated(5).await;
        let dst = Arc::new(Tamper::default());
        dst.flipped.lock().unwrap().insert(ids[2]);
        let verify = Options {
            verify: true,
            ..opts(2)
        };
        let report = run(&src, &dst, &verify).await;
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].key.ends_with(&ids[2].to_hex()));
        assert!(report.failures[0].reason.contains("verification"));
        assert_eq!(report.verified, report.copied);
    }

    #[tokio::test]
    async fn a_corrupted_destination_object_is_reported_on_the_next_run() {
        let (src, ids) = populated(5).await;
        let dst = Arc::new(Tamper::default());
        run(&src, &dst, &opts(2)).await;
        dst.flipped.lock().unwrap().insert(ids[1]);
        let report = run(&src, &dst, &opts(2)).await;
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].key.ends_with(&ids[1].to_hex()));
        assert!(report.failures[0].reason.contains("different content"));
        assert_eq!(report.skipped, 6);
    }

    #[tokio::test]
    async fn a_source_object_that_vanishes_is_reported_and_the_rest_copied() {
        let (src, ids) = populated(5).await;
        src.absent.lock().unwrap().insert(ids[3]);
        let dst = Arc::new(Tamper::default());
        let report = run(&src, &dst, &opts(3)).await;
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].key.ends_with(&ids[3].to_hex()));
        assert!(
            report.failures[0]
                .reason
                .contains("missing from the source")
        );
        assert_eq!(report.copied, 6);
        assert!(dst.store().size(&ids[3]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_vanished_source_object_is_counted_apart_when_that_is_allowed() {
        let (src, ids) = populated(5).await;
        src.absent.lock().unwrap().insert(ids[3]);
        let dst = Arc::new(Tamper::default());
        let online = Options {
            vanished_ok: true,
            ..opts(3)
        };
        let report = run(&src, &dst, &online).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!((report.copied, report.vanished), (6, 1));
        assert!(report.summary(false, false).contains("vanished: 1"));
    }

    #[tokio::test]
    async fn skipping_by_size_reads_nothing_already_copied() {
        let (src, ids) = populated(5).await;
        let dst = Arc::new(Tamper::default());
        run(&src, &dst, &opts(2)).await;
        dst.flipped.lock().unwrap().insert(ids[1]);
        let quick = Options {
            skip_by_size: true,
            ..opts(2)
        };
        let report = run(&src, &dst, &quick).await;
        assert!(report.failures.is_empty(), "unread, so not compared");
        assert_eq!((report.copied, report.skipped), (0, 7));
        let thorough = run(&src, &dst, &opts(2)).await;
        assert_eq!(thorough.failures.len(), 1);
    }

    #[tokio::test]
    async fn a_source_object_that_does_not_hash_to_its_key_is_not_copied() {
        let (src, ids) = populated(3).await;
        src.flipped.lock().unwrap().insert(ids[0]);
        let dst = Arc::new(Tamper::default());
        let report = run(&src, &dst, &opts(2)).await;
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].reason.contains("do not hash"));
        assert!(dst.store().size(&ids[0]).await.unwrap().is_none());
    }

    #[test]
    fn the_failure_list_is_capped() {
        let report = Report {
            failures: (0..45)
                .map(|n| Failure {
                    key: format!("key{n}"),
                    reason: "bad".into(),
                })
                .collect(),
            ..Report::default()
        };
        let text = report.summary(false, false);
        assert!(text.contains("failed: 45"));
        assert!(text.contains("key19") && !text.contains("key20"));
        assert!(text.contains("and 25 more"));
    }

    #[tokio::test]
    async fn a_listing_error_stops_the_run() {
        struct Blind(MemoryObjectStore);
        #[async_trait]
        impl ObjectBackend for Blind {
            fn store(&self, space: &Space) -> Arc<dyn ObjectStore> {
                self.0.store(space)
            }
            async fn list_all(&self, _: Option<&str>, _: usize) -> pyn_core::Result<SpacePage> {
                Err(pyn_core::PynError::Storage("cannot list".into()))
            }
            async fn copy_keys(
                &self,
                f: &Space,
                t: &Space,
                k: &[StoredKey],
            ) -> pyn_core::Result<()> {
                self.0.copy_keys(f, t, k).await
            }
            async fn delete_root(&self, s: &Space) -> pyn_core::Result<()> {
                self.0.delete_root(s).await
            }
            async fn read_marker(&self) -> pyn_core::Result<Option<Vec<u8>>> {
                self.0.read_marker().await
            }
            async fn write_marker(&self, b: &[u8]) -> pyn_core::Result<()> {
                self.0.write_marker(b).await
            }
            async fn read_hash_record(&self) -> pyn_core::Result<Option<Vec<u8>>> {
                self.0.read_hash_record().await
            }

            async fn write_hash_record(&self, body: &[u8]) -> pyn_core::Result<()> {
                self.0.write_hash_record(body).await
            }

            async fn holds_objects(&self) -> pyn_core::Result<bool> {
                self.0.holds_objects().await
            }
        }
        let blind: Arc<dyn ObjectBackend> = Arc::new(Blind(MemoryObjectStore::new()));
        let err = migrate(blind, Arc::new(MemoryObjectStore::new()), &opts(1), &|_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot list"), "{err}");
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_flags_name_both_sides_and_default_to_four_jobs() {
        let a = Args::parse(&args(&["--from-data-dir", "/d", "--to-s3"])).unwrap();
        assert_eq!(a.from, Side::DataDir("/d".into()));
        assert_eq!(
            (a.to, a.jobs, a.dry_run, a.verify, a.force),
            (Side::S3, 4, false, false, false)
        );
        let a = Args::parse(&args(&[
            "--from-s3",
            "--to-data-dir=/e",
            "--jobs",
            "9",
            "--dry-run",
            "--verify",
            "--force",
        ]))
        .unwrap();
        assert_eq!(a.to, Side::DataDir("/e".into()));
        assert_eq!(
            (a.jobs, a.dry_run, a.verify, a.force),
            (9, true, true, true)
        );
    }

    #[test]
    fn bad_flags_are_refused() {
        for bad in [
            &[][..],
            &["--from-s3"],
            &["--to-s3"],
            &["--from-s3", "--to-s3"],
            &["--from-data-dir"],
            &["--from-data-dir", "/d", "--to-s3", "--jobs", "0"],
            &["--from-data-dir", "/d", "--to-s3", "--jobs", "65"],
            &["--from-data-dir", "/d", "--to-s3", "--jobs", "x"],
            &["--from-data-dir", "/d", "--to-s3", "--delete"],
            &["--from-data-dir", "/d", "--to-s3", "--dry-run=yes"],
        ] {
            assert!(Args::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_same_directory_or_a_nested_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("inner");
        std::fs::create_dir(&inner).unwrap();
        assert!(check_distinct(dir.path(), dir.path()).is_err());
        assert!(check_distinct(dir.path(), &dir.path().join("./inner/..")).is_err());
        assert!(check_distinct(dir.path(), &inner).is_err());
        assert!(check_distinct(&inner, dir.path()).is_err());
        assert!(check_distinct(&inner, &dir.path().join("new")).is_ok());
    }
}
