const TREE_PAGE: usize = 5_000;
/// Commits since an older base read to see what the branch showed; more leaves the base stale.
const BASE_WALK: usize = 2_000;

mod archive;
mod branch_status;
mod compare;
mod diff;
mod edited_from;
mod enforce;
mod fetch;
mod file_states;
mod head;
mod history;
mod import;
mod issues;
mod lfs;
mod lfs_tus;
mod merging;
mod pages;
mod pending;
mod pulls;
mod push;
mod push_merge;
mod reviews;
mod tree_walk;
mod unmerged;
mod uploads;
mod verify;
pub use lfs::is_lfs_oid;
pub(crate) use lfs::{LFS_POINTER_MAX_BYTES, lfs_pointer_oid};
pub use lfs_tus::{
    TUS_APPEND_LEASE_MINUTES, TUS_MAX_SESSIONS_PER_USER, TUS_REMOVAL_HOLD_SECS,
    TUS_REMOVAL_RETRY_SECS, TUS_SESSION_TTL_HOURS, TusAppended, TusError, TusStatus,
};
pub use uploads::{DEFAULT_LEFTOVER_UPLOAD_BYTES, DEFAULT_UNREFERENCED_UPLOAD_BYTES};

pub use archive::{
    ARCHIVE_PAGE, ArchiveLimits, ArchiveSize, DEFAULT_ARCHIVE_MAX_BYTES, DEFAULT_ARCHIVE_MAX_FILES,
};
pub use branch_status::BranchStatus;
pub use compare::{COMPARE_MAX_COMMITS, COMPARE_MAX_PATHS, ChangeKind, Comparison, PathChange};
pub use diff::{
    CommitDiff, DIFF_DEFAULT_CONTEXT, DIFF_MAX_CONTEXT, DIFF_MAX_FILE_BYTES, DIFF_MAX_TOTAL_BYTES,
    Diff, DiffHunk, DiffLine, DiffLineKind, DiffOptions, DiffStatus, FileDiff, FileLines,
    LINES_MAX,
};
pub use edited_from::EditedFrom;
pub use fetch::{
    FETCH_DEFAULT_LIMIT, FETCH_MAX_EXAMINED, FETCH_MAX_HAVES, FETCH_MAX_LIMIT, FetchPage,
    FetchQuery, FetchedCommit,
};
pub use issues::OpenIssue;
pub use pages::{BranchView, LockView};
pub use pulls::{MergePull, OpenPull, PullDetail, PullMergeability};
pub use push::{PushObjects, Pushed};
pub use reviews::{LineComment, ReviewBlock, ReviewStatus, SubmitReview, ThreadView, Verdict};
pub use unmerged::UnmergedChange;
pub use verify::VERIFY_BUDGET;
pub(crate) use verify::verify_log_step;

use enforce::Admission;
use file_states::FileAt;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, Duration, Utc};

use crate::access::{Permission, Principal};
use crate::audit::{
    Actor, AuditAction, AuditDetail, AuditEvent, AuditQuery, AuditScope, AuditStore, LockAudit,
    LockAuditChange, NewAuditEvent, brief,
};
use crate::branch::{Branch, DEFAULT_BRANCH, conflicts, validate_branch_name};
use crate::clock::Clock;
use crate::enforce::WritePath;
use crate::error::{PynError, Result};
use crate::freeze::OwnerWrites;
use crate::history::{HISTORY_DEFAULT_LIMIT, HISTORY_MAX_LIMIT, PathHistoryPage, PathSeek};
use crate::integrity::{BreakKind, check_events, revision_breaks, verify_revisions};
use crate::languages::LanguageShare;
use crate::limit_events::{DomainEvent, LockChange, PullAction, RevisionKind};
use crate::limits::{StorageCap, StorageCaps};
use crate::log_order::CommitCursor;
use crate::object::ObjectStore;
use crate::object_space::{Area, ObjectBackend, RepoScope, Space};
use crate::pull::PullChange;
use crate::read_at::{ReadAt, RefKind};
use crate::repo::DEFAULT_MAX_LOCKS_PER_USER;
use crate::repo::ObjectFormat;
use crate::rules::{MAX_POLICY_BYTES, Mode, POLICY_PATH, Rules, policy_too_large};
use crate::store::{LockBase, LockGrant, MetadataStore};
use crate::stranded::StrandedVersion;
use crate::sync::{Locked, RwLocked};
use crate::tag::{Tag, validate_tag_name};
use crate::tree::{
    ACTIVITY_ACTIONS, EntryKind, EntryMode, HeadCounts, RepoSummary, TREE_MAX_PATHS, TreeEntry,
};
use crate::types::{
    AccountId, ChangesetItem, Commit, CommitFilter, ExpectedHead, HeadFile, Lock,
    MAX_CHANGESET_ITEMS, NewRevision, RepoId, RepoPath, Revision, RevisionId, SubmoduleEntry,
    UserId, validate_message,
};
use pyn_gitattr::attributes::Attributes;
use pyn_gitattr::lockable::{self, Disagreement};
use pyn_object::{Algorithm, FileMode, ObjectId, fold_key, parse_tree};

/// What one revision writes: the content, its file mode and the revision it restores, if any.
struct Write {
    content: ObjectId,
    file_mode: FileMode,
    restored_from: Option<RevisionId>,
}

fn check_file_mode(path: &RepoPath, mode: FileMode) -> Result<()> {
    let read_by_pyn = matches!(path.as_str(), ".pyn/pyn.toml" | ".pyn/ignore");
    match mode {
        FileMode::Symlink if pyn_object::safepath::ends_in_pyn_folder(path.as_str().as_bytes()) => {
            Err(PynError::InvalidRequest(format!(
                "{path} must not be a symbolic link: no repository records a `.pyn` link"
            )))
        }
        FileMode::Symlink if read_by_pyn => Err(PynError::InvalidRequest(format!(
            "{path} must be a regular file, not a symbolic link"
        ))),
        FileMode::Regular | FileMode::Executable | FileMode::Symlink => Ok(()),
        other => Err(PynError::InvalidRequest(format!(
            "file mode {} cannot be recorded for a file",
            other.as_str()
        ))),
    }
}

/// A base commit as it is looked up.
fn base_spec(spec: &str) -> String {
    spec.trim().to_ascii_lowercase()
}

/// The exclusive paths among `paths`, which the lock rule checks.
fn exclusive_of<'a>(paths: impl IntoIterator<Item = (&'a RepoPath, Mode)>) -> Vec<RepoPath> {
    paths
        .into_iter()
        .filter(|(_, m)| *m == Mode::Exclusive)
        .map(|(p, _)| p.clone())
        .collect()
}

/// The actor of the change an upgrade makes to a repository that had removed its policy file.
pub const POLICY_UPGRADE_ACTOR: &str = "@policy-upgrade";

/// Why a policy releases a lock.
const SHARED_BY_POLICY: &str = "now shared by policy";

/// Ends a late removal's released lock entry, before the policy's name.
const BY_POLICY: &str = " by policy ";

/// The audit detail of a lock a policy released.
fn released_by_policy(lock: &Lock) -> String {
    let holder = lock.holder.account();
    format!("released {holder}'s lock: {SHARED_BY_POLICY}")
}

/// Bounds the walk over the commits made since a policy commit; more than any repository has.
const SINCE_POLICY_MAX: usize = u32::MAX as usize;

/// How messages and audit entries name a version of the policy file: by the commit that made it.
fn policy_name(commit: &ObjectId) -> String {
    commit.to_hex()[..12].to_string()
}

const CONVERSION_PREFIX: &str = "Convert to exclusive: policy ";

fn conversion_message(policy: &ObjectId) -> String {
    format!("{CONVERSION_PREFIX}{}", policy_name(policy))
}

fn is_conversion(message: &str) -> bool {
    message.starts_with(CONVERSION_PREFIX)
}

/// Joins a stranded version's description to the policy that stranded it.
const STRANDED: &str = " is stranded by policy ";

fn stranded_version(v: &StrandedVersion) -> String {
    let version = v.revision.map_or_else(
        || format!("commit {}", v.commit.to_hex()),
        |r| format!("r{r}"),
    );
    format!(
        "branch {} (created by {}): {version} by {}",
        v.branch, v.branch_owner, v.author
    )
}

/// A policy applied again or after the fact. With `current`, a removal applied late: locks and conversions follow the rules
/// in force now. Heads written exclusive since are not converted, and entries and stranded versions already logged are not
/// recorded again.
struct Settle<'a> {
    current: Option<&'a Rules>,
    /// The oldest policy the change starts from: an exclusive version made after it needs no conversion.
    start: &'a Revision,
    reshared: Reshared,
    /// A removal applied late rather than a policy applied again.
    late: bool,
    /// The commit that made `current`, if a policy file was committed since the removal.
    filed: Option<ObjectId>,
    /// Upgrade entries a cut-short run wrote.
    written: &'a HashSet<(AuditAction, RepoPath, String)>,
    stranded: HashSet<(RepoPath, String)>,
    /// Locks a cut-short run released and versions it called stranded, for the summary.
    earlier: (usize, usize),
}

/// A file's revision number, content and mode.
type HeadKey = (Option<RevisionId>, ObjectId, FileMode);

fn head_key(file: &FileAt) -> HeadKey {
    (file.number(), file.content, file.file_mode)
}

/// A path the policies between may have moved while shared: its head and whether that was written as exclusive.
struct Left {
    exclusive: bool,
    file: FileAt,
}

/// What the policies between the first and the last of a change left behind.
#[derive(Default)]
struct Reshared {
    /// Files exclusive before and after the change that moved while shared in between: the head that needs a
    /// conversion revision, `None` when an exclusive version followed.
    heads: BTreeMap<RepoPath, Option<HeadKey>>,
    /// Locks on paths the default branch had shared since they were taken.
    locks: Vec<Lock>,
}

/// The policies a change of policy goes through, which take effect as one.
struct Owed {
    /// The policy file before them; `None` for the rules of a repository without one.
    before: Option<Revision>,
    /// Each policy and the commit of the default branch's line it came into force with, oldest first.
    line: Vec<(ObjectId, Revision)>,
    /// The commits made since, parents first; none when there is only one policy.
    commits: Vec<Commit>,
}

/// `tip` and its first parents, newest first, as far as `commits` has them.
fn first_parents(commits: &[Commit], tip: ObjectId) -> Vec<&Commit> {
    let by_id: HashMap<ObjectId, &Commit> = commits.iter().map(|c| (c.id, c)).collect();
    let next = |c: &&Commit| c.parents.first().and_then(|p| by_id.get(p).copied());
    std::iter::successors(by_id.get(&tip).copied(), next).collect()
}

/// Whether `detail` names the policy made by `commit` right after `marker`.
fn names_policy(detail: &str, marker: &str, commit: &ObjectId) -> bool {
    detail.rsplit_once(marker).is_some_and(|(_, rest)| {
        let id = rest.split(|c: char| !c.is_ascii_alphanumeric()).next();
        id == Some(policy_name(commit).as_str())
    })
}

fn changeset_id() -> Result<String> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).map_err(|e| PynError::Storage(format!("no randomness: {e}")))?;
    Ok(hex::encode(buf))
}

/// One path in a repository listing: its policy, head revision and live lock.
/// The policy in force at the default branch head.
#[derive(Debug, Clone)]
pub struct ActivePolicy {
    pub rules: Arc<Rules>,
    /// The rules come from `.pyn/pyn.toml` rather than the initial policy.
    pub from_file: bool,
    /// The default branch head the policy was read at; `None` before the first commit.
    pub commit: Option<ObjectId>,
    /// Set when the file at the head is invalid and the initial policy is shown instead.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: RepoPath,
    pub mode: Mode,
    pub revision: Option<RevisionId>,
    /// The blob id of the file; `None` for a path that is only locked.
    pub content: Option<ObjectId>,
    /// The head revision's file mode; regular when the path has no revision yet.
    pub file_mode: FileMode,
    pub lock: Option<Lock>,
}

/// One path of a changeset as the caller names it: the uploaded content and the revision it was based on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeEntry {
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
    pub base: Option<RevisionId>,
}

/// One path a changeset removes: the revision of it the caller saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deletion {
    pub path: RepoPath,
    pub base: Option<RevisionId>,
}

/// One path of a snapshot: the file the commit holds, with the mode `.pyn/pyn.toml` gave it at that commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub path: RepoPath,
    pub mode: Mode,
    pub content: ObjectId,
    pub file_mode: FileMode,
    /// The revision the commit points at, when it has one for what the file holds.
    pub revision: Option<Revision>,
}

/// The whole repository as of one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The commit the entries are as of; `None` for a repository with no commits.
    pub commit: Option<ObjectId>,
    /// Ordered by path.
    pub entries: Vec<SnapshotEntry>,
}

/// One page of commits, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPage {
    pub commits: Vec<Commit>,
    /// Pass back as `before` for the next, older page; `None` on the last page.
    pub next: Option<ObjectId>,
}

/// One page of a filtered commit listing, newest first; `next` is `None` on the last page.
#[derive(Debug, Clone)]
pub struct CommitListing {
    pub commits: Vec<Commit>,
    pub next: Option<CommitCursor>,
}

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Lock lifetime; checking out again renews it.
    pub lease: Duration,
    /// Locks one user may hold when the policy file sets no limit.
    pub max_locks: u32,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            lease: Duration::hours(8),
            max_locks: DEFAULT_MAX_LOCKS_PER_USER,
        }
    }
}

/// The owner and event dependencies shared by a repository's operations.
pub struct RepoServiceContext {
    pub owner: UserId,
    pub owner_id: AccountId,
    pub clock: Arc<dyn Clock>,
    pub limit_events: Arc<dyn crate::LimitEvents>,
}

type LockEvents = Box<dyn Fn(LockChange<'_>) -> Result<crate::EventDraft> + Send + Sync>;
type PullEvents = Box<dyn Fn(PullChange<'_>) -> Result<crate::EventDraft> + Send + Sync>;

/// What a write says the caller's copy of a path is based on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    /// The path's revision; `None` for no file.
    Revision(Option<RevisionId>),
    /// A commit of any branch, by id or unique hex prefix.
    Commit(String),
}

/// The version a restore brings back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreSource {
    Revision(RevisionId),
    /// The file a commit of any branch holds, by commit id or unique hex prefix.
    Commit(String),
}

impl From<RevisionId> for RestoreSource {
    fn from(id: RevisionId) -> Self {
        Self::Revision(id)
    }
}

/// What a restore writes: content, mode, `restored_from` and the source's name.
type Restored = (ObjectId, FileMode, Option<RevisionId>, String);

/// What a base commit holds at the paths a write names.
struct Read {
    pointers: HashMap<RepoPath, Revision>,
    files: HashMap<RepoPath, (ObjectId, FileMode)>,
}

impl Read {
    fn take(&mut self, path: &RepoPath) -> Seen {
        let pointer = self.pointers.remove(path).filter(|r| !r.deleted);
        Seen::At {
            file: self.files.remove(path),
            pointer: pointer.map(Box::new),
        }
    }
}

/// `Base` with the commit read.
enum Seen {
    Revision(Option<RevisionId>),
    /// The pointer of the named commit, and the file its tree has.
    At {
        file: Option<(ObjectId, FileMode)>,
        pointer: Option<Box<Revision>>,
    },
}

impl Seen {
    fn is_none(&self) -> bool {
        matches!(self, Self::Revision(None) | Self::At { pointer: None, .. })
    }
}

/// Which locks a checkout may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taking {
    /// None: the path must be free or the caller's own.
    Free,
    /// Also a live lock of one of the person's own agents; anyone else's still refuses.
    Over,
}

/// Whether a lock request is refused when its path is a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folders {
    Refuse,
    /// For a caller who may not read contents: the answer must not tell a folder from a missing path.
    Ignore,
}

/// The per-user lock limit in force and whether the policy file set it, with the policy's cap on one lock's hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockLimit {
    pub max: u32,
    pub from_policy: bool,
    /// `meta.max_lease_hours`, when the policy file sets it.
    pub max_lease_hours: Option<u32>,
}

/// The commit that made a version of the policy file; ordered by when the store wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PolicyCommit {
    seq: u64,
    id: ObjectId,
}

impl PartialOrd for PolicyCommit {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.seq.partial_cmp(&other.seq)
    }
}

/// The exclusive count of a head under the rules of one policy.
#[derive(Clone, Copy)]
struct LiveCount {
    policy: Option<ObjectId>,
    exclusive: u64,
}

/// Heads whose live exclusive count is kept; the cache starts over past this.
const LIVE_COUNT_HEADS: usize = 64;

/// Largest repository whose summary re-counts exclusive paths against the live rules; larger ones report the recorded count.
const SUMMARY_LIVE_MAX_FILES: u64 = 100_000;
const SUMMARY_PAGE: usize = 5_000;
/// The folders one name is followed into when it has several spellings; a pushed tree can name far more.
const MAX_SPELLINGS: usize = 100;
/// The language breakdown reads at most this many paths of the default branch, in path order.
pub const LANGUAGE_MAX_PATHS: usize = 50_000;

/// The rules in force and the policy they came from (`None` for the initial rules).
struct Applied {
    policy: Option<PolicyCommit>,
    rules: Arc<Rules>,
}

/// The effect a policy change would have, as `preview_policy` reports it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PolicyPreview {
    pub to_shared: Vec<RepoPath>,
    pub to_exclusive: Vec<RepoPath>,
    pub released_locks: Vec<Lock>,
    /// Diverged shared versions on other branches of the paths that would become exclusive.
    pub stranded: Vec<StrandedVersion>,
    /// Paths where `lockable` in `.gitattributes` and the proposed policy's mode disagree, by path.
    pub disagreements: Vec<(RepoPath, Disagreement)>,
}

/// A recorded revision and what applying it did beyond the revision itself.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub revision: Revision,
    /// Versions a policy change to exclusive stranded; empty for any other write.
    pub stranded: Vec<StrandedVersion>,
}

/// Server-side policy for one repository. Enforcement lives here and in the `MetadataStore` primitives.
pub struct RepoService {
    repo: RepoId,
    /// The server rules: the starting policy of an older repository, and what a stored policy that no longer parses falls back to.
    fallback: Arc<Rules>,
    /// The rules for a branch with no policy commit in its ancestry.
    initial: Arc<Rules>,
    /// Stands in for `initial` while the default branch has no policy file.
    import: Option<Arc<Rules>>,
    applied: RwLock<Applied>,
    /// One pending change of policy applies at a time in this process.
    policy_gate: tokio::sync::Mutex<()>,
    /// Parsed policy files by content.
    parsed: Mutex<HashMap<ObjectId, Arc<Rules>>>,
    live_exclusive: Mutex<HashMap<ObjectId, LiveCount>>,
    languages: Mutex<Option<(ObjectId, Arc<Vec<LanguageShare>>)>>,
    meta: Arc<dyn MetadataStore>,
    /// File content (chunks and manifests) of this repository.
    objects: Arc<dyn ObjectStore>,
    /// Git LFS objects of this repository.
    lfs: Arc<dyn ObjectStore>,
    /// The backend and this repository's place in it, for the folders of resumable uploads.
    backend: Arc<dyn ObjectBackend>,
    scope: RepoScope,
    audit: Arc<dyn AuditStore>,
    clock: Arc<dyn Clock>,
    config: ServiceConfig,
    storage: Option<(UserId, Arc<dyn StorageCaps>)>,
    repo_storage: Option<(String, u64)>,
    writes: Option<Arc<dyn OwnerWrites>>,
    limit_events: (UserId, AccountId, Arc<dyn crate::LimitEvents>),
    unreferenced_cap: u64,
    leftover_cap: u64,
    merge_slots: Arc<tokio::sync::Semaphore>,
    object_format: ObjectFormat,
    conversion_chunk: usize,
    #[cfg(any(feature = "test-support", feature = "contract"))]
    interleave: enforce::Interleave,
}

impl RepoService {
    pub fn new(
        repo: RepoId,
        rules: Rules,
        meta: Arc<dyn MetadataStore>,
        objects: Arc<dyn ObjectBackend>,
        audit: Arc<dyn AuditStore>,
        context: RepoServiceContext,
        config: ServiceConfig,
    ) -> Self {
        let rules = Arc::new(rules);
        let scope = RepoScope::new(context.owner_id.clone(), repo.clone());
        let lfs = objects.store(&Space::repo(&scope, Area::Lfs));
        let backend = objects.clone();
        let objects = objects.store(&Space::repo(&scope, Area::Content));
        Self {
            repo,
            fallback: rules.clone(),
            initial: rules.clone(),
            import: None,
            applied: RwLock::new(Applied {
                policy: None,
                rules,
            }),
            policy_gate: tokio::sync::Mutex::new(()),
            parsed: Mutex::new(HashMap::new()),
            live_exclusive: Mutex::new(HashMap::new()),
            languages: Mutex::new(None),
            meta,
            objects,
            lfs,
            backend,
            scope,
            audit,
            clock: context.clock,
            config,
            storage: None,
            repo_storage: None,
            writes: None,
            limit_events: (context.owner, context.owner_id, context.limit_events),
            unreferenced_cap: DEFAULT_UNREFERENCED_UPLOAD_BYTES,
            leftover_cap: DEFAULT_LEFTOVER_UPLOAD_BYTES,
            merge_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::merge::default_concurrent_merges(),
            )),
            object_format: ObjectFormat::default(),
            conversion_chunk: MAX_CHANGESET_ITEMS,
            #[cfg(any(feature = "test-support", feature = "contract"))]
            interleave: std::sync::Mutex::new(None),
        }
    }

    /// Converts at most `paths` paths in one commit.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    pub fn with_conversion_chunk(mut self, paths: usize) -> Self {
        self.conversion_chunk = paths;
        self
    }

    /// Starts the repository under `rules` instead of the server fallback.
    pub fn with_initial_policy(mut self, rules: Rules) -> Self {
        let rules = Arc::new(rules);
        self.initial = rules.clone();
        self.applied
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rules = rules;
        self
    }

    /// Starts an imported repository under `rules` until its default branch has a policy file; call after
    /// `with_initial_policy`.
    pub fn with_import_policy(mut self, rules: Rules) -> Self {
        let rules = Arc::new(rules);
        self.import = Some(rules.clone());
        self.applied
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rules = rules;
        self
    }

    /// The format recorded for the repository.
    pub fn with_object_format(mut self, format: ObjectFormat) -> Self {
        self.object_format = format;
        self
    }

    /// The hash of this repository's object ids.
    pub fn algorithm(&self) -> Algorithm {
        self.object_format.algorithm()
    }

    /// Shares `slots` as the bound on text merges running at once.
    pub fn with_merge_slots(mut self, slots: Arc<tokio::sync::Semaphore>) -> Self {
        self.merge_slots = slots;
        self
    }

    /// Enforces the storage ceiling `caps` reports for the repository's `owner`, if one is set.
    pub fn with_storage_caps(mut self, owner: UserId, caps: Arc<dyn StorageCaps>) -> Self {
        self.storage = Some((owner, caps));
        self
    }

    /// Caps the bytes the repository `address` may use.
    pub fn with_repo_storage_cap(mut self, address: String, cap: Option<u64>) -> Self {
        self.repo_storage = cap.map(|c| (address, c));
        self
    }

    /// Refuses every write once `writes` reports the repository's owner frozen or the repository restricted.
    pub fn with_owner_writes(mut self, writes: Arc<dyn OwnerWrites>) -> Self {
        self.writes = Some(writes);
        self
    }

    pub async fn ensure_writable(&self) -> Result<()> {
        match &self.writes {
            Some(writes) => {
                writes.ensure_writable(&self.limit_events.0).await?;
                writes.ensure_repo_unrestricted(&self.repo).await
            }
            None => Ok(()),
        }
    }

    async fn limit_result<T>(&self, result: Result<T>) -> Result<T> {
        let (owner, owner_id, events) = &self.limit_events;
        let id = std::future::ready(Ok(owner_id.clone()));
        crate::limit_events::limit_result(events.as_ref(), owner, id, result, self.clock.now())
            .await
    }

    async fn record(
        &self,
        actor: Actor<'_>,
        action: AuditAction,
        path: &RepoPath,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        let event = self.audit_event(actor, action, path, detail);
        self.audit
            .record(&AuditScope::Repo(self.repo.clone()), event)
            .await
    }

    /// Whether the audit log is kept by the metadata store itself, so a change can write its entry in its own transaction.
    pub(crate) fn log_in_store(&self) -> bool {
        crate::audit::kept_by(self.audit.as_ref(), &self.meta)
    }

    /// The entries of lock changes by `actor`; `forced` words the detail of a lock removed by force.
    fn lock_audit(
        &self,
        actor: Actor<'_>,
        forced: impl Fn(&Lock) -> String + Send + Sync + 'static,
    ) -> LockAudit {
        let (user, admin) = (actor.user.clone(), actor.acting_admin.cloned());
        let at = self.clock.now();
        LockAudit::new(AuditScope::Repo(self.repo.clone()), move |change| {
            let (action, path, detail) = match change {
                LockAuditChange::Displaced(l) => {
                    (AuditAction::Release, &l.path, "released".to_string().into())
                }
                LockAuditChange::GaveUp(p) => {
                    (AuditAction::Release, p, "released".to_string().into())
                }
                LockAuditChange::Taken(l) => (
                    AuditAction::Checkout,
                    &l.path,
                    AuditDetail::from("locked".to_string()).time("expires_at", l.expires_at),
                ),
                LockAuditChange::Renewed(l) => (
                    AuditAction::Checkout,
                    &l.path,
                    AuditDetail::from("renewed".to_string()).time("expires_at", l.expires_at),
                ),
                LockAuditChange::Forced(l) => (AuditAction::ForceUnlock, &l.path, forced(l).into()),
            };
            NewAuditEvent {
                at,
                actor: user.clone(),
                acting_admin: admin.clone(),
                action,
                path: Some(path.clone()),
                detail: detail.text,
                times: detail.times,
            }
        })
    }

    /// Writes the entries of `changes` where the store did not, and tells a wrapping log of those it did.
    async fn lock_audited(
        &self,
        audit: &LockAudit,
        in_store: bool,
        changes: &[LockAuditChange<'_>],
    ) -> Result<()> {
        let entries: Vec<NewAuditEvent> = changes.iter().map(|c| audit.entry(*c)).collect();
        if !in_store {
            self.audit.record_all(&audit.scope, entries).await
        } else {
            if self.audit.inner().is_some() {
                self.audit.appended(&audit.scope, &entries);
            }
            Ok(())
        }
    }

    fn audit_event(
        &self,
        actor: Actor<'_>,
        action: AuditAction,
        path: &RepoPath,
        detail: impl Into<AuditDetail>,
    ) -> NewAuditEvent {
        let detail = detail.into();
        NewAuditEvent {
            at: self.clock.now(),
            actor: actor.user.clone(),
            acting_admin: actor.acting_admin.cloned(),
            action,
            path: Some(path.clone()),
            detail: detail.text,
            times: detail.times,
        }
    }

    async fn record_repo(
        &self,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        let detail = detail.into();
        let event = NewAuditEvent {
            at: self.clock.now(),
            actor: actor.user.clone(),
            acting_admin: actor.acting_admin.cloned(),
            action,
            path: None,
            detail: detail.text,
            times: detail.times,
        };
        self.audit
            .record(&AuditScope::Repo(self.repo.clone()), event)
            .await
    }

    pub fn repo(&self) -> &RepoId {
        &self.repo
    }

    fn rules(&self) -> Arc<Rules> {
        self.applied.read_locked().rules.clone()
    }

    fn applied_commit(&self) -> Option<ObjectId> {
        self.applied.read_locked().policy.map(|p| p.id)
    }

    async fn policy_commit(&self, id: ObjectId) -> Result<PolicyCommit> {
        let seq = self.meta.commit_seq(&self.repo, &id).await?;
        let seq = seq.ok_or_else(|| PynError::Storage(format!("policy commit {id} is missing")))?;
        Ok(PolicyCommit { seq, id })
    }

    pub fn mode_for(&self, path: &RepoPath) -> Mode {
        self.rules().mode_for(path)
    }

    /// The policy at the default branch head: the file's, the import or initial policy when there is no file, or the
    /// initial policy when it does not parse.
    pub async fn active_policy(&self) -> Result<ActivePolicy> {
        let commit = self.default_head().await?;
        let mut active = ActivePolicy {
            rules: self.import.as_ref().unwrap_or(&self.initial).clone(),
            from_file: false,
            commit,
            warning: None,
        };
        let Some(tip) = commit else {
            return Ok(active);
        };
        if let Some(rev) = self.policy_file_at(&tip).await? {
            match self.parse_policy(&rev.content).await {
                Ok(rules) => {
                    active.rules = Arc::new(rules);
                    active.from_file = true;
                }
                Err(e) => {
                    active.rules = self.initial.clone();
                    active.warning = Some(format!("{POLICY_PATH} is invalid: {e}"));
                }
            }
        }
        Ok(active)
    }

    /// The effective policy of `branch`: the default branch's policy as of the latest policy commit the branch contains.
    async fn rules_on(&self, branch: &str) -> Result<Arc<Rules>> {
        let branch = self.branch(branch).await?;
        if branch.default {
            return Ok(self.rules());
        }
        self.rules_at(branch.head.as_ref()).await
    }

    async fn rules_for(&self, at: &ReadAt) -> Result<Arc<Rules>> {
        if at.is_branch() && self.branch(&at.name).await?.default {
            return Ok(self.rules());
        }
        self.rules_at(at.commit.as_ref()).await
    }

    /// The policy file `commit` holds. A deleted one is none, though its revision stays the path's pointer.
    async fn policy_file_at(&self, commit: &ObjectId) -> Result<Option<Revision>> {
        let found = self.policy_entry_at(commit).await?;
        Ok(found.filter(|r| !r.deleted))
    }

    /// The policy path's revision at `commit`, a deletion included, read from the commit that made it: a repository
    /// without the file has none to search its history for.
    async fn policy_entry_at(&self, commit: &ObjectId) -> Result<Option<Revision>> {
        let Some(made) = self.meta.policy_pointer(&self.repo, commit).await? else {
            return Ok(None);
        };
        let policy = RepoPath::new(POLICY_PATH)?;
        self.meta.revision_at(&self.repo, &made, &policy).await
    }

    /// The rules without a policy commit: the import policy while the default branch has no policy file, else the initial.
    async fn unfiled_rules(&self) -> Result<Arc<Rules>> {
        let Some(import) = &self.import else {
            return Ok(self.initial.clone());
        };
        let filed = match self.default_head().await? {
            Some(tip) => self.policy_file_at(&tip).await?.is_some(),
            None => false,
        };
        Ok(if filed { &self.initial } else { import }.clone())
    }

    /// The effective policy of `commit`; `unfiled_rules` while no policy commit is in its ancestry.
    async fn rules_at(&self, commit: Option<&ObjectId>) -> Result<Arc<Rules>> {
        let Some(commit) = commit else {
            return self.unfiled_rules().await;
        };
        match self.policy_revision_at(commit).await? {
            Some(rev) => self.rules_of(&rev).await,
            None => self.unfiled_rules().await,
        }
    }

    /// The rules a pointer of the policy file gives, wherever it was read; `unfiled_rules` where it is a deletion.
    async fn rules_of(&self, rev: &Revision) -> Result<Arc<Rules>> {
        if rev.deleted {
            return self.unfiled_rules().await;
        }
        if let Some(rules) = self.parsed.locked().get(&rev.content) {
            return Ok(rules.clone());
        }
        let rules = match self.parse_policy(&rev.content).await {
            Ok(rules) => Arc::new(rules),
            Err(_) => self.fallback.clone(),
        };
        self.parsed.locked().insert(rev.content, rules.clone());
        Ok(rules)
    }

    /// The latest version of the policy file in `commit`'s ancestry whose commit is on the default branch's history.
    async fn policy_revision_at(&self, commit: &ObjectId) -> Result<Option<Revision>> {
        match self.default_head().await? {
            Some(tip) => self.policy_revision_under(commit, &tip).await,
            None => Ok(None),
        }
    }

    /// `policy_revision_at` as it would be with the default branch at `tip`.
    async fn policy_revision_under(
        &self,
        commit: &ObjectId,
        tip: &ObjectId,
    ) -> Result<Option<Revision>> {
        let policy = RepoPath::new(POLICY_PATH)?;
        let Some(top) = self.policy_entry_at(commit).await? else {
            return Ok(None);
        };
        // The entry is in `commit`'s ancestry, so at the tip itself nothing has to be walked.
        if commit == tip || self.meta.is_ancestor(&self.repo, &top.commit, tip).await? {
            return Ok(Some(top));
        }
        for rev in self
            .meta
            .history(&self.repo, &policy, Some(commit))
            .await?
            .into_iter()
            .rev()
        {
            if rev.id < top.id && self.meta.is_ancestor(&self.repo, &rev.commit, tip).await? {
                return Ok(Some(rev));
            }
        }
        Ok(None)
    }

    /// `meta.exclusive_read_only` of the policy in force, when the file sets it.
    pub fn exclusive_read_only(&self) -> Option<bool> {
        self.rules().exclusive_read_only()
    }

    pub fn lock_limit(&self) -> LockLimit {
        let rules = self.rules();
        let policy = rules.max_locks_per_user();
        LockLimit {
            max: policy.unwrap_or(self.config.max_locks),
            from_policy: policy.is_some(),
            max_lease_hours: rules.max_lease_hours(),
        }
    }

    /// Applies the head of `.pyn/pyn.toml` if it is newer than the applied one; otherwise the current rules stay.
    pub async fn load_policy(&self) -> Result<()> {
        let Some(tip) = self.default_head().await? else {
            return Ok(());
        };
        let Some(at) = self.meta.policy_pointer(&self.repo, &tip).await? else {
            return Ok(());
        };
        // Every request comes here, so an applied policy is not read again.
        let made = self.policy_commit(at).await?;
        if self.applied.read_locked().policy.is_some_and(|p| p >= made) {
            return Ok(());
        }
        if let Some(head) = self.policy_file_at(&at).await? {
            let rules = self.parse_policy(&head.content).await?;
            self.apply(made, rules);
        }
        Ok(())
    }

    /// Enforces policy `revision` as a server that missed the later policy commits did.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    pub async fn enforce_policy(&self, revision: RevisionId) -> Result<()> {
        let policy = RepoPath::new(POLICY_PATH)?;
        let Some(rev) = self
            .meta
            .get_revision(&self.repo, &policy, revision)
            .await?
        else {
            return Err(PynError::RevisionNotFound {
                path: policy,
                revision: revision.to_string(),
            });
        };
        let rules = self.parse_policy(&rev.content).await?;
        self.apply(self.policy_commit(rev.commit).await?, rules);
        self.meta
            .set_applied_policy(&self.repo, &rev.commit)
            .await?;
        Ok(())
    }

    /// Applies the removal of the policy file made by `commit`, which the last server went on enforcing, as a policy commit's
    /// change; a policy file committed since does not matter. Entries a cut-short run wrote are not written again.
    /// Returns whether it applied anything.
    pub(crate) async fn settle_removed_policy(&self, commit: ObjectId) -> Result<bool> {
        if self.default_head().await?.is_none() {
            return Ok(false);
        }
        let policy = RepoPath::new(POLICY_PATH)?;
        let removal = self.meta.revision_at(&self.repo, &commit, &policy).await?;
        let Some(removal) = removal.filter(|r| r.deleted) else {
            return Ok(false);
        };
        let who = Principal::unrestricted(UserId::new(POLICY_UPGRADE_ACTOR));
        let applied = format!("{} applied", policy_name(&commit));
        let done = self
            .upgrade_entries(&[AuditAction::PolicyChanged], Some(POLICY_UPGRADE_ACTOR))
            .await?;
        if done
            .iter()
            .any(|(_, path, detail)| *path == policy && detail.split(';').next() == Some(&applied))
        {
            return Ok(false);
        }
        let old = match self.parse_policy(&removal.content).await {
            Ok(rules) => Arc::new(rules),
            Err(PynError::InvalidRules(_)) => self.fallback.clone(),
            Err(e) => return Err(e),
        };
        let new = self.import.as_ref().unwrap_or(&self.initial).clone();
        let (current, filed) = {
            let applied = self.applied.read_locked();
            (applied.rules.clone(), applied.policy.map(|p| p.id))
        };
        let entries = self
            .upgrade_entries(
                &[
                    AuditAction::ModeConverted,
                    AuditAction::ForceUnlock,
                    AuditAction::VersionStranded,
                ],
                Some(POLICY_UPGRADE_ACTOR),
            )
            .await?;
        let count = |action, marker| {
            entries
                .iter()
                .filter(|(a, _, d)| *a == action && names_policy(d, marker, &commit))
                .count()
        };
        let earlier = (
            count(AuditAction::ForceUnlock, BY_POLICY),
            count(AuditAction::VersionStranded, STRANDED),
        );
        let written = entries
            .iter()
            .map(|(a, p, d)| {
                (
                    *a,
                    p.clone(),
                    d.split(';').next().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let settle = Settle {
            current: Some(&current),
            start: &removal,
            reshared: Reshared::default(),
            late: true,
            filed,
            written: &written,
            stranded: self.stranded_on_record().await?,
            earlier,
        };
        self.policy_applied_but(&who, &removal, &old, &new, settle)
            .await?;
        Ok(true)
    }

    /// What `actor` (anyone if `None`) has audited as `actions`: the action, path and detail.
    async fn upgrade_entries(
        &self,
        actions: &[AuditAction],
        actor: Option<&str>,
    ) -> Result<Vec<(AuditAction, RepoPath, String)>> {
        let mut found = Vec::new();
        for &action in actions {
            let mut query = AuditQuery {
                actor: actor.map(UserId::new),
                action: Some(action),
                limit: 1000,
                ..Default::default()
            };
            loop {
                let page = self
                    .audit
                    .list(&AuditScope::Repo(self.repo.clone()), &query)
                    .await?;
                let Some(last) = page.last() else { break };
                query.before = Some(last.id);
                for e in &page {
                    if let Some(path) = &e.path {
                        found.push((action, path.clone(), e.detail.to_string()));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Every stranded version the log holds, by any actor: the path and the detail before " is stranded".
    async fn stranded_on_record(&self) -> Result<HashSet<(RepoPath, String)>> {
        let mut found = HashSet::new();
        let mut query = AuditQuery {
            action: Some(AuditAction::VersionStranded),
            limit: 1000,
            ..Default::default()
        };
        loop {
            let page = self
                .audit
                .list(&AuditScope::Repo(self.repo.clone()), &query)
                .await?;
            let Some(last) = page.last() else { break };
            query.before = Some(last.id);
            for e in &page {
                if let (Some(path), Some((version, _))) = (&e.path, e.detail.split_once(STRANDED)) {
                    found.insert((path.clone(), version.to_string()));
                }
            }
        }
        Ok(found)
    }

    async fn parse_policy(&self, content: &ObjectId) -> Result<Rules> {
        let bytes = match self.objects.get_limited(content, MAX_POLICY_BYTES).await {
            Ok(found) => found.ok_or_else(|| PynError::ObjectMissing(content.to_string()))?,
            Err(PynError::ObjectTooLarge { .. }) => return Err(policy_too_large()),
            Err(e) => return Err(e),
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| PynError::InvalidRules(format!("{POLICY_PATH} is not UTF-8 text")))?;
        Rules::from_toml(text)
    }

    /// Swaps in `rules` unless a newer policy is already applied; returns the rules replaced.
    fn apply(&self, policy: PolicyCommit, rules: impl Into<Arc<Rules>>) -> Option<Arc<Rules>> {
        let mut applied = self.applied.write_locked();
        if applied.policy.is_some_and(|current| current >= policy) {
            return None;
        }
        applied.policy = Some(policy);
        Some(std::mem::replace(&mut applied.rules, rules.into()))
    }

    /// The policies the default branch's line had in force since the one last applied, `stored`, up to its present one
    /// `head`, or since the last removal of the policy file. `applied`: whether the log has a policy as applied.
    async fn owed_policies(
        &self,
        tip: ObjectId,
        head: Revision,
        stored: Option<Revision>,
        applied: impl Fn(&ObjectId) -> bool + Send,
    ) -> Result<Owed> {
        if head.base == stored.as_ref().map(|s| s.id) {
            return Ok(Owed {
                before: stored.filter(|s| !s.deleted),
                line: vec![(head.commit, head)],
                commits: Vec::new(),
            });
        }
        let commits = self.commits_after(stored.as_ref(), &tip).await?;
        let policy = RepoPath::new(POLICY_PATH)?;
        // With a stored policy, `commits` are those stored after it.
        let since: HashSet<ObjectId> = commits.iter().map(|c| c.id).collect();
        let replaced = stored.is_some();
        let made: BTreeMap<RevisionId, Revision> = self
            .meta
            .history(&self.repo, &policy, Some(&tip))
            .await?
            .into_iter()
            .map(|r| (r.id, r))
            .collect();
        let by_commit: HashMap<ObjectId, RevisionId> =
            made.values().map(|r| (r.commit, r.id)).collect();
        let on_line = first_parents(&commits, tip);
        let on_line: HashMap<ObjectId, &Commit> = on_line.into_iter().map(|c| (c.id, c)).collect();
        let (mut before, mut line) = (stored.filter(|s| !s.deleted), Vec::new());
        let mut at = Some(&head);
        while let Some(rev) = at {
            // A policy from a merged branch came into force with the merge, the first on the line to have it.
            let came = on_line.get(&rev.commit).copied().or_else(|| {
                let mut having = HashSet::from([rev.commit]);
                commits.iter().find(|c| {
                    let has = c.parents.iter().any(|p| having.contains(p));
                    has && (having.insert(c.id) && on_line.contains_key(&c.id))
                })
            });
            let Some(came) = came else { break };
            line.push((came.id, rev.clone()));
            let previous = match (rev.base, came.parents.first()) {
                (Some(base), _) if came.id == rev.commit => made.get(&base).map(|r| r.commit),
                (_, Some(parent)) => self.meta.policy_pointer(&self.repo, parent).await?,
                (_, None) => None,
            };
            if replaced && previous.is_none_or(|p| !since.contains(&p)) {
                break;
            }
            let id = previous.and_then(|p| by_commit.get(&p));
            at = id.and_then(|id| made.get(id)).filter(|r| !r.deleted);
            // Until the upgrade applied a removal, the policy before it was still enforced.
            if at.is_none() && previous.as_ref().is_none_or(&applied) {
                before = None;
            }
        }
        line.reverse();
        if line.is_empty() {
            line.push((head.commit, head));
        }
        Ok(Owed {
            before,
            line,
            commits,
        })
    }

    /// The commits of `tip`'s history stored after the one that made `rev`, parents first; all of them without `rev`.
    async fn commits_after(&self, rev: Option<&Revision>, tip: &ObjectId) -> Result<Vec<Commit>> {
        self.meta
            .missing_commits(
                &self.repo,
                &[*tip],
                &[],
                rev.map(|r| &r.commit),
                SINCE_POLICY_MAX,
                SINCE_POLICY_MAX,
            )
            .await
    }

    /// What the `owed` policies before the last one, `new`, did to paths that have the same mode under it and `old`. A
    /// version counts by when it came to the default branch's line, whatever commit or mode it was made under.
    async fn reshared(
        &self,
        tip: &ObjectId,
        old: &Rules,
        new: &Rules,
        owed: &Owed,
    ) -> Result<Reshared> {
        let mut found = Reshared::default();
        let Some((_, between)) = owed.line.split_last() else {
            return Ok(found);
        };
        let Some((first, _)) = between.first() else {
            return Ok(found);
        };
        let both = |p: &RepoPath, mode| old.mode_for(p) == mode && new.mode_for(p) == mode;
        let mut locks = self.meta.list_locks(&self.repo, self.clock.now()).await?;
        let before: HashMap<RepoPath, RevisionId> = self
            .meta
            .snapshot(&self.repo, first)
            .await?
            .into_iter()
            .map(|r| (r.path, r.id))
            .collect();
        let (diff, _) = self.tree_diff(Some(first), tip, usize::MAX).await?;
        let diff: HashSet<RepoPath> = diff.into_iter().map(|d| d.path).collect();
        let heads = self.files_of(tip).await?;
        let there: HashSet<RepoPath> = heads.keys().cloned().collect();
        let mut left: HashMap<RepoPath, Left> = heads
            .into_iter()
            .filter(|(path, f)| {
                let moved = before.get(path).copied() != f.number() || diff.contains(path);
                moved && both(path, Mode::Exclusive)
            })
            .map(|(path, f)| {
                let exclusive = !f.shared();
                (path, Left { exclusive, file: f })
            })
            .collect();
        for lock in &locks {
            if !there.contains(&lock.path) && both(&lock.path, Mode::Exclusive) {
                let rev = self.meta.revision_at(&self.repo, tip, &lock.path).await?;
                let file = rev.filter(|r| r.deleted).map_or_else(
                    || FileAt::removal(lock.path.clone(), (*tip, FileMode::Regular), None),
                    FileAt::of,
                );
                let exclusive = !file.shared();
                left.insert(lock.path.clone(), Left { exclusive, file });
            }
        }
        // A lock taken under a policy whose change could not be applied, on a path that is shared again.
        let mut open: HashSet<RepoPath> = locks
            .iter()
            .filter(|l| both(&l.path, Mode::Shared))
            .map(|l| l.path.clone())
            .collect();
        let mut released = HashSet::new();
        let mut line = first_parents(&owed.commits, *tip).into_iter().peekable();
        let mut parsed: HashMap<ObjectId, Arc<Rules>> = HashMap::new();
        for (n, (began, policy)) in owed.line.iter().enumerate().rev() {
            if left.is_empty() && open.is_empty() {
                break;
            }
            let rules = match parsed.get(&policy.content) {
                Some(rules) => rules.clone(),
                None => {
                    let rules = self.rules_in(&policy.content).await?;
                    parsed.insert(policy.content, rules.clone());
                    rules
                }
            };
            if n + 1 < owed.line.len() {
                open.retain(|p| {
                    let held = rules.mode_for(p) == Mode::Exclusive;
                    if held {
                        released.insert(p.clone());
                    }
                    !held
                });
            }
            let shared = |p: &RepoPath| rules.mode_for(p) == Mode::Shared;
            // The commit a policy came with was judged by the one before it.
            while let Some(c) = line.next_if(|c| c.id != *began) {
                if !left.keys().any(shared) {
                    continue;
                }
                // Each path the commit moved, and whether that made the head.
                let mut moved = Vec::new();
                for r in self.meta.commit_pointers(&self.repo, &c.id).await? {
                    let head = left.get(&r.path).map(|l| l.file.number() == Some(r.id));
                    moved.extend(head.map(|head| (r.path, head)));
                }
                let (diff, _) = self.tree_diff(c.parents.first(), &c.id, usize::MAX).await?;
                for d in diff {
                    if let Some(l) = left.get(&d.path)
                        && !moved.iter().any(|(path, _)| path == &d.path)
                    {
                        moved.push((d.path, l.file.number().is_none()));
                    }
                }
                for (path, last) in moved {
                    if !shared(&path) {
                        continue;
                    }
                    let Some(head) = left.remove(&path) else {
                        continue;
                    };
                    if last {
                        released.insert(path.clone());
                    }
                    if there.contains(&path) && (last || head.exclusive) {
                        found.heads.insert(path, last.then(|| head_key(&head.file)));
                    }
                }
            }
        }
        locks.retain(|l| released.contains(&l.path));
        found.locks = locks;
        Ok(found)
    }

    /// The rules a stored policy file gives; the fallback when they no longer parse.
    async fn rules_in(&self, content: &ObjectId) -> Result<Arc<Rules>> {
        match self.parse_policy(content).await {
            Ok(rules) => Ok(Arc::new(rules)),
            Err(PynError::InvalidRules(_)) => Ok(self.fallback.clone()),
            Err(e) => Err(e),
        }
    }

    /// Applies a change of policy that is still owed as the author of the policy in force, not as whoever finds it.
    pub(crate) async fn settle_pending_policy(&self) -> Result<()> {
        let Some(tip) = self.default_head().await? else {
            return Ok(());
        };
        if let Some(head) = self.policy_file_at(&tip).await? {
            let author = Principal::unrestricted(head.author);
            self.apply_pending_policy(&author).await?;
        }
        Ok(())
    }

    /// Applies a change of policy a stopped server left owed up to the policy made by `at`, as that policy's author, so
    /// that what is owed after a write is the write's own. The write goes on if it cannot be applied.
    pub(super) async fn settle_owed_policy(&self, at: Option<ObjectId>) -> Result<()> {
        let Some(at) = at else { return Ok(()) };
        if let Some(applied) = self.meta.applied_policy(&self.repo).await?
            && self.policy_commit(applied).await? >= self.policy_commit(at).await?
        {
            return Ok(());
        }
        let policy = RepoPath::new(POLICY_PATH)?;
        let Some(rev) = self.meta.revision_at(&self.repo, &at, &policy).await? else {
            return Ok(());
        };
        let author = Principal::unrestricted(rev.author);
        if let Err(e) = Box::pin(self.apply_pending_policy(&author)).await {
            let policy = policy_name(&at);
            tracing::warn!(repository = %self.repo, error = %e, "the change of policy {policy} is still owed");
        }
        Ok(())
    }

    /// Applies what the default branch's policy file changed since the policy last applied, as stored, whatever this
    /// process has cached. Several policies take effect as one. Returns the versions stranded and the locks released.
    pub(crate) async fn apply_pending_policy(
        &self,
        who: &Principal,
    ) -> Result<(Vec<StrandedVersion>, Vec<Lock>)> {
        let _one = self.policy_gate.lock().await;
        let _claim = self.meta.policy_claim(&self.repo).await?;
        let Some(tip) = self.default_head().await? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let Some(head) = self.policy_file_at(&tip).await? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let new = Arc::new(self.parse_policy(&head.content).await?);
        let made = self.policy_commit(head.commit).await?;
        self.apply(made, new.clone());
        let stored = self.meta.applied_policy(&self.repo).await?;
        if let Some(applied) = stored
            && self.policy_commit(applied).await? >= made
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let policy = RepoPath::new(POLICY_PATH)?;
        let entries = self
            .upgrade_entries(
                &[AuditAction::PolicyChanged, AuditAction::ModeConverted],
                None,
            )
            .await?;
        // A run cut short before it marked the revision applied: the last entry it writes is there.
        let written: HashSet<_> = entries
            .into_iter()
            .map(|(a, p, d)| (a, p, d.split(';').next().unwrap_or_default().to_string()))
            .collect();
        let applied = |id: &ObjectId| {
            let entry = format!("{} applied", policy_name(id));
            written.contains(&(AuditAction::PolicyChanged, policy.clone(), entry))
        };
        if applied(&head.commit) {
            self.meta
                .set_applied_policy(&self.repo, &head.commit)
                .await?;
            return Ok((Vec::new(), Vec::new()));
        }
        let stored = match stored {
            Some(id) => self.meta.revision_at(&self.repo, &id, &policy).await?,
            None => None,
        };
        let owed = self
            .owed_policies(tip, head.clone(), stored, applied)
            .await?;
        let old = match &owed.before {
            Some(rev) => self.rules_in(&rev.content).await?,
            None => self.import.as_ref().unwrap_or(&self.initial).clone(),
        };
        let rerun = Settle {
            current: None,
            start: owed.line.first().map_or(&head, |(_, first)| first),
            reshared: self.reshared(&tip, &old, &new, &owed).await?,
            late: false,
            filed: None,
            written: &written,
            stranded: self.stranded_on_record().await?,
            earlier: (0, 0),
        };
        let done = self
            .policy_applied_but(who, &head, &old, &new, rerun)
            .await?;
        self.meta
            .set_applied_policy(&self.repo, &head.commit)
            .await?;
        Ok(done)
    }

    /// Applies a recorded policy's conversions: releases locks on paths that became shared, gives paths that
    /// became exclusive a conversion revision of their current content, and audits each step. `settle`: see `Settle`.
    /// Returns the versions it stranded and the locks it released.
    async fn policy_applied_but(
        &self,
        who: &Principal,
        rev: &Revision,
        old: &Rules,
        new: &Rules,
        settle: Settle<'_>,
    ) -> Result<(Vec<StrandedVersion>, Vec<Lock>)> {
        let current = settle.current;
        let still = |path: &RepoPath, mode| current.is_none_or(|c| c.mode_for(path) == mode);
        let wrote = |action, path: &RepoPath, detail: &str| {
            let head = detail.split(';').next().unwrap_or_default();
            settle
                .written
                .contains(&(action, path.clone(), head.to_string()))
        };
        let now = self.clock.now();
        let mut found = self.conversions(old, new).await?;
        let events = self
            .lock_events(Some(who.into()), Some(SHARED_BY_POLICY.to_string()))
            .await;
        let name = policy_name(&rev.commit);
        let mut released = 0;
        found
            .released_locks
            .retain(|l| still(&l.path, Mode::Shared));
        found.released_locks.extend(settle.reshared.locks);
        let reshared = settle.reshared.heads;
        found.to_exclusive.extend(reshared.keys().cloned());
        let releasing = found.released_locks;
        for lock in &releasing {
            let late = settle.late;
            let id = name.clone();
            let audit = self.lock_audit(who.into(), move |l| {
                let text = released_by_policy(l);
                if late { format!("{text} {id}") } else { text }
            });
            let in_store = self.log_in_store();
            let skip = late
                && wrote(
                    AuditAction::ForceUnlock,
                    &lock.path,
                    &format!("{} {name}", released_by_policy(lock)),
                );
            // Where the log is apart, a late removal records first, so a run cut short in between still leaves the entry.
            let first = late && !skip && !in_store;
            if first {
                self.lock_audited(&audit, false, &[LockAuditChange::Forced(lock)])
                    .await?;
                released += 1;
            }
            let forced = self
                .meta
                .force_release_lock_with_events(
                    &self.repo,
                    &lock.path,
                    now,
                    Some(lock.acquired_at),
                    events.as_deref(),
                    (in_store && !skip).then_some(&audit),
                )
                .await?;
            if let Some(gone) = forced.filter(|_| !skip && !first) {
                released += 1;
                self.lock_audited(&audit, in_store, &[LockAuditChange::Forced(&gone)])
                    .await?;
            }
        }
        for path in &found.to_shared {
            let detail = format!("exclusive -> shared by policy {name}");
            if wrote(AuditAction::ModeConverted, path, &detail) {
                continue;
            }
            self.record(who.into(), AuditAction::ModeConverted, path, detail)
                .await?;
        }
        let kept: Vec<RepoPath> = found
            .to_exclusive
            .iter()
            .filter(|p| still(p, Mode::Exclusive))
            .cloned()
            .collect();
        let mut converting = kept.clone();
        if settle.late
            && let Some(tip) = self.default_head().await?
        {
            // A head written exclusive since the removal, by a later policy or a checkin under it, needs no conversion;
            // the ones a cut-short run of this step made are its own author's.
            let wanted: HashSet<&RepoPath> = kept.iter().collect();
            let heads: Vec<Revision> = self
                .files_of(&tip)
                .await?
                .into_values()
                .filter_map(|f| f.revision)
                .filter(|h| wanted.contains(&h.path) && h.author != who.user)
                .collect();
            let done: HashSet<RepoPath> = self
                .converted_since(&heads, rev, &tip)
                .await?
                .into_keys()
                .collect();
            converting.retain(|p| !done.contains(p));
        }
        let conversions = self
            .convert_to_exclusive(
                who,
                &converting,
                (settle.start, &rev.commit),
                &reshared,
                current.unwrap_or(new),
            )
            .await?;
        let mut audited = Vec::with_capacity(found.to_exclusive.len());
        for path in &found.to_exclusive {
            let detail = match conversions.get(path) {
                Some(conv) => {
                    format!("shared -> exclusive by policy {name}; conversion revision r{conv}")
                }
                None => format!("shared -> exclusive by policy {name}"),
            };
            if !wrote(AuditAction::ModeConverted, path, &detail) {
                audited.push(self.audit_event(
                    who.into(),
                    AuditAction::ModeConverted,
                    path,
                    detail,
                ));
            }
        }
        self.audit
            .record_all(&AuditScope::Repo(self.repo.clone()), audited)
            .await?;
        // The policy filed since left these out, as it changed them from the removed rules, not from `new`.
        if let Some(filed) = settle.filed {
            let back = found
                .to_shared
                .iter()
                .filter(|p| !still(p, Mode::Shared))
                .map(|p| (p, "shared -> exclusive"))
                .chain(
                    found
                        .to_exclusive
                        .iter()
                        .filter(|p| !still(p, Mode::Exclusive))
                        .map(|p| (p, "exclusive -> shared")),
                );
            for (path, change) in back {
                let detail = format!("{change} by policy {}", policy_name(&filed));
                if !wrote(AuditAction::ModeConverted, path, &detail) {
                    self.record(who.into(), AuditAction::ModeConverted, path, detail)
                        .await?;
                }
            }
        }
        let mut stranded = self.stranded_versions(&kept, &conversions).await?;
        stranded.retain(|v| {
            !settle
                .stranded
                .contains(&(v.path.clone(), stranded_version(v)))
        });
        for v in &stranded {
            let detail = format!(
                "{}{STRANDED}{name}{}",
                stranded_version(v),
                v.conversion
                    .map(|c| format!("; the path converted to exclusive at r{c}"))
                    .unwrap_or_default()
            );
            let detail = AuditDetail::from(detail).time("written_at", v.created_at);
            self.record(who.into(), AuditAction::VersionStranded, &v.path, detail)
                .await?;
        }
        let (before, stranded_before) = settle.earlier;
        let detail = format!(
            "{name} applied; {} lock(s) released, {} path(s) to shared, {} to exclusive, {} stranded version(s)",
            released + before,
            found.to_shared.len(),
            conversions.len(),
            stranded.len() + stranded_before
        );
        self.record(who.into(), AuditAction::PolicyChanged, &rev.path, detail)
            .await?;
        Ok((stranded, releasing))
    }

    /// The shared versions branches hold of `paths`, which are exclusive on the default branch: revisions made under
    /// the shared mode that the default branch's history does not contain and whose content differs from the default
    /// branch's. `conversions` names each path's conversion revision when it has been made.
    async fn stranded_versions(
        &self,
        paths: &[RepoPath],
        conversions: &BTreeMap<RepoPath, RevisionId>,
    ) -> Result<Vec<StrandedVersion>> {
        let Some(tip) = self.default_head().await? else {
            return Ok(Vec::new());
        };
        let branches: Vec<Branch> = self
            .branches()
            .await?
            .into_iter()
            .filter(|b| !b.default && b.head.is_some())
            .collect();
        let mut found = Vec::new();
        if branches.is_empty() || paths.is_empty() {
            return Ok(found);
        }
        let wanted: BTreeSet<&RepoPath> = paths.iter().collect();
        let mut held = Vec::new();
        for branch in &branches {
            let Some(head) = branch.head else { continue };
            let (diff, _) = self.tree_diff(Some(&tip), &head, usize::MAX).await?;
            let differing: Vec<(RepoPath, (ObjectId, FileMode))> = diff
                .into_iter()
                .filter(|d| wanted.contains(&d.path))
                .filter_map(|d| Some((d.path, d.new?)))
                .collect();
            let named: Vec<RepoPath> = differing.iter().map(|(p, _)| p.clone()).collect();
            let mut pointed: HashMap<RepoPath, Revision> = self
                .meta
                .revisions_at(&self.repo, &head, &named)
                .await?
                .into_iter()
                .map(|r| (r.path.clone(), r))
                .collect();
            for (path, (content, file_mode)) in differing {
                let revision = pointed
                    .remove(&path)
                    .filter(|r| !r.deleted && r.content == content && r.file_mode == file_mode);
                let mut file = match revision {
                    Some(r) => FileAt::of(r),
                    None => FileAt {
                        path,
                        content,
                        file_mode,
                        deleted: false,
                        revision: None,
                        made: None,
                        from: None,
                    },
                };
                if file.shared() {
                    self.fill_made(&pending::Pending::default(), &head, &mut file)
                        .await?;
                    held.push((branch, file));
                }
            }
        }
        let commits: HashSet<ObjectId> = held.iter().filter_map(|(_, f)| f.made).collect();
        let in_default = self
            .ancestors_in(&pending::Pending::default(), &commits, &[tip])
            .await?;
        for (branch, file) in held {
            let Some(commit) = file.made.filter(|c| !in_default.contains(c)) else {
                continue;
            };
            let (author, created_at) = self.made_by(&file).await?;
            found.push(StrandedVersion {
                conversion: conversions.get(&file.path).copied(),
                revision: file.number(),
                path: file.path,
                branch: branch.name.clone(),
                branch_owner: branch.created_by.clone(),
                commit,
                author,
                created_at,
            });
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    }

    /// Those of `heads`, files at `tip`, whose present stretch of exclusive began at `policy` and has a version already: an
    /// exclusive one made after that policy commit.
    async fn converted_since(
        &self,
        heads: &[Revision],
        policy: &Revision,
        tip: &ObjectId,
    ) -> Result<BTreeMap<RepoPath, RevisionId>> {
        let exclusive = |r: &&Revision| r.mode == Some(Mode::Exclusive);
        if !heads.iter().any(|r| exclusive(&r)) {
            return Ok(BTreeMap::new());
        }
        let since = self.commits_after(Some(policy), tip).await?;
        // Parents come first, so one pass finds the commits that have the policy commit in their history.
        let mut after = HashSet::from([policy.commit]);
        for c in &since {
            if c.parents.iter().any(|p| after.contains(p)) {
                after.insert(c.id);
            }
        }
        after.remove(&policy.commit);
        Ok(heads
            .iter()
            .filter(exclusive)
            .filter(|r| after.contains(&r.commit))
            .map(|r| (r.path.clone(), r.id))
            .collect())
    }

    /// Records each path's content on the default branch as the next revision of its line under the new mode, in
    /// commits of at most `conversion_chunk` paths. Returns the revision of each path the branch has.
    async fn convert_to_exclusive(
        &self,
        who: &Principal,
        paths: &[RepoPath],
        (start, policy): (&Revision, &ObjectId),
        reshared: &BTreeMap<RepoPath, Option<HeadKey>>,
        new: &Rules,
    ) -> Result<BTreeMap<RepoPath, RevisionId>> {
        let mut done = BTreeMap::new();
        for chunk in paths.chunks(self.conversion_chunk) {
            let made = self.convert_chunk(who, chunk, (start, policy), reshared, new);
            done.extend(made.await?);
        }
        Ok(done)
    }

    /// One conversion commit; no lock is needed. Retries when a concurrent checkin moves one of the lines.
    async fn convert_chunk(
        &self,
        who: &Principal,
        paths: &[RepoPath],
        (start, policy): (&Revision, &ObjectId),
        reshared: &BTreeMap<RepoPath, Option<HeadKey>>,
        new: &Rules,
    ) -> Result<Vec<(RepoPath, RevisionId)>> {
        let wanted: BTreeSet<&RepoPath> = paths.iter().collect();
        for _ in 0..3 {
            let default = self.default_branch_name().await?;
            let Some(tip) = self.head_of(&default).await? else {
                return Ok(Vec::new());
            };
            let message: Arc<str> = conversion_message(policy).into();
            let mut current = self.files_of(&tip).await?;
            current.retain(|path, _| wanted.contains(path));
            // A change that was cut short converts only what is left.
            let numbered: Vec<Revision> = current
                .values()
                .filter_map(|f| f.revision.clone())
                .collect();
            let mut done = self.converted_since(&numbered, start, &tip).await?;
            for (path, file) in &current {
                match reshared.get(path) {
                    Some(head) if *head == Some(head_key(file)) => {
                        done.remove(path);
                    }
                    Some(_) => done.extend(file.number().map(|n| (path.clone(), n))),
                    None => {}
                }
            }
            current.retain(|path, _| !done.contains_key(path));
            if current.is_empty() {
                return Ok(done.into_iter().collect());
            }
            let contents: Vec<ObjectId> = current.values().map(|f| f.content).collect();
            let sizes = self.meta.content_sizes(&self.repo, &contents).await?;
            let changeset = (current.len() > 1).then(changeset_id).transpose()?;
            let now = self.clock.now();
            // The branch's pointers, which a file a shared write left does not match.
            let named: Vec<RepoPath> = current.keys().cloned().collect();
            let pointers: HashMap<RepoPath, RevisionId> = self
                .meta
                .revisions_at(&self.repo, &tip, &named)
                .await?
                .into_iter()
                .map(|r| (r.path.clone(), r.id))
                .collect();
            let mut items = Vec::with_capacity(current.len());
            for (path, file) in current {
                let size = match sizes.get(&file.content) {
                    Some(size) => *size,
                    None => self.stored_size(&file.content).await?,
                };
                items.push(ChangesetItem {
                    expected_head: pointers.get(&path).copied().into(),
                    lock_holder: None,
                    revision: NewRevision {
                        mode: new.mode_for(&path),
                        path,
                        content: file.content,
                        file_mode: file.file_mode,
                        author: who.user.clone(),
                        person: who.person(),
                        message: message.clone(),
                        created_at: now,
                        restored_from: None,
                        deleted: false,
                        size,
                        changeset: changeset.clone(),
                        from_client: false,
                        pieces: Vec::new(),
                    },
                });
            }
            let guard = self
                .admit(
                    who,
                    Admission {
                        path: WritePath::Conversion,
                        branch: &default,
                        stamp: None,
                        present: Vec::new(),
                        removed: Vec::new(),
                        exclusive: Vec::new(),
                        pull: None,
                    },
                )
                .await?;
            match self
                .meta
                .commit_changeset_on_with_events(
                    &self.repo, &default, items, now, None, None, &guard,
                )
                .await
            {
                Err(PynError::StaleBase { .. }) => continue,
                other => {
                    let made = other?.into_iter().map(|r| (r.path, r.id));
                    return Ok(done.into_iter().chain(made).collect());
                }
            }
        }
        Err(PynError::InvalidRequest(
            "files kept changing while converting them to exclusive".to_string(),
        ))
    }

    /// Paths of the default branch whose resolved mode differs between `old` and `new`, and the live locks on those becoming shared.
    async fn conversions(&self, old: &Rules, new: &Rules) -> Result<PolicyPreview> {
        let mut preview = PolicyPreview::default();
        let mut paths: BTreeMap<RepoPath, ()> = BTreeMap::new();
        if let Some(tip) = self.default_head().await? {
            for file in self.tree_files(&tip, None, None, usize::MAX).await? {
                paths.insert(file.path, ());
            }
        }
        let locks = self.meta.list_locks(&self.repo, self.clock.now()).await?;
        for lock in &locks {
            paths.insert(lock.path.clone(), ());
        }
        for path in paths.into_keys() {
            match (old.mode_for(&path), new.mode_for(&path)) {
                (Mode::Exclusive, Mode::Shared) => preview.to_shared.push(path),
                (Mode::Shared, Mode::Exclusive) => preview.to_exclusive.push(path),
                _ => {}
            }
        }
        preview.released_locks = locks
            .into_iter()
            .filter(|l| preview.to_shared.contains(&l.path))
            .collect();
        Ok(preview)
    }

    /// Validates a policy revision before it is recorded: `who` needs the policy permission and the file must parse.
    async fn check_policy_edit(&self, who: &Principal, content: &ObjectId) -> Result<Rules> {
        who.require(Permission::EditPolicy)?;
        self.parse_policy(content).await
    }

    /// `check_policy_edit` for a policy about to take effect.
    async fn check_new_policy(&self, who: &Principal, content: &ObjectId) -> Result<Rules> {
        let rules = self.check_policy_edit(who, content).await?;
        rules.check_new()?;
        Ok(rules)
    }

    /// Builds lock events for this repository, `None` when it is gone. `by` is who caused the change (`None` when the
    /// clock did); `forced_reason` is the reason of a forced release.
    async fn lock_events(
        &self,
        by: Option<Actor<'_>>,
        forced_reason: Option<String>,
    ) -> Option<LockEvents> {
        self.change_events(by, forced_reason, false).await
    }

    /// Builds pull request events for this repository, `None` when it is gone. `actor` is who made the change.
    async fn pull_change_events(&self, actor: &UserId) -> Option<PullEvents> {
        let record = self.meta.get_repo(&self.repo).await.ok().flatten()?;
        let (owner, owner_id, events) = self.limit_events.clone();
        let (now, actor) = (self.clock.now(), actor.clone());
        Some(Box::new(move |change| {
            let (repo, repo_id) = (record.name.clone(), record.id.clone());
            let (owner, owner_id) = (owner.clone(), owner_id.clone());
            let changed = |kind, p: &crate::pull::PullRequest, commit| DomainEvent::PullChanged {
                owner: owner.clone(),
                owner_id: owner_id.clone(),
                repo: repo.clone(),
                repo_id: repo_id.clone(),
                kind,
                number: p.number,
                title: p.title.clone(),
                base: p.base.clone(),
                head: p.head.clone(),
                author: p.author.clone(),
                merge_commit: commit,
                actor: actor.clone(),
            };
            let event = match change {
                PullChange::Opened(p) => changed(PullAction::Opened, p, None),
                PullChange::Closed(p) => changed(PullAction::Closed, p, None),
                PullChange::Reopened(p) => changed(PullAction::Reopened, p, None),
                PullChange::Merged(p) => changed(PullAction::Merged, p, p.merge_commit),
                PullChange::Reviewed(p, r) => DomainEvent::PullReviewed {
                    owner: owner.clone(),
                    owner_id: owner_id.clone(),
                    repo: repo.clone(),
                    repo_id: repo_id.clone(),
                    number: p.number,
                    review: r.id,
                    state: r.state.as_str().to_string(),
                    commit: r.commit,
                    reviewer: r.reviewer.clone(),
                },
            };
            events.draft(event, now)
        }))
    }

    /// `lock_events`, also for the branch moves of a commit; `restore` makes a check-in's move read as a restore.
    async fn change_events(
        &self,
        by: Option<Actor<'_>>,
        forced_reason: Option<String>,
        restore: bool,
    ) -> Option<LockEvents> {
        let acting_admin = by.and_then(|a| a.acting_admin.cloned());
        let by_user = by.map(|a| a.user.clone());
        let record = self.meta.get_repo(&self.repo).await.ok().flatten()?;
        let (owner, owner_id, events) = self.limit_events.clone();
        let now = self.clock.now();
        let max_hold = self.rules().max_lease();
        Some(Box::new(move |change| {
            let (repo, owner) = (record.name.clone(), owner.clone());
            let (repo_id, owner_id) = (record.id.clone(), owner_id.clone());
            let event = match change {
                LockChange::Acquired(l) => DomainEvent::LockAcquired {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    path: l.path.clone(),
                    holder: l.holder.account().clone(),
                    expires_at: l.expires_at,
                    acting_admin: acting_admin.clone(),
                },
                LockChange::Released(l) => DomainEvent::LockReleased {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    path: l.path.clone(),
                    holder: l.holder.account().clone(),
                    reason: None,
                    acting_admin: acting_admin.clone(),
                },
                LockChange::CheckedIn(l) => DomainEvent::LockReleased {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    path: l.path.clone(),
                    holder: l.holder.account().clone(),
                    reason: Some("checkin".into()),
                    acting_admin: acting_admin.clone(),
                },
                LockChange::Expiring(l) => DomainEvent::LockExpiring {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    path: l.path.clone(),
                    holder: l.holder.account().clone(),
                    expires_at: l.expires_at,
                    renewable_until: max_hold.map(|m| l.acquired_at + m),
                },
                LockChange::Expired(l) => DomainEvent::LockExpired {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    path: l.path.clone(),
                    holder: l.holder.account().clone(),
                    expires_at: l.expires_at,
                },
                LockChange::BranchMoved(m) => DomainEvent::RevisionCreated {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    branch: m.branch.to_string(),
                    kind: match m.kind {
                        RevisionKind::Checkin if restore => RevisionKind::Restore,
                        other => other,
                    },
                    head: *m.head,
                    previous: m.previous.copied(),
                    actor: by_user.clone().unwrap_or_else(|| UserId::new("")),
                },
                LockChange::Branch(b) => DomainEvent::BranchChanged {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    kind: b.kind,
                    branch: b.branch.to_string(),
                    previous_name: b.previous_name.map(str::to_string),
                    head: b.head.copied(),
                    actor: by_user.clone().unwrap_or_else(|| UserId::new("")),
                },
                LockChange::PolicyMoved(m) => DomainEvent::PolicyChanged {
                    owner,
                    owner_id,
                    repo,
                    repo_id,
                    revision: m.revision,
                    commit: *m.head,
                    actor: by_user.clone().unwrap_or_else(|| UserId::new("")),
                },
                LockChange::Forced(l) => {
                    let actor = by_user
                        .clone()
                        .unwrap_or_else(|| l.holder.account().clone());
                    let reason = forced_reason.clone();
                    DomainEvent::LockForced {
                        owner,
                        owner_id,
                        repo,
                        repo_id,
                        path: l.path.clone(),
                        holder: l.holder.account().clone(),
                        actor,
                        reason,
                        acting_admin: acting_admin.clone(),
                    }
                }
            };
            events.draft(event, now)
        }))
    }

    /// Take the lock on an exclusive path. `base` must equal the default branch's revision of it so nobody edits a
    /// stale copy; the holder renews by checking out again.
    pub async fn checkout<'a>(
        &self,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        base: Option<RevisionId>,
    ) -> Result<Lock> {
        let default = self.default_branch_name().await?;
        self.checkout_on(&default, path, user, base).await
    }

    /// Like `checkout`, for a commit on `branch`: the path must be exclusive under the branch's effective policy or the
    /// default branch's, whose policy a merge brings the branch (resolving a conversion conflict takes the lock first).
    pub async fn checkout_on<'a>(
        &self,
        branch: &str,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        base: Option<RevisionId>,
    ) -> Result<Lock> {
        self.checkout_as(branch, path, user, base, Taking::Free)
            .await
    }

    /// `checkout_on`, which with `Taking::Over` also replaces the lock of one of the caller's own agents in one step.
    pub async fn checkout_as<'a>(
        &self,
        branch: &str,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        base: Option<RevisionId>,
        taking: Taking,
    ) -> Result<Lock> {
        self.checkout_with(branch, path, user, base, taking, Folders::Refuse)
            .await
    }

    /// `checkout_as` with the choice of refusing a folder.
    pub async fn checkout_with<'a>(
        &self,
        branch: &str,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        base: Option<RevisionId>,
        taking: Taking,
        folders: Folders,
    ) -> Result<Lock> {
        let user = user.into();
        self.ensure_writable().await?;
        self.ensure_lockable(branch, path, user, folders).await?;
        let seen = Seen::Revision(base);
        let expected = self
            .expected_head(branch, path, Mode::Exclusive, seen)
            .await?;
        let tip = self.head_of(branch).await?;
        let head = self.pointer_at(tip.as_ref(), path).await?.map(|r| r.id);
        let file = self.tree_file(tip.as_ref(), path).await?;
        if !expected.holds(head, file) {
            return Err(PynError::StaleBase {
                path: path.clone(),
                expected: expected.revision(),
                actual: head,
            });
        }
        let base = LockBase { branch, head };
        self.take_lock(path, user, Some(base), taking).await
    }

    /// Like `checkout_on`, with the base taken from history: the path's revision at commit `spec` (any branch, a unique
    /// hex prefix in either case) must be the branch's current one (no file on both sides counts as the same).
    pub async fn checkout_from<'a>(
        &self,
        branch: &str,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        spec: &str,
    ) -> Result<Lock> {
        self.checkout_from_as(branch, path, user, spec, Taking::Free)
            .await
    }

    /// `checkout_from` with `Taking`, as `checkout_as`.
    pub async fn checkout_from_as<'a>(
        &self,
        branch: &str,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        spec: &str,
        taking: Taking,
    ) -> Result<Lock> {
        let user = user.into();
        self.ensure_writable().await?;
        self.ensure_lockable(branch, path, user, Folders::Refuse)
            .await?;
        self.branch(branch).await?;
        let commit = self.base_commit(&base_spec(spec)).await?;
        let base = self.pointer_at(Some(&commit), path).await?;
        let tip = self.head_of(branch).await?;
        let head = self.pointer_at(tip.as_ref(), path).await?;
        let changed = self.tree_file(Some(&commit), path).await?
            != self.tree_file(tip.as_ref(), path).await?;
        let raised = self
            .raised_base(branch, path, base.as_ref().map(|r| r.id))
            .await?;
        let absent = |r: &Option<Revision>| r.as_ref().is_none_or(|r| r.deleted);
        let (expected, actual) = (base.as_ref().map(|r| r.id), head.as_ref().map(|r| r.id));
        if changed || (raised != actual && !(absent(&base) && absent(&head))) {
            return Err(PynError::StaleBase {
                path: path.clone(),
                expected,
                actual,
            });
        }
        let base = LockBase {
            branch,
            head: actual,
        };
        self.take_lock(path, user, Some(base), taking).await
    }

    /// `PathIsFolder` when `path` is a folder at the head of `branch` (any letter case) and not also a file spelled
    /// exactly so. Not asked of `Folders::Ignore` callers or of the holder of a live lock on `path` (a renewal).
    async fn ensure_file(
        &self,
        branch: &str,
        path: &RepoPath,
        who: Actor<'_>,
        folders: Folders,
    ) -> Result<()> {
        if folders == Folders::Ignore {
            return Ok(());
        }
        if let Some(held) = self.lock_of(path).await?
            && who.claimant().holds(&held)
        {
            return Ok(());
        }
        match self.is_folder_at(branch, path).await? {
            true => Err(PynError::PathIsFolder(path.clone())),
            false => Ok(()),
        }
    }

    /// Walks the head commit's stored trees one segment at a time, matching names with `fold_key`.
    async fn is_folder_at(&self, branch: &str, path: &RepoPath) -> Result<bool> {
        let Some(tip) = self.head_of(branch).await? else {
            return Ok(false);
        };
        let commits = self.meta.commits_by_id(&self.repo, &[tip]).await?;
        let Some(commit) = commits.first() else {
            return Ok(false);
        };
        let segments: Vec<&str> = path.as_str().split('/').collect();
        let mut level = vec![commit.tree];
        for (i, segment) in segments.iter().enumerate() {
            let last = i + 1 == segments.len();
            let key = fold_key(segment);
            let (mut next, mut folder, mut file) = (Vec::new(), false, false);
            for id in &level {
                let body = self.tree_body(id).await?;
                let entries = parse_tree(self.algorithm(), &body)
                    .map_err(|e| PynError::Storage(format!("tree {id}: {e}")))?;
                for e in entries {
                    if fold_key(&String::from_utf8_lossy(&e.name)) != key {
                        continue;
                    }
                    match (e.mode.is_tree(), last) {
                        (true, true) => folder = true,
                        (true, false) if next.len() < MAX_SPELLINGS && !next.contains(&e.id) => {
                            next.push(e.id);
                        }
                        (true, false) => {}
                        (false, true) => file |= e.name == segment.as_bytes(),
                        (false, false) => {}
                    }
                }
            }
            if last {
                return Ok(folder && !file);
            }
            if next.is_empty() {
                return Ok(false);
            }
            level = next;
        }
        Ok(false)
    }

    /// The path must be exclusive under the branch's effective policy or the default branch's, and not a folder.
    async fn ensure_lockable(
        &self,
        branch: &str,
        path: &RepoPath,
        who: Actor<'_>,
        folders: Folders,
    ) -> Result<()> {
        if self.rules_on(branch).await?.mode_for(path) != Mode::Exclusive
            && self.mode_for(path) != Mode::Exclusive
        {
            return Err(PynError::NotExclusive(path.clone()));
        }
        self.refuse_submodules(branch, &[path]).await?;
        self.ensure_file(branch, path, who, folders).await
    }

    /// A submodule is kept and not worked with: nothing is locked or written over one.
    async fn refuse_submodules(&self, branch: &str, paths: &[&RepoPath]) -> Result<()> {
        let held = match self.head_of(branch).await? {
            Some(tip) => self.link_among(&tip, paths).await?,
            None => None,
        };
        match held {
            Some(path) => Err(PynError::InvalidRequest(format!(
                "{path} is a submodule, not a file"
            ))),
            None => Ok(()),
        }
    }

    /// Takes or renews the lease and audits it; no mode check. A `base` is compared in the store's grant.
    async fn take_lock(
        &self,
        path: &RepoPath,
        who: Actor<'_>,
        base: Option<LockBase<'_>>,
        taking: Taking,
    ) -> Result<Lock> {
        let claimant = who.claimant();
        let now = self.clock.now();
        let events = self.lock_events(Some(who), None).await;
        let audit = self.lock_audit(who, |_| String::new());
        let in_store = self.log_in_store();
        let LockGrant { lock, taken_over } = self
            .limit_result(
                self.meta
                    .acquire_lock_with_events(
                        &self.repo,
                        path,
                        &claimant,
                        now,
                        now + self.config.lease,
                        self.lock_limit().max,
                        self.rules().max_lease(),
                        base,
                        taking == Taking::Over,
                        events.as_deref(),
                        in_store.then_some(&audit),
                    )
                    .await,
            )
            .await?;
        let mut changes = Vec::new();
        if let Some(taken) = &taken_over {
            changes.push(LockAuditChange::Displaced(taken));
        }
        changes.push(LockAuditChange::Taken(&lock));
        self.lock_audited(&audit, in_store, &changes).await?;
        Ok(lock)
    }

    /// Locks `path` for the LFS Locks API. An exclusive path is locked as `checkout` does at its current head; any
    /// other path gets an advisory lock that commits do not check.
    pub async fn lock_path<'a>(&self, path: &RepoPath, user: impl Into<Actor<'a>>) -> Result<Lock> {
        self.lock_path_with(path, user, Folders::Refuse).await
    }

    /// `lock_path` with the choice of refusing a folder.
    pub async fn lock_path_with<'a>(
        &self,
        path: &RepoPath,
        user: impl Into<Actor<'a>>,
        folders: Folders,
    ) -> Result<Lock> {
        let user = user.into();
        let default = self.default_branch_name().await?;
        if self.mode_for(path) == Mode::Exclusive {
            let head = self.pointer_on(&default, path).await?.map(|r| r.id);
            return self
                .checkout_with(&default, path, user, head, Taking::Free, folders)
                .await;
        }
        self.ensure_writable().await?;
        self.ensure_file(&default, path, user, folders).await?;
        self.take_lock(path, user, None, Taking::Free).await
    }

    /// The live lock on `path`, whoever holds it.
    pub async fn lock_of(&self, path: &RepoPath) -> Result<Option<Lock>> {
        self.meta.get_lock(&self.repo, path, self.clock.now()).await
    }

    /// Gives up the caller's lock, or that of one of their own agents.
    pub async fn release<'a>(&self, path: &RepoPath, user: impl Into<Actor<'a>>) -> Result<()> {
        let user = user.into();
        let events = self.lock_events(Some(user), None).await;
        let audit = self.lock_audit(user, |_| String::new());
        let in_store = self.log_in_store();
        self.meta
            .release_lock_with_events(
                &self.repo,
                path,
                &user.claimant(),
                self.clock.now(),
                events.as_deref(),
                in_store.then_some(&audit),
            )
            .await?;
        self.lock_audited(&audit, in_store, &[LockAuditChange::GaveUp(path)])
            .await
    }

    /// Extends the leases the caller holds on `paths` (every one here when empty) by the repository's lease, up to the
    /// policy's `max_lease_hours` and an agent token's expiry; takes no slot. See `MetadataStore::renew_locks`.
    pub async fn renew<'a>(
        &self,
        paths: &[RepoPath],
        user: impl Into<Actor<'a>>,
    ) -> Result<crate::LeaseRenewal> {
        let user = user.into();
        if paths.len() > crate::repo::MAX_LOCKS_PER_USER_CEILING as usize {
            return Err(PynError::InvalidRequest(format!(
                "a renewal names at most {} paths",
                crate::repo::MAX_LOCKS_PER_USER_CEILING
            )));
        }
        self.ensure_writable().await?;
        let mut named = paths.to_vec();
        named.sort();
        named.dedup();
        let now = self.clock.now();
        let audit = self.lock_audit(user, |_| String::new());
        let in_store = self.log_in_store();
        let renewal = self
            .meta
            .renew_locks(
                &self.repo,
                &user.claimant(),
                (!named.is_empty()).then_some(named.as_slice()),
                now,
                now + self.config.lease,
                self.rules().max_lease(),
                in_store.then_some(&audit),
            )
            .await?;
        let changes: Vec<_> = renewal
            .renewed
            .iter()
            .map(LockAuditChange::Renewed)
            .collect();
        self.lock_audited(&audit, in_store, &changes).await?;
        Ok(renewal)
    }

    /// Queues `lock.expiring` for the path's lease if it ends within `lead` and no caller has yet; false otherwise.
    pub async fn warn_expiring(&self, path: &RepoPath, lead: Duration) -> Result<bool> {
        let Some(events) = self.lock_events(None, None).await else {
            return Ok(false);
        };
        Ok(self
            .meta
            .warn_expiring_lock_with_events(
                &self.repo,
                path,
                self.clock.now(),
                lead,
                Some(events.as_ref()),
            )
            .await?
            .is_some())
    }

    /// Removes a lease that ran out and queues `lock.expired`; false when it was already swept or taken again.
    pub async fn expire_lock(&self, path: &RepoPath) -> Result<bool> {
        let Some(events) = self.lock_events(None, None).await else {
            return Ok(false);
        };
        let lapsed = self
            .meta
            .expire_lock_with_events(&self.repo, path, self.clock.now(), Some(events.as_ref()))
            .await?;
        Ok(lapsed.is_some())
    }

    /// What applying the policy `text` would change: paths whose mode flips and live locks it would release.
    pub async fn preview_policy(&self, who: &Principal, text: &str) -> Result<PolicyPreview> {
        who.require(Permission::EditPolicy)?;
        let new = Rules::from_toml(text)?;
        new.check_new()?;
        let mut preview = self.conversions(&self.rules(), &new).await?;
        preview.stranded = self
            .stranded_versions(&preview.to_exclusive, &BTreeMap::new())
            .await?;
        preview.disagreements = self.lockable_disagreements(&new).await?;
        Ok(preview)
    }

    /// Default-branch paths where `lockable` (from the `.gitattributes` files at the tip) and `rules` disagree.
    async fn lockable_disagreements(&self, rules: &Rules) -> Result<Vec<(RepoPath, Disagreement)>> {
        let Some(tip) = self.default_head().await? else {
            return Ok(Vec::new());
        };
        let snapshot = self.tree_files(&tip, None, None, usize::MAX).await?;
        let mut files: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
        for rev in &snapshot {
            let path = rev.path.to_string();
            let dir = match path.strip_suffix(".gitattributes") {
                Some("") => "",
                Some(d) => match d.strip_suffix('/') {
                    Some(d) => d,
                    None => continue,
                },
                None => continue,
            };
            let bytes = self
                .objects
                .get(&rev.content)
                .await?
                .ok_or_else(|| PynError::ObjectMissing(rev.content.to_string()))?;
            files.insert(dir.as_bytes().to_vec(), bytes);
        }
        let attrs = Attributes::new(b"", b"", Box::new(move |d| files.get(d).cloned()), false);
        let lockable: Vec<(String, bool)> = snapshot
            .iter()
            .map(|r| {
                let path = r.path.to_string();
                let on = attrs.for_path(path.as_bytes()).get("lockable").is_set();
                (path, on)
            })
            .collect();
        let found = lockable::lint(lockable.iter().map(|(p, l)| (p.as_str(), *l)), |p| {
            RepoPath::from_stored(p.to_owned()).is_ok_and(|p| rules.mode_for(&p) == Mode::Exclusive)
        });
        found
            .into_iter()
            .map(|(p, d)| Ok((RepoPath::from_stored(p.to_owned())?, d)))
            .collect()
    }

    /// Removes someone else's live lock. The reason is required because it goes into the audit log.
    pub async fn force_unlock<'a>(
        &self,
        path: &RepoPath,
        actor: impl Into<Actor<'a>>,
        reason: &str,
    ) -> Result<Lock> {
        let actor = actor.into();
        if reason.trim().is_empty() {
            return Err(PynError::InvalidRequest(
                "a reason is required to force an unlock".into(),
            ));
        }
        let events = self
            .lock_events(Some(actor), Some(reason.trim().to_string()))
            .await;
        let reason = reason.trim().to_string();
        let audit = self.lock_audit(actor, move |l| {
            format!("removed {}'s lock: {reason}", l.holder.account())
        });
        let in_store = self.log_in_store();
        let lock = self
            .meta
            .force_release_lock_with_events(
                &self.repo,
                path,
                self.clock.now(),
                None,
                events.as_deref(),
                in_store.then_some(&audit),
            )
            .await?
            .ok_or_else(|| PynError::NotLocked(path.clone()))?;
        self.lock_audited(&audit, in_store, &[LockAuditChange::Forced(&lock)])
            .await?;
        Ok(lock)
    }

    /// Audit events, newest first.
    pub async fn audit(&self, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        let scope = AuditScope::Repo(self.repo.clone());
        check_events(&scope, self.audit.list(&scope, query).await?)
    }

    /// Appends the revision on `branch` under the rules in force; a policy revision is validated first and, on the
    /// default branch, applied once recorded. The first policy revision is the owner's bootstrap: no lock, and the mode
    /// it declares for itself applies.
    #[allow(clippy::too_many_arguments)]
    async fn commit(
        &self,
        via: WritePath,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        write: Write,
        base: &Base,
        message: String,
    ) -> Result<Recorded> {
        validate_message(&message)?;
        let Write {
            content,
            file_mode,
            restored_from,
        } = write;
        let policy = path.as_str() == POLICY_PATH;
        let parsed = if policy {
            Some(self.check_new_policy(who, &content).await?)
        } else {
            None
        };
        self.head(path).await?;
        self.refuse_submodules(branch, &[path]).await?;
        let (rules, stamp) = self.judge(branch).await?;
        let on_default = stamp.on_default;
        let seen = self.seen(path, base).await?;
        let bootstrap = policy && on_default && seen.is_none();
        let mode = match &parsed {
            Some(new) if bootstrap => new.mode_for(path),
            _ => rules.mode_for(path),
        };
        let expected_head = self.expected_head(branch, path, mode, seen).await?;
        let lock_holder = (mode == Mode::Exclusive && !bootstrap).then(|| who.claimant());
        let now = self.clock.now();
        let size = self
            .objects
            .size(&content)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(content.to_string()))?;
        let cap = self.storage_cap().await?;
        let revision = NewRevision {
            path: path.clone(),
            content,
            file_mode,
            author: who.user.clone(),
            person: who.person(),
            message: message.into(),
            created_at: now,
            restored_from,
            mode,
            deleted: false,
            size,
            changeset: None,
            from_client: false,
            pieces: self.objects.pieces_of(&content).await?,
        };
        let item = ChangesetItem {
            revision,
            expected_head,
            lock_holder,
        };
        let guard = self
            .admit(
                who,
                Admission {
                    path: via,
                    branch,
                    stamp: Some(stamp),
                    present: vec![path.clone()],
                    removed: Vec::new(),
                    exclusive: exclusive_of([(path, mode)]),
                    pull: None,
                },
            )
            .await?;
        let events = self
            .change_events(Some(who.into()), None, via == WritePath::Restore)
            .await;
        let mut revs = self
            .limit_result(
                self.meta
                    .commit_changeset_on_with_events(
                        &self.repo,
                        branch,
                        vec![item],
                        now,
                        cap,
                        events.as_deref(),
                        &guard,
                    )
                    .await,
            )
            .await?;
        let rev = revs.remove(0);
        let mut stranded = Vec::new();
        if on_default && parsed.is_some() {
            stranded = self.apply_pending_policy(who).await?.0;
        }
        Ok(Recorded {
            revision: rev,
            stranded,
        })
    }

    /// Record a revision of `content` (already in the object store). Exclusive paths need the caller's
    /// live lock; every path needs `base` == the branch's revision of it. `.pyn/pyn.toml` also needs the policy permission.
    pub async fn checkin(
        &self,
        who: &Principal,
        path: &RepoPath,
        content: ObjectId,
        base: Option<RevisionId>,
        message: String,
    ) -> Result<Revision> {
        self.checkin_as(who, path, content, FileMode::Regular, base, message)
            .await
    }

    /// Like `checkin`, with the git file mode the content has: regular, executable or symlink.
    pub async fn checkin_as(
        &self,
        who: &Principal,
        path: &RepoPath,
        content: ObjectId,
        file_mode: FileMode,
        base: Option<RevisionId>,
        message: String,
    ) -> Result<Revision> {
        let default = self.default_branch_name().await?;
        self.checkin_on(&default, who, path, content, file_mode, base, message)
            .await
    }

    /// Like `checkin_as`, as a commit on `branch`. The `base` is the path's revision on that branch.
    #[allow(clippy::too_many_arguments)]
    pub async fn checkin_on(
        &self,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        content: ObjectId,
        file_mode: FileMode,
        base: Option<RevisionId>,
        message: String,
    ) -> Result<Revision> {
        Ok(self
            .checkin_recorded(branch, who, path, content, file_mode, base, message)
            .await?
            .revision)
    }

    /// Like `checkin_on`, with the stranded versions a policy change made.
    #[allow(clippy::too_many_arguments)]
    pub async fn checkin_recorded(
        &self,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        content: ObjectId,
        file_mode: FileMode,
        base: Option<RevisionId>,
        message: String,
    ) -> Result<Recorded> {
        let base = Base::Revision(base);
        self.checkin_based(branch, who, path, content, file_mode, &base, message)
            .await
    }

    /// Like `checkin_recorded`, with the base as a revision or a commit.
    #[allow(clippy::too_many_arguments)]
    pub async fn checkin_based(
        &self,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        content: ObjectId,
        file_mode: FileMode,
        base: &Base,
        message: String,
    ) -> Result<Recorded> {
        self.ensure_writable().await?;
        check_file_mode(path, file_mode)?;
        self.referenced_size(&content).await?;
        let detail = brief(&message);
        let recorded = self
            .commit(
                WritePath::Checkin,
                branch,
                who,
                path,
                Write {
                    content,
                    file_mode,
                    restored_from: None,
                },
                base,
                message,
            )
            .await?;
        let rev = &recorded.revision;
        self.record(who.into(), AuditAction::Checkin, path, rev.labelled(detail))
            .await?;
        Ok(recorded)
    }

    /// Checks several paths in as one atomic commit with one message: every stale-base, lock and storage check
    /// passes or nothing is written. `.pyn/pyn.toml` is not allowed here; it has its own validated flow.
    pub async fn checkin_changeset(
        &self,
        who: &Principal,
        entries: Vec<ChangeEntry>,
        message: String,
    ) -> Result<Vec<Revision>> {
        let default = self.default_branch_name().await?;
        self.checkin_changeset_on(&default, who, entries, message)
            .await
    }

    /// Like `checkin_changeset`, as one commit on `branch`.
    pub async fn checkin_changeset_on(
        &self,
        branch: &str,
        who: &Principal,
        entries: Vec<ChangeEntry>,
        message: String,
    ) -> Result<Vec<Revision>> {
        self.checkin_changes_on(branch, who, entries, Vec::new(), message)
            .await
    }

    /// Like `checkin_changeset_on`, with paths to remove. A removed path keeps its history as a deletion revision; an
    /// exclusive one needs the caller's lock, consumed like a checkin's. Revisions come back entries first.
    pub async fn checkin_changes_on(
        &self,
        branch: &str,
        who: &Principal,
        entries: Vec<ChangeEntry>,
        deletions: Vec<Deletion>,
        message: String,
    ) -> Result<Vec<Revision>> {
        let commits = BTreeMap::new();
        self.checkin_changes_from(branch, who, entries, deletions, &commits, message)
            .await
    }

    /// Like `checkin_changes_on`; a path named in `commits` is based on that commit instead of its `base` revision.
    pub async fn checkin_changes_from(
        &self,
        branch: &str,
        who: &Principal,
        entries: Vec<ChangeEntry>,
        deletions: Vec<Deletion>,
        commits: &BTreeMap<RepoPath, String>,
        message: String,
    ) -> Result<Vec<Revision>> {
        self.ensure_writable().await?;
        if entries.is_empty() && deletions.is_empty() {
            return Err(PynError::InvalidRequest(
                "a changeset needs at least one path".into(),
            ));
        }
        if entries.len() + deletions.len() > MAX_CHANGESET_ITEMS {
            return Err(PynError::InvalidRequest(format!(
                "a changeset holds at most {MAX_CHANGESET_ITEMS} paths"
            )));
        }
        validate_message(&message)?;
        let mut seen = std::collections::BTreeSet::new();
        let named = entries
            .iter()
            .map(|e| &e.path)
            .chain(deletions.iter().map(|d| &d.path));
        for p in named {
            if p.as_str() == POLICY_PATH {
                return Err(PynError::InvalidRequest(format!(
                    "{POLICY_PATH} cannot be part of a changeset"
                )));
            }
            if !seen.insert(p) {
                return Err(PynError::InvalidRequest(format!(
                    "{p} appears twice in the changeset"
                )));
            }
        }
        for e in &entries {
            check_file_mode(&e.path, e.file_mode)?;
            self.head(&e.path).await?;
        }
        let written: Vec<&RepoPath> = entries.iter().map(|e| &e.path).collect();
        self.refuse_submodules(branch, &written).await?;
        let now = self.clock.now();
        let changeset = changeset_id()?;
        let cap = self.storage_cap().await?;
        let (rules, stamp) = self.judge(branch).await?;
        let detail = brief(&message);
        let message: Arc<str> = message.into();
        // Paths by the commit they name, so each commit is resolved and read once.
        let mut bases: BTreeMap<String, Vec<RepoPath>> = BTreeMap::new();
        for (p, spec) in commits.iter().filter(|(p, _)| seen.contains(p)) {
            bases.entry(base_spec(spec)).or_default().push(p.clone());
        }
        let mut read = HashMap::new();
        let mut items = Vec::with_capacity(entries.len() + deletions.len());
        for e in entries {
            let size = self.referenced_size(&e.content).await?;
            let mode = rules.mode_for(&e.path);
            let seen = match commits.get(&e.path) {
                Some(commit) => self.seen_among(&e.path, commit, &bases, &mut read).await?,
                None => Seen::Revision(e.base),
            };
            let expected_head = self.expected_head(branch, &e.path, mode, seen).await?;
            items.push(ChangesetItem {
                revision: NewRevision {
                    path: e.path,
                    content: e.content,
                    file_mode: e.file_mode,
                    author: who.user.clone(),
                    person: who.person(),
                    message: message.clone(),
                    created_at: now,
                    restored_from: None,
                    mode,
                    deleted: false,
                    size,
                    changeset: Some(changeset.clone()),
                    from_client: true,
                    pieces: Vec::new(),
                },
                expected_head,
                lock_holder: (mode == Mode::Exclusive).then(|| who.claimant()),
            });
        }
        // The branch's files and pointers, read once for every deletion.
        let held = match deletions.is_empty() {
            true => None,
            false => self.head_of(branch).await?,
        };
        let mut tip = match held {
            Some(tip) => {
                let gone: Vec<RepoPath> = deletions.iter().map(|d| d.path.clone()).collect();
                Some(self.read_base(&tip, &gone).await?)
            }
            None => None,
        };
        for d in deletions {
            let current = tip
                .as_mut()
                .and_then(|t| t.files.remove(&d.path))
                .ok_or_else(|| PynError::PathNotFound(d.path.to_string()))?;
            let pointer = tip
                .as_ref()
                .and_then(|t| t.pointers.get(&d.path))
                .map(|r| r.id);
            let mode = rules.mode_for(&d.path);
            let seen = match commits.get(&d.path) {
                Some(commit) => self.seen_among(&d.path, commit, &bases, &mut read).await?,
                None => Seen::Revision(d.base),
            };
            let expected_head = self.expected_head(branch, &d.path, mode, seen).await?;
            if !expected_head.holds(pointer, Some(current)) {
                return Err(PynError::StaleBase {
                    path: d.path,
                    expected: expected_head.revision(),
                    actual: pointer,
                });
            }
            let (content, file_mode) = current;
            let size = self
                .objects
                .size(&content)
                .await?
                .ok_or_else(|| PynError::ObjectMissing(content.to_string()))?;
            items.push(ChangesetItem {
                revision: NewRevision {
                    path: d.path,
                    content,
                    file_mode,
                    author: who.user.clone(),
                    person: who.person(),
                    message: message.clone(),
                    created_at: now,
                    restored_from: None,
                    mode,
                    deleted: true,
                    size,
                    changeset: Some(changeset.clone()),
                    from_client: false,
                    pieces: Vec::new(),
                },
                expected_head,
                lock_holder: (mode == Mode::Exclusive).then(|| who.claimant()),
            });
        }
        let guard = self
            .admit(
                who,
                Admission {
                    path: WritePath::Changeset,
                    branch,
                    stamp: Some(stamp),
                    present: items
                        .iter()
                        .filter(|i| !i.revision.deleted)
                        .map(|i| i.revision.path.clone())
                        .collect(),
                    removed: items
                        .iter()
                        .filter(|i| i.revision.deleted)
                        .map(|i| i.revision.path.clone())
                        .collect(),
                    exclusive: exclusive_of(
                        items.iter().map(|i| (&i.revision.path, i.revision.mode)),
                    ),
                    pull: None,
                },
            )
            .await?;
        let events = self.lock_events(Some(who.into()), None).await;
        let revs = self
            .limit_result(
                self.meta
                    .commit_changeset_on_with_events(
                        &self.repo,
                        branch,
                        items,
                        now,
                        cap,
                        events.as_deref(),
                        &guard,
                    )
                    .await,
            )
            .await?;
        for rev in &revs {
            let action = if rev.deleted {
                AuditAction::Delete
            } else {
                AuditAction::Checkin
            };
            self.record(
                who.into(),
                action,
                &rev.path,
                rev.labelled(format!("{detail} (changeset {changeset})")),
            )
            .await?;
        }
        Ok(revs)
    }

    async fn storage_cap(&self) -> Result<Option<StorageCap>> {
        let Some((owner, caps)) = &self.storage else {
            return Ok(None);
        };
        let max_bytes = caps.storage_cap(owner).await?;
        let group = caps.group_cap(owner).await?;
        if max_bytes.is_none() && group.is_none() && self.repo_storage.is_none() {
            return Ok(None);
        }
        let (repository, repo_max_bytes) = match &self.repo_storage {
            Some((address, cap)) => (address.clone(), Some(*cap)),
            None => (String::new(), None),
        };
        Ok(Some(StorageCap {
            owner: owner.clone(),
            group,
            max_bytes,
            repository,
            repo_max_bytes,
        }))
    }

    /// Makes an older revision's content the branch's revision as a fresh one marked `restored_from`; history is untouched.
    /// Needs the caller's live lock, `base` equal to the branch's revision, and `confirm` naming the one being replaced.
    pub async fn restore(
        &self,
        who: &Principal,
        path: &RepoPath,
        source: RevisionId,
        base: RevisionId,
        confirm: &str,
        message: Option<String>,
    ) -> Result<Revision> {
        let default = self.default_branch_name().await?;
        self.restore_on(&default, who, path, source, base, confirm, message)
            .await
    }

    /// Like `restore`, as a commit on `branch`.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_on(
        &self,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        source: RevisionId,
        base: RevisionId,
        confirm: &str,
        message: Option<String>,
    ) -> Result<Revision> {
        Ok(self
            .restore_recorded(branch, who, path, source, base, confirm, message)
            .await?
            .revision)
    }

    /// Like `restore_on`, with the stranded versions a restored policy file made.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_recorded(
        &self,
        branch: &str,
        who: &Principal,
        path: &RepoPath,
        source: impl Into<RestoreSource> + Send,
        base: RevisionId,
        confirm: &str,
        message: Option<String>,
    ) -> Result<Recorded> {
        self.ensure_writable().await?;
        if let Some(message) = &message {
            validate_message(message)?;
        }
        if self.rules_on(branch).await?.mode_for(path) != Mode::Exclusive {
            return Err(PynError::NotExclusive(path.clone()));
        }
        let expected = format!("{path}@r{base}");
        if confirm != expected {
            return Err(PynError::ConfirmationRequired { expected });
        }
        let (content, file_mode, restored_from, from) = match source.into() {
            RestoreSource::Revision(id) => self.restored_revision(path, id, base).await?,
            RestoreSource::Commit(spec) => self.restored_from_commit(branch, path, &spec).await?,
        };
        check_file_mode(path, file_mode)?;
        self.referenced_size(&content).await?;
        let message = message.unwrap_or_else(|| format!("Restore {from}"));
        let recorded = self
            .commit(
                WritePath::Restore,
                branch,
                who,
                path,
                Write {
                    content,
                    file_mode,
                    restored_from,
                },
                &Base::Revision(Some(base)),
                message,
            )
            .await?;
        self.record(
            who.into(),
            AuditAction::Restore,
            path,
            format!("r{} restored from {from}", recorded.revision.id),
        )
        .await?;
        Ok(recorded)
    }

    /// The content, mode, `restored_from` and name of revision `source` of `path`.
    async fn restored_revision(
        &self,
        path: &RepoPath,
        source: RevisionId,
        base: RevisionId,
    ) -> Result<Restored> {
        let old = self
            .meta
            .get_revision(&self.repo, path, source)
            .await?
            .ok_or_else(|| PynError::RevisionNotFound {
                path: path.clone(),
                revision: source.to_string(),
            })?;
        if old.deleted {
            return Err(PynError::InvalidRequest(format!(
                "r{source} deleted {path}; there is no content to restore"
            )));
        }
        if source == base {
            return Err(PynError::InvalidRequest(format!(
                "r{source} is already the head"
            )));
        }
        Ok((
            old.content,
            old.file_mode,
            Some(source),
            format!("r{source}"),
        ))
    }

    /// Like `restored_revision`, for the file commit `spec` holds; it has a number only if a revision there matches.
    async fn restored_from_commit(
        &self,
        branch: &str,
        path: &RepoPath,
        spec: &str,
    ) -> Result<Restored> {
        let commit = self.base_commit(&base_spec(spec)).await?;
        let hex = commit.to_hex();
        let from = format!("commit {}", hex.get(..10).unwrap_or(&hex));
        let Some((content, file_mode)) = self.file_in(&commit, path).await? else {
            return Err(PynError::InvalidRequest(format!(
                "{path} is not a file in {from}; there is no content to restore"
            )));
        };
        let same = |r: &Revision| !r.deleted && r.content == content && r.file_mode == file_mode;
        if self
            .pointer_on(branch, path)
            .await?
            .as_ref()
            .is_some_and(same)
        {
            return Err(PynError::InvalidRequest(format!(
                "{path} in {from} is already the head"
            )));
        }
        let held = self.pointer_at(Some(&commit), path).await?;
        let number = held.filter(same).map(|r| r.id);
        Ok((content, file_mode, number, from))
    }

    /// The file at `path` in the tree of `commit`.
    async fn file_in(
        &self,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<(ObjectId, FileMode)>> {
        let found = self.meta.get_commit(&self.repo, commit).await?;
        let mut tree = found
            .ok_or_else(|| PynError::CommitNotFound(commit.to_hex()))?
            .tree;
        let mut names = path.as_str().split('/').peekable();
        while let Some(name) = names.next() {
            let (entries, _) = self.load_tree(&tree, &HashMap::new()).await?;
            let Some(entry) = entries.iter().find(|e| e.name == name.as_bytes()) else {
                break;
            };
            if names.peek().is_none() {
                return Ok(entry.mode.is_file().then_some((entry.id, entry.mode)));
            }
            if !entry.mode.is_tree() {
                break;
            }
            tree = entry.id;
        }
        Ok(None)
    }

    pub async fn locks(&self) -> Result<Vec<Lock>> {
        self.meta.list_locks(&self.repo, self.clock.now()).await
    }

    /// Paths with a revision or a live lock, ordered by path, starting after `after`.
    pub async fn files(&self, after: Option<&RepoPath>, limit: usize) -> Result<Vec<FileEntry>> {
        let default = self.default_branch_name().await?;
        self.files_on(&default, after, limit).await
    }

    /// Like `files`, with each path's revision as of the head of `branch`.
    pub async fn files_on(
        &self,
        branch: &str,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        let at = self.branch_at(branch).await?;
        self.files_at(&at, after, limit).await
    }

    /// Like `files`, as of `at`; live locks are listed at a branch only.
    pub async fn files_at(
        &self,
        at: &ReadAt,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<FileEntry>> {
        let now = self.clock.now();
        let rules = self.rules_for(at).await?;
        let mut entries: BTreeMap<RepoPath, FileEntry> = BTreeMap::new();
        for file in self
            .heads_page(at.commit.as_ref(), None, after, limit)
            .await?
        {
            let mode = rules.mode_for(&file.path);
            let revision = file.number();
            entries.insert(
                file.path.clone(),
                FileEntry {
                    path: file.path,
                    mode,
                    revision,
                    content: Some(file.content),
                    file_mode: file.file_mode,
                    lock: None,
                },
            );
        }
        for lock in self.locks_at(at, now).await? {
            let path = lock.path.clone();
            let mode = rules.mode_for(&path);
            entries
                .entry(path.clone())
                .or_insert_with(|| FileEntry {
                    path,
                    mode,
                    revision: None,
                    content: None,
                    file_mode: FileMode::Regular,
                    lock: None,
                })
                .lock = Some(lock);
        }
        Ok(entries
            .into_values()
            .filter(|e| after.is_none_or(|a| &e.path > a))
            .take(limit)
            .collect())
    }

    /// The children of `dir` (the root when `None`): folders first, then files, each by name. A folder's mode is
    /// `Mixed` unless every file under it has the same mode. The heads are read a page at a time and folded into the
    /// children, so memory follows the children; one listing reads at most `TREE_MAX_PATHS` heads.
    pub async fn tree(&self, dir: Option<&RepoPath>) -> Result<Vec<TreeEntry>> {
        let default = self.default_branch_name().await?;
        self.tree_on(&default, dir).await
    }

    /// Like `tree`, as of the head of `branch`.
    pub async fn tree_on(&self, branch: &str, dir: Option<&RepoPath>) -> Result<Vec<TreeEntry>> {
        self.tree_bounded(branch, dir, TREE_PAGE, TREE_MAX_PATHS)
            .await
    }

    /// Like `tree`, as of `at`; live locks are shown at a branch only.
    pub async fn tree_at(&self, at: &ReadAt, dir: Option<&RepoPath>) -> Result<Vec<TreeEntry>> {
        self.tree_bounded_at(at, dir, TREE_PAGE, TREE_MAX_PATHS)
            .await
    }

    /// Like `tree_on`, reading heads `page` at a time and refusing a folder of more than `max` files.
    pub async fn tree_bounded(
        &self,
        branch: &str,
        dir: Option<&RepoPath>,
        page_size: usize,
        max: usize,
    ) -> Result<Vec<TreeEntry>> {
        let at = self.branch_at(branch).await?;
        self.tree_bounded_at(&at, dir, page_size, max).await
    }

    async fn tree_bounded_at(
        &self,
        at: &ReadAt,
        dir: Option<&RepoPath>,
        page_size: usize,
        max: usize,
    ) -> Result<Vec<TreeEntry>> {
        let page_size = page_size.max(1);
        let rules = self.rules_for(at).await?;
        let tip = at.commit.as_ref();
        let prefix = dir.map_or(String::new(), |d| format!("{d}/"));
        let heads_prefix = dir.is_some().then_some(prefix.as_str());
        let live = self.locks_at(at, self.clock.now()).await?;
        let mut locks: BTreeMap<RepoPath, Lock> = BTreeMap::new();
        for lock in live.iter().cloned() {
            if heads_prefix.is_none_or(|p| lock.path.as_str().starts_with(p)) {
                locks.insert(lock.path.clone(), lock);
            }
        }
        let mut children: BTreeMap<(EntryKind, String), TreeEntry> = BTreeMap::new();
        let mut fold = |path: &RepoPath,
                        file_mode: Option<FileMode>,
                        rev: Option<Revision>,
                        lock: Option<Lock>|
         -> Result<()> {
            let Some(rest) = path.as_str().strip_prefix(&prefix) else {
                return Ok(());
            };
            let (kind, name) = match rest.split_once('/') {
                Some((first, _)) => (EntryKind::Folder, first),
                None => (EntryKind::File, rest),
            };
            let mode = rules.mode_for(path);
            match children.entry((kind, name.to_string())) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    let child = RepoPath::from_stored(format!("{prefix}{name}"))?;
                    let folder = kind == EntryKind::Folder;
                    v.insert(TreeEntry {
                        name: name.to_string(),
                        path: child,
                        kind,
                        mode: mode.into(),
                        file_mode: file_mode.filter(|_| !folder),
                        last_change: rev,
                        last_commit: None,
                        locked_count: folder.then(|| u64::from(lock.is_some())),
                        lock: if folder { None } else { lock },
                    });
                }
                std::collections::btree_map::Entry::Occupied(mut o) => {
                    let entry = o.get_mut();
                    entry.mode = entry.mode.merge(mode);
                    if lock.is_some()
                        && let Some(n) = entry.locked_count.as_mut()
                    {
                        *n += 1;
                    }
                    if let Some(rev) = rev
                        && entry
                            .last_change
                            .as_ref()
                            .is_none_or(|c| rev.created_at > c.created_at)
                    {
                        entry.last_change = Some(rev);
                    }
                }
            }
            Ok(())
        };
        let mut after: Option<RepoPath> = None;
        let mut read = 0;
        loop {
            let page = self
                .heads_page(tip, heads_prefix, after.as_ref(), page_size)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            read += page.len();
            if read > max {
                return Err(PynError::InvalidRequest(format!(
                    "a listing reads at most {max} files; list a folder below this one"
                )));
            }
            let full = page.len() == page_size;
            for file in page {
                let lock = locks.remove(&file.path);
                fold(&file.path, Some(file.file_mode), file.revision, lock)?;
            }
            if !full {
                break;
            }
        }
        for (path, lock) in std::mem::take(&mut locks) {
            fold(&path, None, None, Some(lock))?;
        }
        // A folder holding nothing but submodules has no file to fold it from.
        let held = match tip {
            Some(tip) => self.folder_entries(tip, dir).await?,
            None => None,
        };
        let mut links = false;
        for e in held.iter().flatten() {
            let Ok(name) = std::str::from_utf8(&e.name) else {
                continue;
            };
            links |= e.mode == FileMode::Gitlink;
            if e.mode.is_tree() {
                let child = children.entry((EntryKind::Folder, name.to_string()));
                if let std::collections::btree_map::Entry::Vacant(v) = child {
                    v.insert(TreeEntry {
                        name: name.to_string(),
                        path: RepoPath::from_stored(format!("{prefix}{name}"))?,
                        kind: EntryKind::Folder,
                        mode: EntryMode::Shared,
                        file_mode: None,
                        last_change: None,
                        last_commit: None,
                        lock: None,
                        locked_count: Some(0),
                    });
                }
            }
        }
        if children.is_empty()
            && !links
            && let Some(dir) = dir
        {
            let held = match tip {
                Some(tip) => self.head_file(tip, dir).await?.is_some(),
                None => false,
            };
            let is_file = held || live.iter().any(|l| &l.path == dir);
            return Err(if is_file {
                PynError::InvalidRequest(format!("{dir} is a file, not a folder"))
            } else {
                PynError::PathNotFound(dir.to_string())
            });
        }
        if let Some(tip) = tip {
            let changed = self.meta.last_changes(&self.repo, tip, dir).await?;
            for ((kind, name), entry) in &mut children {
                let key = (name.clone(), *kind == EntryKind::Folder);
                entry.last_commit = changed.get(&key).copied();
            }
        }
        Ok(children.into_values().collect())
    }

    /// The entries of the folder `dir` in `commit`'s tree; `None` when it holds no such folder.
    async fn folder_entries(
        &self,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> Result<Option<Vec<pyn_object::TreeEntry>>> {
        let id = match dir {
            Some(dir) => match self.entry_at(commit, dir.as_str()).await? {
                Some((id, mode)) if mode.is_tree() => Some(id),
                _ => None,
            },
            None => {
                let found = self.meta.get_commit(&self.repo, commit).await?;
                found.map(|c| c.tree)
            }
        };
        let Some(id) = id else { return Ok(None) };
        let body = self.tree_body(&id).await?;
        let entries = parse_tree(self.algorithm(), &body)
            .map_err(|e| PynError::HistoryCorrupt(format!("tree {id} cannot be read: {e}")))?;
        Ok(Some(entries))
    }

    /// The submodules directly in `dir` (the root when `None`) as of `at`, by name.
    pub async fn tree_links(
        &self,
        at: &ReadAt,
        dir: Option<&RepoPath>,
    ) -> Result<Vec<SubmoduleEntry>> {
        let Some(tip) = at.commit.as_ref() else {
            return Ok(Vec::new());
        };
        let prefix = dir.map_or(String::new(), |d| format!("{d}/"));
        let mut out = Vec::new();
        for e in self.folder_entries(tip, dir).await?.into_iter().flatten() {
            if e.mode != FileMode::Gitlink {
                continue;
            }
            let Ok(name) = String::from_utf8(e.name) else {
                continue;
            };
            out.push(SubmoduleEntry {
                path: RepoPath::from_stored(format!("{prefix}{name}"))?,
                name,
                commit: e.id,
                last_commit: None,
            });
        }
        if !out.is_empty() {
            let changed = self.meta.last_changes(&self.repo, tip, dir).await?;
            for link in &mut out {
                link.last_commit = changed.get(&(link.name.clone(), false)).copied();
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Counts, live locks and the newest `activity_limit` file and lock events. The counts are stored per commit.
    pub async fn summary(&self, activity_limit: usize) -> Result<RepoSummary> {
        self.summary_on(None, activity_limit).await
    }

    /// `summary` with the file counts and time of `branch` (the default branch when `None`); locks and activity stay
    /// repository-wide. `BranchNotFound` for an unknown branch.
    pub async fn summary_on(
        &self,
        branch: Option<&str>,
        activity_limit: usize,
    ) -> Result<RepoSummary> {
        let at = self.read_at(branch, None).await?;
        self.summary_at(&at, activity_limit).await
    }

    /// `summary` with the file counts and time of `at`; locks and activity stay repository-wide.
    pub async fn summary_at(&self, at: &ReadAt, activity_limit: usize) -> Result<RepoSummary> {
        let mut counts = HeadCounts::default();
        if let Some(head) = at.commit {
            counts = self.meta.head_counts(&self.repo, &head).await?;
            counts.exclusive_files = self.live_exclusive(&head, &counts).await?;
        }
        let mut locks = self.meta.list_locks(&self.repo, self.clock.now()).await?;
        locks.sort_by(|a, b| a.path.cmp(&b.path));
        let scope = AuditScope::Repo(self.repo.clone());
        let query = AuditQuery {
            actions: ACTIVITY_ACTIONS.to_vec(),
            limit: activity_limit,
            ..AuditQuery::default()
        };
        let activity = check_events(&scope, self.audit.list(&scope, &query).await?)?;
        Ok(RepoSummary {
            default_branch: self.default_branch_name().await?,
            branch_count: crate::types::count_u32(self.branches().await?.len()),
            files: counts.files,
            exclusive_files: counts.exclusive_files,
            shared_files: counts.files - counts.exclusive_files,
            updated_at: counts.updated_at,
            locks,
            activity,
        })
    }

    /// Bytes per language at the head of the default branch, largest first; computed once per head.
    pub async fn languages(&self) -> Result<Arc<Vec<LanguageShare>>> {
        let Some(head) = self.default_head().await? else {
            return Ok(Arc::default());
        };
        if let Some((at, shares)) = &*self.languages.locked()
            && *at == head
        {
            return Ok(shares.clone());
        }
        let (mut files, mut after) = (Vec::new(), None);
        while files.len() < LANGUAGE_MAX_PATHS {
            let page = self
                .tree_files(&head, None, after.as_ref(), SUMMARY_PAGE)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            files.extend(
                page.into_iter()
                    .filter(|r| crate::languages::language_of(r.path.as_str()).is_some())
                    .map(|r| (r.path, r.content)),
            );
        }
        files.truncate(LANGUAGE_MAX_PATHS);
        let ids: Vec<ObjectId> = files.iter().map(|(_, c)| *c).collect();
        let sizes = self.meta.content_sizes(&self.repo, &ids).await?;
        let shares =
            Arc::new(crate::languages::breakdown(files.iter().map(|(p, c)| {
                (p.as_str(), sizes.get(c).copied().unwrap_or_default())
            })));
        *self.languages.locked() = Some((head, shares.clone()));
        Ok(shares)
    }

    /// Paths in `head`'s snapshot the current rules make exclusive. The stored count follows recorded modes, which a policy
    /// change to shared leaves behind, so it is re-counted (once per head and policy) when it is not already zero.
    async fn live_exclusive(&self, head: &ObjectId, counts: &HeadCounts) -> Result<u64> {
        if counts.exclusive_files == 0 || counts.files > SUMMARY_LIVE_MAX_FILES {
            return Ok(counts.exclusive_files);
        }
        let policy = self.applied_commit();
        if let Some(c) = self.live_exclusive.locked().get(head)
            && c.policy == policy
        {
            return Ok(c.exclusive);
        }
        let (mut exclusive, mut after) = (0, None);
        loop {
            let page = self
                .tree_files(head, None, after.as_ref(), SUMMARY_PAGE)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            exclusive += page
                .iter()
                .filter(|r| self.mode_for(&r.path) == Mode::Exclusive)
                .count() as u64;
        }
        let mut cache = self.live_exclusive.locked();
        if cache.len() >= LIVE_COUNT_HEADS {
            cache.clear();
        }
        cache.insert(*head, LiveCount { policy, exclusive });
        Ok(exclusive)
    }

    /// A revision and its content; the head of the default branch when `revision` is `None`.
    pub async fn read(
        &self,
        path: &RepoPath,
        revision: Option<RevisionId>,
    ) -> Result<(HeadFile, Vec<u8>)> {
        let default = self.default_branch_name().await?;
        self.read_on(&default, path, revision).await
    }

    /// Like `read`, taking the path's revision at the head of `branch` when `revision` is `None`.
    pub async fn read_on(
        &self,
        branch: &str,
        path: &RepoPath,
        revision: Option<RevisionId>,
    ) -> Result<(HeadFile, Vec<u8>)> {
        let tip = match revision {
            Some(_) => None,
            None => self.head_of(branch).await?,
        };
        let file = self.find_file(tip.as_ref(), path, revision).await?;
        let bytes = self
            .objects
            .get(&file.content)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(file.content.to_string()))?;
        Ok((file, bytes))
    }

    /// The file revision `revision` of `path` holds, or the file at `tip` when `None`.
    async fn find_file(
        &self,
        tip: Option<&ObjectId>,
        path: &RepoPath,
        revision: Option<RevisionId>,
    ) -> Result<HeadFile> {
        let found = match (revision, tip) {
            (Some(id), _) => {
                let found = self.meta.get_revision(&self.repo, path, id).await?;
                found.iter().try_for_each(Revision::verify)?;
                found.filter(|r| !r.deleted).map(|r| HeadFile {
                    path: path.clone(),
                    content: r.content,
                    file_mode: r.file_mode,
                    revision: Some(r),
                })
            }
            (None, Some(tip)) => self.head_file(tip, path).await?,
            (None, None) => None,
        };
        found.ok_or_else(|| PynError::RevisionNotFound {
            path: path.clone(),
            revision: revision.map_or("(head)".to_string(), |r| r.to_string()),
        })
    }

    /// Like `read`, but streams the content, or the byte `range` of it.
    pub async fn read_stream(
        &self,
        path: &RepoPath,
        revision: Option<RevisionId>,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<(HeadFile, crate::ObjectRead)> {
        let default = self.default_branch_name().await?;
        self.read_stream_on(&default, path, revision, range).await
    }

    /// A blob by id, or the byte `range` of it, if a commit of this repository names it.
    pub async fn read_blob(
        &self,
        id: &ObjectId,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<crate::ObjectRead> {
        if !self.meta.has_content(&self.repo, id).await? {
            return Err(PynError::ObjectNotFound(id.to_string()));
        }
        self.objects
            .read(id, range)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(id.to_string()))
    }

    /// Like `read_stream`, taking the path's revision at the head of `branch` when `revision` is `None`.
    pub async fn read_stream_on(
        &self,
        branch: &str,
        path: &RepoPath,
        revision: Option<RevisionId>,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<(HeadFile, crate::ObjectRead)> {
        let at = self.branch_at(branch).await?;
        self.read_stream_at(&at, path, revision, range).await
    }

    /// Like `read_stream`, taking the path's revision at `at` when `revision` is `None`.
    pub async fn read_stream_at(
        &self,
        at: &ReadAt,
        path: &RepoPath,
        revision: Option<RevisionId>,
        range: Option<std::ops::Range<u64>>,
    ) -> Result<(HeadFile, crate::ObjectRead)> {
        let file = self.find_file(at.commit.as_ref(), path, revision).await?;
        let read = self
            .objects
            .read(&file.content, range)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(file.content.to_string()))?;
        Ok((file, read))
    }

    /// The path's revision at the head of `branch`, checked against its hash; `None` once it is deleted there.
    pub async fn revision_on(&self, branch: &str, path: &RepoPath) -> Result<Option<Revision>> {
        Ok(self.pointer_on(branch, path).await?.filter(|r| !r.deleted))
    }

    /// The branch's pointer for the path, a deletion revision included.
    async fn pointer_on(&self, branch: &str, path: &RepoPath) -> Result<Option<Revision>> {
        let tip = self.head_of(branch).await?;
        self.pointer_at(tip.as_ref(), path).await
    }

    /// The path's revision at `tip`, a deletion included, checked against its hash.
    async fn pointer_at(
        &self,
        tip: Option<&ObjectId>,
        path: &RepoPath,
    ) -> Result<Option<Revision>> {
        let Some(tip) = tip else {
            return Ok(None);
        };
        let rev = self.meta.revision_at(&self.repo, tip, path).await?;
        rev.iter().try_for_each(Revision::verify)?;
        Ok(rev)
    }

    /// The content and mode `tip`'s tree has at the path.
    async fn tree_file(
        &self,
        tip: Option<&ObjectId>,
        path: &RepoPath,
    ) -> Result<Option<(ObjectId, FileMode)>> {
        let Some(tip) = tip else {
            return Ok(None);
        };
        let file = self.head_file(tip, path).await?;
        Ok(file.map(|f| (f.content, f.file_mode)))
    }

    /// A caller that sees no file has no base, but the branch's pointer is the deletion that removed it: that is its base.
    async fn effective_base(
        &self,
        branch: &str,
        path: &RepoPath,
        base: Option<RevisionId>,
    ) -> Result<Option<RevisionId>> {
        if base.is_some() {
            return Ok(base);
        }
        Ok(self
            .pointer_on(branch, path)
            .await?
            .filter(|r| r.deleted)
            .map(|r| r.id))
    }

    async fn base_commit(&self, spec: &str) -> Result<ObjectId> {
        if spec.is_empty() || !spec.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PynError::InvalidRequest(format!(
                "base_commit {spec:?} is not a commit id"
            )));
        }
        self.resolve_commit(spec).await
    }

    /// `seen` for a commit base of a changeset: the first path naming a commit reads it for all of them into `read`.
    async fn seen_among(
        &self,
        path: &RepoPath,
        spec: &str,
        bases: &BTreeMap<String, Vec<RepoPath>>,
        read: &mut HashMap<String, Read>,
    ) -> Result<Seen> {
        let spec = base_spec(spec);
        if !read.contains_key(&spec) {
            let commit = self.base_commit(&spec).await?;
            let paths = bases.get(&spec).map_or(&[][..], Vec::as_slice);
            read.insert(spec.clone(), self.read_base(&commit, paths).await?);
        }
        let found = read
            .get_mut(&spec)
            .ok_or_else(|| PynError::Storage(format!("base {spec} was not read")))?;
        Ok(found.take(path))
    }

    async fn read_base(&self, commit: &ObjectId, paths: &[RepoPath]) -> Result<Read> {
        let pointers = self.meta.revisions_at(&self.repo, commit, paths).await?;
        pointers.iter().try_for_each(Revision::verify)?;
        let files = self.tree_files_at(commit, paths).await?;
        Ok(Read {
            pointers: pointers.into_iter().map(|r| (r.path.clone(), r)).collect(),
            files: files
                .into_iter()
                .map(|f| (f.path, (f.content, f.file_mode)))
                .collect(),
        })
    }

    async fn seen(&self, path: &RepoPath, base: &Base) -> Result<Seen> {
        Ok(match base {
            Base::Revision(revision) => Seen::Revision(*revision),
            Base::Commit(spec) => {
                let commit = self.base_commit(&base_spec(spec)).await?;
                let mut read = self.read_base(&commit, std::slice::from_ref(path)).await?;
                read.take(path)
            }
        })
    }

    /// A shared path is compared by content, also when the base is a number; an exclusive one by revision and content.
    async fn expected_head(
        &self,
        branch: &str,
        path: &RepoPath,
        mode: Mode,
        seen: Seen,
    ) -> Result<ExpectedHead> {
        if mode == Mode::Shared {
            let at = match seen {
                Seen::At { file, pointer } => {
                    return Ok(ExpectedHead::Content {
                        revision: pointer.map(|r| r.id),
                        file,
                    });
                }
                Seen::Revision(None) => None,
                Seen::Revision(Some(id)) => {
                    match self.meta.get_revision(&self.repo, path, id).await? {
                        Some(r) => {
                            r.verify()?;
                            Some(r)
                        }
                        // No pointer can equal a number the path never had.
                        None => return Ok(ExpectedHead::Revision(Some(id))),
                    }
                }
            };
            return Ok(ExpectedHead::Content {
                revision: at.as_ref().map(|r| r.id),
                file: at.filter(|r| !r.deleted).map(|r| (r.content, r.file_mode)),
            });
        }
        let (base, file) = match seen {
            Seen::At { file, pointer } => {
                let base = pointer.map(|r| r.id);
                (self.effective_base(branch, path, base).await?, file)
            }
            Seen::Revision(base) => {
                let base = self.effective_base(branch, path, base).await?;
                let at = match base {
                    Some(id) => match self.meta.get_revision(&self.repo, path, id).await? {
                        Some(r) => {
                            r.verify()?;
                            Some(r)
                        }
                        None => return Ok(ExpectedHead::Revision(base)),
                    },
                    None => None,
                };
                let file = at.filter(|r| !r.deleted);
                (base, file.map(|r| (r.content, r.file_mode)))
            }
        };
        let base = self.raised_base(branch, path, base).await?;
        Ok(ExpectedHead::Exact {
            revision: base,
            file,
        })
    }

    /// The branch's pointer where `base` is an older revision of its history and the branch has shown only that
    /// version since, else `base` (decision #2784).
    async fn raised_base(
        &self,
        branch: &str,
        path: &RepoPath,
        base: Option<RevisionId>,
    ) -> Result<Option<RevisionId>> {
        let Some(old) = base else { return Ok(base) };
        let Some(head) = self.pointer_on(branch, path).await? else {
            return Ok(base);
        };
        if old >= head.id {
            return Ok(base);
        }
        let Some(seen) = self.meta.get_revision(&self.repo, path, old).await? else {
            return Ok(base);
        };
        seen.verify()?;
        let version = |r: &Revision| (r.content, r.file_mode, r.deleted);
        let Some(tip) = self.head_of(branch).await? else {
            return Ok(base);
        };
        if version(&seen) != version(&head)
            || !self
                .meta
                .is_ancestor(&self.repo, &seen.commit, &tip)
                .await?
            || !self.showed_only(&tip, &seen, version(&head)).await?
        {
            return Ok(base);
        }
        Ok(Some(head.id))
    }

    /// Whether every commit under `tip` stored since `seen` was made shows the path at `version`: by the pointers
    /// each records, and for a merge by what it holds, which may be its first parent's.
    async fn showed_only(
        &self,
        tip: &ObjectId,
        seen: &Revision,
        version: (ObjectId, FileMode, bool),
    ) -> Result<bool> {
        let since = self.meta.missing_commits(
            &self.repo,
            std::slice::from_ref(tip),
            std::slice::from_ref(&seen.commit),
            Some(&seen.commit),
            BASE_WALK,
            BASE_WALK,
        );
        let since = match since.await {
            Ok(since) => since,
            Err(PynError::InvalidRequest(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let ids: Vec<ObjectId> = since.iter().map(|c| c.id).collect();
        let path = &seen.path;
        let mut shown = HashSet::new();
        for id in self.meta.pointed_among(&self.repo, path, &ids).await? {
            if id == RevisionId::NONE {
                return Ok(false);
            }
            shown.insert(id);
        }
        for merge in since.iter().filter(|c| c.parents.len() > 1) {
            match self.pointer_at(Some(&merge.id), path).await? {
                Some(r) => shown.insert(r.id),
                None => return Ok(false),
            };
        }
        for id in shown {
            let Some(r) = self.meta.get_revision(&self.repo, path, id).await? else {
                return Ok(false);
            };
            r.verify()?;
            if (r.content, r.file_mode, r.deleted) != version {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Every file at `tip`, ordered by path.
    async fn heads_page(
        &self,
        tip: Option<&ObjectId>,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<HeadFile>> {
        match tip {
            Some(tip) => self.head_files(tip, prefix, after, limit).await,
            None => Ok(Vec::new()),
        }
    }

    /// The live locks a read at `at` shows: all of them at a branch, none at a tag or a commit.
    async fn locks_at(&self, at: &ReadAt, now: DateTime<Utc>) -> Result<Vec<Lock>> {
        if !at.is_branch() {
            return Ok(Vec::new());
        }
        self.meta.list_locks(&self.repo, now).await
    }

    pub async fn head(&self, path: &RepoPath) -> Result<Option<Revision>> {
        let head = self.meta.head_revision(&self.repo, path).await?;
        head.iter().try_for_each(Revision::verify)?;
        Ok(head)
    }

    /// A path's revisions on every branch, oldest first, after checking each hash and the links between them.
    pub async fn history(&self, path: &RepoPath) -> Result<Vec<Revision>> {
        let revisions = self.meta.history(&self.repo, path, None).await?;
        if let Some((id, kind)) = verify_revisions(&revisions).first() {
            return Err(PynError::HistoryCorrupt(format!(
                "{path}@r{id}: {}",
                kind.as_str()
            )));
        }
        Ok(revisions)
    }

    /// The part of a path's history that `branch` contains, oldest first, read page by page.
    pub async fn history_on(&self, branch: &str, path: &RepoPath) -> Result<Vec<Revision>> {
        let mut all = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .history_page_on(branch, path, after, Some(HISTORY_MAX_LIMIT))
                .await?;
            all.extend(page.revisions);
            after = page.next;
            if after.is_none() {
                return Ok(all);
            }
        }
    }

    /// One page of a path's revisions on `branch`, oldest first, numbered above `after`; each is checked against its
    /// hash, its predecessor and its base. `limit` defaults to 50 and is capped at 200.
    pub async fn history_page_on(
        &self,
        branch: &str,
        path: &RepoPath,
        after: Option<RevisionId>,
        limit: Option<usize>,
    ) -> Result<PathHistoryPage> {
        let at = self.branch_at(branch).await?;
        self.history_page_at(&at, path, PathSeek::After(after), limit)
            .await
    }

    /// Like `history_page_on`, for the history `at` contains and in either direction.
    pub async fn history_page_at(
        &self,
        at: &ReadAt,
        path: &RepoPath,
        seek: PathSeek,
        limit: Option<usize>,
    ) -> Result<PathHistoryPage> {
        let limit = limit
            .unwrap_or(HISTORY_DEFAULT_LIMIT)
            .clamp(1, HISTORY_MAX_LIMIT);
        let Some(tip) = at.commit else {
            return Ok(PathHistoryPage {
                revisions: Vec::new(),
                next: None,
            });
        };
        let mut revisions = self
            .meta
            .history_page(&self.repo, path, Some(&tip), seek, limit + 1)
            .await?;
        let next = (revisions.len() > limit)
            .then(|| {
                revisions.truncate(limit);
                revisions.last().map(|r| r.id)
            })
            .flatten();
        let newest_first = matches!(seek, PathSeek::Before(_));
        // the check reads a run oldest first
        if newest_first {
            revisions.reverse();
        }
        if let Some((id, kind)) = self.run_breaks(path, &revisions).await?.first() {
            return Err(PynError::HistoryCorrupt(format!(
                "{path}@r{id}: {}",
                kind.as_str()
            )));
        }
        if newest_first {
            revisions.reverse();
        }
        Ok(PathHistoryPage { revisions, next })
    }

    /// Breaks in `run`, revisions of one path oldest first that need not be consecutive: each is checked against the
    /// next lower revision, read from the store when it may not be in `run`, and against its base.
    async fn run_breaks(
        &self,
        path: &RepoPath,
        run: &[Revision],
    ) -> Result<Vec<(RevisionId, BreakKind)>> {
        let mut breaks = Vec::new();
        for (i, r) in run.iter().enumerate() {
            let pred = i
                .checked_sub(1)
                .and_then(|j| run.get(j))
                .filter(|p| p.id.0 + 1 == r.id.0);
            let fetched;
            let pred = match pred {
                Some(p) => Some(p),
                None if r.id.0 > 1 => {
                    let below = PathSeek::Before(Some(r.id));
                    fetched = self
                        .meta
                        .history_page(&self.repo, path, None, below, 1)
                        .await?;
                    fetched.first()
                }
                None => None,
            };
            breaks.extend(revision_breaks(r, pred).into_iter().map(|k| (r.id, k)));
            if let Some(base) = r.base {
                let known = base < r.id
                    && (run.iter().any(|o| o.id == base)
                        || self
                            .meta
                            .get_revision(&self.repo, path, base)
                            .await?
                            .is_some());
                if !known {
                    breaks.push((r.id, BreakKind::Base));
                }
            }
        }
        Ok(breaks)
    }

    /// The head of the default branch; `None` for a repository with no commits.
    pub async fn head_commit(&self) -> Result<Option<ObjectId>> {
        self.default_head().await
    }

    async fn default_head(&self) -> Result<Option<ObjectId>> {
        Ok(self.default_branch().await?.head)
    }

    /// The repository's default branch; a repository written to without being registered has an empty `main`.
    pub async fn default_branch(&self) -> Result<Branch> {
        let stored = self.meta.default_branch(&self.repo).await?;
        Ok(stored.unwrap_or_else(|| self.empty_default()))
    }

    pub async fn default_branch_name(&self) -> Result<String> {
        Ok(self.default_branch().await?.name)
    }

    /// `branch` when it names one, else the default branch's name.
    pub async fn branch_or_default(&self, branch: Option<&str>) -> Result<String> {
        match branch {
            Some(name) => Ok(name.to_string()),
            None => self.default_branch_name().await,
        }
    }

    /// Refuses making `to` the default branch when any branch would read another policy for it; returns the heads
    /// checked, which the store holds the change to. A repository with no commits may take any name.
    pub(crate) async fn check_default_change(&self, to: &str) -> Result<Vec<ObjectId>> {
        validate_branch_name(to)?;
        let all = self.branches().await?;
        let checked: Vec<ObjectId> = all.iter().filter_map(|b| b.head).collect();
        let Some(from) = all.iter().find(|b| b.default) else {
            return Err(PynError::BranchNotFound(to.to_string()));
        };
        let Some(target) = all.iter().find(|b| b.name == to) else {
            if from.head.is_none() && all.len() == 1 {
                return Ok(checked);
            }
            return Err(PynError::BranchNotFound(to.to_string()));
        };
        let refuse = |stale: Option<String>| PynError::DefaultBranchPolicy {
            target: to.to_string(),
            current: from.name.clone(),
            stale,
        };
        let pointer = |head: Option<ObjectId>| async move {
            match head {
                Some(head) => self.meta.policy_pointer(&self.repo, &head).await,
                None => Ok(None),
            }
        };
        let current = pointer(from.head).await?;
        if pointer(target.head).await? != current {
            return Err(refuse(None));
        }
        let (Some(old), Some(new)) = (from.head, target.head) else {
            return Ok(checked);
        };
        for branch in &all {
            let Some(head) = branch.head else { continue };
            if pointer(Some(head)).await? == current {
                continue;
            }
            let before = self.policy_revision_under(&head, &old).await?;
            let after = self.policy_revision_under(&head, &new).await?;
            let file = |r: Option<Revision>| r.filter(|r| !r.deleted).map(|r| r.content);
            if file(before) != file(after) {
                return Err(refuse(Some(branch.name.clone())));
            }
        }
        Ok(checked)
    }

    /// The head of `branch`; `BranchNotFound` unless it is the default branch, which exists from the start.
    pub async fn head_of(&self, branch: &str) -> Result<Option<ObjectId>> {
        Ok(self.branch(branch).await?.head)
    }

    /// A read at the head of `branch`; `BranchNotFound` for an unknown one.
    pub async fn branch_at(&self, branch: &str) -> Result<ReadAt> {
        Ok(ReadAt {
            kind: RefKind::Branch,
            name: branch.to_string(),
            commit: self.head_of(branch).await?,
        })
    }

    /// What `spec` names: a branch, else a tag, else a commit id or unique abbreviation. `RefNotFound` when none
    /// matches; an abbreviation of several commits stays `AmbiguousCommit`.
    pub async fn resolve_read(&self, spec: &str) -> Result<ReadAt> {
        let at = |kind, name: &str, commit| ReadAt {
            kind,
            name: name.to_string(),
            commit,
        };
        if let Some(b) = self.meta.get_branch(&self.repo, spec).await? {
            return Ok(at(RefKind::Branch, &b.name, b.head));
        }
        if spec == DEFAULT_BRANCH && self.default_branch().await?.name == spec {
            return Ok(at(RefKind::Branch, spec, None));
        }
        if let Some(t) = self.meta.get_tag(&self.repo, spec).await? {
            return Ok(at(RefKind::Tag, &t.name, Some(t.commit)));
        }
        match self.resolve_commit(spec).await {
            Ok(id) => Ok(at(RefKind::Commit, &id.to_hex(), Some(id))),
            Err(PynError::CommitNotFound(_)) => Err(PynError::RefNotFound(spec.to_string())),
            Err(e) => Err(e),
        }
    }

    /// The target of a read: `reference` when given, else `branch`, else the default branch.
    pub async fn read_at(&self, branch: Option<&str>, reference: Option<&str>) -> Result<ReadAt> {
        match (branch, reference) {
            (Some(_), Some(_)) => Err(PynError::InvalidRequest(
                "branch and ref exclude each other".into(),
            )),
            (None, Some(spec)) => self.resolve_read(spec).await,
            (branch, None) => self.branch_at(&self.branch_or_default(branch).await?).await,
        }
    }

    /// The committed time of the branch's head commit; `None` for a branch with no commits.
    pub async fn branch_updated_at(&self, branch: &Branch) -> Result<Option<DateTime<Utc>>> {
        let Some(head) = &branch.head else {
            return Ok(None);
        };
        let commit = self.meta.get_commit(&self.repo, head).await?;
        Ok(commit.map(|c| c.created_at))
    }

    /// The committed time of a commit; `None` when the commit is not known.
    pub async fn commit_time(&self, id: &ObjectId) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .meta
            .get_commit(&self.repo, id)
            .await?
            .map(|c| c.created_at))
    }

    /// A branch by name. The default branch always exists, empty until its first commit.
    pub async fn branch(&self, name: &str) -> Result<Branch> {
        if let Some(found) = self.meta.get_branch(&self.repo, name).await? {
            return Ok(found);
        }
        let default = self.default_branch().await?;
        match default.name == name {
            true => Ok(default),
            false => Err(PynError::BranchNotFound(name.to_string())),
        }
    }

    fn empty_default(&self) -> Branch {
        Branch {
            name: DEFAULT_BRANCH.to_string(),
            head: None,
            default: true,
            created_at: self.clock.now(),
            created_by: UserId::new(""),
        }
    }

    /// The branches, the default one first, then by name.
    pub async fn branches(&self) -> Result<Vec<Branch>> {
        let mut all = self.meta.list_branches(&self.repo).await?;
        if !all.iter().any(|b| b.default) {
            all.insert(0, self.empty_default());
        }
        Ok(all)
    }

    /// Makes `name` at `start`: a branch name, a commit id or abbreviation, or the default branch's head if `None`.
    pub async fn create_branch(
        &self,
        who: &Principal,
        name: &str,
        start: Option<&str>,
    ) -> Result<Branch> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        validate_branch_name(name)?;
        if self
            .branches()
            .await?
            .iter()
            .any(|b| conflicts(&b.name, name))
        {
            return Err(PynError::BranchExists(name.to_string()));
        }
        let at = self.start_point(start).await?.ok_or_else(|| {
            PynError::InvalidRequest("there is no commit to start the branch from yet".into())
        })?;
        let now = self.clock.now();
        let events = self.change_events(Some(who.into()), None, false).await;
        let branch = self
            .meta
            .create_branch(&self.repo, name, &at, &who.user, now, events.as_deref())
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::BranchCreated,
            format!("{name} at {at}"),
        )
        .await?;
        Ok(branch)
    }

    /// The commit a new branch or tag starts at: `spec` is a branch name, a tag name, a commit id or abbreviation, or the
    /// default branch's head if `None`. `None` is returned for a branch with no commit yet.
    async fn start_point(&self, spec: Option<&str>) -> Result<Option<ObjectId>> {
        let Some(spec) = spec else {
            return self.default_head().await;
        };
        if let Some(b) = self.meta.get_branch(&self.repo, spec).await? {
            return Ok(b.head);
        }
        if let Some(t) = self.meta.get_tag(&self.repo, spec).await? {
            return Ok(Some(t.commit));
        }
        Ok(Some(self.resolve_commit(spec).await?))
    }

    /// The tags, by name.
    pub async fn tags(&self) -> Result<Vec<Tag>> {
        self.meta.list_tags(&self.repo).await
    }

    /// The tags by name, each with its commit's time, read in one batch.
    pub async fn tags_with_times(&self) -> Result<Vec<(Tag, Option<DateTime<Utc>>)>> {
        let tags = self.tags().await?;
        let found = self.commit_subjects(tags.iter().map(|t| t.commit)).await?;
        let times: HashMap<_, _> = found.into_iter().map(|c| (c.id, c.created_at)).collect();
        Ok(tags
            .into_iter()
            .map(|t| {
                let at = times.get(&t.commit).copied();
                (t, at)
            })
            .collect())
    }

    /// A tag by name.
    pub async fn tag(&self, name: &str) -> Result<Tag> {
        self.meta
            .get_tag(&self.repo, name)
            .await?
            .ok_or_else(|| PynError::TagNotFound(name.to_string()))
    }

    /// Makes the tag `name` at `target` (a branch, tag, commit id or abbreviation; the default branch's head if `None`).
    /// The name must be unused and not a folder of another tag's name; only `move_tag` moves one.
    pub async fn create_tag(
        &self,
        who: &Principal,
        name: &str,
        target: Option<&str>,
        message: Option<&str>,
    ) -> Result<Tag> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        validate_tag_name(name)?;
        if self.tags().await?.iter().any(|t| conflicts(&t.name, name)) {
            return Err(PynError::TagExists(name.to_string()));
        }
        let at = self
            .start_point(target)
            .await?
            .ok_or_else(|| PynError::InvalidRequest("there is no commit to tag yet".into()))?;
        let tag = self
            .meta
            .create_tag(&self.repo, name, &at, message, &who.user, self.clock.now())
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::TagCreated,
            format!("{name} at {at}"),
        )
        .await?;
        Ok(tag)
    }

    /// `create_tag` that moves a taken name instead. A move is audited as the old tag deleted and the new one created.
    pub async fn move_tag(
        &self,
        who: &Principal,
        name: &str,
        target: Option<&str>,
        message: Option<&str>,
    ) -> Result<Tag> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        let Some(current) = self.meta.get_tag(&self.repo, name).await? else {
            return self.create_tag(who, name, target, message).await;
        };
        let at = self
            .start_point(target)
            .await?
            .ok_or_else(|| PynError::InvalidRequest("there is no commit to tag yet".into()))?;
        if current.commit == at && current.message.as_deref() == message {
            return Ok(current);
        }
        let now = self.clock.now();
        let old = self
            .meta
            .move_tag(&self.repo, name, &at, message, &who.user, now)
            .await?;
        for (action, commit) in [
            (AuditAction::TagDeleted, old.commit),
            (AuditAction::TagCreated, at),
        ] {
            self.record_repo(who.into(), action, format!("{name} at {commit}"))
                .await?;
        }
        Ok(Tag {
            name: name.to_string(),
            commit: at,
            message: message.map(str::to_string),
            created_at: now,
            created_by: who.user.clone(),
        })
    }

    /// Removes the name; the commit stays.
    pub async fn delete_tag(&self, who: &Principal, name: &str) -> Result<()> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        let tag = self.tag(name).await?;
        self.meta.delete_tag(&self.repo, name).await?;
        self.record_repo(
            who.into(),
            AuditAction::TagDeleted,
            format!("{name} at {}", tag.commit),
        )
        .await
    }

    /// Removes the name. Without `force` the branch must be contained in the default branch, so no commit is lost
    /// from view; the default branch is never deleted.
    pub async fn delete_branch(&self, who: &Principal, name: &str, force: bool) -> Result<()> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        let branch = self.branch(name).await?;
        if branch.default {
            return Err(PynError::InvalidRequest(
                "the default branch cannot be deleted".into(),
            ));
        }
        if !force
            && let (Some(head), Some(tip)) = (branch.head, self.default_head().await?)
            && !self.meta.is_ancestor(&self.repo, &head, &tip).await?
        {
            return Err(PynError::BranchNotMerged(name.to_string()));
        }
        let events = self.change_events(Some(who.into()), None, false).await;
        self.meta
            .delete_branch(&self.repo, name, branch.head.as_ref(), events.as_deref())
            .await?;
        let at = branch.head.map_or_else(String::new, |h| format!(" at {h}"));
        self.record_repo(
            who.into(),
            AuditAction::BranchDeleted,
            format!("{name}{at}"),
        )
        .await
    }

    /// Renames a branch other than the default one.
    pub async fn rename_branch(&self, who: &Principal, from: &str, to: &str) -> Result<Branch> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        validate_branch_name(to)?;
        let events = self.change_events(Some(who.into()), None, false).await;
        let branch = self
            .meta
            .rename_branch(&self.repo, from, to, events.as_deref())
            .await?;
        self.meta
            .pulls()
            .rename_pull_branch(&self.repo, from, to)
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::BranchRenamed,
            format!("{from} to {to}"),
        )
        .await?;
        Ok(branch)
    }

    /// A full commit id, or an unambiguous prefix of at least `MIN_COMMIT_PREFIX` hex digits.
    pub async fn resolve_commit(&self, spec: &str) -> Result<ObjectId> {
        let spec = spec.trim();
        let hex = spec.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !hex || spec.len() < MIN_COMMIT_PREFIX {
            return Err(PynError::CommitNotFound(spec.to_string()));
        }
        let mut found = self.meta.commits_by_prefix(&self.repo, spec, 2).await?;
        match found.len() {
            0 => Err(PynError::CommitNotFound(spec.to_string())),
            1 => Ok(found.remove(0)),
            _ => Err(PynError::AmbiguousCommit(spec.to_string())),
        }
    }

    /// What a listing shows of each commit among `ids`, once per commit, in the order `ids` first names them.
    pub async fn commit_subjects(
        &self,
        ids: impl IntoIterator<Item = ObjectId>,
    ) -> Result<Vec<crate::CommitSubject>> {
        let mut seen = HashSet::new();
        let ids: Vec<ObjectId> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
        let mut found: HashMap<ObjectId, crate::CommitSubject> = self
            .meta
            .commit_subjects(&self.repo, &ids)
            .await?
            .into_iter()
            .map(|c| (c.id, c))
            .collect();
        Ok(ids.into_iter().filter_map(|id| found.remove(&id)).collect())
    }

    /// The whole message of each commit among `ids` without its final newline, once per commit, in the order `ids`
    /// first names them.
    pub async fn commit_messages(
        &self,
        ids: impl IntoIterator<Item = ObjectId>,
    ) -> Result<Vec<(ObjectId, String)>> {
        let mut seen = HashSet::new();
        let ids: Vec<ObjectId> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
        let mut found: HashMap<ObjectId, String> = self
            .meta
            .commit_messages(&self.repo, &ids)
            .await?
            .into_iter()
            .map(|(id, mut message)| {
                if message.ends_with('\n') {
                    message.pop();
                }
                (id, message)
            })
            .collect();
        Ok(ids
            .into_iter()
            .filter_map(|id| found.remove(&id).map(|m| (id, m)))
            .collect())
    }

    pub async fn get_commit(&self, id: &ObjectId) -> Result<Commit> {
        let commit = self
            .meta
            .get_commit(&self.repo, id)
            .await?
            .ok_or_else(|| PynError::CommitNotFound(id.to_string()))?;
        commit.verify()?;
        commit.revisions.iter().try_for_each(Revision::verify)?;
        Ok(commit)
    }

    /// The commits among `ids` that exist, without their revisions, in any order.
    pub async fn commits_by_id(&self, ids: &[ObjectId]) -> Result<Vec<Commit>> {
        let commits = self.meta.commits_by_id(&self.repo, ids).await?;
        commits.iter().try_for_each(Commit::verify)?;
        Ok(commits)
    }

    /// Commits of the default branch newest first; `limit` defaults to 50 and is capped at 200.
    pub async fn commits(
        &self,
        before: Option<&ObjectId>,
        limit: Option<usize>,
    ) -> Result<CommitPage> {
        let default = self.default_branch_name().await?;
        self.commits_on(&default, before, limit).await
    }

    /// The commits `branch` contains, newest first, paged like `commits`.
    pub async fn commits_on(
        &self,
        branch: &str,
        before: Option<&ObjectId>,
        limit: Option<usize>,
    ) -> Result<CommitPage> {
        let Some(tip) = self.head_of(branch).await? else {
            return Ok(CommitPage {
                commits: Vec::new(),
                next: None,
            });
        };
        let limit = limit
            .unwrap_or(HISTORY_DEFAULT_LIMIT)
            .clamp(1, HISTORY_MAX_LIMIT);
        if let Some(b) = before {
            self.get_commit(b).await?;
        }
        let mut commits = self
            .meta
            .commits(&self.repo, Some(&tip), before, limit + 1)
            .await?;
        for c in &commits {
            c.verify()?;
            c.revisions.iter().try_for_each(Revision::verify)?;
        }
        let next = (commits.len() > limit)
            .then(|| {
                commits.truncate(limit);
                commits.last().map(|c| c.id)
            })
            .flatten();
        Ok(CommitPage { commits, next })
    }

    async fn known_commit(&self, id: &ObjectId) -> Result<()> {
        match self.get_commit(id).await {
            Err(PynError::CommitNotFound(c)) => {
                Err(PynError::InvalidRequest(format!("unknown revision {c}")))
            }
            r => r.map(drop),
        }
    }

    /// Newest first, paged like `commits`, keeping the commits `filter` matches among those reachable from `from` (the
    /// tip of `branch` when `None`). Unknown `from`/`exclude` commits are `InvalidRequest`.
    pub async fn commits_filtered(
        &self,
        branch: &str,
        from: Option<&ObjectId>,
        filter: &CommitFilter,
        before: Option<&CommitCursor>,
        limit: Option<usize>,
    ) -> Result<CommitListing> {
        let tip = match from {
            Some(f) => {
                self.known_commit(f).await?;
                Some(*f)
            }
            None => self.head_of(branch).await?,
        };
        if let Some(x) = &filter.exclude {
            self.known_commit(x).await?;
        }
        let Some(tip) = tip else {
            return Ok(CommitListing {
                commits: Vec::new(),
                next: None,
            });
        };
        let limit = limit
            .unwrap_or(HISTORY_DEFAULT_LIMIT)
            .clamp(1, HISTORY_MAX_LIMIT);
        if let Some(CommitCursor::After(b)) = before {
            self.get_commit(b).await?;
        }
        let page = self
            .meta
            .commits_page(&self.repo, Some(&tip), before, filter, limit)
            .await?;
        for c in &page.commits {
            c.verify()?;
            c.revisions.iter().try_for_each(Revision::verify)?;
        }
        Ok(page)
    }

    /// Every path as of `commit` (the head of the default branch when `None`). A path's mode is the one
    /// `.pyn/pyn.toml` gives it at that commit, and its revision is the highest-numbered one made in the commit or an
    /// ancestor.
    pub async fn snapshot(&self, commit: Option<&ObjectId>) -> Result<Snapshot> {
        let id = match commit {
            Some(id) => {
                self.get_commit(id).await?;
                Some(*id)
            }
            None => self.default_head().await?,
        };
        self.snapshot_at(id).await
    }

    /// Like `snapshot`, as of the head of `branch`.
    pub async fn snapshot_on(&self, branch: &str) -> Result<Snapshot> {
        let head = self.head_of(branch).await?;
        self.snapshot_at(head).await
    }

    async fn snapshot_at(&self, id: Option<ObjectId>) -> Result<Snapshot> {
        self.snapshot_page(id, None, usize::MAX).await
    }

    /// Like `snapshot`, for the commit `id` (none for an empty repository): only the first `limit` paths after `after`.
    pub async fn snapshot_page(
        &self,
        id: Option<ObjectId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Snapshot> {
        let Some(id) = id else {
            return Ok(Snapshot {
                commit: None,
                entries: Vec::new(),
            });
        };
        let files = self.head_files(&id, None, after, limit).await?;
        let rules = self.rules_at(Some(&id)).await?;
        let entries = files
            .into_iter()
            .map(|f| SnapshotEntry {
                mode: rules.mode_for(&f.path),
                path: f.path,
                content: f.content,
                file_mode: f.file_mode,
                revision: f.revision,
            })
            .collect();
        Ok(Snapshot {
            commit: Some(id),
            entries,
        })
    }
}

/// The shortest commit abbreviation the server resolves.
pub const MIN_COMMIT_PREFIX: usize = 4;
