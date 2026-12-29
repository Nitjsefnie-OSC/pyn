//! Lifecycle event schema: the JSON body of a webhook delivery. Event types are an open set, so a receiver
//! must keep working when a type it does not know arrives.

use chrono::{DateTime, Utc};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use utoipa::ToSchema;

use crate::{Limits, OwnerKind};

/// The envelope version this build writes. Adding an event type or an optional `data` field keeps it; a breaking
/// change to the envelope or to an existing payload raises it.
pub const EVENT_VERSION: u32 = 1;

/// Which limit an owner ran into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    Repositories,
    Members,
    StorageBytes,
    Locks,
}

/// `account.created`: a new account exists (sign-up, external sign-in or an administrator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountCreatedData {
    pub user: String,
    /// The account's stable id.
    pub user_id: String,
    /// True when an administrator must approve the account before it can sign in.
    pub pending_approval: bool,
}

/// `account.approved`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountApprovedData {
    pub user: String,
    pub user_id: String,
    /// The administrator or service credential that approved it.
    pub actor: String,
}

/// `account.disabled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountDisabledData {
    pub user: String,
    pub user_id: String,
    pub actor: String,
    /// The reason given when it was disabled, if any.
    #[schema(required = true)]
    pub reason: Option<String>,
}

/// `account.enabled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountEnabledData {
    pub user: String,
    pub user_id: String,
    pub actor: String,
}

/// `account.deletion_scheduled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountDeletionScheduledData {
    pub user: String,
    pub user_id: String,
    /// The account itself (self-service) or the administrator that scheduled it.
    pub actor: String,
    /// True when the account holder scheduled it and may restore it until `purge_at`.
    pub by_owner: bool,
    /// An administrator's reason; null for self-service.
    #[schema(required = true)]
    pub reason: Option<String>,
    /// When the account is deleted unless restored.
    pub purge_at: DateTime<Utc>,
}

/// `account.deletion_restored`: the account holder cancelled a scheduled deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountDeletionRestoredData {
    pub user: String,
    pub user_id: String,
}

/// `account.deleted`: the account was purged. Its name stays reserved; history keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountDeletedData {
    pub user: String,
    pub user_id: String,
    /// The administrator that deleted it, or `@account-deletion` for the server's timers.
    pub actor: String,
    #[schema(required = true)]
    pub reason: Option<String>,
}

/// `account.renamed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountRenamedData {
    pub old_name: String,
    pub new_name: String,
    pub user_id: String,
    /// Who renamed it: the account itself.
    pub actor: String,
}

/// `organization.created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrganizationCreatedData {
    pub name: String,
    /// The organization's stable id.
    pub org_id: String,
    /// The organization's first owner.
    pub owner: String,
    pub owner_id: String,
    pub actor: String,
}

/// `organization.deleted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrganizationDeletedData {
    pub name: String,
    /// The deleted organization's id, never issued again.
    pub org_id: String,
    pub actor: String,
}

/// `repository.created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepositoryCreatedData {
    /// The repository's stable id.
    pub repo_id: String,
    pub owner: String,
    pub owner_id: String,
    pub name: String,
    pub visibility: crate::Visibility,
    pub actor: String,
}

/// `repository.renamed`: the name changed; the owner never does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepositoryRenamedData {
    /// Unchanged by the rename: re-key on it.
    pub repo_id: String,
    pub owner: String,
    pub owner_id: String,
    pub name: String,
    pub previous_name: String,
    pub actor: String,
}

/// `repository.deleted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepositoryDeletedData {
    /// The deleted repository's id, never issued again.
    pub repo_id: String,
    pub owner: String,
    pub owner_id: String,
    pub name: String,
    pub actor: String,
}

/// `repository.storage_cap_changed`: a repository's own storage cap was set or removed; `storage_cap` is the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RepositoryStorageCapChangedData {
    pub repo_id: String,
    pub owner: String,
    pub owner_id: String,
    pub name: String,
    /// Bytes the repository may store; null when it has no cap of its own.
    #[schema(required = true)]
    pub storage_cap: Option<u64>,
    pub actor: String,
}

/// `owner.limits_changed`: an owner's own limits were set; `limits` is the result, null meaning the server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerLimitsChangedData {
    pub owner: String,
    pub owner_id: String,
    pub kind: OwnerKind,
    pub limits: Limits,
    pub actor: String,
}

/// `owner.frozen`: every write under the owner is refused until it is unfrozen. Refreezing an owner raises it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerFrozenData {
    pub owner: String,
    pub owner_id: String,
    pub kind: OwnerKind,
    pub reason: String,
    pub actor: String,
}

/// `owner.unfrozen`: writes under the owner work again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerUnfrozenData {
    pub owner: String,
    pub owner_id: String,
    pub kind: OwnerKind,
    pub actor: String,
}

/// `owner.limit_reached`: an operation was refused because the owner is at a limit. It names no actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OwnerLimitReachedData {
    pub owner: String,
    pub owner_id: String,
    pub limit: LimitKind,
    /// The limit in force when the operation was refused.
    pub value: u64,
}

/// `lock.acquired`: a path was locked, including when a lapsed lease was taken over. A renewal raises nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockAcquiredData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub path: String,
    /// Member-only in a repository's lock stream; always present in a webhook delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    pub expires_at: DateTime<Utc>,
    /// The administrator who acted as `holder` in an access session; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_admin: Option<String>,
}

/// `lock.released`: the holder released the lock, or a check-in consumed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockReleasedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub path: String,
    /// Member-only in a repository's lock stream; always present in a webhook delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// `checkin` when a revision of the path consumed the lock; null for an explicit release.
    #[schema(required = true)]
    pub reason: Option<String>,
    /// The administrator who acted as `holder` in an access session; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_admin: Option<String>,
}

/// `lock.expiring`: a live lease ends within the server's warning lead (`PYN_LOCK_EXPIRING_MINUTES`). Raised once per
/// lease: a renewal starts a new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockExpiringData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub path: String,
    /// Member-only in a repository's lock stream; always present in a webhook delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// When the lease ends unless renewed.
    pub expires_at: DateTime<Utc>,
    /// The latest a renewal can move the lease to, under the policy's `meta.max_lease_hours`; null when it sets none.
    #[schema(required = true)]
    pub renewable_until: Option<DateTime<Utc>>,
}

/// `lock.expired`: a lease ran out. A periodic sweep raises it, or a new lock on the path if that comes first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockExpiredData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub path: String,
    /// Who held the lapsed lease. Member-only in a repository's lock stream; always present in a webhook delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// When the lease ran out.
    pub expires_at: DateTime<Utc>,
}

/// `lock.forced`: a live lock was removed without its holder, by a forced unlock or a policy change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LockForcedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub path: String,
    /// Whose lock was removed. Member-only in a repository's lock stream, like `actor`; both are always present in a
    /// webhook delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Null in a repository's lock stream for a caller with no role in the repository.
    #[schema(required = true)]
    pub reason: Option<String>,
    /// The administrator who acted as `actor` in an access session; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acting_admin: Option<String>,
}

/// How a branch came to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevisionKind {
    Checkin,
    Restore,
    Push,
    Merge,
    FastForward,
}

/// `revision.created`: a branch moved to a new head by a check-in, a restore, a push, a merge or a fast-forward. One
/// event per move: a push of several commits raises one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RevisionCreatedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub branch: String,
    pub kind: RevisionKind,
    /// The branch's new head commit.
    pub head: String,
    /// Its head before the move; null for a branch that had none.
    #[schema(required = true)]
    pub previous: Option<String>,
    pub actor: String,
}

/// `policy.changed`: the default branch moved to a head whose policy file (`.pyn/pyn.toml`) is at another revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PolicyChangedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    /// The policy file's revision number at the new head; null when it has none, being a shared file.
    #[schema(required = true)]
    pub revision: Option<u64>,
    /// The default branch's new head commit.
    pub commit: String,
    pub actor: String,
}

/// `member.changed`: who may do what in the repository changed, queued in the transaction of the change. Provisional: `change` and `detail` are the audit
/// entry's kind and text, not a structured record of the grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MemberChangedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    /// `member_added`, `member_removed`, `role_changed`, `role_permissions_changed`, `team_access_set`,
    /// `team_access_removed` or `base_role_changed`.
    pub change: String,
    pub detail: String,
    pub actor: String,
}

/// `branch.created`, `branch.deleted` and `branch.renamed`. A push to a branch that did not exist raises
/// `branch.created` as well as `revision.created`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BranchEventData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    /// The branch's name; for a rename, the new one.
    pub branch: String,
    /// The old name of a renamed branch; null otherwise.
    #[schema(required = true)]
    pub previous_name: Option<String>,
    /// The commit the branch pointed at; null for a branch that had none.
    #[schema(required = true)]
    pub head: Option<String>,
    pub actor: String,
}

/// `pull.opened`, `pull.closed`, `pull.reopened` and `pull.merged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PullRequestEventData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub number: u64,
    pub title: String,
    /// The branch that moves when it merges.
    pub base: String,
    /// The branch whose commits are proposed.
    pub head: String,
    /// Who opened it.
    pub author: String,
    /// The commit a merge wrote, or the head's own for a fast-forward; null otherwise.
    #[schema(required = true)]
    pub merge_commit: Option<String>,
    /// Who did this.
    pub actor: String,
}

/// `pull.reviewed`: a review was submitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PullReviewedData {
    pub owner: String,
    pub owner_id: String,
    pub repo: String,
    pub repo_id: String,
    pub number: u64,
    /// The review's id.
    pub review: u64,
    /// `comment`, `approve` or `request_changes`.
    pub state: String,
    /// The head commit the review was given on.
    pub commit: String,
    pub reviewer: String,
}

/// `ping`: a test delivery that a repository administrator or an organization owner asked for. It goes to that webhook
/// alone and is not a type a webhook can list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PingData {
    pub owner: String,
    pub owner_id: String,
    /// The repository of a repository webhook; left out for an organization's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    /// The webhook the ping was sent to.
    pub webhook_id: i64,
    pub actor: String,
}

/// One lock change in a repository's stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LockStreamEvent {
    /// Resume after this event by passing it as `after`.
    pub cursor: String,
    /// The same envelope a webhook delivers: `lock.acquired`, `lock.released`, `lock.expiring`, `lock.expired` or
    /// `lock.forced`.
    pub event: Event,
}

/// A page of a repository's lock changes, oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LockStreamPage {
    pub events: Vec<LockStreamEvent>,
    /// Pass it as `after` to get what follows this page. It is the position of the last event returned, or of the
    /// request when none was; without `after` it is the position of now and `events` is empty.
    pub cursor: String,
}

/// The typed `data` of an event, chosen by its `type`.
#[derive(Debug, Clone, PartialEq)]
pub enum EventData {
    AccountCreated(AccountCreatedData),
    AccountApproved(AccountApprovedData),
    AccountDisabled(AccountDisabledData),
    AccountEnabled(AccountEnabledData),
    AccountDeletionScheduled(AccountDeletionScheduledData),
    AccountDeletionRestored(AccountDeletionRestoredData),
    AccountDeleted(AccountDeletedData),
    AccountRenamed(AccountRenamedData),
    OrganizationCreated(OrganizationCreatedData),
    OrganizationDeleted(OrganizationDeletedData),
    RepositoryCreated(RepositoryCreatedData),
    RepositoryRenamed(RepositoryRenamedData),
    RepositoryDeleted(RepositoryDeletedData),
    RepositoryStorageCapChanged(RepositoryStorageCapChangedData),
    OwnerLimitsChanged(OwnerLimitsChangedData),
    OwnerFrozen(OwnerFrozenData),
    OwnerUnfrozen(OwnerUnfrozenData),
    OwnerLimitReached(OwnerLimitReachedData),
    LockAcquired(LockAcquiredData),
    LockReleased(LockReleasedData),
    LockExpiring(LockExpiringData),
    LockExpired(LockExpiredData),
    LockForced(LockForcedData),
    RevisionCreated(RevisionCreatedData),
    PolicyChanged(PolicyChangedData),
    MemberChanged(MemberChangedData),
    BranchCreated(BranchEventData),
    BranchDeleted(BranchEventData),
    BranchRenamed(BranchEventData),
    PullOpened(PullRequestEventData),
    PullClosed(PullRequestEventData),
    PullReopened(PullRequestEventData),
    PullMerged(PullRequestEventData),
    PullReviewed(PullReviewedData),
    Ping(PingData),
    /// A type this build does not know, kept verbatim so it round-trips.
    Other {
        event_type: String,
        data: Value,
    },
}

/// Every event type this build knows.
pub const KNOWN_EVENT_TYPES: [&str; 34] = [
    "account.created",
    "account.approved",
    "account.disabled",
    "account.enabled",
    "account.deletion_scheduled",
    "account.deletion_restored",
    "account.deleted",
    "account.renamed",
    "organization.created",
    "organization.deleted",
    "repository.created",
    "repository.renamed",
    "repository.deleted",
    "repository.storage_cap_changed",
    "owner.limits_changed",
    "owner.frozen",
    "owner.unfrozen",
    "owner.limit_reached",
    "lock.acquired",
    "lock.released",
    "lock.expiring",
    "lock.expired",
    "lock.forced",
    "revision.created",
    "policy.changed",
    "member.changed",
    "branch.created",
    "branch.deleted",
    "branch.renamed",
    "pull.opened",
    "pull.closed",
    "pull.reopened",
    "pull.merged",
    "pull.reviewed",
];

/// Whose webhooks may list an event type: the server's, an organization's or a repository's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventScope {
    Server,
    Organization,
    Repository,
}

/// The server types that are also about one organization, which its own webhooks may list.
const ORGANIZATION_EVENT_TYPES: [&str; 8] = [
    "repository.created",
    "repository.renamed",
    "repository.deleted",
    "repository.storage_cap_changed",
    "owner.limits_changed",
    "owner.frozen",
    "owner.unfrozen",
    "owner.limit_reached",
];

/// The server or repository family of a known type; `None` for a type this build does not know.
pub fn event_type_scope(event_type: &str) -> Option<EventScope> {
    if !KNOWN_EVENT_TYPES.contains(&event_type) {
        return None;
    }
    Some(
        if [
            "lock.",
            "revision.",
            "policy.",
            "member.",
            "branch.",
            "pull.",
        ]
        .iter()
        .any(|p| event_type.starts_with(p))
        {
            EventScope::Repository
        } else {
            EventScope::Server
        },
    )
}

/// Whether a webhook of `scope` may list the type.
pub fn scope_lists(scope: EventScope, event_type: &str) -> bool {
    match scope {
        EventScope::Organization => ORGANIZATION_EVENT_TYPES.contains(&event_type),
        _ => event_type_scope(event_type) == Some(scope),
    }
}

/// The known types of one scope, in the documented order.
pub fn event_types_of(scope: EventScope) -> impl Iterator<Item = &'static str> {
    KNOWN_EVENT_TYPES
        .into_iter()
        .filter(move |t| scope_lists(scope, t))
}

/// The one-line description of a known event type, as offered to a webhook form.
pub fn event_type_description(event_type: &str) -> Option<&'static str> {
    Some(match event_type {
        "account.created" => {
            "An account was created (sign-up, first external sign-in or by an administrator)."
        }
        "account.approved" => "An administrator approved a pending account.",
        "account.disabled" => "An administrator disabled an account.",
        "account.enabled" => "An administrator enabled a disabled account.",
        "account.deletion_scheduled" => "An account was scheduled for deletion.",
        "account.deletion_restored" => "A scheduled account deletion was cancelled.",
        "account.deleted" => "An account was deleted for good.",
        "account.renamed" => "An account changed its name.",
        "organization.created" => "An organization was created.",
        "organization.deleted" => "An organization was deleted.",
        "repository.created" => "A repository was created.",
        "repository.renamed" => "A repository was renamed.",
        "repository.deleted" => "A repository was deleted.",
        "repository.storage_cap_changed" => "A repository's storage cap was set or cleared.",
        "owner.limits_changed" => "An owner's limits were changed.",
        "owner.frozen" => "An owner was frozen: it can read but not write.",
        "owner.unfrozen" => "A frozen owner was unfrozen.",
        "owner.limit_reached" => "An operation was refused because an owner reached a limit.",
        "lock.acquired" => "A path was locked.",
        "lock.released" => "A lock was released, or consumed by a check-in.",
        "lock.expiring" => "A lock's lease ends soon unless its holder renews it.",
        "lock.expired" => "A lock lapsed and its lease ended.",
        "lock.forced" => "An administrator or a policy change broke a lock.",
        "revision.created" => {
            "A branch moved to a new head by a check-in, restore, push, merge or fast-forward."
        }
        "policy.changed" => "A policy revision was recorded and applied.",
        "branch.created" => "A branch was created, by a request or by a push to a new name.",
        "branch.deleted" => "A branch was deleted.",
        "branch.renamed" => "A branch was renamed.",
        "pull.opened" => "A pull request was opened.",
        "pull.closed" => "A pull request was closed without merging.",
        "pull.reopened" => "A closed pull request was reopened.",
        "pull.merged" => "A pull request was merged.",
        "pull.reviewed" => "A review was submitted on a pull request.",
        "member.changed" => {
            "Who may do what in the repository changed: a member, a role, a team or the base role."
        }
        _ => return None,
    })
}

/// A webhook event type name; the schema is the closed set of every type a subscription may list.
pub struct WebhookEventType;

impl utoipa::PartialSchema for WebhookEventType {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ObjectBuilder, SchemaType, Type};
        ObjectBuilder::new()
            .schema_type(SchemaType::Type(Type::String))
            .enum_values(Some(KNOWN_EVENT_TYPES))
            .description(Some(
                "An event type; `GET /v1/admin/webhooks/event-types` describes each.",
            ))
            .into()
    }
}

impl ToSchema for WebhookEventType {}

impl EventData {
    /// The event's `type` string.
    pub fn event_type(&self) -> &str {
        match self {
            Self::AccountCreated(_) => "account.created",
            Self::AccountApproved(_) => "account.approved",
            Self::AccountDisabled(_) => "account.disabled",
            Self::AccountEnabled(_) => "account.enabled",
            Self::AccountDeletionScheduled(_) => "account.deletion_scheduled",
            Self::AccountDeletionRestored(_) => "account.deletion_restored",
            Self::AccountDeleted(_) => "account.deleted",
            Self::AccountRenamed(_) => "account.renamed",
            Self::OrganizationCreated(_) => "organization.created",
            Self::OrganizationDeleted(_) => "organization.deleted",
            Self::RepositoryCreated(_) => "repository.created",
            Self::RepositoryRenamed(_) => "repository.renamed",
            Self::RepositoryDeleted(_) => "repository.deleted",
            Self::RepositoryStorageCapChanged(_) => "repository.storage_cap_changed",
            Self::OwnerLimitsChanged(_) => "owner.limits_changed",
            Self::OwnerFrozen(_) => "owner.frozen",
            Self::OwnerUnfrozen(_) => "owner.unfrozen",
            Self::OwnerLimitReached(_) => "owner.limit_reached",
            Self::LockAcquired(_) => "lock.acquired",
            Self::LockReleased(_) => "lock.released",
            Self::LockExpiring(_) => "lock.expiring",
            Self::LockExpired(_) => "lock.expired",
            Self::LockForced(_) => "lock.forced",
            Self::RevisionCreated(_) => "revision.created",
            Self::PolicyChanged(_) => "policy.changed",
            Self::MemberChanged(_) => "member.changed",
            Self::BranchCreated(_) => "branch.created",
            Self::BranchDeleted(_) => "branch.deleted",
            Self::BranchRenamed(_) => "branch.renamed",
            Self::PullOpened(_) => "pull.opened",
            Self::PullClosed(_) => "pull.closed",
            Self::PullReopened(_) => "pull.reopened",
            Self::PullMerged(_) => "pull.merged",
            Self::PullReviewed(_) => "pull.reviewed",
            Self::Ping(_) => "ping",
            Self::Other { event_type, .. } => event_type,
        }
    }

    fn to_value(&self) -> Result<Value, serde_json::Error> {
        match self {
            Self::AccountCreated(d) => serde_json::to_value(d),
            Self::AccountApproved(d) => serde_json::to_value(d),
            Self::AccountDisabled(d) => serde_json::to_value(d),
            Self::AccountEnabled(d) => serde_json::to_value(d),
            Self::AccountDeletionScheduled(d) => serde_json::to_value(d),
            Self::AccountDeletionRestored(d) => serde_json::to_value(d),
            Self::AccountDeleted(d) => serde_json::to_value(d),
            Self::AccountRenamed(d) => serde_json::to_value(d),
            Self::OrganizationCreated(d) => serde_json::to_value(d),
            Self::OrganizationDeleted(d) => serde_json::to_value(d),
            Self::RepositoryCreated(d) => serde_json::to_value(d),
            Self::RepositoryRenamed(d) => serde_json::to_value(d),
            Self::RepositoryDeleted(d) => serde_json::to_value(d),
            Self::RepositoryStorageCapChanged(d) => serde_json::to_value(d),
            Self::OwnerLimitsChanged(d) => serde_json::to_value(d),
            Self::OwnerFrozen(d) => serde_json::to_value(d),
            Self::OwnerUnfrozen(d) => serde_json::to_value(d),
            Self::OwnerLimitReached(d) => serde_json::to_value(d),
            Self::LockAcquired(d) => serde_json::to_value(d),
            Self::LockReleased(d) => serde_json::to_value(d),
            Self::LockExpiring(d) => serde_json::to_value(d),
            Self::LockExpired(d) => serde_json::to_value(d),
            Self::LockForced(d) => serde_json::to_value(d),
            Self::RevisionCreated(d) => serde_json::to_value(d),
            Self::PolicyChanged(d) => serde_json::to_value(d),
            Self::MemberChanged(d) => serde_json::to_value(d),
            Self::BranchCreated(d) | Self::BranchDeleted(d) | Self::BranchRenamed(d) => {
                serde_json::to_value(d)
            }
            Self::PullOpened(d)
            | Self::PullClosed(d)
            | Self::PullReopened(d)
            | Self::PullMerged(d) => serde_json::to_value(d),
            Self::PullReviewed(d) => serde_json::to_value(d),
            Self::Ping(d) => serde_json::to_value(d),
            Self::Other { data, .. } => Ok(data.clone()),
        }
    }

    fn from_parts(event_type: &str, data: Value) -> Result<Self, serde_json::Error> {
        Ok(match event_type {
            "account.created" => Self::AccountCreated(serde_json::from_value(data)?),
            "account.approved" => Self::AccountApproved(serde_json::from_value(data)?),
            "account.disabled" => Self::AccountDisabled(serde_json::from_value(data)?),
            "account.enabled" => Self::AccountEnabled(serde_json::from_value(data)?),
            "account.deletion_scheduled" => {
                Self::AccountDeletionScheduled(serde_json::from_value(data)?)
            }
            "account.deletion_restored" => {
                Self::AccountDeletionRestored(serde_json::from_value(data)?)
            }
            "account.deleted" => Self::AccountDeleted(serde_json::from_value(data)?),
            "account.renamed" => Self::AccountRenamed(serde_json::from_value(data)?),
            "organization.created" => Self::OrganizationCreated(serde_json::from_value(data)?),
            "organization.deleted" => Self::OrganizationDeleted(serde_json::from_value(data)?),
            "repository.created" => Self::RepositoryCreated(serde_json::from_value(data)?),
            "repository.renamed" => Self::RepositoryRenamed(serde_json::from_value(data)?),
            "repository.deleted" => Self::RepositoryDeleted(serde_json::from_value(data)?),
            "repository.storage_cap_changed" => {
                Self::RepositoryStorageCapChanged(serde_json::from_value(data)?)
            }
            "owner.limits_changed" => Self::OwnerLimitsChanged(serde_json::from_value(data)?),
            "owner.frozen" => Self::OwnerFrozen(serde_json::from_value(data)?),
            "owner.unfrozen" => Self::OwnerUnfrozen(serde_json::from_value(data)?),
            "owner.limit_reached" => Self::OwnerLimitReached(serde_json::from_value(data)?),
            "lock.acquired" => Self::LockAcquired(serde_json::from_value(data)?),
            "lock.released" => Self::LockReleased(serde_json::from_value(data)?),
            "lock.expiring" => Self::LockExpiring(serde_json::from_value(data)?),
            "lock.expired" => Self::LockExpired(serde_json::from_value(data)?),
            "lock.forced" => Self::LockForced(serde_json::from_value(data)?),
            "revision.created" => Self::RevisionCreated(serde_json::from_value(data)?),
            "policy.changed" => Self::PolicyChanged(serde_json::from_value(data)?),
            "member.changed" => Self::MemberChanged(serde_json::from_value(data)?),
            "branch.created" => Self::BranchCreated(serde_json::from_value(data)?),
            "branch.deleted" => Self::BranchDeleted(serde_json::from_value(data)?),
            "branch.renamed" => Self::BranchRenamed(serde_json::from_value(data)?),
            "pull.opened" => Self::PullOpened(serde_json::from_value(data)?),
            "pull.closed" => Self::PullClosed(serde_json::from_value(data)?),
            "pull.reopened" => Self::PullReopened(serde_json::from_value(data)?),
            "pull.merged" => Self::PullMerged(serde_json::from_value(data)?),
            "pull.reviewed" => Self::PullReviewed(serde_json::from_value(data)?),
            "ping" => Self::Ping(serde_json::from_value(data)?),
            other => Self::Other {
                event_type: other.to_string(),
                data,
            },
        })
    }
}

/// The body of one webhook delivery. `type` and `data` go together: see the payload schemas named
/// `*Data` for each known type. A receiver ignores types it does not know.
#[derive(Debug, Clone, PartialEq, ToSchema)]
pub struct Event {
    /// Unique per event; a redelivery keeps it.
    pub id: String,
    /// The event type, a dotted name such as `repository.created`. An open set: new types are added without a
    /// new `version`.
    #[serde(rename = "type")]
    #[schema(rename = "type", value_type = String, examples("repository.created"))]
    pub event_type: String,
    pub created_at: DateTime<Utc>,
    /// The server's public base URL.
    pub server: String,
    /// The envelope version, `1` today.
    pub version: u32,
    /// The request that caused the event; absent for background work.
    pub request_id: Option<String>,
    /// The user action that caused the event; absent for background work.
    pub operation_id: Option<String>,
    /// The payload for `type`.
    #[schema(value_type = Object)]
    pub data: EventData,
}

impl Event {
    pub fn new(
        id: impl Into<String>,
        created_at: DateTime<Utc>,
        server: impl Into<String>,
        data: EventData,
    ) -> Self {
        Self {
            id: id.into(),
            event_type: data.event_type().to_string(),
            created_at,
            server: server.into(),
            version: EVENT_VERSION,
            request_id: None,
            operation_id: None,
            data,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Wire {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    created_at: DateTime<Utc>,
    server: String,
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operation_id: Option<String>,
    data: Value,
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Wire {
            id: self.id.clone(),
            event_type: self.data.event_type().to_string(),
            created_at: self.created_at,
            server: self.server.clone(),
            version: self.version,
            request_id: self.request_id.clone(),
            operation_id: self.operation_id.clone(),
            data: self.data.to_value().map_err(serde::ser::Error::custom)?,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = Wire::deserialize(deserializer)?;
        let data = EventData::from_parts(&wire.event_type, wire.data)
            .map_err(|e| D::Error::custom(format!("{}: {e}", wire.event_type)))?;
        Ok(Self {
            id: wire.id,
            event_type: wire.event_type,
            created_at: wire.created_at,
            server: wire.server,
            version: wire.version,
            request_id: wire.request_id,
            operation_id: wire.operation_id,
            data,
        })
    }
}
