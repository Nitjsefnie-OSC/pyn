use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::access::AccountKind;
use crate::repo::Visibility;
use crate::sync::Locked;
use crate::{
    AccountId, EventDraft, Limits, Lock, ObjectId, PynError, RepoId, RepoPath, Result, UserId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    Repositories,
    Members,
    StorageBytes,
    Locks,
}

/// An operation refused at the resource owner's limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitReached {
    pub owner: UserId,
    pub owner_id: AccountId,
    pub kind: LimitKind,
    pub value: u64,
}

/// A change to an account, organization, repository or owner limits, as a plain fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainEvent {
    AccountCreated {
        user: UserId,
        user_id: AccountId,
        pending_approval: bool,
    },
    AccountApproved {
        user: UserId,
        user_id: AccountId,
        actor: UserId,
    },
    AccountDisabled {
        user: UserId,
        user_id: AccountId,
        actor: UserId,
        reason: Option<String>,
    },
    AccountEnabled {
        user: UserId,
        user_id: AccountId,
        actor: UserId,
    },
    AccountDeletionScheduled {
        user: UserId,
        user_id: AccountId,
        actor: UserId,
        by_owner: bool,
        reason: Option<String>,
        purge_at: DateTime<Utc>,
    },
    AccountDeletionRestored {
        user: UserId,
        user_id: AccountId,
    },
    AccountDeleted {
        user: UserId,
        user_id: AccountId,
        actor: UserId,
        reason: Option<String>,
    },
    AccountRenamed {
        old_name: UserId,
        new_name: UserId,
        user_id: AccountId,
        actor: UserId,
    },
    OrganizationCreated {
        name: UserId,
        org_id: AccountId,
        owner: UserId,
        owner_id: AccountId,
        actor: UserId,
    },
    OrganizationDeleted {
        name: UserId,
        org_id: AccountId,
        actor: UserId,
    },
    RepositoryCreated {
        repo_id: RepoId,
        owner: UserId,
        owner_id: AccountId,
        name: String,
        visibility: Visibility,
        actor: UserId,
    },
    RepositoryRenamed {
        repo_id: RepoId,
        owner: UserId,
        owner_id: AccountId,
        name: String,
        previous_name: String,
        actor: UserId,
    },
    RepositoryDeleted {
        repo_id: RepoId,
        owner: UserId,
        owner_id: AccountId,
        name: String,
        actor: UserId,
    },
    RepositoryStorageCapChanged {
        repo_id: RepoId,
        owner: UserId,
        owner_id: AccountId,
        name: String,
        storage_cap: Option<u64>,
        actor: UserId,
    },
    OwnerLimitsChanged {
        owner: UserId,
        owner_id: AccountId,
        kind: AccountKind,
        limits: Limits,
        actor: UserId,
    },
    OwnerFrozen {
        owner: UserId,
        owner_id: AccountId,
        kind: AccountKind,
        reason: String,
        actor: UserId,
    },
    OwnerUnfrozen {
        owner: UserId,
        owner_id: AccountId,
        kind: AccountKind,
        actor: UserId,
    },
    LockAcquired {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        path: RepoPath,
        holder: UserId,
        expires_at: DateTime<Utc>,
        /// The administrator acting as `holder` in an access session.
        acting_admin: Option<UserId>,
    },
    LockReleased {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        path: RepoPath,
        holder: UserId,
        /// `checkin` when a revision consumed the lock; none for an explicit release.
        reason: Option<String>,
        acting_admin: Option<UserId>,
    },
    /// A live lease ends within the warning lead; raised once per lease.
    LockExpiring {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        path: RepoPath,
        holder: UserId,
        expires_at: DateTime<Utc>,
        /// The latest a renewal can move the lease to, when the policy caps the hold.
        renewable_until: Option<DateTime<Utc>>,
    },
    /// A lease that lapsed and was taken over; `expires_at` is when it ran out.
    LockExpired {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        path: RepoPath,
        holder: UserId,
        expires_at: DateTime<Utc>,
    },
    LockForced {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        path: RepoPath,
        holder: UserId,
        actor: UserId,
        reason: Option<String>,
        /// The administrator acting as `actor` in an access session.
        acting_admin: Option<UserId>,
    },
    /// A branch moved to a new head.
    RevisionCreated {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        branch: String,
        kind: RevisionKind,
        head: ObjectId,
        previous: Option<ObjectId>,
        actor: UserId,
    },
    /// A policy revision was recorded and applied.
    PolicyChanged {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        revision: u64,
        commit: ObjectId,
        actor: UserId,
    },
    /// Who may do what in the repository changed; `change` names the kind and `detail` is the audit text.
    MemberChanged {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        change: String,
        detail: String,
        actor: UserId,
    },
    /// A branch was created, deleted or renamed.
    BranchChanged {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        kind: BranchAction,
        branch: String,
        previous_name: Option<String>,
        head: Option<ObjectId>,
        actor: UserId,
    },
    /// A pull request was opened, closed, reopened or merged.
    PullChanged {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        kind: PullAction,
        number: u64,
        title: String,
        base: String,
        head: String,
        author: UserId,
        merge_commit: Option<ObjectId>,
        actor: UserId,
    },
    /// A review was submitted on a pull request.
    PullReviewed {
        owner: UserId,
        owner_id: AccountId,
        repo: String,
        repo_id: RepoId,
        number: u64,
        review: u64,
        state: String,
        commit: ObjectId,
        reviewer: UserId,
    },
    /// A test delivery a repository administrator asked for.
    WebhookPing {
        owner: UserId,
        owner_id: AccountId,
        /// The repository's name and id; none for an organization's webhook.
        repo: Option<(String, RepoId)>,
        webhook_id: i64,
        actor: UserId,
    },
}

/// What happened to a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchAction {
    Created,
    Deleted,
    Renamed,
}

impl BranchAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
        }
    }
}

/// What happened to a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullAction {
    Opened,
    Closed,
    Reopened,
    Merged,
}

impl PullAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Closed => "closed",
            Self::Reopened => "reopened",
            Self::Merged => "merged",
        }
    }
}

/// A branch created, deleted or renamed in a store's transaction. `head` is the commit it pointed at; `previous_name`
/// is set for a rename.
#[derive(Debug, Clone, Copy)]
pub struct BranchEvent<'a> {
    pub kind: BranchAction,
    pub branch: &'a str,
    pub previous_name: Option<&'a str>,
    pub head: Option<&'a ObjectId>,
}

/// How a branch came to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionKind {
    Checkin,
    Restore,
    Push,
    Merge,
    FastForward,
}

impl RevisionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checkin => "checkin",
            Self::Restore => "restore",
            Self::Push => "push",
            Self::Merge => "merge",
            Self::FastForward => "fast_forward",
        }
    }
}

/// A branch that moved in a store's transaction: `previous` is its head before, `head` after.
#[derive(Debug, Clone, Copy)]
pub struct BranchMove<'a> {
    pub branch: &'a str,
    pub kind: RevisionKind,
    pub previous: Option<&'a ObjectId>,
    pub head: &'a ObjectId,
}

/// The default branch's move to a head whose policy file is at `revision`.
#[derive(Debug, Clone, Copy)]
pub struct PolicyMove<'a> {
    pub revision: u64,
    pub head: &'a ObjectId,
}

/// What a store did to a lock, handed to the builder that turns it into a queued event.
#[derive(Debug, Clone, Copy)]
pub enum LockChange<'a> {
    Acquired(&'a Lock),
    Released(&'a Lock),
    /// Consumed by a revision of its path.
    CheckedIn(&'a Lock),
    /// A live lease entered the warning lead.
    Expiring(&'a Lock),
    Expired(&'a Lock),
    Forced(&'a Lock),
    /// A commit, push or merge moved a branch.
    BranchMoved(BranchMove<'a>),
    /// The default branch moved to a head with another policy revision.
    PolicyMoved(PolicyMove<'a>),
    /// A branch was created, deleted or renamed.
    Branch(BranchEvent<'a>),
}

/// Builds the event for a lock change inside the store's transaction, once the change is known.
pub type LockEventBuilder<'a> = &'a (dyn Fn(LockChange<'_>) -> Result<EventDraft> + Send + Sync);

impl DomainEvent {
    /// The repository a lock or repository event belongs to; none for other events.
    pub fn repo_id(&self) -> Option<&RepoId> {
        match self {
            Self::RepositoryCreated { repo_id, .. }
            | Self::RepositoryRenamed { repo_id, .. }
            | Self::RepositoryDeleted { repo_id, .. }
            | Self::RepositoryStorageCapChanged { repo_id, .. }
            | Self::LockAcquired { repo_id, .. }
            | Self::LockReleased { repo_id, .. }
            | Self::LockExpiring { repo_id, .. }
            | Self::LockExpired { repo_id, .. }
            | Self::LockForced { repo_id, .. }
            | Self::RevisionCreated { repo_id, .. }
            | Self::PolicyChanged { repo_id, .. }
            | Self::BranchChanged { repo_id, .. }
            | Self::PullChanged { repo_id, .. }
            | Self::PullReviewed { repo_id, .. }
            | Self::MemberChanged { repo_id, .. } => Some(repo_id),
            Self::WebhookPing { repo, .. } => repo.as_ref().map(|(_, id)| id),
            _ => None,
        }
    }

    /// The owner of an event an organization's webhooks may receive (when that owner is an organization).
    pub fn org_event_owner(&self) -> Option<&AccountId> {
        match self {
            Self::RepositoryCreated { owner_id, .. }
            | Self::RepositoryRenamed { owner_id, .. }
            | Self::RepositoryDeleted { owner_id, .. }
            | Self::RepositoryStorageCapChanged { owner_id, .. }
            | Self::OwnerLimitsChanged { owner_id, .. }
            | Self::OwnerFrozen { owner_id, .. }
            | Self::OwnerUnfrozen { owner_id, .. } => Some(owner_id),
            _ => None,
        }
    }

    pub fn event_type(&self) -> &'static str {
        match self {
            Self::AccountCreated { .. } => "account.created",
            Self::AccountApproved { .. } => "account.approved",
            Self::AccountDisabled { .. } => "account.disabled",
            Self::AccountEnabled { .. } => "account.enabled",
            Self::AccountDeletionScheduled { .. } => "account.deletion_scheduled",
            Self::AccountDeletionRestored { .. } => "account.deletion_restored",
            Self::AccountDeleted { .. } => "account.deleted",
            Self::AccountRenamed { .. } => "account.renamed",
            Self::OrganizationCreated { .. } => "organization.created",
            Self::OrganizationDeleted { .. } => "organization.deleted",
            Self::RepositoryCreated { .. } => "repository.created",
            Self::RepositoryRenamed { .. } => "repository.renamed",
            Self::RepositoryDeleted { .. } => "repository.deleted",
            Self::RepositoryStorageCapChanged { .. } => "repository.storage_cap_changed",
            Self::OwnerLimitsChanged { .. } => "owner.limits_changed",
            Self::OwnerFrozen { .. } => "owner.frozen",
            Self::OwnerUnfrozen { .. } => "owner.unfrozen",
            Self::LockAcquired { .. } => "lock.acquired",
            Self::LockReleased { .. } => "lock.released",
            Self::LockExpiring { .. } => "lock.expiring",
            Self::LockExpired { .. } => "lock.expired",
            Self::LockForced { .. } => "lock.forced",
            Self::RevisionCreated { .. } => "revision.created",
            Self::PolicyChanged { .. } => "policy.changed",
            Self::BranchChanged { kind, .. } => match kind {
                BranchAction::Created => "branch.created",
                BranchAction::Deleted => "branch.deleted",
                BranchAction::Renamed => "branch.renamed",
            },
            Self::PullChanged { kind, .. } => match kind {
                PullAction::Opened => "pull.opened",
                PullAction::Closed => "pull.closed",
                PullAction::Reopened => "pull.reopened",
                PullAction::Merged => "pull.merged",
            },
            Self::PullReviewed { .. } => "pull.reviewed",
            Self::MemberChanged { .. } => "member.changed",
            Self::WebhookPing { .. } => "ping",
        }
    }
}

/// The lock of an agent token that ended, with the repository it was in.
#[derive(Debug, Clone, Copy)]
pub struct AgentRelease<'a> {
    pub lock: &'a Lock,
    pub repo_id: &'a RepoId,
    pub repo: &'a str,
    pub owner: &'a UserId,
    pub owner_id: &'a AccountId,
}

/// What a lock released with an agent token leaves: its event and, for a store that keeps the audit log, the entry
/// written in the same transaction.
pub struct AgentReleased {
    pub event: EventDraft,
    pub audit: Option<crate::NewAuditEvent>,
}

impl From<EventDraft> for AgentReleased {
    fn from(event: EventDraft) -> Self {
        Self { event, audit: None }
    }
}

/// Builds what each lock released with an agent token leaves, inside the transaction that ends the token.
pub type AgentReleaseBuilder<'a> =
    &'a (dyn Fn(AgentRelease<'_>) -> Result<AgentReleased> + Send + Sync);

/// Builds the owner's changed limits into an event inside the store's transaction, from the stored result.
pub type LimitsEvent<'a> = &'a (dyn Fn(&Limits) -> Result<EventDraft> + Send + Sync);

/// Records limit refusals and turns domain facts into queueable events; the implementation owns the wire format.
#[async_trait]
pub trait LimitEvents: Send + Sync {
    async fn record(&self, event: LimitReached, now: DateTime<Utc>) -> Result<()>;

    fn draft(&self, event: DomainEvent, now: DateTime<Utc>) -> Result<EventDraft>;
}

/// Keeps the domain facts, for tests.
#[derive(Debug, Default)]
pub struct MemoryLimitEvents {
    recorded: Mutex<Vec<LimitReached>>,
}

impl MemoryLimitEvents {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorded(&self) -> Vec<LimitReached> {
        self.recorded.locked().clone()
    }
}

#[async_trait]
impl LimitEvents for MemoryLimitEvents {
    async fn record(&self, event: LimitReached, _now: DateTime<Utc>) -> Result<()> {
        self.recorded.locked().push(event);
        Ok(())
    }

    fn draft(&self, event: DomainEvent, now: DateTime<Utc>) -> Result<EventDraft> {
        let event_type = event.event_type();
        Ok(EventDraft {
            event_type: event_type.into(),
            payload: format!("{{\"type\":\"{event_type}\"}}"),
            at: now,
            repo_id: event.repo_id().map(|r| r.to_string()),
            owner_id: event.org_event_owner().map(|o| o.to_string()),
        })
    }
}

pub(crate) async fn limit_result<T>(
    events: &dyn LimitEvents,
    owner: &UserId,
    owner_id: impl std::future::Future<Output = Result<AccountId>>,
    result: Result<T>,
    now: DateTime<Utc>,
) -> Result<T> {
    let (kind, value) = match &result {
        Err(PynError::RepoLimitReached { limit, .. }) => (LimitKind::Repositories, *limit),
        Err(PynError::MemberLimitReached { limit, .. }) => (LimitKind::Members, *limit),
        Err(
            PynError::StorageLimitReached { limit, .. }
            | PynError::ForkStorageLimitReached { limit, .. },
        ) => (LimitKind::StorageBytes, *limit),
        Err(PynError::LockLimitReached { limit }) => (LimitKind::Locks, u64::from(*limit)),
        _ => return result,
    };
    let recorded = match owner_id.await {
        Ok(owner_id) => {
            events
                .record(
                    LimitReached {
                        owner: owner.clone(),
                        owner_id,
                        kind,
                        value,
                    },
                    now,
                )
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = recorded {
        tracing::warn!(%owner, ?kind, %error, "failed to record limit reached event");
    }
    result
}
