//! `pyn-server backup-objects`, `restore-objects`, `check-objects` and the prune commands: the object half of a backup
//! whose database is dumped apart (`scripts/backup-bucket.sh`), the check that the store holds every object the
//! database names, and the removal of content its owner deleted.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use futures_util::stream::BoxStream;
use futures_util::{StreamExt, TryStreamExt};
use pyn_core::{
    AccessStore, AccountId, Area, ChunkedBackend, MetadataStore, ObjectBackend, ObjectId, RepoId,
    RepoScope, Space, UploadId, UserId,
};
use pyn_fs::FsObjectStore;
use pyn_postgres::PgMetadataStore;
use pyn_s3::{S3ObjectStore, S3Settings};

use crate::host_admin::USAGE;
use crate::migrate_objects::{Options, Report, check_distinct, migrate, server_answers};
use crate::storage::ObjectStoreSetting;

const MAX_JOBS: usize = 64;
/// Problems printed in the summary; the rest are only counted.
const PROBLEM_LIST_CAP: usize = 20;
const PROGRESS_EVERY: u64 = 10_000;
const PAGE: usize = 500;
/// Allowed difference between the backup host's clock and the database's.
const CLOCK_SKEW: TimeDelta = TimeDelta::hours(1);

/// Each bucket setting and its twin naming the backup bucket.
const BACKUP_S3: [(&str, &str); 15] = [
    ("PYN_S3_ALLOW_PLAINTEXT", "PYN_BACKUP_S3_ALLOW_PLAINTEXT"),
    ("PYN_S3_ALLOW_TLS12", "PYN_BACKUP_S3_ALLOW_TLS12"),
    ("PYN_S3_ENDPOINT", "PYN_BACKUP_S3_ENDPOINT"),
    ("PYN_S3_REGION", "PYN_BACKUP_S3_REGION"),
    ("PYN_S3_BUCKET", "PYN_BACKUP_S3_BUCKET"),
    ("PYN_S3_ACCESS_KEY_ID", "PYN_BACKUP_S3_ACCESS_KEY_ID"),
    (
        "PYN_S3_ACCESS_KEY_ID_FILE",
        "PYN_BACKUP_S3_ACCESS_KEY_ID_FILE",
    ),
    (
        "PYN_S3_SECRET_ACCESS_KEY",
        "PYN_BACKUP_S3_SECRET_ACCESS_KEY",
    ),
    (
        "PYN_S3_SECRET_ACCESS_KEY_FILE",
        "PYN_BACKUP_S3_SECRET_ACCESS_KEY_FILE",
    ),
    ("PYN_S3_PREFIX", "PYN_BACKUP_S3_PREFIX"),
    ("PYN_S3_PATH_STYLE", "PYN_BACKUP_S3_PATH_STYLE"),
    ("PYN_S3_SPOOL_DIR", "PYN_BACKUP_S3_SPOOL_DIR"),
    ("PYN_S3_SPOOL_THRESHOLD", "PYN_BACKUP_S3_SPOOL_THRESHOLD"),
    (
        "PYN_S3_REQUEST_TIMEOUT_SECS",
        "PYN_BACKUP_S3_REQUEST_TIMEOUT_SECS",
    ),
    ("PYN_S3_MAX_RETRIES", "PYN_BACKUP_S3_MAX_RETRIES"),
];

/// Where the backup copy of the objects is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copy {
    Dir(PathBuf),
    /// The bucket named by the `PYN_BACKUP_S3_*` settings.
    Bucket,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BackupArgs {
    pub to: Copy,
    pub verify: bool,
    pub jobs: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RestoreArgs {
    pub from: Copy,
    pub verify: bool,
    pub jobs: usize,
    pub into_non_empty: bool,
    pub force: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckArgs {
    pub jobs: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PruneBackupArgs {
    pub copy: Copy,
    /// When the oldest dump still kept was started.
    pub oldest_dump: DateTime<Utc>,
}

impl PruneBackupArgs {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let (mut copy, mut oldest) = (None, None);
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let mut value = || {
                it.next()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("{arg} needs a value\n{USAGE}"))
            };
            match arg.as_str() {
                "--in-dir" => copy = Some(Copy::Dir(value()?.into())),
                "--in-backup-s3" => copy = Some(Copy::Bucket),
                "--oldest-dump" => {
                    let stamp = value()?;
                    let at = NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ")
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "--oldest-dump takes a UTC stamp such as 20260101T040000Z, not {stamp}"
                            )
                        })?;
                    oldest = Some(at.and_utc());
                }
                other => anyhow::bail!("unknown option {other}\n{USAGE}"),
            }
        }
        match (copy, oldest) {
            (Some(copy), Some(oldest_dump)) => Ok(Self { copy, oldest_dump }),
            _ => anyhow::bail!(
                "name the copy with --in-dir PATH or --in-backup-s3, and the oldest kept dump with --oldest-dump\n{USAGE}"
            ),
        }
    }

    /// Only what was deleted before this is named by no kept dump.
    pub fn deleted_before(&self) -> DateTime<Utc> {
        self.oldest_dump - CLOCK_SKEW
    }
}

#[derive(Default)]
struct Flags {
    copy: Option<Copy>,
    verify: bool,
    jobs: Option<usize>,
    into_non_empty: bool,
    force: bool,
}

/// Parses `args`; `side` names the directory and bucket flags when the command takes one, `switches` the boolean flags.
fn flags(args: &[String], side: Option<(&str, &str)>, switches: &[&str]) -> anyhow::Result<Flags> {
    let mut out = Flags::default();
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
        let switch = inline.is_none() && switches.contains(&name);
        match name {
            "--jobs" => {
                out.jobs = Some(
                    value("a number")?
                        .parse()
                        .ok()
                        .filter(|n| (1..=MAX_JOBS).contains(n))
                        .ok_or_else(|| {
                            anyhow::anyhow!("--jobs must be a number from 1 to {MAX_JOBS}")
                        })?,
                );
            }
            n if side.is_some_and(|(dir, _)| dir == n) => {
                out.copy = Some(Copy::Dir(value("a directory")?.into()));
            }
            n if inline.is_none() && side.is_some_and(|(_, bucket)| bucket == n) => {
                out.copy = Some(Copy::Bucket);
            }
            "--verify" if switch => out.verify = true,
            "--into-non-empty" if switch => out.into_non_empty = true,
            "--force" if switch => out.force = true,
            other => anyhow::bail!("unknown option {other}\n{USAGE}"),
        }
    }
    Ok(out)
}

impl BackupArgs {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let f = flags(args, Some(("--to-dir", "--to-backup-s3")), &["--verify"])?;
        Ok(Self {
            to: f.copy.ok_or_else(|| {
                anyhow::anyhow!("name the copy with --to-dir PATH or --to-backup-s3\n{USAGE}")
            })?,
            verify: f.verify,
            jobs: f.jobs.unwrap_or(4),
        })
    }
}

impl RestoreArgs {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let f = flags(
            args,
            Some(("--from-dir", "--from-backup-s3")),
            &["--verify", "--into-non-empty", "--force"],
        )?;
        Ok(Self {
            from: f.copy.ok_or_else(|| {
                anyhow::anyhow!("name the copy with --from-dir PATH or --from-backup-s3\n{USAGE}")
            })?,
            verify: f.verify,
            jobs: f.jobs.unwrap_or(4),
            into_non_empty: f.into_non_empty,
            force: f.force,
        })
    }
}

impl CheckArgs {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let f = flags(args, None, &[])?;
        Ok(Self {
            jobs: f.jobs.unwrap_or(8),
        })
    }
}

/// The backup bucket from `PYN_BACKUP_S3_*`, read like `PYN_S3_*`; errors name the backup variables.
pub fn backup_s3_from_env(
    get: impl Fn(&str) -> Option<String>,
    read: impl Fn(&str) -> std::io::Result<String>,
) -> Result<S3Settings, String> {
    let twin = |name: &str| {
        BACKUP_S3
            .iter()
            .find(|(live, _)| *live == name)
            .and_then(|(_, backup)| get(backup))
    };
    crate::storage::s3_from_env(twin, read).map_err(|e| {
        BACKUP_S3
            .iter()
            .fold(e, |text, (live, backup)| text.replace(live, backup))
            .replace("PYN_S3_*", "PYN_BACKUP_S3_*")
    })
}

/// Whether two settings reach the same keys: one endpoint, bucket and prefix.
pub fn same_bucket(a: &S3Settings, b: &S3Settings) -> bool {
    a.endpoint.trim_end_matches('/') == b.endpoint.trim_end_matches('/')
        && a.bucket == b.bucket
        && a.prefix.trim_matches('/') == b.prefix.trim_matches('/')
}

/// The server's own store, as `PYN_S3_*` or `PYN_DATA_DIR` select it.
enum Live {
    Dir(PathBuf),
    Bucket(Box<S3Settings>),
}

impl Live {
    fn from_env() -> anyhow::Result<Self> {
        match ObjectStoreSetting::from_env(
            |n| std::env::var(n).ok(),
            |p| std::fs::read_to_string(p),
        )
        .map_err(anyhow::Error::msg)?
        {
            ObjectStoreSetting::S3(settings) => Ok(Self::Bucket(settings)),
            ObjectStoreSetting::Filesystem(dir) => Ok(Self::Dir(dir)),
            ObjectStoreSetting::Memory => anyhow::bail!(
                "no object store is configured: set PYN_S3_* (or PYN_DATA_DIR) as the server has them"
            ),
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Dir(dir) => format!("data directory {}", dir.display()),
            Self::Bucket(s) => format!("bucket {}", s.bucket),
        }
    }

    /// `write` probes a bucket or creates a directory and marks an empty store with the layout; otherwise nothing is
    /// changed. A store of the flat layout is refused either way.
    async fn open(&self, write: bool) -> anyhow::Result<Arc<dyn ObjectBackend>> {
        match self {
            Self::Dir(dir) => open_dir(dir, write).await,
            Self::Bucket(settings) => {
                open_bucket(settings.as_ref().clone(), write, "PYN_S3_*").await
            }
        }
    }
}

async fn open_dir(dir: &std::path::Path, write: bool) -> anyhow::Result<Arc<dyn ObjectBackend>> {
    let store = if write {
        FsObjectStore::open(dir).await
    } else {
        FsObjectStore::open_existing(dir).await
    }
    .map_err(|e| anyhow::anyhow!("directory {}: {e}", dir.display()))?;
    crate::storage::check_layout(&store, &format!("directory {}", dir.display()), write).await?;
    Ok(Arc::new(store))
}

async fn open_bucket(
    settings: S3Settings,
    write: bool,
    names: &str,
) -> anyhow::Result<Arc<dyn ObjectBackend>> {
    let bucket = settings.bucket.clone();
    let store: Arc<S3ObjectStore> = if write {
        crate::storage::open_s3(settings)
            .await
            .map_err(|e| anyhow::anyhow!("{names} (bucket {bucket}): {e}"))?
    } else {
        Arc::new(
            S3ObjectStore::open(settings)
                .await
                .map_err(|e| anyhow::anyhow!("{names}: {e}"))?,
        )
    };
    crate::storage::check_layout(store.as_ref(), &format!("bucket {bucket}"), write).await?;
    Ok(store)
}

/// Opens the backup copy, refusing one that is the live store itself.
async fn open_copy(
    copy: &Copy,
    live: &Live,
    write: bool,
) -> anyhow::Result<(Arc<dyn ObjectBackend>, String)> {
    match copy {
        Copy::Dir(dir) => {
            if let Live::Dir(own) = live {
                check_distinct(own, dir)?;
            }
            Ok((
                open_dir(dir, write).await?,
                format!("directory {}", dir.display()),
            ))
        }
        Copy::Bucket => {
            let settings =
                backup_s3_from_env(|n| std::env::var(n).ok(), |p| std::fs::read_to_string(p))
                    .map_err(anyhow::Error::msg)?;
            if let Live::Bucket(own) = live {
                anyhow::ensure!(
                    !same_bucket(own, &settings),
                    "PYN_BACKUP_S3_* names the same bucket and prefix as PYN_S3_*; the copy must live elsewhere"
                );
            }
            let name = format!("backup bucket {}", settings.bucket);
            Ok((open_bucket(settings, write, "PYN_BACKUP_S3_*").await?, name))
        }
    }
}

fn finish(report: &Report, verify: bool) -> anyhow::Result<()> {
    print!("{}", report.summary(false, verify));
    anyhow::ensure!(
        report.failures.is_empty(),
        "{} object(s) failed; fix the cause and run again (a re-run skips what is already copied)",
        report.failures.len()
    );
    Ok(())
}

/// Makes every directory this process creates 0700 and every file 0600, whatever umask it was started with.
fn owner_only() {
    #[cfg(unix)]
    rustix::process::umask(rustix::fs::Mode::RWXG | rustix::fs::Mode::RWXO);
}

/// Copies the live store into the backup copy; meant to run after the database dump, with the server running.
pub async fn backup(args: BackupArgs) -> anyhow::Result<()> {
    owner_only();
    let live = Live::from_env()?;
    let src = live.open(false).await?;
    let (dst, to_name) = open_copy(&args.to, &live, true).await?;
    eprintln!("backing up objects from {} to {to_name}", live.name());
    let opts = Options {
        verify: args.verify,
        jobs: args.jobs,
        vanished_ok: true,
        skip_by_size: true,
        ..Options::default()
    };
    let report = migrate(src, dst, &opts, &|line| eprintln!("{line}")).await?;
    finish(&report, args.verify)
}

/// Refuses a target that already holds a stored key; the layout marker does not count.
pub async fn ensure_empty(store: &dyn ObjectBackend, name: &str) -> anyhow::Result<()> {
    let held = store
        .holds_objects()
        .await
        .map_err(|e| anyhow::anyhow!("listing the {name}: {e}"))?;
    anyhow::ensure!(
        !held,
        "the {name} already holds objects; restore into an empty one, or pass --into-non-empty to add to it (nothing there is removed or overwritten)"
    );
    Ok(())
}

/// Copies the backup copy into the live store, which must be empty unless `into_non_empty`.
pub async fn restore(args: RestoreArgs) -> anyhow::Result<()> {
    let addr = std::env::var("PYN_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
    if !args.force && server_answers(&addr).await {
        anyhow::bail!("a server answers on {addr}; stop it before restoring (--force runs anyway)");
    }
    let live = Live::from_env()?;
    let (src, from_name) = open_copy(&args.from, &live, false).await?;
    let dst = live.open(true).await?;
    if !args.into_non_empty {
        ensure_empty(dst.as_ref(), &live.name()).await?;
    }
    eprintln!("restoring objects from {from_name} to {}", live.name());
    let opts = Options {
        verify: args.verify,
        jobs: args.jobs,
        ..Options::default()
    };
    let report = migrate(src, dst, &opts, &|line| eprintln!("{line}")).await?;
    finish(&report, args.verify)
}

#[derive(Debug, Default)]
pub struct CheckReport {
    pub objects: u64,
    pub chunks: u64,
    /// Each missing or unreadable object, as `<owner>/<repo> content|lfs <id>`, `<owner> avatar <id>` or the same
    /// with `chunk <id> of <id>`, with the reason.
    pub problems: Vec<String>,
    /// Faults of the database's object record: no stored content is missing.
    pub record: Vec<String>,
    /// Repositories whose piece lists are unread, left out of the record checks.
    pub unread: u64,
}

impl CheckReport {
    pub fn summary(&self) -> String {
        let mut text = format!(
            "checked: {} objects, {} chunks\nmissing: {}\n",
            self.objects,
            self.chunks,
            self.problems.len()
        );
        list(&mut text, &self.problems);
        text.push_str(&format!("record faults: {}\n", self.record.len()));
        list(&mut text, &self.record);
        if self.unread > 0 {
            text.push_str(&format!(
                "not checked: the piece lists of {} repositories are not read yet (a running server reads them)\n",
                self.unread
            ));
        }
        text
    }
}

fn list(text: &mut String, lines: &[String]) {
    for line in lines.iter().take(PROBLEM_LIST_CAP) {
        text.push_str(&format!("  {line}\n"));
    }
    if lines.len() > PROBLEM_LIST_CAP {
        text.push_str(&format!("  and {} more\n", lines.len() - PROBLEM_LIST_CAP));
    }
}

/// The piece lists the database records.
#[async_trait::async_trait]
pub trait PieceLists: Sync {
    /// The pieces recorded for `id`, empty for a whole file; `None` when there is nothing to compare.
    async fn recorded(
        &self,
        space: &Space,
        id: &ObjectId,
    ) -> pyn_core::Result<Option<Vec<ObjectId>>>;
}

#[async_trait::async_trait]
impl PieceLists for PgMetadataStore {
    async fn recorded(
        &self,
        space: &Space,
        id: &ObjectId,
    ) -> pyn_core::Result<Option<Vec<ObjectId>>> {
        match space {
            Space::Repo(scope, area) => self.recorded_pieces(&scope.repo, *area, id).await,
            Space::Avatars(_) => Ok(None),
        }
    }
}

/// Exit status of `check-objects` when every object is there and only the record is wrong.
const RECORD_FAULT_EXIT: i32 = 2;

/// What the database names in one space: the space and the object's id.
type Target = (Space, ObjectId);

/// How a space reads in a report: the repository (or owner) it belongs to and what kind of content it is.
fn describe(space: &Space) -> String {
    match space {
        Space::Repo(scope, area) => {
            let kind = match area {
                pyn_core::Area::Content => "content",
                pyn_core::Area::Lfs => "lfs",
                pyn_core::Area::Upload(_) => "upload",
            };
            format!("{}/{} {kind}", scope.owner, scope.repo)
        }
        Space::Avatars(owner) => format!("{owner} avatar"),
    }
}

/// The problems with one referenced object: absent, or a chunk its manifest names is absent. Chunks in `seen` were
/// checked already and are skipped. A list that differs from the manifest is added to `record`.
async fn check_one(
    backend: &dyn ObjectBackend,
    (space, id): Target,
    seen: &Mutex<HashSet<Target>>,
    lists: Option<&dyn PieceLists>,
    record: &Mutex<Vec<String>>,
) -> (u64, Vec<String>) {
    let store = backend.store(&space);
    let what = describe(&space);
    match store.exists(&id).await {
        Ok(true) => {}
        Ok(false) => return (0, vec![format!("{what} {id}: missing")]),
        Err(e) => return (0, vec![format!("{what} {id}: {e}")]),
    }
    let chunks = match store.chunks_of(&id).await {
        Ok(chunks) => chunks,
        Err(e) => return (0, vec![format!("{what} {id}: reading its manifest: {e}")]),
    };
    let (mut checked, mut problems) = (0, Vec::new());
    if let Some(lists) = lists {
        // A file whose only piece is itself has no list.
        let expected: &[ObjectId] = if chunks.contains(&id) { &[] } else { &chunks };
        match lists.recorded(&space, &id).await {
            Ok(Some(listed)) if listed != expected => {
                if let Ok(mut r) = record.lock() {
                    r.push(format!(
                        "{what} {id}: its list of pieces differs from its manifest"
                    ));
                }
            }
            Ok(_) => {}
            // The check did not finish for this object, which is not a fault of the record.
            Err(e) => problems.push(format!("{what} {id}: reading its list of pieces: {e}")),
        }
    }
    for chunk in chunks {
        let fresh = seen
            .lock()
            .map(|mut s| s.insert((space.clone(), chunk)))
            .unwrap_or(true);
        if !fresh {
            continue;
        }
        checked += 1;
        match store.exists(&chunk).await {
            Ok(true) => {}
            Ok(false) => problems.push(format!("{what} chunk {chunk} of {id}: missing")),
            Err(e) => problems.push(format!("{what} chunk {chunk} of {id}: {e}")),
        }
    }
    (checked, problems)
}

/// Checks that `backend` holds every object in `ids` and every chunk their manifests name. An error reading `ids`
/// stops the check; a problem with one object is recorded and the check goes on.
pub async fn check(
    ids: BoxStream<'_, pyn_core::Result<Target>>,
    backend: &dyn ObjectBackend,
    jobs: usize,
    progress: &(dyn Fn(&str) + Sync),
    lists: Option<&dyn PieceLists>,
) -> anyhow::Result<CheckReport> {
    let seen = &Mutex::new(HashSet::new());
    let record = &Mutex::new(Vec::new());
    let mut report = CheckReport::default();
    let mut done = ids
        .map_err(|e| anyhow::anyhow!("reading the referenced objects: {e}"))
        .map_ok(|target| async move { Ok(check_one(backend, target, seen, lists, record).await) })
        .try_buffer_unordered(jobs.max(1));
    while let Some((chunks, problems)) = done.try_next().await? {
        report.objects += 1;
        report.chunks += chunks;
        report.problems.extend(problems);
        if report.objects % PROGRESS_EVERY == 0 {
            progress(&format!(
                "progress: {} objects checked, {} missing",
                report.objects,
                report.problems.len()
            ));
        }
    }
    drop(done);
    report.record = record
        .lock()
        .map(|mut r| std::mem::take(&mut *r))
        .unwrap_or_default();
    Ok(report)
}

/// Checks the live store against every object the database names: repository content, LFS objects, icons, avatars.
pub async fn check_against(
    meta: &dyn MetadataStore,
    access: &dyn AccessStore,
    backend: &dyn ObjectBackend,
    jobs: usize,
    progress: &(dyn Fn(&str) + Sync),
    lists: Option<&dyn PieceLists>,
) -> anyhow::Result<CheckReport> {
    let owners: Mutex<HashMap<UserId, Option<AccountId>>> = Mutex::new(HashMap::new());
    let unknown: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let (owners, unknown_ref) = (&owners, &unknown);
    let repos = meta
        .referenced_objects(None)
        .try_filter_map(move |found| async move {
            let known = owners
                .lock()
                .ok()
                .and_then(|m| m.get(&found.owner).cloned());
            let owner = match known {
                Some(owner) => owner,
                None => {
                    let owner = access.account(&found.owner).await?.map(|a| a.id);
                    if let Ok(mut m) = owners.lock() {
                        m.insert(found.owner.clone(), owner.clone());
                    }
                    owner
                }
            };
            let Some(owner) = owner else {
                if let Ok(mut u) = unknown_ref.lock() {
                    u.push(format!(
                        "{}/{} {}: the owner has no account",
                        found.owner, found.repo, found.id
                    ));
                }
                return Ok(None);
            };
            let scope = RepoScope::new(owner, found.repo);
            Ok(Some((Space::repo(&scope, found.area), found.id)))
        });
    let avatars = access
        .avatar_objects()
        .map_ok(|(owner, id)| (Space::Avatars(owner), id));
    let mut report = check(repos.chain(avatars).boxed(), backend, jobs, progress, lists).await?;
    report
        .problems
        .extend(unknown.into_inner().unwrap_or_default());
    Ok(report)
}

/// Repositories and accounts their owners deleted.
#[derive(Debug, Default)]
pub struct Deleted {
    pub repos: HashSet<RepoId>,
    pub accounts: HashSet<AccountId>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OrphanArgs {
    /// The backup copy to look in; the live store when `None`.
    pub copy: Option<Copy>,
    pub remove: bool,
    /// Confirms a removal of more prefixes than would be left.
    pub remove_most: bool,
}

impl OrphanArgs {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut out = Self::default();
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--in-dir" => {
                    let dir = it
                        .next()
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("--in-dir needs a directory\n{USAGE}"))?;
                    out.copy = Some(Copy::Dir(dir.into()));
                }
                "--in-backup-s3" => out.copy = Some(Copy::Bucket),
                "--yes" => out.remove = true,
                "--remove-most" => out.remove_most = true,
                other => anyhow::bail!("unknown option {other}\n{USAGE}"),
            }
        }
        Ok(out)
    }
}

/// What a store holds, by owner of the content.
#[derive(Debug, Default)]
pub struct Held {
    repos: BTreeSet<RepoScope>,
    avatars: HashSet<(AccountId, ObjectId)>,
    /// Upload folders, which belong to a repository's open or just ended uploads.
    uploads: BTreeSet<(RepoScope, UploadId)>,
}

/// Lists the store. Read the database only afterwards, so nothing created in between looks orphaned.
pub async fn held(store: &dyn ObjectBackend) -> anyhow::Result<Held> {
    let mut held = Held::default();
    let mut after: Option<String> = None;
    loop {
        let page = store
            .list_all(after.as_deref(), PAGE)
            .await
            .map_err(|e| anyhow::anyhow!("listing the store: {e}"))?;
        for (space, key) in page.keys {
            match space {
                Space::Repo(scope, area) => {
                    if let Area::Upload(id) = area {
                        held.uploads.insert((scope.clone(), id));
                    }
                    held.repos.insert(scope);
                }
                Space::Avatars(owner) => {
                    held.avatars.insert((owner, key.id));
                }
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(held),
        }
    }
}

/// What the database knows.
#[derive(Debug, Default)]
pub struct Known {
    pub repos: HashSet<RepoId>,
    pub accounts: HashSet<AccountId>,
    /// Upload folders an open session or a pending removal owns.
    pub uploads: HashSet<(RepoId, UploadId)>,
}

/// What no row of the database accounts for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Orphans {
    /// Repository and avatar prefixes in the store that the database accounts for.
    pub matched: usize,
    /// Prefixes of repositories and owners that do not exist.
    pub prefixes: BTreeSet<Space>,
    /// Upload folders of existing repositories that no session owns.
    pub uploads: BTreeSet<Space>,
}

impl Orphans {
    /// Whether more prefixes would go than stay, as with a wrong or outdated database.
    pub fn takes_most(&self) -> bool {
        self.prefixes.len() > self.matched
    }

    pub fn lines(&self) -> Vec<String> {
        let uploads = self.uploads.iter().map(Space::folder);
        self.prefixes
            .iter()
            .map(Space::root)
            .chain(uploads)
            .collect()
    }
}

/// `recorded` is left to the prune commands, which know when it was deleted. Replaced avatars stay for garbage
/// collection. Refused when the store holds nothing the database knows, as with the wrong database.
pub fn orphans(held: &Held, known: &Known, recorded: &Deleted) -> anyhow::Result<Orphans> {
    let mut out = Orphans::default();
    let mut owners = HashSet::new();
    for scope in &held.repos {
        if known.repos.contains(&scope.repo) {
            out.matched += 1;
        } else if !recorded.repos.contains(&scope.repo) {
            out.prefixes.insert(Space::repo(scope, Area::Content));
        }
    }
    for (scope, id) in &held.uploads {
        if known.repos.contains(&scope.repo) && !known.uploads.contains(&(scope.repo.clone(), *id))
        {
            out.uploads.insert(Space::repo(scope, Area::Upload(*id)));
        }
    }
    for (owner, _) in &held.avatars {
        if known.accounts.contains(owner) {
            if owners.insert(owner) {
                out.matched += 1;
            }
        } else if !recorded.accounts.contains(owner) {
            out.prefixes.insert(Space::Avatars(owner.clone()));
        }
    }
    anyhow::ensure!(
        out.matched > 0 || out.prefixes.is_empty(),
        "nothing in the store belongs to anything in the database; check that PYN_DATABASE_URL is the database of this store. Nothing was removed"
    );
    Ok(out)
}

pub async fn remove_orphans(store: &dyn ObjectBackend, orphans: &Orphans) -> anyhow::Result<()> {
    for space in orphans.prefixes.iter().chain(&orphans.uploads) {
        let root = space.folder();
        store
            .delete_root(space)
            .await
            .map_err(|e| anyhow::anyhow!("removing {root}: {e}"))?;
    }
    Ok(())
}

/// Lists what no database row accounts for in the live store or a copy, and removes it with `--yes`.
pub async fn prune_orphans(args: OrphanArgs) -> anyhow::Result<()> {
    let url = crate::host_admin::database_url()?;
    let tls = crate::settings::database_tls().map_err(anyhow::Error::msg)?;
    let meta = pyn_postgres::PgMetadataStore::connect_for_pruning(&url, tls).await?;
    let live = Live::from_env()?;
    let (store, name) = match &args.copy {
        Some(copy) => open_copy(copy, &live, false).await?,
        None => (live.open(false).await?, live.name()),
    };
    let held = held(store.as_ref()).await?;
    let (repos, accounts) = meta.repository_and_account_ids().await?;
    let known = Known {
        repos: repos.into_iter().collect(),
        accounts: accounts.into_iter().collect(),
        uploads: meta.tus_owned_uploads().await?.into_iter().collect(),
    };
    // A copy keeps recently deleted content for the dumps that name them.
    let recorded = match args.copy {
        Some(_) => deleted_in(&meta, None).await?,
        None => Deleted::default(),
    };
    let found = orphans(&held, &known, &recorded)?;
    let lines = found.lines();
    for line in &lines {
        println!("{line}");
    }
    println!(
        "prefixes: {} the database knows, {} it does not, {} unowned upload folders",
        found.matched,
        found.prefixes.len(),
        found.uploads.len()
    );
    eprintln!(
        "after restoring an older database, content that newer dumps name looks orphaned: remove nothing while newer dumps are kept"
    );
    if !args.remove {
        println!(
            "found: {} in the {name}; nothing removed, --yes removes them",
            lines.len()
        );
        return Ok(());
    }
    anyhow::ensure!(
        args.remove_most || !found.takes_most(),
        "most of the {name} would be removed; check that PYN_DATABASE_URL is the current database of this store, then add --remove-most. Nothing was removed"
    );
    remove_orphans(store.as_ref(), &found).await?;
    println!("pruned: {}", lines.len());
    Ok(())
}

/// Removes from `store` everything of the repositories (under any owner) and the avatars of the accounts in
/// `deleted`, and nothing else; returns the prefixes removed.
pub async fn prune(store: &dyn ObjectBackend, deleted: &Deleted) -> anyhow::Result<Vec<String>> {
    if deleted.repos.is_empty() && deleted.accounts.is_empty() {
        return Ok(Vec::new());
    }
    let mut gone = BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let page = store
            .list_all(after.as_deref(), PAGE)
            .await
            .map_err(|e| anyhow::anyhow!("listing the store: {e}"))?;
        for (space, _) in page.keys {
            match space {
                Space::Repo(scope, _) if deleted.repos.contains(&scope.repo) => {
                    gone.insert(Space::repo(&scope, Area::Content));
                }
                Space::Avatars(owner) if deleted.accounts.contains(&owner) => {
                    gone.insert(Space::Avatars(owner));
                }
                _ => {}
            }
        }
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let mut removed = Vec::with_capacity(gone.len());
    for space in gone {
        let root = space.root();
        store
            .delete_root(&space)
            .await
            .map_err(|e| anyhow::anyhow!("removing {root}: {e}"))?;
        removed.push(root);
    }
    Ok(removed)
}

async fn deleted_since(before: Option<DateTime<Utc>>) -> anyhow::Result<Deleted> {
    // Never migrates: a backup must not change the schema under a running server.
    let url = crate::host_admin::database_url()?;
    let tls = crate::settings::database_tls().map_err(anyhow::Error::msg)?;
    let meta = pyn_postgres::PgMetadataStore::connect_for_pruning(&url, tls).await?;
    deleted_in(&meta, before).await
}

async fn deleted_in(
    meta: &pyn_postgres::PgMetadataStore,
    before: Option<DateTime<Utc>>,
) -> anyhow::Result<Deleted> {
    let (repos, accounts) = meta.deleted_owners_and_repositories(before).await?;
    Ok(Deleted {
        repos: repos.into_iter().collect(),
        accounts: accounts.into_iter().collect(),
    })
}

fn report_pruned(removed: &[String], from: &str) {
    for root in removed {
        eprintln!("removed {root} from the {from}");
    }
    println!("pruned: {}", removed.len());
}

/// Removes from the backup copy what was deleted before the oldest kept dump was taken.
pub async fn prune_backup(args: PruneBackupArgs) -> anyhow::Result<()> {
    let live = Live::from_env()?;
    let deleted = deleted_since(Some(args.deleted_before())).await?;
    let (copy, name) = open_copy(&args.copy, &live, false).await?;
    report_pruned(&prune(copy.as_ref(), &deleted).await?, &name);
    Ok(())
}

/// Removes from the live store what the database records as deleted: for after a restore, whose copy may still hold it.
pub async fn prune_live() -> anyhow::Result<()> {
    let live = Live::from_env()?;
    let deleted = deleted_since(None).await?;
    let store = live.open(false).await?;
    report_pruned(&prune(store.as_ref(), &deleted).await?, &live.name());
    Ok(())
}

pub async fn run_check(args: CheckArgs) -> anyhow::Result<()> {
    // Never migrates: a restored dump must stay usable by the release that wrote it.
    let url = crate::host_admin::database_url()?;
    let pool = pyn_postgres::PoolSettings {
        tls: crate::settings::database_tls().map_err(anyhow::Error::msg)?,
        ..Default::default()
    };
    let meta = pyn_postgres::PgMetadataStore::connect_for_checking(&url, pool).await?;
    let live = Live::from_env()?;
    let backend = ChunkedBackend::new(live.open(false).await?);
    eprintln!("checking {} against the database", live.name());
    let mut report = check_against(
        &meta,
        &meta,
        &backend,
        args.jobs,
        &|line| eprintln!("{line}"),
        Some(&meta),
    )
    .await?;
    let (faults, unread) = meta.record_faults().await?;
    report.record.extend(faults);
    report.unread = unread;
    print!("{}", report.summary());
    anyhow::ensure!(
        report.problems.is_empty(),
        "{} object(s) the database names are not in the {}",
        report.problems.len(),
        live.name()
    );
    if !report.record.is_empty() {
        std::io::stdout().flush()?;
        eprintln!(
            "{} fault(s) in the database's object record",
            report.record.len()
        );
        std::process::exit(RECORD_FAULT_EXIT);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pyn_core::memory::{MemoryAccessStore, MemoryMetadataStore, MemoryObjectStore};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn backup_takes_one_copy_and_defaults_to_four_jobs() {
        assert_eq!(
            BackupArgs::parse(&args(&["--to-dir", "/b"])).unwrap(),
            BackupArgs {
                to: Copy::Dir("/b".into()),
                verify: false,
                jobs: 4
            }
        );
        assert_eq!(
            BackupArgs::parse(&args(&["--to-backup-s3", "--verify", "--jobs=9"])).unwrap(),
            BackupArgs {
                to: Copy::Bucket,
                verify: true,
                jobs: 9
            }
        );
        for bad in [
            &[][..],
            &["--to-dir"],
            &["--from-dir", "/b"],
            &["--to-dir", "/b", "--force"],
            &["--to-dir", "/b", "--into-non-empty"],
            &["--to-backup-s3=yes"],
            &["--to-dir", "/b", "--jobs", "0"],
            &["--to-dir", "/b", "--jobs", "65"],
            &["--to-dir", "/b", "--verify=yes"],
        ] {
            assert!(BackupArgs::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn restore_takes_one_copy_and_its_switches() {
        assert_eq!(
            RestoreArgs::parse(&args(&[
                "--from-backup-s3",
                "--into-non-empty",
                "--force",
                "--verify"
            ]))
            .unwrap(),
            RestoreArgs {
                from: Copy::Bucket,
                verify: true,
                jobs: 4,
                into_non_empty: true,
                force: true
            }
        );
        assert_eq!(
            RestoreArgs::parse(&args(&["--from-dir=/b"])).unwrap().from,
            Copy::Dir("/b".into())
        );
        for bad in [
            &[][..],
            &["--to-dir", "/b"],
            &["--from-dir", "/b", "--dry-run"],
        ] {
            assert!(RestoreArgs::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn check_takes_only_jobs() {
        assert_eq!(CheckArgs::parse(&[]).unwrap(), CheckArgs { jobs: 8 });
        assert_eq!(
            CheckArgs::parse(&args(&["--jobs", "2"])).unwrap(),
            CheckArgs { jobs: 2 }
        );
        assert!(CheckArgs::parse(&args(&["--to-dir", "/b"])).is_err());
        assert!(CheckArgs::parse(&args(&["--verify"])).is_err());
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_backup_bucket_is_read_from_its_own_variables() {
        let vars = env(&[
            ("PYN_S3_BUCKET", "live"),
            (
                "PYN_BACKUP_S3_ENDPOINT",
                "https://ams3.digitaloceanspaces.com",
            ),
            ("PYN_BACKUP_S3_BUCKET", "copy"),
            ("PYN_BACKUP_S3_REGION", "ams3"),
            ("PYN_BACKUP_S3_ACCESS_KEY_ID", "id"),
            ("PYN_BACKUP_S3_SECRET_ACCESS_KEY_FILE", "/run/secret"),
            ("PYN_BACKUP_S3_PREFIX", "pyn"),
        ]);
        let s = backup_s3_from_env(
            |n| vars.get(n).cloned(),
            |p| {
                assert_eq!(p, "/run/secret");
                Ok("hidden\n".into())
            },
        )
        .unwrap();
        assert_eq!(
            (s.bucket.as_str(), s.region.as_str(), s.prefix.as_str()),
            ("copy", "ams3", "pyn")
        );
        assert_eq!(s.secret_access_key, "hidden");
    }

    #[test]
    fn backup_bucket_errors_name_the_backup_variables() {
        let names_live =
            |e: &str| e.contains("PYN_S3_*") || BACKUP_S3.iter().any(|(live, _)| e.contains(live));
        let err =
            backup_s3_from_env(|_| None, |_| Err(std::io::Error::other("unread"))).unwrap_err();
        assert!(
            err.contains("PYN_BACKUP_S3_BUCKET") && !names_live(&err),
            "{err}"
        );
        let vars = env(&[("PYN_BACKUP_S3_BUCKET", "copy")]);
        let err = backup_s3_from_env(
            |n| vars.get(n).cloned(),
            |_| Err(std::io::Error::other("unread")),
        )
        .unwrap_err();
        assert!(
            err.contains("PYN_BACKUP_S3_ENDPOINT") && !names_live(&err),
            "{err}"
        );
    }

    #[test]
    fn a_remote_plain_http_backup_bucket_needs_its_own_opt_out() {
        let mut vars = env(&[
            ("PYN_BACKUP_S3_ENDPOINT", "http://backup:9000"),
            ("PYN_BACKUP_S3_BUCKET", "copy"),
            ("PYN_BACKUP_S3_ACCESS_KEY_ID", "id"),
            ("PYN_BACKUP_S3_SECRET_ACCESS_KEY", "key"),
            ("PYN_S3_ALLOW_PLAINTEXT", "true"),
        ]);
        let read = |vars: &HashMap<String, String>| {
            backup_s3_from_env(
                |n| vars.get(n).cloned(),
                |_| Err(std::io::Error::other("unread")),
            )
        };
        let err = read(&vars).unwrap_err();
        assert!(
            err.contains("PYN_BACKUP_S3_ENDPOINT")
                && err.contains("PYN_BACKUP_S3_ALLOW_PLAINTEXT=true"),
            "{err}"
        );
        vars.insert("PYN_BACKUP_S3_ALLOW_PLAINTEXT".into(), "true".into());
        assert!(read(&vars).is_ok());
    }

    #[test]
    fn the_same_bucket_and_prefix_is_one_place() {
        let s = |endpoint: &str, bucket: &str, prefix: &str| {
            let mut s = S3Settings::new(endpoint, bucket, "a", "b");
            s.prefix = prefix.into();
            s
        };
        let live = s("https://h", "b", "pyn/");
        assert!(same_bucket(&live, &s("https://h/", "b", "pyn")));
        assert!(!same_bucket(&live, &s("https://h", "b", "copy")));
        assert!(!same_bucket(&live, &s("https://h", "c", "pyn")));
        assert!(!same_bucket(&live, &s("https://other", "b", "pyn")));
    }

    fn space(owner: &str, repo: &str) -> Space {
        let scope = RepoScope::new(AccountId::new(owner), pyn_core::RepoId::new(repo));
        Space::repo(&scope, pyn_core::Area::Content)
    }

    #[test]
    fn pruning_a_copy_needs_the_copy_and_a_dump_stamp() {
        let parsed = PruneBackupArgs::parse(&args(&[
            "--in-dir",
            "/b",
            "--oldest-dump",
            "20260102T040000Z",
        ]))
        .unwrap();
        assert_eq!(parsed.copy, Copy::Dir("/b".into()));
        assert_eq!(
            parsed.deleted_before().to_rfc3339(),
            "2026-01-02T03:00:00+00:00"
        );
        for bad in [
            &["--in-backup-s3"][..],
            &["--oldest-dump", "20260102T040000Z"],
            &["--in-backup-s3", "--oldest-dump", ""],
            &["--in-backup-s3", "--oldest-dump", "yesterday"],
        ] {
            assert!(PruneBackupArgs::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn only_deleted_repositories_and_accounts_leave_a_copy() {
        let dir = std::env::temp_dir().join(format!("pyn-prune-{}", std::process::id()));
        let on_disk = FsObjectStore::open(&dir).await.unwrap();
        let memory = MemoryObjectStore::new();
        for store in [&memory as &dyn ObjectBackend, &on_disk] {
            let lfs = Space::repo(
                &RepoScope::new(AccountId::new("u1"), RepoId::new("gone")),
                Area::Lfs,
            );
            let spaces = [
                space("u1", "gone"),
                lfs,
                // A transfer leaves the old owner's keys in a copy.
                space("u2", "gone"),
                space("u1", "kept"),
                Space::Avatars(AccountId::new("u2")),
                Space::Avatars(AccountId::new("u1")),
            ];
            let mut ids = Vec::new();
            for (n, space) in spaces.iter().enumerate() {
                ids.push(
                    store
                        .store(space)
                        .put(format!("object {n}").into_bytes())
                        .await
                        .unwrap(),
                );
            }
            let nothing = prune(store, &Deleted::default()).await.unwrap();
            assert!(nothing.is_empty());
            let removed = prune(
                store,
                &Deleted {
                    repos: [RepoId::new("gone")].into(),
                    accounts: [AccountId::new("u2")].into(),
                },
            )
            .await
            .unwrap();
            assert_eq!(removed.len(), 3, "{removed:?}");
            for (n, (space, id)) in spaces.iter().zip(ids).enumerate() {
                let held = store.store(space).exists(&id).await.unwrap();
                assert_eq!(held, n == 3 || n == 5, "{space:?}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn orphan_pruning_lists_unless_told_to_remove() {
        let list = OrphanArgs::parse(&[]).unwrap();
        assert_eq!(list, OrphanArgs::default());
        assert!(!list.remove);
        let copy = OrphanArgs::parse(&args(&["--in-dir", "/b", "--yes"])).unwrap();
        assert_eq!(
            (copy.copy, copy.remove),
            (Some(Copy::Dir("/b".into())), true)
        );
        for bad in [&["--in-dir"][..], &["-y"]] {
            assert!(OrphanArgs::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn an_upload_folder_no_session_owns_is_an_orphan() {
        let store = MemoryObjectStore::new();
        let scope = RepoScope::new(AccountId::new("u1"), RepoId::new("kept"));
        let (owned, stray) = (UploadId::random().unwrap(), UploadId::random().unwrap());
        for (n, id) in [owned, stray].into_iter().enumerate() {
            let folder = Space::repo(&scope, Area::Upload(id));
            store
                .store(&folder)
                .put_chunk(vec![u8::try_from(n).unwrap()])
                .await
                .unwrap();
        }
        let held = held(&store).await.unwrap();
        let known = Known {
            repos: [RepoId::new("kept")].into(),
            uploads: [(RepoId::new("kept"), owned)].into(),
            ..Known::default()
        };
        let found = orphans(&held, &known, &Deleted::default()).unwrap();
        assert!(found.prefixes.is_empty());
        assert_eq!(
            found.uploads,
            [Space::repo(&scope, Area::Upload(stray))].into()
        );
        assert!(!found.takes_most());
        remove_orphans(&store, &found).await.unwrap();
        let left = held_after(&store).await;
        assert_eq!(left, vec![Space::repo(&scope, Area::Upload(owned))]);
    }

    async fn held_after(store: &MemoryObjectStore) -> Vec<Space> {
        store
            .list_all(None, 100)
            .await
            .unwrap()
            .keys
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    #[tokio::test]
    async fn only_what_no_row_accounts_for_is_an_orphan() {
        let store = MemoryObjectStore::new();
        let avatars = |owner: &str| Space::Avatars(AccountId::new(owner));
        let mut ids = Vec::new();
        for (n, space) in [
            space("u1", "kept"),
            space("u1", "gone"),
            avatars("u1"),
            avatars("u1"),
            avatars("u2"),
        ]
        .iter()
        .enumerate()
        {
            let objects = store.store(space);
            let byte = u8::try_from(n).unwrap();
            ids.push((space.clone(), objects.put_chunk(vec![byte]).await.unwrap()));
        }
        let held = held(&store).await.unwrap();
        let known = Known {
            repos: [RepoId::new("kept")].into(),
            accounts: [AccountId::new("u1")].into(),
            ..Known::default()
        };
        let found = orphans(&held, &known, &Deleted::default()).unwrap();
        assert_eq!(found.prefixes, [space("u1", "gone"), avatars("u2")].into());
        assert_eq!(found.lines().len(), 2);
        assert_eq!((found.matched, found.takes_most()), (2, false));
        let mostly = Known {
            repos: [RepoId::new("kept")].into(),
            ..Known::default()
        };
        let most = orphans(&held, &mostly, &Deleted::default()).unwrap();
        assert_eq!((most.matched, most.takes_most()), (1, true));

        let recorded = Deleted {
            repos: [RepoId::new("gone")].into(),
            accounts: [AccountId::new("u2")].into(),
        };
        let copy = orphans(&held, &known, &recorded).unwrap();
        assert!(copy.lines().is_empty());
        let err = orphans(&held, &Known::default(), &Deleted::default()).unwrap_err();
        assert!(err.to_string().contains("Nothing was removed"), "{err}");

        remove_orphans(&store, &found).await.unwrap();
        for (n, (space, id)) in ids.iter().enumerate() {
            let there = store.store(space).exists(id).await.unwrap();
            assert_eq!(there, n == 0 || n == 2 || n == 3, "{space:?}");
        }
    }

    #[tokio::test]
    async fn an_empty_store_passes_and_a_used_one_is_refused() {
        let store = MemoryObjectStore::new();
        ensure_empty(&store, "bucket b").await.unwrap();
        pyn_core::ensure_layout(&store).await.unwrap();
        ensure_empty(&store, "bucket b")
            .await
            .expect("the layout marker is not an object");
        store
            .store(&space("u1", "r1"))
            .put(b"x".to_vec())
            .await
            .unwrap();
        let err = ensure_empty(&store, "bucket b").await.unwrap_err();
        assert!(err.to_string().contains("--into-non-empty"), "{err}");
    }

    #[tokio::test]
    async fn the_database_side_names_repository_content_and_avatars() {
        let (meta, access) = (MemoryMetadataStore::new(), MemoryAccessStore::new());
        let alice = UserId::new("alice");
        let now = chrono::Utc::now();
        access.create_user(&alice, now).await.unwrap();
        let owner = access.account(&alice).await.unwrap().unwrap().id;
        let record = pyn_core::RepoRecord {
            id: pyn_core::RepoId::new("game"),
            owner: alice.clone(),
            name: "game".into(),
            visibility: pyn_core::Visibility::Private,
            settings: pyn_core::RepoSettings::default(),
            storage_cap: None,
            object_format: Default::default(),
            initial_policy: None,
            import_policy: None,
            created_at: now,
            about: Default::default(),
            fork_of: None,
            restriction: None,
        };
        meta.create_repo(record).await.unwrap();
        let backend = ChunkedBackend::new(Arc::new(MemoryObjectStore::new()));
        let held = backend
            .store(&space(owner.as_str(), "game"))
            .put(b"held".to_vec())
            .await
            .unwrap();
        let lost = ObjectId::sha256([3; 32]);
        meta.record_upload(
            &pyn_core::RepoId::new("game"),
            &held,
            4,
            1 << 20,
            pyn_core::UploadReservation(0),
        )
        .await
        .unwrap();
        let avatar = pyn_core::profile::Avatar {
            content: lost,
            kind: pyn_core::profile::ImageKind::Png,
            size: 1,
        };
        access.set_avatar(&alice, Some(&avatar), now).await.unwrap();
        let report = check_against(&meta, &access, &backend, 2, &|_| {}, None)
            .await
            .unwrap();
        assert_eq!(report.objects, 2);
        assert_eq!(report.problems, [format!("{owner} avatar {lost}: missing")]);
    }

    #[tokio::test]
    async fn an_unknown_owner_is_a_problem_line_and_the_check_goes_on() {
        let (meta, access) = (MemoryMetadataStore::new(), MemoryAccessStore::new());
        let now = chrono::Utc::now();
        let backend = ChunkedBackend::new(Arc::new(MemoryObjectStore::new()));
        for (repo, owner) in [("ghosted", "ghost"), ("kept", "alice")] {
            access
                .create_user(&UserId::new("alice"), now)
                .await
                .unwrap();
            meta.create_repo(pyn_core::RepoRecord {
                id: pyn_core::RepoId::new(repo),
                owner: UserId::new(owner),
                name: repo.into(),
                visibility: pyn_core::Visibility::Private,
                settings: pyn_core::RepoSettings::default(),
                storage_cap: None,
                object_format: Default::default(),
                initial_policy: None,
                import_policy: None,
                created_at: now,
                about: Default::default(),
                fork_of: None,
                restriction: None,
            })
            .await
            .unwrap();
            let id = ObjectId::sha256([u8::try_from(repo.len()).unwrap(); 32]);
            meta.record_upload(
                &pyn_core::RepoId::new(repo),
                &id,
                1,
                1 << 20,
                pyn_core::UploadReservation(0),
            )
            .await
            .unwrap();
        }
        let report = check_against(&meta, &access, &backend, 2, &|_| {}, None)
            .await
            .unwrap();
        assert_eq!(report.problems.len(), 2, "{:?}", report.problems);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("ghost") && p.contains("ghosted")),
            "{:?}",
            report.problems
        );
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("content") && p.contains("missing"))
        );
    }

    #[tokio::test]
    async fn an_object_in_another_repositorys_space_does_not_count() {
        let backend = ChunkedBackend::new(Arc::new(MemoryObjectStore::new()));
        let id = backend
            .store(&space("u1", "other"))
            .put(b"elsewhere".to_vec())
            .await
            .unwrap();
        let ids = futures_util::stream::iter([Ok((space("u1", "mine"), id))]).boxed();
        let report = check(ids, &backend, 1, &|_| {}, None).await.unwrap();
        assert_eq!(report.problems, [format!("u1/mine content {id}: missing")]);
    }

    #[tokio::test]
    async fn every_named_object_and_chunk_must_be_present() {
        let memory = Arc::new(MemoryObjectStore::new());
        let backend = ChunkedBackend::new(memory.clone());
        let here = space("u1", "r1");
        let store = backend.store(&here);
        let small = store.put(b"small".to_vec()).await.unwrap();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let big: Vec<u8> = (0..(3 << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                u8::try_from((x >> 24) & 0xff).unwrap()
            })
            .collect();
        let large = store.put(big).await.unwrap();
        let chunks = store.chunks_of(&large).await.unwrap();
        assert!(chunks.len() > 1);
        let absent = ObjectId::sha256([9; 32]);

        let ids = |list: Vec<ObjectId>| {
            let here = here.clone();
            futures_util::stream::iter(list.into_iter().map(move |id| Ok((here.clone(), id))))
                .boxed()
        };
        let report = check(ids(vec![small, large]), &backend, 2, &|_| {}, None)
            .await
            .unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!((report.objects, report.chunks), (2, chunks.len() as u64));

        let report = check(ids(vec![small, absent]), &backend, 2, &|_| {}, None)
            .await
            .unwrap();
        assert_eq!(
            report.problems,
            [format!("u1/r1 content {absent}: missing")]
        );

        memory.store(&here).delete(&chunks[1]).await.unwrap();
        let report = check(ids(vec![large]), &backend, 2, &|_| {}, None)
            .await
            .unwrap();
        assert_eq!(
            report.problems,
            [format!(
                "u1/r1 content chunk {} of {large}: missing",
                chunks[1]
            )]
        );
        assert!(report.summary().contains("missing: 1"));
    }

    #[tokio::test]
    async fn an_error_listing_the_references_stops_the_check() {
        let backend = ChunkedBackend::new(Arc::new(MemoryObjectStore::new()));
        let ids =
            futures_util::stream::iter([Err(pyn_core::PynError::Storage("gone".into()))]).boxed();
        let err = check(ids, &backend, 1, &|_| {}, None).await.unwrap_err();
        assert!(err.to_string().contains("gone"), "{err}");
    }

    #[test]
    fn the_problem_list_is_capped() {
        let report = CheckReport {
            problems: (0..25).map(|n| format!("id{n}: missing")).collect(),
            ..CheckReport::default()
        };
        let text = report.summary();
        assert!(text.contains("missing: 25"));
        assert!(text.contains("id19") && !text.contains("id20"));
        assert!(text.contains("and 5 more"));
    }

    #[test]
    fn every_backup_variable_mirrors_a_bucket_variable() {
        for (live, backup) in BACKUP_S3 {
            assert_eq!(backup, format!("PYN_BACKUP_{}", &live[4..]));
        }
    }
}
