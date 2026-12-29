//! The repository registry as a service: who may create, change and delete repositories, and a `RepoService`
//! built on demand for each.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tracing::Instrument as _;

use chrono::{DateTime, Duration, Utc};

use crate::access::{AccountKind, Credential, Identity, OrgRole, Permission, Principal, Role};
use crate::access_service::{AccessService, OwnerLimits};
use crate::audit::{Actor, AuditAction, AuditDetail, AuditScope, AuditStore, NewAuditEvent};
use crate::clock::Clock;
use crate::deletion::{
    AVATAR_GRACE_HOURS, QueuedRemoval, REMOVAL_SETTLE_HOURS, Removal, RemovalSweep, SweepPass,
};
use crate::error::{PynError, Result};
use crate::holder::{AgentCaller, AgentView};
use crate::limit_events::DomainEvent;
use crate::limits::{MAX_LIMIT_VALUE, RepoBreakdown, RepoUsage, StorageCaps, Usage};
use crate::object::ObjectStore;
use crate::object_space::{Area, ObjectBackend, RepoScope, Space};
use crate::paging::{cut, repo_cursor, repo_path_cursor};
use crate::repo::{
    self, DEFAULT_MAX_LOCKS_PER_USER, ForkLimits, RepoAbout, RepoRecord, RepoSettings, RepoUpdate,
    Visibility,
};
use crate::rules::{Mode, POLICY_PATH, Rules, starter_policy};
use crate::service::{
    DEFAULT_LEFTOVER_UPLOAD_BYTES, DEFAULT_UNREFERENCED_UPLOAD_BYTES, LockLimit, RepoService,
    ServiceConfig,
};
use crate::store::MetadataStore;
use crate::sync::Locked;
use crate::types::{Lock, RepoId, RepoPath, UserId};
use crate::webhook::OutboxEvent;

mod activity;
mod batch;
pub use batch::RepoFacts;
pub(crate) mod forks;
mod icon;
mod owner_locks;
use owner_locks::may_list_locks;
pub use owner_locks::{
    ExpiringWithin, ForcedReleases, OwnerLock, OwnerLockFilter, OwnerLockRefusal,
};
mod stars;
pub use stars::{StarState, StarredPage};
mod visible;
mod watching;
pub use watching::WatchedPage;

fn limit_detail(settings: &RepoSettings) -> String {
    settings
        .max_locks
        .map_or(String::new(), |n| format!(", max {n} locks per user"))
}

/// An owner's limits and what they use.
#[derive(Debug, Clone)]
pub struct OwnerReport {
    pub limits: OwnerLimits,
    pub usage: Usage,
    /// What every member of the owner's resource owner uses together, when it is in one.
    pub resource_owner_usage: Option<Usage>,
    pub repositories: Vec<(RepoRecord, RepoUsage)>,
}

/// A resource owner's total use and each member's share.
#[derive(Debug, Clone)]
pub struct ResourceOwnerReport {
    pub resource_owner: crate::ResourceOwner,
    pub usage: Usage,
    pub members: Vec<(UserId, AccountKind, Usage)>,
}

/// What a repository's default branch holds, for its About block.
#[derive(Debug, Clone, Default)]
pub struct CodeFacts {
    pub languages: Arc<Vec<crate::LanguageShare>>,
    /// The newest commit's time; `None` for an empty branch.
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A repository found by address, with the service that enforces its policy.
#[derive(Clone)]
pub struct OpenRepo {
    pub record: RepoRecord,
    pub service: Arc<RepoService>,
}

/// Where a new repository goes, as `creation_target` found it.
#[derive(Debug, Clone, Copy)]
struct CreationTarget {
    in_org: bool,
    org_role: Option<OrgRole>,
}

/// How long a branch may go without a commit before the branch list calls it stale.
pub const DEFAULT_BRANCH_STALE_DAYS: u32 = 90;

/// How long before a lease ends `lock.expiring` is raised.
pub const DEFAULT_LOCK_EXPIRING_MINUTES: u32 = 30;

/// A person's live locks in the repositories they can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockCounts {
    pub held: u64,
    /// Of `held`, those ending within the window asked for.
    pub ending_within: u64,
    /// Of `held`, those ending within the `lock.expiring` lead.
    pub expiring_soon: u64,
}

pub struct Repositories {
    meta: Arc<dyn MetadataStore>,
    objects: Arc<dyn ObjectBackend>,
    audit: Arc<dyn AuditStore>,
    access: Arc<AccessService>,
    clock: Arc<dyn Clock>,
    rules: Rules,
    initial_policy: Option<String>,
    default_max_locks: u32,
    unreferenced_cap: u64,
    leftover_cap: u64,
    uploads: crate::gate::UploadGate,
    merge_slots: Arc<tokio::sync::Semaphore>,
    branch_stale_days: u32,
    expiring_lead: chrono::Duration,
    fork_caps: (u64, u64),
    archive_limits: crate::ArchiveLimits,
    services: Mutex<HashMap<crate::RepoId, (ServiceKey, Arc<RepoService>)>>,
}

/// What a cached service was built from; a change to any part rebuilds it.
type ServiceKey = (RepoSettings, Option<u64>, String);

fn service_key(record: &RepoRecord) -> ServiceKey {
    (record.settings, record.storage_cap, record.address())
}

/// A private stand-in for a repository that does not exist, so a lookup does the work of a real one.
fn absent_record(owner: &str, name: &str) -> RepoRecord {
    RepoRecord {
        id: crate::RepoId::new(String::new()),
        owner: UserId::new(owner),
        name: name.to_string(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: chrono::DateTime::<chrono::Utc>::default(),
        about: Default::default(),
        fork_of: None,
        restriction: None,
    }
}

/// Queued removals and avatar keys handled at once.
const REMOVAL_BATCH: usize = 500;

/// Locks or repositories one listing of a sweep takes.
const SWEEP_PAGE: u32 = 500;

/// A repository as a sweep finds it.
enum Swept {
    Open {
        address: String,
        service: Arc<RepoService>,
    },
    /// Not registered.
    Missing,
    /// It could not be read or its policy not loaded, which is logged.
    Failed,
}

/// The paths of a page of locks by repository, each repository's in the order of the page.
fn by_repository(page: Vec<(RepoId, Lock)>) -> BTreeMap<RepoId, Vec<RepoPath>> {
    let mut repos: BTreeMap<RepoId, Vec<RepoPath>> = BTreeMap::new();
    for (repo, lock) in page {
        repos.entry(repo).or_default().push(lock.path);
    }
    repos
}

impl Repositories {
    /// Drops the resumable LFS uploads that lapsed and removes the folders of ended ones. `done` counts the lapsed
    /// uploads, `failed` the folders left.
    pub async fn sweep_tus_sessions(&self) -> Result<SweepPass> {
        let taken = self.meta.tus_take_expired(None, self.clock.now()).await?;
        let mut failed = 0;
        for (repo, id) in self.meta.tus_removals_due(None).await? {
            if !self.remove_upload_folder(&repo, id).await {
                failed += 1;
            }
        }
        Ok(SweepPass {
            done: taken.len(),
            failed,
        })
    }

    /// Removes one upload folder and its pending record; a failure is logged and tried again by the next sweep.
    async fn remove_upload_folder(&self, repo: &crate::RepoId, id: crate::UploadId) -> bool {
        let done = async {
            if let Some(record) = self.meta.get_repo(repo).await? {
                let space = Space::repo(&self.scope_of(&record).await?, Area::Upload(id));
                self.objects.delete_root(&space).await?;
            }
            self.meta.tus_removal_done(repo, &id).await
        };
        let Err(e) = done.await else {
            return true;
        };
        let hold = Duration::seconds(crate::TUS_REMOVAL_RETRY_SECS);
        let _ = self.meta.tus_removal_hold(repo, &id, hold).await;
        tracing::warn!(%repo, upload = %id, error = %e, "could not remove an upload folder; it will be retried");
        false
    }

    /// Retries the queued object removals; nothing belonging to a repository or account that exists is removed,
    /// except avatars its profile has not shown for the grace period.
    pub async fn sweep_removals(&self) -> Result<RemovalSweep> {
        self.sweep_removals_until(&|| false).await
    }

    /// `sweep_removals` that ends between two steps once `stop` says so, never inside one.
    pub async fn sweep_removals_until(
        &self,
        stop: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<RemovalSweep> {
        let mut sweep = RemovalSweep::default();
        let store = self.access.store_handle();
        for queued in store.pending_removals(REMOVAL_BATCH).await? {
            if stop() {
                break;
            }
            let now = self.clock.now();
            match self.run_removal(&queued, now).await {
                Ok(true) => {
                    store
                        .finish_removal(&queued.removal, queued.queued_at)
                        .await?;
                    sweep.finished += 1;
                }
                Ok(false) => store.removal_attempted(&queued.removal, now).await?,
                Err(e) => {
                    tracing::warn!(removal = ?queued.removal, error = %e, "a queued object removal failed; it will be retried");
                    store.removal_attempted(&queued.removal, now).await?;
                    sweep.failed += 1;
                }
            }
        }
        Ok(sweep)
    }

    /// Whether the entry is finished with.
    async fn run_removal(&self, queued: &QueuedRemoval, now: DateTime<Utc>) -> Result<bool> {
        let age = now - queued.queued_at;
        let settled = age >= Duration::hours(REMOVAL_SETTLE_HOURS);
        let access = self.access.store_handle();
        match &queued.removal {
            Removal::Repo(scope) => {
                // The deletion never happened.
                if self.meta.get_repo(&scope.repo).await?.is_some() {
                    return Ok(settled);
                }
                self.objects.delete_repo(scope).await?;
                Ok(settled)
            }
            Removal::Avatars(owner) => {
                let space = Space::Avatars(owner.clone());
                if access.account_by_id(owner).await?.is_none() {
                    self.objects.delete_root(&space).await?;
                    return Ok(settled);
                }
                if age < Duration::hours(AVATAR_GRACE_HOURS) {
                    return Ok(false);
                }
                // Superseded avatars are left for garbage collection (#207); nothing is deleted inline.
                Ok(true)
            }
        }
    }

    /// Where `record`'s objects are kept: its owner's account id and its own id.
    pub async fn scope_of(&self, record: &RepoRecord) -> Result<RepoScope> {
        let owner = self.access.account_id(&record.owner).await?;
        Ok(RepoScope::new(owner, record.id.clone()))
    }

    async fn content_store(&self, record: &RepoRecord) -> Result<Arc<dyn ObjectStore>> {
        let scope = self.scope_of(record).await?;
        Ok(self.objects.store(&Space::repo(&scope, Area::Content)))
    }

    /// Applies the change of policy of each repository whose default branch holds a policy file newer than the one applied
    /// (a copy that stopped between the commit and the change). Run it at start and in the sweep.
    /// A repository that fails is logged and tried again by the next run.
    pub async fn settle_pending_policies(&self) -> Result<SweepPass> {
        let mut pass = SweepPass::default();
        let mut left_out: BTreeSet<RepoId> = BTreeSet::new();
        loop {
            let except: Vec<RepoId> = left_out.iter().cloned().collect();
            let page = self
                .meta
                .pending_policies(SWEEP_PAGE as usize, &except)
                .await?;
            let full = page.len() >= SWEEP_PAGE as usize;
            for repo in page {
                let done = match self.swept(&repo).await {
                    Swept::Open { address, service } => {
                        match service.settle_pending_policy().await {
                            Ok(()) => {
                                pass.done += 1;
                                true
                            }
                            Err(e) => {
                                tracing::error!(
                                    repository = address,
                                    error = %e,
                                    "a change of policy could not be applied; it will be tried again"
                                );
                                pass.failed += 1;
                                false
                            }
                        }
                    }
                    Swept::Missing => false,
                    Swept::Failed => {
                        pass.failed += 1;
                        false
                    }
                };
                if !done {
                    left_out.insert(repo);
                }
            }
            if !full || left_out.len() == except.len() {
                return Ok(pass);
            }
        }
    }

    /// Removes the leases that ran out, queueing `lock.expired` for each, and the locks of agent tokens that ended
    /// without releasing them. A lock or repository that fails is logged and tried again
    /// by the next run; leases left under a repository that is not registered go without an event.
    pub async fn sweep_expired_locks(&self) -> Result<SweepPass> {
        let removed = self.remove_lapsed_locks().await;
        let orphaned = self.access.release_orphaned_agent_locks().await;
        if let (Err(_), Err(e)) = (&removed, &orphaned) {
            tracing::error!(error = %e, "the locks of ended agent tokens could not be released");
        }
        let mut pass = removed?;
        pass.done += usize::try_from(orphaned?).unwrap_or(usize::MAX);
        Ok(pass)
    }

    async fn remove_lapsed_locks(&self) -> Result<SweepPass> {
        let mut pass = SweepPass::default();
        let mut left_out: BTreeSet<RepoId> = BTreeSet::new();
        loop {
            let except: Vec<RepoId> = left_out.iter().cloned().collect();
            let page = self
                .meta
                .lapsed_locks(self.clock.now(), SWEEP_PAGE, &except)
                .await?;
            let full = page.len() >= SWEEP_PAGE as usize;
            for (repo, paths) in by_repository(page) {
                let mut failed = false;
                match self.swept(&repo).await {
                    Swept::Open { address, service } => {
                        for path in paths {
                            match service.expire_lock(&path).await {
                                Ok(true) => pass.done += 1,
                                Ok(false) | Err(PynError::RepoNotFound(_)) => {}
                                Err(e) => {
                                    failed = true;
                                    pass.failed += 1;
                                    tracing::error!(
                                        repository = address.as_str(),
                                        path = %path,
                                        error = %e,
                                        "a lapsed lock could not be removed; it will be tried again"
                                    );
                                }
                            }
                        }
                    }
                    Swept::Missing => {
                        let now = self.clock.now();
                        match self.meta.remove_unregistered_lapsed_locks(&repo, now).await {
                            Ok(n) => pass.done += usize::try_from(n).unwrap_or(usize::MAX),
                            Err(e) => {
                                failed = true;
                                pass.failed += 1;
                                tracing::error!(
                                    repository = %repo,
                                    error = %e,
                                    "the lapsed locks of an unregistered repository could not be removed"
                                );
                            }
                        }
                    }
                    Swept::Failed => {
                        failed = true;
                        pass.failed += 1;
                    }
                }
                if failed {
                    left_out.insert(repo);
                }
            }
            if !full || left_out.len() == except.len() {
                return Ok(pass);
            }
        }
    }

    /// Queues `lock.expiring` for each live lease ending within the lead that has none yet. A lock or
    /// repository that fails is logged and tried again by the next run.
    pub async fn warn_expiring_locks(&self) -> Result<SweepPass> {
        let mut pass = SweepPass::default();
        if self.expiring_lead <= chrono::Duration::zero() {
            return Ok(pass);
        }
        let mut left_out: BTreeSet<RepoId> = BTreeSet::new();
        loop {
            let except: Vec<RepoId> = left_out.iter().cloned().collect();
            let page = self
                .meta
                .expiring_locks(self.clock.now(), self.expiring_lead, SWEEP_PAGE, &except)
                .await?;
            let full = page.len() >= SWEEP_PAGE as usize;
            for (repo, paths) in by_repository(page) {
                let mut failed = false;
                match self.swept(&repo).await {
                    Swept::Open { address, service } => {
                        for path in paths {
                            match service.warn_expiring(&path, self.expiring_lead).await {
                                Ok(true) => pass.done += 1,
                                Ok(false) | Err(PynError::RepoNotFound(_)) => {}
                                Err(e) => {
                                    failed = true;
                                    pass.failed += 1;
                                    tracing::error!(
                                        repository = address.as_str(),
                                        path = %path,
                                        error = %e,
                                        "an expiring lock could not be warned of; it will be tried again"
                                    );
                                }
                            }
                        }
                    }
                    Swept::Missing => failed = true,
                    Swept::Failed => {
                        failed = true;
                        pass.failed += 1;
                    }
                }
                if failed {
                    left_out.insert(repo);
                }
            }
            if !full || left_out.len() == except.len() {
                return Ok(pass);
            }
        }
    }

    /// Opens a repository for a sweep, which goes on without one that fails.
    async fn swept(&self, repo: &RepoId) -> Swept {
        let record = match self.meta.get_repo(repo).await {
            Ok(Some(record)) => record,
            Ok(None) => return Swept::Missing,
            Err(e) => {
                tracing::error!(
                    repository = %repo,
                    error = %e,
                    "a sweep could not read a repository; it will be tried again"
                );
                return Swept::Failed;
            }
        };
        let address = record.address();
        match self.service_for(&record).await {
            Ok(service) => Swept::Open { address, service },
            Err(e) => {
                tracing::error!(
                    repository = address,
                    error = %e,
                    "a sweep could not open a repository; it will be tried again"
                );
                Swept::Failed
            }
        }
    }

    /// The repository's lock events with an id above `after`, oldest first, and the id to resume from.
    pub async fn lock_events_after(
        &self,
        record: &RepoRecord,
        after: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEvent>> {
        self.access
            .lock_events_after(record.id.as_str(), after, limit)
            .await
    }

    /// The cursor of a lock stream that starts now.
    pub async fn lock_events_head(&self) -> Result<i64> {
        self.access.lock_events_head().await
    }

    /// `rules` apply to a repository until it has a `.pyn/pyn.toml`.
    pub fn new(
        meta: Arc<dyn MetadataStore>,
        objects: Arc<dyn ObjectBackend>,
        audit: Arc<dyn AuditStore>,
        access: Arc<AccessService>,
        clock: Arc<dyn Clock>,
        rules: Rules,
    ) -> Self {
        Self {
            meta,
            objects,
            audit,
            access,
            clock,
            rules,
            initial_policy: None,
            default_max_locks: DEFAULT_MAX_LOCKS_PER_USER,
            unreferenced_cap: DEFAULT_UNREFERENCED_UPLOAD_BYTES,
            leftover_cap: DEFAULT_LEFTOVER_UPLOAD_BYTES,
            uploads: crate::gate::UploadGate::default(),
            merge_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::merge::default_concurrent_merges(),
            )),
            branch_stale_days: DEFAULT_BRANCH_STALE_DAYS,
            expiring_lead: chrono::Duration::minutes(i64::from(DEFAULT_LOCK_EXPIRING_MINUTES)),
            fork_caps: (
                repo::DEFAULT_MAX_FORKS_PER_REPOSITORY,
                repo::DEFAULT_MAX_FORKS_PER_OWNER,
            ),
            archive_limits: crate::ArchiveLimits::default(),
            services: Mutex::new(HashMap::new()),
        }
    }

    /// The `pyn.toml` text new repositories start with, in force until their first policy commit.
    pub fn with_initial_policy(mut self, text: &str) -> Result<Self> {
        Rules::from_toml(text)?;
        self.initial_policy = Some(text.to_string());
        Ok(self)
    }

    /// How long before a lease ends `lock.expiring` is raised; zero raises none.
    pub fn with_lock_expiring_lead(mut self, lead: chrono::Duration) -> Self {
        self.expiring_lead = lead;
        self
    }

    /// The per-user lock limit for repositories that set none; validated 1 to `MAX_LOCKS_PER_USER_CEILING`.
    pub fn with_default_max_locks(mut self, limit: u32) -> Result<Self> {
        self.default_max_locks = repo::validate_max_locks(limit)?;
        Ok(self)
    }

    /// The most bytes one repository may hold in uploads no revision names; 0 refuses every non-empty upload.
    pub fn with_unreferenced_upload_cap(mut self, bytes: u64) -> Self {
        self.unreferenced_cap = bytes;
        self
    }

    /// The most bytes of failed uploads one repository may hold before new uploads are refused; 0 refuses all.
    pub fn with_leftover_upload_cap(mut self, bytes: u64) -> Self {
        self.leftover_cap = bytes;
        self
    }

    pub fn leftover_upload_cap(&self) -> u64 {
        self.leftover_cap
    }

    /// The most uploads one user, and the whole process, may run at once.
    pub fn with_upload_limits(mut self, per_user: u32, per_server: u32) -> Self {
        self.uploads = crate::gate::UploadGate::new(per_user, per_server);
        self
    }

    /// The most text merges that run at once across all repositories; `slots` must be at least 1.
    pub fn with_max_concurrent_merges(mut self, slots: usize) -> Self {
        self.merge_slots = Arc::new(tokio::sync::Semaphore::new(slots));
        self
    }

    /// Days without a commit after which a branch other than the default counts as stale; at least 1.
    pub fn with_branch_stale_days(mut self, days: u32) -> Self {
        self.branch_stale_days = days.max(1);
        self
    }

    /// The most forks one repository may have and one owner may own; 0 turns forking off.
    pub fn with_fork_caps(mut self, per_repository: u64, per_owner: u64) -> Self {
        self.fork_caps = (per_repository, per_owner);
        self
    }

    /// The most files and content bytes one downloaded archive may hold.
    pub fn with_archive_limits(mut self, limits: crate::ArchiveLimits) -> Self {
        self.archive_limits = limits;
        self
    }

    pub fn archive_limits(&self) -> crate::ArchiveLimits {
        self.archive_limits
    }

    pub fn branch_stale_after(&self) -> chrono::Duration {
        chrono::Duration::days(i64::from(self.branch_stale_days))
    }

    /// How long before a lease ends a lock counts as expiring: the `lock.expiring` lead, or its default when warnings are off.
    pub fn lock_expiring_lead(&self) -> chrono::Duration {
        if self.expiring_lead > chrono::Duration::zero() {
            self.expiring_lead
        } else {
            chrono::Duration::minutes(i64::from(DEFAULT_LOCK_EXPIRING_MINUTES))
        }
    }

    /// Admits one more upload by `user`, or `UploadsBusy`; hold the permit until the upload ends.
    pub fn upload_permit(&self, user: &UserId) -> Result<crate::gate::UploadPermit> {
        self.uploads.admit(user)
    }

    pub fn unreferenced_upload_cap(&self) -> u64 {
        self.unreferenced_cap
    }

    async fn record(
        &self,
        record: &RepoRecord,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        let entry = self.audit_entry(actor, action, detail);
        self.audit
            .record(&AuditScope::Repo(record.id.clone()), entry)
            .await
    }

    fn audit_entry(
        &self,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> NewAuditEvent {
        let detail = detail.into();
        NewAuditEvent {
            at: self.clock.now(),
            actor: actor.user.clone(),
            acting_admin: actor.acting_admin.cloned(),
            action,
            path: None,
            detail: detail.text,
            times: detail.times,
        }
    }

    fn cached(&self, record: &RepoRecord) -> Option<Arc<RepoService>> {
        let services = self.services.locked();
        let (key, svc) = services.get(&record.id)?;
        (*key == service_key(record)).then(|| svc.clone())
    }

    /// The cached service, or a new one, with the policy at the repository's head `.pyn/pyn.toml`; other copies may have changed it.
    async fn service_for(&self, record: &RepoRecord) -> Result<Arc<RepoService>> {
        if let Some(svc) = self.cached(record) {
            svc.load_policy().await?;
            return Ok(svc);
        }
        let owner_id = self.access.account_id(&record.owner).await?;
        let svc = RepoService::new(
            record.id.clone(),
            self.rules.clone(),
            self.meta.clone(),
            self.objects.clone(),
            self.audit.clone(),
            crate::RepoServiceContext {
                owner: record.owner.clone(),
                owner_id,
                clock: self.clock.clone(),
                limit_events: self.access.limit_events.clone(),
            },
            ServiceConfig {
                lease: Duration::hours(i64::from(record.settings.lease_hours)),
                max_locks: record.settings.max_locks.unwrap_or(self.default_max_locks),
            },
        );
        let svc = match &record.initial_policy {
            Some(text) => svc.with_initial_policy(Rules::from_toml(text)?),
            None => svc,
        };
        let svc = match &record.import_policy {
            Some(text) => svc.with_import_policy(Rules::from_toml(text)?),
            None => svc,
        };
        let svc = Arc::new(
            svc.with_object_format(record.object_format)
                .with_storage_caps(record.owner.clone(), self.access.clone())
                .with_repo_storage_cap(record.address(), record.storage_cap)
                .with_owner_writes(self.access.clone())
                .with_unreferenced_cap(self.unreferenced_cap)
                .with_leftover_cap(self.leftover_cap)
                .with_merge_slots(self.merge_slots.clone()),
        );
        svc.load_policy().await?;
        let mut services = self.services.locked();
        if let Some((key, existing)) = services.get(&record.id)
            && *key == service_key(record)
        {
            return Ok(existing.clone());
        }
        services.insert(record.id.clone(), (service_key(record), svc.clone()));
        Ok(svc)
    }

    /// Applies to each repository whose removed policy file the last server still enforced what removing it means now:
    /// the modes, locks and audit entries of any change of policy. Once for each; returns how many changed. Run it
    /// before serving. A repository that fails is logged and tried again at the next start.
    pub async fn settle_removed_policies(&self) -> Result<usize> {
        let removed = self.meta.removed_policies().await?;
        let mut settled = 0;
        for crate::RemovedPolicy { repo, commit } in &removed.repos {
            let Some(record) = self.meta.get_repo(repo).await? else {
                self.meta.removed_policy_settled(repo).await?;
                continue;
            };
            let address = record.address();
            let changed = match self.service_for(&record).await {
                Ok(svc) => svc.settle_removed_policy(*commit).await,
                Err(e) => Err(e),
            };
            match changed {
                Ok(changed) => {
                    self.meta.removed_policy_settled(repo).await?;
                    if changed {
                        settled += 1;
                        tracing::warn!(
                            repository = address,
                            "{POLICY_PATH} was removed from the default branch but still enforced; it no longer is, and \
                             the repository's initial policy applies: see its audit log, and commit a policy file to set \
                             another"
                        );
                    }
                }
                Err(e) => tracing::error!(
                    repository = address,
                    error = %e,
                    "the removal of {POLICY_PATH} could not be applied; it will be tried again at the next start"
                ),
            }
        }
        drop(removed.held);
        Ok(settled)
    }

    /// A live repository at `owner/name`, else the one a rename of `owner` moved away from there (decision #986).
    async fn find_or_redirect(&self, owner: &str, name: &str) -> Result<Option<RepoRecord>> {
        let owner = UserId::new(owner);
        let name = repo::normalize_name(name);
        let name = name.as_str();
        match self.meta.find_repo(&owner, name).await? {
            Some(live) => Ok(Some(live)),
            None => self.meta.find_repo_redirect(&owner, name).await,
        }
    }

    /// The current address of `owner/name` when that address is only a redirect left by a rename.
    pub async fn moved_to(&self, owner: &str, name: &str) -> Result<Option<String>> {
        let owner = UserId::new(owner);
        let name = repo::normalize_name(name);
        let name = name.as_str();
        if self.meta.find_repo(&owner, name).await?.is_some() {
            return Ok(None);
        }
        Ok(self
            .meta
            .find_repo_redirect(&owner, name)
            .await?
            .map(|r| r.address()))
    }

    /// Finds `owner/name`; `RepoNotFound` if there is none.
    pub async fn open(&self, owner: &str, name: &str) -> Result<OpenRepo> {
        let record = self
            .find_or_redirect(owner, name)
            .await?
            .ok_or_else(|| PynError::RepoNotFound(format!("{owner}/{name}")))?;
        let service = self.service_for(&record).await?;
        Ok(OpenRepo { record, service })
    }

    /// Finds `owner/name` for a caller who may know about it, with what they may do there. A missing repository and one
    /// the caller has no part in are the same `RepoNotFound`, reached through the same lookups.
    pub async fn open_visible(
        &self,
        owner: &str,
        name: &str,
        who: Option<&Identity>,
    ) -> Result<(OpenRepo, Principal)> {
        let record = self.find_or_redirect(owner, name).await?;
        let principal = match &record {
            Some(r) => self.principal_for(r, who).await?,
            None => {
                self.principal_for(&absent_record(owner, name), who).await?;
                None
            }
        };
        match (record, principal) {
            (Some(record), Some(principal)) => {
                record.ensure_readable()?;
                let service = self.service_for(&record).await?;
                Ok((OpenRepo { record, service }, principal))
            }
            _ => Err(PynError::RepoNotFound(format!("{owner}/{name}"))),
        }
    }

    /// What the caller may do in the repository: their role, plus read on a public one for anyone, signed in or not,
    /// as an outsider when that is all they hold. `None` hides a private repository from someone with no part in it.
    pub async fn principal_for(
        &self,
        record: &RepoRecord,
        who: Option<&Identity>,
    ) -> Result<Option<Principal>> {
        let held = match who {
            Some(who) => match self.access.principal_in(&record.id, who).await {
                Ok(p) => Some(p),
                Err(PynError::Unauthenticated(_)) => None,
                Err(PynError::AgentTokensBlocked(org)) => {
                    let public = record.visibility == Visibility::Public;
                    let person = self.access.role_permissions(&record.id, &who.user).await?;
                    return match (public, person.is_empty()) {
                        (true, _) => Ok(Some(Principal {
                            user: who.user.clone(),
                            permissions: [Permission::Read].into(),
                            email: None,
                            acting_admin: None,
                            outsider: true,
                            narrowed: true,
                            agent: who.agent().map(|a| AgentCaller {
                                blocked_by: Some(org.clone()),
                                ..a.to_caller()
                            }),
                        })),
                        (false, true) => Ok(None),
                        (false, false) => Err(PynError::AgentTokensBlocked(org)),
                    };
                }
                Err(e) => return Err(e),
            },
            None => None,
        };
        let public = record.visibility == Visibility::Public;
        Ok(match held {
            Some(mut p) if !p.permissions.is_empty() => {
                if public {
                    p.permissions.insert(Permission::Read);
                }
                Some(p)
            }
            _ if public => Some(Principal {
                user: who.map_or_else(|| UserId::new(""), |w| w.user.clone()),
                permissions: [Permission::Read].into(),
                email: None,
                acting_admin: None,
                outsider: true,
                narrowed: true,
                agent: who.and_then(Identity::agent).map(AgentView::to_caller),
            }),
            _ => None,
        })
    }

    /// The lock limit in force for the repository and whether its policy file sets it.
    pub async fn lock_limit(&self, record: &RepoRecord) -> Result<LockLimit> {
        Ok(self.service_for(record).await?.lock_limit())
    }

    /// Whether exclusive files are read-only without the lock: the policy file, then the owner's setting, then on.
    pub async fn read_only_default(&self, record: &RepoRecord) -> Result<crate::ReadOnlyDefault> {
        let file = self.service_for(record).await?.exclusive_read_only();
        self.access.read_only_default(&record.owner, file).await
    }

    /// The language breakdown of the default branch and the time of its newest commit. Callers check access first.
    pub async fn code_facts(&self, record: &RepoRecord) -> Result<CodeFacts> {
        let service = self.service_for(record).await?;
        let branch = service.default_branch().await?;
        Ok(CodeFacts {
            languages: service.languages().await?,
            updated_at: service.branch_updated_at(&branch).await?,
        })
    }

    /// What one repository uses. Callers check the reader's access first.
    pub async fn repo_usage(&self, record: &RepoRecord) -> Result<RepoUsage> {
        self.meta.repo_usage(&record.id).await
    }

    /// Where the repository's stored bytes sit. Repository admins only.
    pub async fn repo_breakdown(
        &self,
        actor: &Identity,
        record: &RepoRecord,
    ) -> Result<RepoBreakdown> {
        let held = self.access.principal_or_none(&record.id, actor).await?;
        held.require(Permission::ManageRoles)?;
        self.meta.repo_breakdown(&record.id).await
    }

    /// Sets or removes the repository's own storage cap (`None` removes it). The owner, a server administrator or a
    /// `manage_limits` credential may; a frozen owner refuses its own members but not an operator. Deletes nothing.
    pub async fn set_storage_cap(
        &self,
        actor: &Identity,
        owner: &UserId,
        name: &str,
        cap: Option<u64>,
    ) -> Result<RepoRecord> {
        let operator = self.access.require_repo_cap_setter(actor, owner).await?;
        let record = self
            .meta
            .find_repo(owner, &repo::normalize_name(name))
            .await?
            .ok_or_else(|| PynError::RepoNotFound(format!("{owner}/{name}")))?;
        if cap.is_some_and(|c| c > MAX_LIMIT_VALUE) {
            return Err(PynError::InvalidRequest(format!(
                "a limit is at most {MAX_LIMIT_VALUE}"
            )));
        }
        if !operator {
            self.access.ensure_owner_writable(owner).await?;
        }
        let owner_id = self.access.account_id(owner).await?;
        let event = self
            .access
            .draft(DomainEvent::RepositoryStorageCapChanged {
                repo_id: record.id.clone(),
                owner: owner.clone(),
                owner_id,
                name: record.name.clone(),
                storage_cap: cap,
                actor: actor.user.clone(),
            })?;
        let update = RepoUpdate {
            storage_cap: Some(cap),
            ..RepoUpdate::default()
        };
        let updated = self
            .meta
            .update_repo_with_events(&record.id, update, &[event])
            .await?;
        let detail = format!(
            "{}: storage cap {}",
            updated.address(),
            cap.map_or_else(|| "none".to_string(), |c| format!("{c} bytes"))
        );
        self.record(
            &updated,
            actor.into(),
            AuditAction::RepoStorageCapChanged,
            detail,
        )
        .await?;
        Ok(updated)
    }

    /// The owner's limits, usage and per-repository usage, for the owner, an owner of the organization, a server
    /// administrator or a service credential with `manage_limits`.
    pub async fn owner_report(&self, actor: &Identity, owner: &UserId) -> Result<OwnerReport> {
        let limits = self.access.owner_limits(actor, owner).await?;
        let mut usage = self.meta.owner_usage(owner).await?;
        if limits.kind == AccountKind::Org {
            usage.members = Some(self.access.member_count(owner).await?);
        } else {
            usage.owned_orgs = Some(self.access.owned_org_count(owner).await?);
        }
        let records = self.meta.list_repos(Some(owner)).await?;
        let ids: Vec<_> = records.iter().map(|r| r.id.clone()).collect();
        let mut used = self.meta.repo_usages(&ids).await?;
        let mut repositories: Vec<_> = records
            .into_iter()
            .map(|r| {
                let used = used.remove(&r.id).unwrap_or_default();
                (r, used)
            })
            .collect();
        repositories.sort_by(|(a, x), (b, y)| {
            (y.stored_bytes + y.lfs_bytes, a.address())
                .cmp(&(x.stored_bytes + x.lfs_bytes, b.address()))
        });
        let resource_owner_usage = match &limits.resource_owner {
            Some(group) => Some(self.group_usage(&group.id).await?.0),
            None => None,
        };
        Ok(OwnerReport {
            limits,
            usage,
            resource_owner_usage,
            repositories,
        })
    }

    /// The total use of the resource owner's members, and each member's.
    async fn group_usage(&self, id: &str) -> Result<(Usage, Vec<(UserId, Usage)>)> {
        let mut total = Usage::default();
        let mut each = Vec::new();
        for member in self.access.resource_owner_member_names(id).await? {
            let used = self.meta.owner_usage(&member).await?;
            total.repositories += used.repositories;
            total.stored_bytes += used.stored_bytes;
            total.lfs_bytes += used.lfs_bytes;
            total.failed_bytes += used.failed_bytes;
            total.unnamed_bytes += used.unnamed_bytes;
            total.open_upload_bytes += used.open_upload_bytes;
            total.still_counting |= used.still_counting;
            each.push((member, used));
        }
        Ok((total, each))
    }

    /// A resource owner's usage next to each member's. Server administrators and `manage_limits` only.
    pub async fn resource_owner_report(
        &self,
        actor: &Identity,
        name: &str,
    ) -> Result<ResourceOwnerReport> {
        let (resource_owner, kinds) = self.access.resource_owner(actor, name).await?;
        let (usage, each) = self.group_usage(&resource_owner.id).await?;
        let members = each
            .into_iter()
            .filter_map(|(user, used)| {
                let kind = kinds.iter().find(|(u, _)| *u == user)?.1;
                Some((user, kind, used))
            })
            .collect();
        Ok(ResourceOwnerReport {
            resource_owner,
            usage,
            members,
        })
    }

    /// `owner/name` for a repository id; the id itself if the repository no longer exists.
    pub async fn address_of(&self, id: &crate::RepoId) -> Result<String> {
        Ok(match self.meta.get_repo(id).await? {
            Some(record) => record.address(),
            None => id.to_string(),
        })
    }

    /// Creates `owner/name` in the actor's namespace or an organization whose policy lets them; the creator of a
    /// user's repository, or a non-owner's in an organization, becomes its admin. A token must be unscoped and
    /// carry `manage_roles`.
    pub async fn create(
        &self,
        actor: &Identity,
        owner: &UserId,
        name: &str,
        visibility: Option<Visibility>,
        settings: Option<RepoSettings>,
    ) -> Result<RepoRecord> {
        self.create_with_starter(
            actor,
            owner,
            name,
            visibility,
            settings,
            None,
            RepoAbout::default(),
            None,
            None,
        )
        .await
    }

    /// Like `create`; with `starter` the first commit holds `.pyn/pyn.toml` with the starter policy whose `default` is
    /// that mode, on `default_branch` (`main` if `None`). Nothing is left behind when the commit fails. `import_policy`
    /// is the policy until the default branch has a policy file, so it excludes `starter`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_with_starter(
        &self,
        actor: &Identity,
        owner: &UserId,
        name: &str,
        visibility: Option<Visibility>,
        settings: Option<RepoSettings>,
        starter: Option<Mode>,
        about: RepoAbout,
        default_branch: Option<&str>,
        import_policy: Option<String>,
    ) -> Result<RepoRecord> {
        actor.require_new_repository(owner)?;
        if let Some(text) = &import_policy {
            if starter.is_some() {
                return Err(PynError::InvalidRequest(
                    "an import policy needs a repository created without the starter policy".into(),
                ));
            }
            Rules::from_toml(text)?.check_new()?;
        }
        let default_branch = default_branch.unwrap_or(crate::branch::DEFAULT_BRANCH);
        crate::branch::validate_branch_name(default_branch)?;
        let visibility = visibility.unwrap_or(Visibility::Private);
        let target = self.creation_target(actor, owner, visibility).await?;
        let record = RepoRecord {
            id: repo::generate_id()?,
            owner: owner.clone(),
            name: repo::validate_name(name)?,
            visibility,
            settings: settings.unwrap_or_default().validate()?,
            storage_cap: None,
            object_format: Default::default(),
            initial_policy: self.initial_policy.clone(),
            import_policy,
            created_at: self.clock.now(),
            about: about.validated()?,
            fork_of: None,
            restriction: None,
        };
        let max_repos = self.access.effective_limits(owner).await?.repositories;
        let owner_id = self.access.account_id(owner).await?;
        let created = self.access.draft(DomainEvent::RepositoryCreated {
            repo_id: record.id.clone(),
            owner: owner.clone(),
            owner_id,
            name: record.name.clone(),
            visibility,
            actor: actor.user.clone(),
        })?;
        let result = self
            .meta
            .create_repo_capped_with_events(record, default_branch, max_repos, &[created])
            .await;
        let record = self
            .access
            .limit_result(owner, result, self.clock.now())
            .await?;
        let named = match default_branch {
            crate::branch::DEFAULT_BRANCH => String::new(),
            other => format!(", default branch {other}"),
        };
        let detail = format!(
            "created {} ({}, lease {}h{}{named})",
            record.address(),
            record.visibility,
            record.settings.lease_hours,
            limit_detail(&record.settings)
        );
        self.finish_create(actor, &record, target, detail).await?;
        if let Some(default) = starter
            && let Err(e) = self.commit_starter(&record, &actor.user, default).await
        {
            self.undo_create(&record, &actor.user).await;
            let _ = self.access.forget_repo(&record.id).await;
            return Err(e);
        }
        Ok(record)
    }

    /// Checks the actor may create a repository of `visibility` under `owner`: their own namespace, or an organization
    /// whose creation policy allows it. Returns whether `owner` is an organization and the actor's role there.
    async fn creation_target(
        &self,
        actor: &Identity,
        owner: &UserId,
        visibility: Visibility,
    ) -> Result<CreationTarget> {
        let in_org = owner != &actor.user && self.access.is_org(owner).await?;
        let mut org_role = None;
        if in_org {
            org_role = Some(
                self.access
                    .require_repo_creator(owner, &actor.user, visibility)
                    .await?,
            );
            self.access.require_org_open(owner).await?;
        } else if owner != &actor.user {
            return Err(PynError::NotNamespaceOwner(owner.to_string()));
        }
        self.access.ensure_owner_writable(owner).await?;
        Ok(CreationTarget { in_org, org_role })
    }

    /// After the insert: re-checks the owner, makes the creator admin, applies an organization's default base role,
    /// starts the creator's watch and records `detail`. A failed step removes the repository again.
    async fn finish_create(
        &self,
        actor: &Identity,
        record: &RepoRecord,
        target: CreationTarget,
        detail: String,
    ) -> Result<()> {
        let owner = &record.owner;
        let settled = if target.in_org {
            self.access.require_org_open(owner).await
        } else {
            Ok(())
        };
        if let Err(e) = settled.and(self.access.ensure_owner_writable(owner).await) {
            self.undo_create(record, &actor.user).await;
            return Err(e);
        }
        let granted = if target.org_role != Some(OrgRole::Owner) {
            self.add_creator(record, owner, target.in_org, &actor.user)
                .await
        } else {
            Ok(())
        };
        let based = match granted {
            Ok(()) if target.in_org => {
                self.access
                    .apply_default_base_role(record, actor.into())
                    .await
            }
            other => other,
        };
        if let Err(e) = based {
            self.undo_create(record, &actor.user).await;
            let _ = self.access.forget_repo(&record.id).await;
            return Err(e);
        }
        self.access.watch_by_default(&record.id, &actor.user).await;
        self.record(record, actor.into(), AuditAction::RepoCreated, detail)
            .await
    }

    async fn commit_starter(&self, record: &RepoRecord, who: &UserId, default: Mode) -> Result<()> {
        let principal = self.access.principal(&record.id, who).await?;
        let service = self.service_for(record).await?;
        let content = service
            .upload_blob(starter_policy(default).into_bytes())
            .await?;
        service
            .checkin(
                &principal,
                &RepoPath::new(POLICY_PATH)?,
                content,
                None,
                "Initial policy".into(),
            )
            .await?;
        Ok(())
    }

    /// Removes a repository whose creation did not complete, queueing its deletion after the creation event.
    async fn undo_create(&self, record: &RepoRecord, actor: &UserId) {
        undo_create(&self.meta, &self.access, record, actor).await;
    }

    /// Makes the creator admin; in an organization, also re-checks they are still a member.
    async fn add_creator(
        &self,
        record: &RepoRecord,
        owner: &UserId,
        in_org: bool,
        creator: &UserId,
    ) -> Result<()> {
        self.access.add_creator(&record.id, creator).await?;
        if in_org && self.access.org_role(owner, creator).await?.is_none() {
            return Err(PynError::NotOrgMember(owner.to_string()));
        }
        Ok(())
    }

    /// One page of the repositories the identity belongs to (every repository for the development identity),
    /// optionally one owner's, ordered by address after `after` (`owner/name`), with the identity's role in each.
    /// `query` keeps those whose address contains it, case-insensitively.
    pub async fn list(
        &self,
        who: &Identity,
        owner: Option<&UserId>,
        query: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(RepoRecord, Option<Role>)>, Option<String>)> {
        let query = crate::access_service::organizations::search_term(query)?;
        let after = after.map(repo_cursor).transpose()?;
        let mut found: Vec<RepoRecord> = match &who.credential {
            Credential::Unrestricted => self.meta.list_repos(owner).await?,
            Credential::Service(_) => Vec::new(),
            Credential::Session | Credential::AccessSession(_) | Credential::Token(_) => {
                let ids = self.access.repos_of(&who.user).await?;
                self.meta
                    .repos_by_id(&ids)
                    .await?
                    .into_iter()
                    .filter(|r| owner.is_none_or(|o| *o == r.owner))
                    .filter(|r| match &who.credential {
                        Credential::Token(t) => t.covers(&r.id, &r.owner),
                        _ => true,
                    })
                    .collect()
            }
        };
        found.retain(|r| {
            after
                .as_ref()
                .is_none_or(|(o, n)| (r.owner.as_str(), r.name.as_str()) > (o.as_str(), *n))
                && query
                    .as_deref()
                    .is_none_or(|q| r.address().to_lowercase().contains(q))
        });
        found.sort_by(|a, b| (a.owner.as_str(), &a.name).cmp(&(b.owner.as_str(), &b.name)));
        let (found, next) = cut(found, limit, RepoRecord::address);
        Ok((self.with_roles(found, Some(who)).await?, next))
    }

    /// One page of every repository of any visibility ordered by address, for a server administrator, and the address
    /// to pass back as `after` for the next page. `query` matches the address, case-insensitively.
    pub async fn list_all(
        &self,
        actor: &Identity,
        query: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<RepoRecord>, Option<String>)> {
        actor.require_full_scope()?;
        if !self.access.is_server_admin(actor).await? {
            return Err(PynError::ServerAdminRequired);
        }
        let query = crate::access_service::organizations::search_term(query)?;
        let limit = limit.max(1);
        let after = after.map(repo_cursor).transpose()?;
        let found = self
            .meta
            .list_repos_page(
                query.as_deref(),
                after.as_ref().map(|(o, n)| (o, *n)),
                limit.saturating_add(1),
            )
            .await?;
        Ok(cut(found, limit, RepoRecord::address))
    }

    /// One page of public repositories ordered by address, strictly after `after` (`owner/name`), with the caller's
    /// role in each and the address to pass back for the next page. Works without an identity.
    pub async fn list_public(
        &self,
        who: Option<&Identity>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(RepoRecord, Option<Role>)>, Option<String>)> {
        let limit = limit.max(1);
        let after = after.map(repo_cursor).transpose()?;
        let found = self
            .meta
            .list_public_repos(
                after.as_ref().map(|(o, n)| (o, *n)),
                limit.saturating_add(1),
            )
            .await?;
        let (found, next) = cut(found, limit, RepoRecord::address);
        Ok((self.with_roles(found, who).await?, next))
    }

    /// One page of the live locks `Holder::lists` gives the caller, in every repository they can read and the credential
    /// covers (an `account_locks` read token: its creator), by address then path, after `after` (`owner/name/path`).
    pub async fn locks_of(
        &self,
        who: &Identity,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(RepoRecord, Lock)>, Option<String>)> {
        let after = after.map(repo_path_cursor).transpose()?;
        let mut out = self.readable_locks_of(who).await?;
        out.retain(|(r, l)| {
            after
                .as_ref()
                .is_none_or(|(a, p)| (r.address().as_str(), l.path.as_str()) > (a.as_str(), *p))
        });
        out.sort_by_cached_key(|(r, l)| (r.address(), l.path.clone()));
        Ok(cut(out, limit, |(r, l)| {
            format!("{}/{}", r.address(), l.path)
        }))
    }

    /// How many live locks `locks_of` lists in all, how many of those leases end within `within`, and how many within the
    /// `lock.expiring` lead.
    pub async fn lock_counts_of(&self, who: &Identity, within: Duration) -> Result<LockCounts> {
        let now = self.clock.now();
        let all = self.readable_locks_of(who).await?;
        let ending = all
            .iter()
            .filter(|(_, l)| l.expires_at - now < within)
            .count();
        let repos: HashSet<_> = all.iter().map(|(r, _)| r.id.clone()).collect();
        let repos: Vec<_> = repos.into_iter().collect();
        let expiring_soon = self
            .meta
            .count_expiring_locks_of(
                who.claimant().holder(),
                &repos,
                now,
                self.lock_expiring_lead(),
            )
            .await?;
        Ok(LockCounts {
            held: all.len() as u64,
            ending_within: ending as u64,
            expiring_soon,
        })
    }

    /// The caller's live locks in the repositories they can read and the credential covers, in no order.
    async fn readable_locks_of(&self, who: &Identity) -> Result<Vec<(RepoRecord, Lock)>> {
        let creator = Identity {
            user: who.user.clone(),
            credential: Credential::Session,
        };
        let claimant = who.claimant();
        let who = if who.holds_account_grant(crate::access::needs::ACCOUNT_LOCKS_READ) {
            &creator
        } else {
            who
        };
        let mut out = Vec::new();
        let mut readable: HashMap<crate::RepoId, Option<RepoRecord>> = HashMap::new();
        let held = self
            .meta
            .list_locks_of(claimant.holder(), self.clock.now())
            .await?;
        for (id, lock) in held {
            if !self.access.covers(&id, who).await? {
                continue;
            }
            if !readable.contains_key(&id) {
                let record = match self.meta.get_repo(&id).await? {
                    Some(r) => match self.principal_for(&r, Some(who)).await? {
                        Some(p) if may_list_locks(&r, who, &p) => Some(r),
                        _ => None,
                    },
                    None => None,
                };
                readable.insert(id.clone(), record);
            }
            if let Some(Some(record)) = readable.get(&id) {
                out.push((record.clone(), lock));
            }
        }
        Ok(out)
    }

    /// Only the owner (or an owner of the owning organization), holding admin rights in the repository, may
    /// rename, delete or reconfigure it.
    async fn require_owner_admin(&self, actor: &Identity, record: &RepoRecord) -> Result<()> {
        if record.owner != actor.user {
            if !self.access.is_org(&record.owner).await? {
                return Err(PynError::NotNamespaceOwner(record.owner.to_string()));
            }
            self.access
                .require_org_owner(&record.owner, &actor.user)
                .await?;
        }
        let held = self.access.principal_or_none(&record.id, actor).await?;
        held.require(Permission::ManageRoles)
    }

    pub async fn update(
        &self,
        actor: &Identity,
        record: &RepoRecord,
        mut update: RepoUpdate,
    ) -> Result<RepoRecord> {
        self.require_owner_admin(actor, record).await?;
        record.ensure_writable()?;
        self.access.ensure_owner_writable(&record.owner).await?;
        if let Some(name) = &update.name {
            update.name = Some(repo::validate_name(name)?);
        }
        if update.visibility == Some(Visibility::Public) {
            self.require_public_source(record).await?;
        }
        if let Some(settings) = update.settings {
            let settings = settings.validate()?;
            if settings.max_locks != record.settings.max_locks
                && self.lock_limit(record).await?.from_policy
            {
                return Err(PynError::InvalidRequest(
                    "the lock limit is set by .pyn/pyn.toml; change it there".into(),
                ));
            }
            update.settings = Some(settings);
        }
        if let Some(description) = update.description.take() {
            update.description = Some(repo::validate_description(description)?);
        }
        if let Some(links) = update.links.take() {
            update.links = Some(repo::validate_links(links)?);
        }
        if let Some(topics) = update.topics.take() {
            update.topics = Some(crate::languages::validate_topics(topics)?);
        }
        let mut moved_default = None;
        if let Some(to) = update.default_branch.take() {
            let service = self.service_for(record).await?;
            let from = service.default_branch_name().await?;
            if from != to {
                update.default_heads = service.check_default_change(&to).await?;
                moved_default = Some((from, to.clone()));
                update.default_branch = Some(to);
            }
        }
        let mut events = Vec::new();
        if let Some(name) = update.name.as_ref().filter(|n| **n != record.name) {
            let owner_id = self.access.account_id(&record.owner).await?;
            events.push(self.access.draft(DomainEvent::RepositoryRenamed {
                repo_id: record.id.clone(),
                owner: record.owner.clone(),
                owner_id,
                name: name.clone(),
                previous_name: record.name.clone(),
                actor: actor.user.clone(),
            })?);
        }
        let updated = self
            .meta
            .update_repo_with_events(&record.id, update, &events)
            .await?;
        let visibility = if record.visibility == updated.visibility {
            updated.visibility.to_string()
        } else {
            format!("visibility {} -> {}", record.visibility, updated.visibility)
        };
        let mut detail = format!(
            "{} -> {} ({visibility}, lease {}h{})",
            record.address(),
            updated.address(),
            updated.settings.lease_hours,
            limit_detail(&updated.settings)
        );
        let about = [
            (
                "description",
                record.about.description != updated.about.description,
            ),
            ("links", record.about.links != updated.about.links),
            ("topics", record.about.topics != updated.about.topics),
            ("icon", record.about.icon != updated.about.icon),
        ];
        let changed: Vec<_> = about.iter().filter(|(_, c)| *c).map(|(f, _)| *f).collect();
        if !changed.is_empty() {
            detail.push_str(&format!(", changed {}", changed.join(", ")));
        }
        if let Some((from, to)) = moved_default {
            detail.push_str(&format!(", default branch {from} -> {to}"));
        }
        self.record(&updated, actor.into(), AuditAction::RepoUpdated, detail)
            .await?;
        Ok(updated)
    }

    /// Whether `delete` would pass its permission checks for the actor, as its credential narrows its role.
    pub async fn may_delete(&self, actor: &Identity, record: &RepoRecord) -> Result<bool> {
        match self.require_deletable(actor, record).await {
            Ok(()) => Ok(true),
            Err(
                PynError::NotNamespaceOwner(_)
                | PynError::NotOrgOwner(_)
                | PynError::Forbidden(_)
                | PynError::FullSignInRequired
                | PynError::OwnerFrozen { .. }
                | PynError::RepoReadOnly { .. },
            ) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn require_deletable(&self, actor: &Identity, record: &RepoRecord) -> Result<()> {
        self.require_owner_admin(actor, record).await?;
        record.ensure_writable()?;
        self.access.ensure_owner_writable(&record.owner).await
    }

    /// Removes the repository, its locks, revisions, access and stored content. Its audit log stays and ends with the
    /// deletion; one refused as `ServerBusy` changes nothing and may be tried again.
    pub async fn delete(&self, actor: &Identity, record: &RepoRecord) -> Result<()> {
        self.require_deletable(actor, record).await?;
        let detail = format!("deleted {}", record.address());
        let entry = self.audit_entry(actor.into(), AuditAction::RepoDeleted, detail);
        let owner_id = self.access.account_id(&record.owner).await?;
        let scope = RepoScope::new(owner_id.clone(), record.id.clone());
        let deleted = self.access.draft(DomainEvent::RepositoryDeleted {
            repo_id: record.id.clone(),
            owner: record.owner.clone(),
            owner_id,
            name: record.name.clone(),
            actor: actor.user.clone(),
        })?;
        let (meta, objects, id) = (self.meta.clone(), self.objects.clone(), record.id.clone());
        let audit = self.audit.clone();
        let in_store = crate::audit::kept_by(audit.as_ref(), &meta);
        self.access
            .queue_removal(&Removal::Repo(scope.clone()))
            .await?;
        // Spawned so that a dropped request cannot leave the objects behind or the deletion out of the log.
        let logged = tokio::spawn(crate::correlation::carry(async move {
            let removed = meta
                .delete_repo_with_events(&id, &[deleted], in_store.then_some(&entry))
                .await?;
            let log = AuditScope::Repo(id.clone());
            let logged = match (removed, in_store) {
                (false, _) => Ok(()),
                (true, true) => {
                    audit.appended(&log, &[entry]);
                    Ok(())
                }
                (true, false) => audit.record(&log, entry).await,
            };
            if let Err(e) = objects.delete_repo(&scope).await {
                tracing::warn!(repo = %id, error = %e, "the deleted repository's objects could not be removed; it will be retried");
            }
            Ok::<_, PynError>(logged)
        }).instrument(tracing::Span::current()))
        .await
        .map_err(|e| PynError::Storage(e.to_string()))??;
        self.services.locked().remove(&record.id);
        self.access.forget_repo(&record.id).await?;
        logged
    }
}

/// How often a creation that failed asks for its repository's deletion while the store is busy; each time has waited.
const UNDO_ATTEMPTS: usize = 10;

/// `undo_create` on shared handles, so a spawned task can run it. Whether the repository is gone.
pub(crate) async fn undo_create(
    meta: &Arc<dyn MetadataStore>,
    access: &AccessService,
    record: &RepoRecord,
    actor: &UserId,
) -> bool {
    let deleted = delete_created(meta, access, record, actor).await;
    if let Err(e) = &deleted {
        tracing::error!(
            repository = record.address(),
            id = %record.id,
            error = %e,
            "a repository whose creation failed could not be removed"
        );
    }
    deleted.is_ok()
}

async fn delete_created(
    meta: &Arc<dyn MetadataStore>,
    access: &AccessService,
    record: &RepoRecord,
    actor: &UserId,
) -> Result<()> {
    let owner_id = access.account_id(&record.owner).await?;
    let events: Vec<_> = access
        .draft(DomainEvent::RepositoryDeleted {
            repo_id: record.id.clone(),
            owner: record.owner.clone(),
            owner_id,
            name: record.name.clone(),
            actor: actor.clone(),
        })
        .into_iter()
        .collect();
    let mut attempt = 1;
    loop {
        let deleted = meta
            .delete_repo_with_events(&record.id, &events, None)
            .await;
        match deleted {
            Err(PynError::ServerBusy) if attempt < UNDO_ATTEMPTS => attempt += 1,
            other => return other.map(|_| ()),
        }
    }
}
