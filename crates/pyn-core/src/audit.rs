use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::access::{Identity, Principal};
use crate::access_service::SERVER_AUDIT_ID;
use crate::error::{PynError, Result};
use crate::holder::{AgentCaller, AgentView, Claimant};
use crate::store::PushWritten;
use crate::types::{AccountId, RepoId, RepoPath, UserId};

/// The most message bytes an audit detail carries.
pub const AUDIT_MESSAGE_BYTES: usize = 256;

/// `text` cut to `AUDIT_MESSAGE_BYTES` on a character boundary, marked when cut.
pub fn brief(text: &str) -> String {
    if text.len() <= AUDIT_MESSAGE_BYTES {
        return text.to_string();
    }
    let mut end = AUDIT_MESSAGE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", text.get(..end).unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    Checkout,
    Release,
    Checkin,
    Restore,
    ForceUnlock,
    MemberAdded,
    MemberRemoved,
    RoleChanged,
    RolePermissionsChanged,
    TokenCreated,
    TokenRevoked,
    RepoCreated,
    RepoUpdated,
    RepoDeleted,
    PolicyChanged,
    ModeConverted,
    AccountApproved,
    AccountDisabled,
    AccountEnabled,
    AccountDeletionScheduled,
    AccountDeletionRestored,
    AccountDeleted,
    OrgCreated,
    OrgDeleted,
    OrgMemberAdded,
    OrgMemberRemoved,
    OrgMemberRoleChanged,
    OrgProfileUpdated,
    OrgAvatarSet,
    OrgAvatarRemoved,
    OrgMemberInvited,
    OrgInvitationAccepted,
    OrgInvitationDeclined,
    OrgInvitationCancelled,
    OrgInvitationExpired,
    TeamCreated,
    TeamUpdated,
    TeamDeleted,
    TeamMemberAdded,
    TeamMemberRemoved,
    TeamAccessSet,
    TeamAccessRemoved,
    RepoCreationPolicyChanged,
    RepoCreationRuleSet,
    RepoCreationRuleRemoved,
    OrgSettingChanged,
    BaseRoleChanged,
    ServiceCredentialCreated,
    ServiceCredentialBootstrapped,
    ServiceCredentialRevoked,
    ServiceCredentialRefused,
    ServerSetupCompleted,
    ServerAccessModeChanged,
    ServerRegistrationModeChanged,
    AdminGranted,
    AdminRevoked,
    AccountRenamed,
    EmailAdded,
    EmailVerified,
    EmailPrimaryChanged,
    EmailRemoved,
    CommitEmailChanged,
    TwoFactorAdded,
    TwoFactorRemoved,
    RecoveryCodesRegenerated,
    RecoveryCodeUsed,
    TwoFactorReset,
    AllSessionsRevoked,
    PasskeyAdded,
    PasskeyRemoved,
    PasskeyCloneSuspected,
    ServerTwoFactorRequirementChanged,
    OrgTwoFactorRequirementChanged,
    OwnerLimitsChanged,
    ResourceOwnerCreated,
    ResourceOwnerDeleted,
    ResourceOwnerLimitsChanged,
    ResourceOwnerMemberSet,
    ResourceOwnerMemberRemoved,
    RepoStorageCapChanged,
    OwnerFrozen,
    OwnerUnfrozen,
    RepoDisabled,
    RepoMadeReadOnly,
    RepoRestrictionLifted,
    ExternalAccountCreated,
    ExternalIdentityLinked,
    ExternalIdentityUnlinked,
    InviteCreated,
    InviteRevoked,
    BranchCreated,
    BranchDeleted,
    BranchRenamed,
    BranchMerged,
    TagCreated,
    TagDeleted,
    VersionStranded,
    WebhookCreated,
    WebhookUpdated,
    WebhookDeleted,
    WebhookSecretRotated,
    WebhookSecretRetired,
    WebhookRedelivered,
    AccessSessionStarted,
    AccessSessionReached,
    AccessSessionEnded,
    AccountAddedByAdmin,
    AccountConfirmationResent,
    ServerInvitationCreated,
    ServerInvitationRevoked,
    ServerInvitationUsed,
    AnnouncementCreated,
    AnnouncementUpdated,
    AnnouncementDeleted,
    Delete,
    PullReviewSubmitted,
    PullReviewDismissed,
    ReviewRuleChanged,
    PasswordResetRequested,
    PasswordReset,
}

impl AuditAction {
    pub const ALL: [AuditAction; 120] = [
        AuditAction::Checkout,
        AuditAction::Release,
        AuditAction::Checkin,
        AuditAction::Restore,
        AuditAction::ForceUnlock,
        AuditAction::MemberAdded,
        AuditAction::MemberRemoved,
        AuditAction::RoleChanged,
        AuditAction::RolePermissionsChanged,
        AuditAction::TokenCreated,
        AuditAction::TokenRevoked,
        AuditAction::RepoCreated,
        AuditAction::RepoUpdated,
        AuditAction::RepoDeleted,
        AuditAction::PolicyChanged,
        AuditAction::ModeConverted,
        AuditAction::AccountApproved,
        AuditAction::AccountDisabled,
        AuditAction::AccountEnabled,
        AuditAction::AccountDeletionScheduled,
        AuditAction::AccountDeletionRestored,
        AuditAction::AccountDeleted,
        AuditAction::OrgCreated,
        AuditAction::OrgDeleted,
        AuditAction::OrgMemberAdded,
        AuditAction::OrgMemberRemoved,
        AuditAction::OrgMemberRoleChanged,
        AuditAction::OrgProfileUpdated,
        AuditAction::OrgAvatarSet,
        AuditAction::OrgAvatarRemoved,
        AuditAction::OrgMemberInvited,
        AuditAction::OrgInvitationAccepted,
        AuditAction::OrgInvitationDeclined,
        AuditAction::OrgInvitationCancelled,
        AuditAction::OrgInvitationExpired,
        AuditAction::TeamCreated,
        AuditAction::TeamUpdated,
        AuditAction::TeamDeleted,
        AuditAction::TeamMemberAdded,
        AuditAction::TeamMemberRemoved,
        AuditAction::TeamAccessSet,
        AuditAction::TeamAccessRemoved,
        AuditAction::RepoCreationPolicyChanged,
        AuditAction::RepoCreationRuleSet,
        AuditAction::RepoCreationRuleRemoved,
        AuditAction::OrgSettingChanged,
        AuditAction::BaseRoleChanged,
        AuditAction::ServiceCredentialCreated,
        AuditAction::ServiceCredentialBootstrapped,
        AuditAction::ServiceCredentialRevoked,
        AuditAction::ServiceCredentialRefused,
        AuditAction::ServerSetupCompleted,
        AuditAction::ServerAccessModeChanged,
        AuditAction::ServerRegistrationModeChanged,
        AuditAction::AdminGranted,
        AuditAction::AdminRevoked,
        AuditAction::AccountRenamed,
        AuditAction::EmailAdded,
        AuditAction::EmailVerified,
        AuditAction::EmailPrimaryChanged,
        AuditAction::EmailRemoved,
        AuditAction::CommitEmailChanged,
        AuditAction::TwoFactorAdded,
        AuditAction::TwoFactorRemoved,
        AuditAction::RecoveryCodesRegenerated,
        AuditAction::RecoveryCodeUsed,
        AuditAction::TwoFactorReset,
        AuditAction::AllSessionsRevoked,
        AuditAction::PasskeyAdded,
        AuditAction::PasskeyRemoved,
        AuditAction::PasskeyCloneSuspected,
        AuditAction::ServerTwoFactorRequirementChanged,
        AuditAction::OrgTwoFactorRequirementChanged,
        AuditAction::OwnerLimitsChanged,
        AuditAction::ResourceOwnerCreated,
        AuditAction::ResourceOwnerDeleted,
        AuditAction::ResourceOwnerLimitsChanged,
        AuditAction::ResourceOwnerMemberSet,
        AuditAction::ResourceOwnerMemberRemoved,
        AuditAction::RepoStorageCapChanged,
        AuditAction::OwnerFrozen,
        AuditAction::OwnerUnfrozen,
        AuditAction::RepoDisabled,
        AuditAction::RepoMadeReadOnly,
        AuditAction::RepoRestrictionLifted,
        AuditAction::ExternalAccountCreated,
        AuditAction::ExternalIdentityLinked,
        AuditAction::ExternalIdentityUnlinked,
        AuditAction::InviteCreated,
        AuditAction::InviteRevoked,
        AuditAction::BranchCreated,
        AuditAction::BranchDeleted,
        AuditAction::BranchRenamed,
        AuditAction::BranchMerged,
        AuditAction::TagCreated,
        AuditAction::TagDeleted,
        AuditAction::VersionStranded,
        AuditAction::WebhookCreated,
        AuditAction::WebhookUpdated,
        AuditAction::WebhookDeleted,
        AuditAction::WebhookSecretRotated,
        AuditAction::WebhookSecretRetired,
        AuditAction::WebhookRedelivered,
        AuditAction::AccessSessionStarted,
        AuditAction::AccessSessionReached,
        AuditAction::AccessSessionEnded,
        AuditAction::AccountAddedByAdmin,
        AuditAction::AccountConfirmationResent,
        AuditAction::ServerInvitationCreated,
        AuditAction::ServerInvitationRevoked,
        AuditAction::ServerInvitationUsed,
        AuditAction::AnnouncementCreated,
        AuditAction::AnnouncementUpdated,
        AuditAction::AnnouncementDeleted,
        AuditAction::Delete,
        AuditAction::PullReviewSubmitted,
        AuditAction::PullReviewDismissed,
        AuditAction::ReviewRuleChanged,
        AuditAction::PasswordResetRequested,
        AuditAction::PasswordReset,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checkout => "checkout",
            Self::Release => "release",
            Self::Checkin => "checkin",
            Self::Restore => "restore",
            Self::ForceUnlock => "force_unlock",
            Self::MemberAdded => "member_added",
            Self::MemberRemoved => "member_removed",
            Self::RoleChanged => "role_changed",
            Self::RolePermissionsChanged => "role_permissions_changed",
            Self::TokenCreated => "token_created",
            Self::TokenRevoked => "token_revoked",
            Self::RepoCreated => "repo_created",
            Self::RepoUpdated => "repo_updated",
            Self::RepoDeleted => "repo_deleted",
            Self::PolicyChanged => "policy_changed",
            Self::ModeConverted => "mode_converted",
            Self::AccountApproved => "account_approved",
            Self::AccountDisabled => "account_disabled",
            Self::AccountEnabled => "account_enabled",
            Self::AccountDeletionScheduled => "account_deletion_scheduled",
            Self::AccountDeletionRestored => "account_deletion_restored",
            Self::AccountDeleted => "account_deleted",
            Self::OrgCreated => "org_created",
            Self::OrgDeleted => "org_deleted",
            Self::OrgMemberAdded => "org_member_added",
            Self::OrgMemberRemoved => "org_member_removed",
            Self::OrgMemberRoleChanged => "org_member_role_changed",
            Self::OrgProfileUpdated => "org_profile_updated",
            Self::OrgAvatarSet => "org_avatar_set",
            Self::OrgAvatarRemoved => "org_avatar_removed",
            Self::OrgMemberInvited => "org_member_invited",
            Self::OrgInvitationAccepted => "org_invitation_accepted",
            Self::OrgInvitationDeclined => "org_invitation_declined",
            Self::OrgInvitationCancelled => "org_invitation_cancelled",
            Self::OrgInvitationExpired => "org_invitation_expired",
            Self::TeamCreated => "team_created",
            Self::TeamUpdated => "team_updated",
            Self::TeamDeleted => "team_deleted",
            Self::TeamMemberAdded => "team_member_added",
            Self::TeamMemberRemoved => "team_member_removed",
            Self::TeamAccessSet => "team_access_set",
            Self::TeamAccessRemoved => "team_access_removed",
            Self::RepoCreationPolicyChanged => "repo_creation_policy_changed",
            Self::RepoCreationRuleSet => "repo_creation_rule_set",
            Self::RepoCreationRuleRemoved => "repo_creation_rule_removed",
            Self::OrgSettingChanged => "org_setting_changed",
            Self::BaseRoleChanged => "base_role_changed",
            Self::ServiceCredentialCreated => "service_credential_created",
            Self::ServiceCredentialBootstrapped => "service_credential_bootstrapped",
            Self::ServiceCredentialRevoked => "service_credential_revoked",
            Self::ServiceCredentialRefused => "service_credential_refused",
            Self::ServerSetupCompleted => "server_setup_completed",
            Self::ServerAccessModeChanged => "server_access_mode_changed",
            Self::ServerRegistrationModeChanged => "server_registration_mode_changed",
            Self::AdminGranted => "admin_granted",
            Self::AdminRevoked => "admin_revoked",
            Self::AccountRenamed => "account_renamed",
            Self::EmailAdded => "email_added",
            Self::EmailVerified => "email_verified",
            Self::EmailPrimaryChanged => "email_primary_changed",
            Self::EmailRemoved => "email_removed",
            Self::CommitEmailChanged => "commit_email_changed",
            Self::TwoFactorAdded => "two_factor_added",
            Self::TwoFactorRemoved => "two_factor_removed",
            Self::RecoveryCodesRegenerated => "recovery_codes_regenerated",
            Self::RecoveryCodeUsed => "recovery_code_used",
            Self::TwoFactorReset => "two_factor_reset",
            Self::AllSessionsRevoked => "all_sessions_revoked",
            Self::PasskeyAdded => "passkey_added",
            Self::PasskeyRemoved => "passkey_removed",
            Self::PasskeyCloneSuspected => "passkey_clone_suspected",
            Self::ServerTwoFactorRequirementChanged => "server_two_factor_requirement_changed",
            Self::OrgTwoFactorRequirementChanged => "org_two_factor_requirement_changed",
            Self::OwnerLimitsChanged => "owner_limits_changed",
            Self::ResourceOwnerCreated => "resource_owner_created",
            Self::ResourceOwnerDeleted => "resource_owner_deleted",
            Self::ResourceOwnerLimitsChanged => "resource_owner_limits_changed",
            Self::ResourceOwnerMemberSet => "resource_owner_member_set",
            Self::ResourceOwnerMemberRemoved => "resource_owner_member_removed",
            Self::RepoStorageCapChanged => "repo_storage_cap_changed",
            Self::OwnerFrozen => "owner_frozen",
            Self::OwnerUnfrozen => "owner_unfrozen",
            Self::RepoDisabled => "repo_disabled",
            Self::RepoMadeReadOnly => "repo_made_read_only",
            Self::RepoRestrictionLifted => "repo_restriction_lifted",
            Self::ExternalAccountCreated => "external_account_created",
            Self::ExternalIdentityLinked => "external_identity_linked",
            Self::ExternalIdentityUnlinked => "external_identity_unlinked",
            Self::InviteCreated => "invite_created",
            Self::InviteRevoked => "invite_revoked",
            Self::BranchCreated => "branch_created",
            Self::BranchDeleted => "branch_deleted",
            Self::BranchRenamed => "branch_renamed",
            Self::BranchMerged => "branch_merged",
            Self::TagCreated => "tag_created",
            Self::TagDeleted => "tag_deleted",
            Self::VersionStranded => "version_stranded",
            Self::WebhookCreated => "webhook_created",
            Self::WebhookUpdated => "webhook_updated",
            Self::WebhookDeleted => "webhook_deleted",
            Self::WebhookSecretRotated => "webhook_secret_rotated",
            Self::WebhookSecretRetired => "webhook_secret_retired",
            Self::WebhookRedelivered => "webhook_redelivered",
            Self::AccessSessionStarted => "access_session_started",
            Self::AccessSessionReached => "access_session_reached",
            Self::AccessSessionEnded => "access_session_ended",
            Self::AccountAddedByAdmin => "account_added_by_admin",
            Self::AccountConfirmationResent => "account_confirmation_resent",
            Self::ServerInvitationCreated => "server_invitation_created",
            Self::ServerInvitationRevoked => "server_invitation_revoked",
            Self::ServerInvitationUsed => "server_invitation_used",
            Self::AnnouncementCreated => "announcement_created",
            Self::AnnouncementUpdated => "announcement_updated",
            Self::AnnouncementDeleted => "announcement_deleted",
            Self::Delete => "delete",
            Self::PullReviewSubmitted => "pull_review_submitted",
            Self::PullReviewDismissed => "pull_review_dismissed",
            Self::ReviewRuleChanged => "review_rule_changed",
            Self::PasswordResetRequested => "password_reset_requested",
            Self::PasswordReset => "password_reset",
        }
    }
}

impl fmt::Display for AuditAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuditAction {
    type Err = PynError;
    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|a| a.as_str() == s)
            .ok_or_else(|| PynError::InvalidRequest(format!("unknown audit action {s:?}")))
    }
}

/// An action as a log holds it. A newer release sharing the database may have written one this release does not know.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StoredAction {
    Known(AuditAction),
    Other(String),
}

impl StoredAction {
    pub fn from_stored(text: &str) -> Self {
        text.parse()
            .map_or_else(|_| Self::Other(text.to_string()), Self::Known)
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(action) => action.as_str(),
            Self::Other(text) => text,
        }
    }

    pub fn known(&self) -> Option<AuditAction> {
        match self {
            Self::Known(action) => Some(*action),
            Self::Other(_) => None,
        }
    }
}

impl From<AuditAction> for StoredAction {
    fn from(action: AuditAction) -> Self {
        Self::Known(action)
    }
}

impl PartialEq<AuditAction> for StoredAction {
    fn eq(&self, other: &AuditAction) -> bool {
        self.known() == Some(*other)
    }
}

impl fmt::Display for StoredAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who an audited action is attributed to: the account, and the administrator acting as it in an access session.
/// Every audit helper takes this, so a caller that holds an identity cannot record the account alone by omission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Actor<'a> {
    pub user: &'a UserId,
    pub acting_admin: Option<&'a UserId>,
    /// The agent token the request came with, for the lock rules; never recorded.
    pub agent: Option<AgentView<'a>>,
}

impl Actor<'_> {
    pub fn claimant(&self) -> Claimant {
        Claimant::new(self.user, self.agent, self.acting_admin.is_some())
    }
}

/// An actor outside any access session.
impl<'a> From<&'a UserId> for Actor<'a> {
    fn from(user: &'a UserId) -> Self {
        Self {
            user,
            acting_admin: None,
            agent: None,
        }
    }
}

impl<'a> From<&'a Identity> for Actor<'a> {
    fn from(who: &'a Identity) -> Self {
        Self {
            user: &who.user,
            acting_admin: who.acting_admin(),
            agent: who.agent(),
        }
    }
}

impl<'a> From<&'a Principal> for Actor<'a> {
    fn from(who: &'a Principal) -> Self {
        Self {
            user: &who.user,
            acting_admin: who.acting_admin.as_ref(),
            agent: who.agent.as_ref().map(AgentCaller::view),
        }
    }
}

impl<'a> From<&'a Actor<'a>> for Actor<'a> {
    fn from(who: &'a Actor<'a>) -> Self {
        *who
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub actor: UserId,
    /// The administrator who acted as `actor` in an access session; covered by the hash.
    pub acting_admin: Option<UserId>,
    pub action: StoredAction,
    pub path: Option<RepoPath>,
    pub detail: String,
    /// Times the event names (`expires_at`, ...), kept out of `detail`; covered by the hash.
    pub times: BTreeMap<String, DateTime<Utc>>,
    /// Hash of the preceding event in the same log; `None` for the first.
    pub previous: Option<String>,
    pub hash: String,
    /// The encoding `hash` uses; `None` for an event stored by a release that recorded none.
    pub hash_version: Option<u32>,
    /// The request that caused the event, and the user action it belonged to. Not covered by `hash`.
    pub request_id: Option<String>,
    pub operation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAuditEvent {
    pub at: DateTime<Utc>,
    pub actor: UserId,
    pub acting_admin: Option<UserId>,
    pub action: AuditAction,
    pub path: Option<RepoPath>,
    pub detail: String,
    pub times: BTreeMap<String, DateTime<Utc>>,
}

/// Revisions whose entries are built at once.
const PUSH_PAGE: usize = 2_000;

type PushEntries = dyn Fn(&PushWritten, Range<usize>) -> Vec<NewAuditEvent> + Send + Sync;

/// The audit entries of a push, built from what the store wrote and a range of its revisions, so a store that keeps the log with the repository can
/// write them in the push's own transaction.
#[derive(Clone)]
pub struct PushAudit {
    pub scope: AuditScope,
    build: std::sync::Arc<PushEntries>,
}

impl PushAudit {
    pub fn new(
        scope: AuditScope,
        build: impl Fn(&PushWritten, Range<usize>) -> Vec<NewAuditEvent> + Send + Sync + 'static,
    ) -> Self {
        Self {
            scope,
            build: std::sync::Arc::new(build),
        }
    }

    /// The entries in order, a page at a time: those of an import are many.
    pub fn pages<'a>(
        &'a self,
        written: &'a PushWritten,
    ) -> impl Iterator<Item = Vec<NewAuditEvent>> + 'a {
        let all = written.revisions.len();
        (0..all.max(1)).step_by(PUSH_PAGE).map(move |from| {
            let to = (from + PUSH_PAGE).min(all);
            (self.build)(written, from..to)
        })
    }
}

impl std::fmt::Debug for PushAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushAudit")
            .field("scope", &self.scope)
            .finish()
    }
}

/// What a store did to a lock, for the audit entry written in the same transaction.
#[derive(Debug, Clone, Copy)]
pub enum LockAuditChange<'a> {
    /// A lock replaced by its holder's other claimant.
    Displaced(&'a crate::Lock),
    Taken(&'a crate::Lock),
    Renewed(&'a crate::Lock),
    GaveUp(&'a RepoPath),
    Forced(&'a crate::Lock),
}

type LockEntry = dyn Fn(LockAuditChange<'_>) -> NewAuditEvent + Send + Sync;

/// The audit entries of lock changes, so a store that keeps the log with the repository writes them in the change's
/// own transaction.
#[derive(Clone)]
pub struct LockAudit {
    pub scope: AuditScope,
    build: std::sync::Arc<LockEntry>,
}

impl LockAudit {
    pub fn new(
        scope: AuditScope,
        build: impl Fn(LockAuditChange<'_>) -> NewAuditEvent + Send + Sync + 'static,
    ) -> Self {
        Self {
            scope,
            build: std::sync::Arc::new(build),
        }
    }

    pub fn entry(&self, change: LockAuditChange<'_>) -> NewAuditEvent {
        (self.build)(change)
    }
}

impl std::fmt::Debug for LockAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockAudit")
            .field("scope", &self.scope)
            .finish()
    }
}

/// An event's detail text and the times it names, which stay out of the text so clients format them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditDetail {
    pub text: String,
    pub times: BTreeMap<String, DateTime<Utc>>,
}

impl AuditDetail {
    pub fn time(mut self, name: &str, at: DateTime<Utc>) -> Self {
        self.times.insert(name.to_string(), at);
        self
    }
}

impl From<String> for AuditDetail {
    fn from(text: String) -> Self {
        Self {
            text,
            times: BTreeMap::new(),
        }
    }
}

/// Which events to list: all matching filters, newest first, starting below `before`.
#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub path: Option<RepoPath>,
    pub actor: Option<UserId>,
    pub action: Option<AuditAction>,
    /// Any of these actions; no restriction when empty.
    pub actions: Vec<AuditAction>,
    pub request_id: Option<String>,
    pub operation_id: Option<String>,
    pub before: Option<i64>,
    pub limit: usize,
}

/// Where a log's readable entries begin, told by entry ids: replica clocks do not agree.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LogStart {
    Whole,
    /// After an earlier holder's `deleted` entry. Only entries older than the `created` one are also checked by time.
    After {
        deleted: i64,
        created: Option<(i64, DateTime<Utc>)>,
    },
}

impl LogStart {
    pub(crate) fn includes(self, event: &AuditEvent) -> bool {
        match self {
            Self::Whole => true,
            Self::After { deleted, created } => {
                event.id > deleted
                    && created.is_none_or(|(id, at)| event.id >= id || event.at >= at)
            }
        }
    }

    /// Whether `event` and every older one are an earlier holder's.
    pub(crate) fn passed(self, event: &AuditEvent) -> bool {
        matches!(self, Self::After { deleted, .. } if event.id <= deleted)
    }
}

/// What a log belongs to: a repository, an organization, or the server itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AuditScope {
    Repo(RepoId),
    Org(UserId),
    /// An account's security log, keyed by its stable id so a rename keeps it.
    Account(AccountId),
    Server,
}

impl AuditScope {
    /// The stable storage key. Neither `@` form can collide with a repository id or a user name.
    pub fn key(&self) -> String {
        match self {
            Self::Repo(id) => id.to_string(),
            Self::Org(name) => format!("@org:{name}"),
            Self::Account(id) => format!("@account:{id}"),
            Self::Server => SERVER_AUDIT_ID.to_string(),
        }
    }
}

impl AuditScope {
    /// The scope a storage key from `key` names.
    pub fn from_key(key: &str) -> Self {
        if let Some(id) = key.strip_prefix("@account:") {
            return Self::Account(AccountId::new(id));
        }
        match key.strip_prefix("@org:") {
            Some(name) => Self::Org(UserId::new(name)),
            None if key == SERVER_AUDIT_ID => Self::Server,
            None => Self::Repo(RepoId::new(key)),
        }
    }
}

impl From<&RepoId> for AuditScope {
    fn from(id: &RepoId) -> Self {
        Self::Repo(id.clone())
    }
}

/// Whether `store` keeps `log` itself, wrapped or not, so a change can write its entry in its own transaction.
pub(crate) fn kept_by<S: ?Sized>(log: &dyn AuditStore, store: &Arc<S>) -> bool {
    let mut log = log;
    while let Some(inner) = log.inner() {
        log = inner;
    }
    std::ptr::addr_eq(std::ptr::from_ref(log), Arc::as_ptr(store))
}

/// Append-only record of administrative and locking events, hash-chained per scope. Events are never changed or removed.
#[async_trait]
pub trait AuditStore: Send + Sync {
    /// The log this one passes its entries on to, if it only wraps another.
    fn inner(&self) -> Option<&dyn AuditStore>;

    /// Tells a wrapper of entries the log it wraps has written itself, in the transaction of what they describe.
    fn appended(&self, _scope: &AuditScope, _events: &[NewAuditEvent]) {}

    /// Appends the event, chained to the scope's newest one in the same atomic step.
    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()>;

    /// Appends the events in order, in one atomic step where the store can.
    async fn record_all(&self, scope: &AuditScope, events: Vec<NewAuditEvent>) -> Result<()> {
        for event in events {
            self.record(scope, event).await?;
        }
        Ok(())
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>>;

    /// `list` over several logs at once, newest first across all of them, each event with its scope.
    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>>;

    /// Whether any log holds an event whose actor is `actor`; the comparison ignores case.
    async fn actor_appears(&self, actor: &UserId) -> Result<bool>;
}
