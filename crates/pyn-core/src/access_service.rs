use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};

use crate::access::needs::*;
use crate::access::{
    AccessMode, AccountKind, AccountRecord, AccountStatus, AgentAccess, AgentTarget, Credential,
    GrantLevel, GrantNeed, GrantScope, Identity, InvitationAccept, InvitationCreate,
    InvitationGrant, InviteId, InviteRecord, MaybeKnown, NewAccount, ORG_DELETE_MARK_SECONDS,
    OrgCreation, OrgInvitation, OrgMemberAdd, OrgRole, Permission, Principal, RegistrationMode,
    RepoAccess, Role, RoleDefinitions, RoleSource, ServerInvitation, ServerSettings,
    ServiceCredentialRecord, ServiceScope, SessionRecord, SessionView, SignupStage, SshKeyRecord,
    TeamRecord, TokenId, TokenRecord, TokenResource, VerificationRecord, account, grant_delta,
    invite, last_use_is_stale, server_invite, service_credential, session, ssh, token,
    verification,
};
use crate::access_session::{
    AccessSessionEnd, AccessSessionReach, AccessSessionReason, AccessSessionRecord,
    AccessSessionView, ReachNote, session_credential,
};
use crate::account_self::{
    AccountEmail, CommitEmailChange, CommitEmailChoice, EmailAdd, EmailRemove, PrimaryChange,
    RenameOutcome,
};
use crate::announcement::{Announcement, AnnouncementEdit, NewAnnouncement};
use crate::audit::{
    Actor, AuditAction, AuditDetail, AuditEvent, AuditQuery, AuditScope, AuditStore, LogStart,
    NewAuditEvent,
};
use crate::clock::{self, Clock};
use crate::deletion::{
    AccountDeletion, AccountPurge, DeletionSchedule, DeletionSweep, NAME_RESERVATION_DAYS,
    NameReservation, PurgeBlockers,
};
use crate::deletion::{QueuedRemoval, Removal};
use crate::device_proof;
use crate::email::{
    EmailMessage, EmailSender, MailerKind, NullEmailSender, address_taken_message,
    sign_up_confirmation_message, test_message, welcome_message,
};
use crate::error::{PynError, Result};
use crate::holder::AgentView;
use crate::integrity::VerifyReport;
use crate::limit_events::{AgentReleaseBuilder, DomainEvent, LimitsEvent};
use crate::limits::{GroupCap, Limits, LimitsChange, StorageCaps};
use crate::memory::{MemoryRateLimitStore, MemoryWebhookStore};
use crate::object_space::{ObjectBackend, Space};
use crate::oidc::{
    ExternalCreate, ExternalIdentity, IdentityLink, IdentityUnlink, NewExternalAccount, OidcFlow,
    OidcProvider,
};
use crate::org_settings::{OrgSettings, OrgSettingsChange};
use crate::passwords::{InlinePasswords, PasswordWorker};
use crate::preferences::{Preferences, PreferencesUpdate};
use crate::profile::{
    Avatar, OrgProfile, OrgProfileFields, OwnerProfile, Profile, ProfileFields, ProfileVisibility,
};
use crate::ratelimit::{NoPause, Pause, RateLimitStore, sign_in_delay};
use crate::repo_policy::{
    CreationEffect, CreationRule, CreationScope, CreationSubject, MemberCreation, RepoPolicy,
};
use crate::resource_owner::{ResourceOwner, ResourceOwnerDelete, ResourceOwnerMove};
use crate::service::verify_log_step;
use crate::source_range;
use crate::store::MetadataStore;
use crate::sync::Locked;
use crate::two_factor::{
    ChallengeRecord, FactorRecord, FactorRemoval, NoticeRecord, PasskeyRecord, TwoFactorPolicy,
};
use crate::types::{AccountId, MAX_LABEL_BYTES, validate_label};
use crate::types::{RepoId, UserId};
use crate::watch::{Notification, WatchLevel};
use crate::webhook::{EventDraft, NewSecret, WebhookSecret, WebhookStore};

/// Server-wide events (account approvals and disables) are recorded in the audit store under this id, which
/// no repository can have.
pub const SERVER_AUDIT_ID: &str = "@server";

mod access_sessions;
mod agents;
mod announcements;
mod base_role;
mod batch;
mod bootstrap;
mod deletion;
mod external;
mod freeze;
mod invitations;
mod issues;
mod limits;
mod org_settings;
pub(crate) mod organizations;
mod passkeys;
mod password_reset;
mod profile;
mod recovery;
mod repo_policy;
mod repo_restriction;
mod revoke_all;
pub use revoke_all::{CredentialInsert, RevokeAll, Revoked};
mod requirements;
mod resource_owners;
mod reviewers;
mod self_service;
mod server_invitations;
mod setup;
mod signatures;
mod stars;
mod teams;
mod two_factor;
mod watches;
mod webhooks;

pub use batch::{RoleFacts, SocialFacts};
pub use bootstrap::{
    BOOTSTRAP_ACTOR, Bootstrap, BootstrapAdministrator, BootstrapCredential, BootstrapReport,
    BootstrapServer, PasswordSource, Sensitive,
};
pub use deletion::ACCOUNT_DELETION_ACTOR;
pub use external::{ExternalSignIn, OidcBegin, OidcFinish, OidcStart};
pub use freeze::OwnerFreezeState;
pub use invitations::OrgAdd;
pub use limits::OwnerLimits;
pub use passkeys::{
    PasskeyAssertion, PasskeyAttestation, PasskeyCreation, PasskeyRegistered, PasskeyRequest,
};
pub use recovery::{AdminRecovery, HOST_RECOVERY_ACTOR};
pub use reviewers::{ReviewerCandidates, ReviewerSearch};
pub use self_service::{AccountRename, CommitEmail, MAX_ACCOUNT_EMAILS};
pub use server_invitations::{CreatedServerInvitation, NewServerInvitation};
pub use setup::{SetupRequest, SetupStatus, generate_setup_token};
pub use teams::TeamDetail;
pub use two_factor::{TotpConfirmed, TotpEnrolment, TwoFactorStatus};
pub use webhooks::{
    CreateWebhook, DEFAULT_MAX_WEBHOOKS_PER_ORG, DEFAULT_MAX_WEBHOOKS_PER_OWNER,
    DEFAULT_MAX_WEBHOOKS_PER_REPO, DeliveryPage, IssuedSecret, WebhookDetail, WebhookSecretInfo,
    WebhookSettings,
};

/// The outcome of changing or removing an organization member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgMemberChange {
    /// Done; carries the role the person held before.
    Done(MaybeKnown<OrgRole>),
    NotMember,
    LastOwner,
}

/// The outcome of replacing a direct role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleReplace {
    Done,
    /// The direct role is no longer the expected one.
    Changed,
    /// The person does not belong to the organization the role is for.
    NotMember,
}

/// The outcome of removing the administrator flag from an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminRevoke {
    Revoked,
    NotAdmin,
    /// No other active administrator would remain.
    LastAdmin,
}

/// The outcome of disabling an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountDisable {
    Disabled,
    NoAccount,
    /// The account is the only active administrator.
    LastAdmin,
}

/// The outcome of marking an organization as being deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgDeleteMark {
    /// This call set the mark.
    Set,
    /// A fresh mark from another delete was already set.
    Held,
    /// No such organization.
    NotFound,
}

/// Builds the event of a membership change inside the store's transaction from the role the change replaced (none when
/// there was none); `None` raises no event.
pub type MembershipEvent<'a> =
    &'a (dyn Fn(Option<MaybeKnown<Role>>) -> Result<Option<EventDraft>> + Send + Sync);

/// Persistence for users, organizations, roles and tokens.
#[async_trait]
pub trait AccessStore: Send + Sync {
    /// Creates the user if it does not exist.
    async fn ensure_user(&self, user: &UserId, now: DateTime<Utc>) -> Result<()>;

    async fn set_role(&self, repo: &RepoId, user: &UserId, role: Role) -> Result<()> {
        self.set_role_with_events(repo, user, role, None).await
    }

    /// Gives the user the role, queueing the event `events` builds from the role it replaced in the same transaction;
    /// a builder error writes nothing.
    async fn set_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<()>;

    /// `set_role_with_events` only while the user's direct role is still `expected` and, with `member_of`, they belong to
    /// that organization; a `remove_org_member` at the same time runs wholly before or after. Nothing is written otherwise.
    async fn replace_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        member_of: Option<&UserId>,
        expected: Option<MaybeKnown<Role>>,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<RoleReplace>;

    /// Takes the user's direct role away while it is still `expected`, queueing the event in the same transaction; false,
    /// and nothing written, otherwise.
    async fn remove_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        expected: MaybeKnown<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool>;

    async fn role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>>;

    /// `role_of`, telling a role this release does not know from none.
    async fn direct_role(&self, repo: &RepoId, user: &UserId) -> Result<Option<MaybeKnown<Role>>> {
        Ok(self.role_of(repo, user).await?.map(MaybeKnown::Known))
    }

    async fn members(&self, repo: &RepoId) -> Result<Vec<(UserId, Role)>>;

    /// The repositories the user has a role in, ordered by id.
    async fn repos_of(&self, user: &UserId) -> Result<Vec<RepoId>>;

    /// The role facts of `user` in each `(repository, owner)`, in order.
    async fn role_facts(
        &self,
        user: &UserId,
        repos: &[(RepoId, UserId)],
    ) -> Result<Vec<RoleFacts>> {
        let mut out = Vec::with_capacity(repos.len());
        for (repo, owner) in repos {
            out.push(RoleFacts {
                direct: self.role_of(repo, user).await?,
                team: self.team_role_of(repo, user).await?,
                org_role: self.org_role(owner, user).await?,
                base: self.base_role(repo).await?,
            });
        }
        Ok(out)
    }

    /// `role_definitions` of each repository, in order.
    async fn role_definitions_many(&self, repos: &[RepoId]) -> Result<Vec<RoleDefinitions>> {
        let mut out = Vec::with_capacity(repos.len());
        for repo in repos {
            out.push(self.role_definitions(repo).await?);
        }
        Ok(out)
    }

    /// Star and watch facts of each repository, in order.
    async fn social_facts(
        &self,
        repos: &[RepoId],
        viewer: Option<&UserId>,
    ) -> Result<Vec<SocialFacts>> {
        let mut out = Vec::with_capacity(repos.len());
        for repo in repos {
            let (starred, watch) = match viewer {
                Some(user) => (
                    self.has_star(repo, user).await?,
                    self.watch_of(repo, user).await?,
                ),
                None => (false, None),
            };
            out.push(SocialFacts {
                stars: self.star_count(repo).await?,
                starred,
                watch,
                watchers: self.watcher_count(repo).await?,
            });
        }
        Ok(out)
    }

    /// Marks the repository for the user; false if it already was.
    async fn add_star(&self, repo: &RepoId, user: &UserId, now: DateTime<Utc>) -> Result<bool>;

    /// Removes the mark; false if there was none.
    async fn remove_star(&self, repo: &RepoId, user: &UserId) -> Result<bool>;

    async fn has_star(&self, repo: &RepoId, user: &UserId) -> Result<bool>;

    async fn star_count(&self, repo: &RepoId) -> Result<u64>;

    /// The repositories the user marked with when, newest first.
    async fn stars_of(&self, user: &UserId) -> Result<Vec<(RepoId, DateTime<Utc>)>>;

    /// Sets the user's watch level on the repository, replacing any earlier one.
    async fn set_watch(
        &self,
        repo: &RepoId,
        user: &UserId,
        level: WatchLevel,
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// Removes the user's level; false if there was none.
    async fn clear_watch(&self, repo: &RepoId, user: &UserId) -> Result<bool>;

    async fn watch_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<WatchLevel>>;

    /// Accounts watching at `All` or `Locks`; an ignoring account is not counted.
    async fn watcher_count(&self, repo: &RepoId) -> Result<u64>;

    /// The user's levels with when each was set, newest first.
    async fn watches_of(&self, user: &UserId) -> Result<Vec<(RepoId, WatchLevel, DateTime<Utc>)>>;

    /// Events queued for the user with an id above `after`, oldest first.
    async fn notifications_of(
        &self,
        user: &UserId,
        after: i64,
        limit: u32,
    ) -> Result<Vec<Notification>>;

    /// Removes the repository's memberships, team roles, role overrides, invitations, stars, watches and queued notifications.
    async fn delete_repo_access(&self, repo: &RepoId) -> Result<()>;

    /// The defaults with the repository's overrides applied.
    async fn role_definitions(&self, repo: &RepoId) -> Result<RoleDefinitions>;

    /// Replaces the role's permissions only while it still grants `expected`; false, writing nothing, otherwise.
    async fn set_role_permissions(
        &self,
        repo: &RepoId,
        role: Role,
        expected: &BTreeSet<Permission>,
        permissions: BTreeSet<Permission>,
    ) -> Result<bool> {
        self.set_role_permissions_with_events(repo, role, expected, permissions, None)
            .await
    }

    /// `set_role_permissions`, queueing the event `events` builds (from `None`) when the change is written.
    async fn set_role_permissions_with_events(
        &self,
        repo: &RepoId,
        role: Role,
        expected: &BTreeSet<Permission>,
        permissions: BTreeSet<Permission>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool>;

    /// Creates the user; false if the name is already taken.
    async fn create_user(&self, user: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let id = AccountId::generate(AccountKind::User)?;
        self.create_user_with_events(user, &id, now, &[]).await
    }

    /// Like `create_user`, with the id the account keeps, queueing `events` in the same transaction when it was created.
    async fn create_user_with_events(
        &self,
        user: &UserId,
        id: &AccountId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool>;

    async fn user_exists(&self, user: &UserId) -> Result<bool>;

    /// Creates the organization with `owner` as its first owner in one step, adding the owner's account if
    /// needed; false if the name is already taken by any account.
    async fn create_org(&self, org: &UserId, owner: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let id = AccountId::generate(AccountKind::Org)?;
        self.create_org_with_events(org, &id, owner, now, None, &[])
            .await
    }

    /// Like `create_org`, with the id the organization keeps, queueing `events` in the same transaction when it was created.
    /// With `max_owned` organizations already owned by `owner` it is `OwnedOrgLimitReached`; the count and the insert are one atomic step.
    async fn create_org_with_events(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// `create_org_with_events`, also writing `entry` to the organization's log in the same transaction if this store
    /// keeps that log. `None` when the name is taken, else whether the entry was written.
    #[allow(
        clippy::too_many_arguments,
        reason = "the creation and its entry are one write"
    )]
    async fn create_org_logged(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
        _entry: &NewAuditEvent,
    ) -> Result<Option<bool>> {
        let created = self
            .create_org_with_events(org, id, owner, now, max_owned, events)
            .await?;
        Ok(created.then_some(false))
    }

    async fn org_role(&self, org: &UserId, user: &UserId) -> Result<Option<OrgRole>>;

    /// At most `limit` organizations ordered by name (bytewise), strictly after `after`, whose name contains `query`
    /// (lowercase), each with its member count.
    async fn list_orgs(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<(AccountRecord, u64)>>;

    /// The organizations the user belongs to with their role, ordered by name.
    async fn orgs_of(&self, user: &UserId) -> Result<Vec<(UserId, OrgRole)>>;

    /// Removes the organization with its member, team and policy records and revokes the tokens others made for
    /// it; false if there is no such organization.
    async fn delete_org(&self, org: &UserId) -> Result<bool> {
        self.delete_org_with_events(org, Utc::now(), &[]).await
    }

    /// Like `delete_org`, queueing `events` in the same transaction when the organization was removed.
    async fn delete_org_with_events(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Sets the organization's deleting mark in one step unless a mark newer than `stale_before` is already set.
    async fn mark_org_deleting(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Result<OrgDeleteMark>;

    /// Clears the organization's deleting mark.
    async fn clear_org_deleting(&self, org: &UserId) -> Result<()>;

    /// The organization's members with their role, ordered by user name.
    async fn org_members(&self, org: &UserId) -> Result<Vec<(UserId, OrgRole)>>;

    /// Adds `user` to the organization; false if they already belong to it.
    async fn add_org_member(&self, org: &UserId, user: &UserId, role: OrgRole) -> Result<bool> {
        self.add_org_member_capped(org, user, role, None, None)
            .await
    }

    /// Like `add_org_member`, but with `max_members` already in the organization the add is
    /// `MemberLimitReached`, and an owner added with `max_owned` organizations already owned is `OwnedOrgLimitReached`;
    /// the counts and the insert are one atomic step.
    async fn add_org_member_capped(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<bool>;

    /// `add_org_member_capped` only while `org_id` still holds the name, in one atomic step; `None` when it does not.
    async fn join_org_of_id(
        &self,
        org: &UserId,
        org_id: &AccountId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<Option<bool>>;

    /// Records the invitation unless the user already belongs to the organization or has one pending. Members plus
    /// invitations open at `created_at`, server invitations with a role in the organization included, reaching
    /// `max_members` is `MemberLimitReached`; one atomic step.
    async fn create_org_invitation(
        &self,
        invitation: &OrgInvitation,
        max_members: Option<u64>,
    ) -> Result<InvitationCreate>;

    /// The organization's invitations, ordered by user name.
    async fn org_invitations(&self, org: &UserId) -> Result<Vec<OrgInvitation>>;

    /// The invitations addressed to the user, ordered by organization name.
    async fn org_invitations_for(&self, user: &UserId) -> Result<Vec<OrgInvitation>>;

    /// Removes the invitation and returns it.
    async fn delete_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
    ) -> Result<Option<OrgInvitation>>;

    /// Removes and returns the invitations that expired by `now`, limited to `org` and `user` when given.
    async fn take_expired_org_invitations(
        &self,
        org: Option<&UserId>,
        user: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<OrgInvitation>>;

    /// Removes the invitation if it is still open at `now` and adds the member with the offered role, as one
    /// step; `MemberLimitReached` and `OwnedOrgLimitReached` (as in `add_org_member_capped`) leave the invitation in place.
    async fn accept_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
        now: DateTime<Utc>,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<InvitationAccept>;

    /// The owner's own limits; all unset when none were stored.
    async fn owner_limits(&self, owner: &UserId) -> Result<Limits>;

    /// Applies `change` to the owner's own limits atomically and returns the result.
    async fn update_owner_limits(&self, owner: &UserId, change: LimitsChange) -> Result<Limits>;

    /// Like `update_owner_limits`, queueing the event `event` builds from the resulting limits in the same transaction.
    async fn update_owner_limits_with_events(
        &self,
        owner: &UserId,
        change: LimitsChange,
        event: LimitsEvent<'_>,
    ) -> Result<Limits>;

    /// Owners with at least one limit of their own, ordered by name.
    async fn list_owner_limits(&self) -> Result<Vec<(UserId, Limits)>>;

    /// Records the resource owner; false if the name is taken.
    async fn create_resource_owner(&self, record: &ResourceOwner) -> Result<bool>;

    /// The resource owner named `name` (lowercase).
    async fn resource_owner(&self, name: &str) -> Result<Option<ResourceOwner>>;

    /// Every resource owner, ordered by name.
    async fn list_resource_owners(&self) -> Result<Vec<ResourceOwner>>;

    /// The resource owner `owner` belongs to; `None` while it is in no group, which is its own.
    async fn resource_owner_of(&self, owner: &UserId) -> Result<Option<ResourceOwner>>;

    /// The members of the resource owner with `id`, ordered by name.
    async fn resource_owner_members(&self, id: &str) -> Result<Vec<UserId>>;

    /// Sets the resource owner's storage limit and returns it; `None` if it is gone.
    async fn set_resource_owner_limit(
        &self,
        id: &str,
        storage_bytes: Option<u64>,
    ) -> Result<Option<ResourceOwner>>;

    /// Puts `owner` into the resource owner with `id`, taking it out of the one it was in. Writers of both groups
    /// are held off while the membership changes.
    async fn move_into_resource_owner(&self, owner: &UserId, id: &str)
    -> Result<ResourceOwnerMove>;

    /// Takes `owner` out of the resource owner with `id` and returns it; `None` if it was not a member of that one.
    async fn leave_resource_owner(&self, owner: &UserId, id: &str)
    -> Result<Option<ResourceOwner>>;

    /// Deletes the resource owner unless it has members.
    async fn delete_resource_owner(&self, id: &str) -> Result<ResourceOwnerDelete>;

    /// Sets a member's role, refusing to leave the organization without an owner. Returns the previous role.
    /// Making a member an owner with `max_owned` organizations already owned is `OwnedOrgLimitReached`.
    async fn set_org_role(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_owned: Option<u64>,
    ) -> Result<OrgMemberChange>;

    /// Removes a member, their team memberships, creation rules and their direct roles in `repos` (the organization's
    /// repositories), refusing to remove the last owner. Returns the role they held.
    async fn remove_org_member(
        &self,
        org: &UserId,
        user: &UserId,
        repos: &[RepoId],
    ) -> Result<OrgMemberChange>;

    /// Creates the team; false if the organization already has one with that slug.
    async fn create_team(&self, team: TeamRecord) -> Result<bool>;

    async fn team(&self, org: &UserId, slug: &str) -> Result<Option<TeamRecord>>;

    /// The organization's teams, ordered by slug.
    async fn teams(&self, org: &UserId) -> Result<Vec<TeamRecord>>;

    /// Replaces the team's name and description; false if there is no such team.
    async fn update_team(&self, team: &TeamRecord) -> Result<bool>;

    /// Removes the team with its members, repository roles and creation rules; false if there is no such team.
    async fn delete_team(&self, org: &UserId, slug: &str) -> Result<bool> {
        self.delete_team_with_events(org, slug, &[]).await
    }

    /// `delete_team`, queueing `events` in the same transaction when the team existed.
    async fn delete_team_with_events(
        &self,
        org: &UserId,
        slug: &str,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// The team's members, ordered by user name.
    async fn team_members(&self, org: &UserId, slug: &str) -> Result<Vec<UserId>>;

    /// Adds an organization member to the team; false if they are already in it.
    async fn add_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool>;

    /// Removes the person from the team; false if they were not in it.
    async fn remove_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool>;

    /// The slugs of the organization's teams the user is in, ordered.
    async fn teams_of(&self, org: &UserId, user: &UserId) -> Result<Vec<String>>;

    /// Gives the team a role on the repository, returning the role it held before.
    async fn set_team_role(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        role: Role,
    ) -> Result<Option<MaybeKnown<Role>>> {
        self.set_team_role_with_events(repo, org, slug, role, None)
            .await
    }

    /// `set_team_role`, queueing the event `events` builds from the role it replaced in the same transaction.
    async fn set_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>>;

    /// Takes the team's role on the repository away, returning the role it held.
    async fn remove_team_role(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
    ) -> Result<Option<MaybeKnown<Role>>> {
        self.remove_team_role_with_events(repo, org, slug, None)
            .await
    }

    /// `remove_team_role`, queueing the event `events` builds from the role it removed in the same transaction.
    async fn remove_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>>;

    /// The team's role in the repository, telling one this release does not know from none.
    async fn team_role(&self, repo: &RepoId, slug: &str) -> Result<Option<MaybeKnown<Role>>> {
        let grants = self.team_grants(repo).await?;
        Ok(grants
            .into_iter()
            .find_map(|(t, role)| (t == slug).then_some(MaybeKnown::Known(role))))
    }

    /// The repository's team grants as (team slug, role), ordered by slug.
    async fn team_grants(&self, repo: &RepoId) -> Result<Vec<(String, Role)>>;

    /// The team's repository roles, ordered by repository.
    async fn team_repos(&self, org: &UserId, slug: &str)
    -> Result<Vec<(RepoId, MaybeKnown<Role>)>>;

    /// The highest role the user's teams hold on the repository.
    async fn team_role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>>;

    /// The repositories where one of the user's teams holds a role, ordered by id.
    async fn team_repos_of(&self, user: &UserId) -> Result<Vec<RepoId>>;

    /// The role every member of the owning organization holds on the repository, if one is set.
    async fn base_role(&self, repo: &RepoId) -> Result<Option<Role>>;

    /// `base_role`, telling one this release does not know from none.
    async fn stored_base_role(&self, repo: &RepoId) -> Result<Option<MaybeKnown<Role>>> {
        Ok(self.base_role(repo).await?.map(MaybeKnown::Known))
    }

    /// Sets or clears (`None`) the base role of a repository `org` owns, returning the previous one.
    async fn set_base_role(
        &self,
        repo: &RepoId,
        org: &UserId,
        role: Option<Role>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        self.set_base_role_with_events(repo, org, role, None).await
    }

    /// `set_base_role`, queueing the event `events` builds from the role it replaced in the same transaction.
    async fn set_base_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        role: Option<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>>;

    /// The organization's repositories that have a base role, with it, ordered by repository.
    async fn org_base_roles(&self, org: &UserId) -> Result<Vec<(RepoId, Role)>>;

    /// The organization's repository defaults; nothing set when none were stored.
    async fn org_settings(&self, org: &UserId) -> Result<OrgSettings>;

    /// Stores the organization's repository defaults, returning the previous ones and the new ones. Turning agent tokens
    /// off releases their live locks in the repositories it owns in the same transaction, queueing the event `agents`
    /// builds for each, and refuses their writes there from then on.
    async fn set_org_settings(
        &self,
        org: &UserId,
        change: OrgSettingsChange,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<(OrgSettings, OrgSettings)>;

    /// The organizations that have turned agent tokens off, sorted.
    async fn orgs_blocking_agents(&self) -> Result<Vec<UserId>>;

    /// The organization's repository-creation policy; the default when none was set.
    async fn repo_policy(&self, org: &UserId) -> Result<RepoPolicy>;

    /// Sets what members may create with no rule, returning the previous setting.
    async fn set_member_creation(
        &self,
        org: &UserId,
        base: MemberCreation,
    ) -> Result<MemberCreation>;

    /// Adds or replaces the rule for its subject and effect; false if the team or member no longer exists.
    async fn set_creation_rule(&self, org: &UserId, rule: &CreationRule) -> Result<bool>;

    /// Removes the rule for the subject and effect, returning the scope it had.
    async fn remove_creation_rule(
        &self,
        org: &UserId,
        subject: &CreationSubject,
        effect: CreationEffect,
    ) -> Result<Option<CreationScope>>;

    /// Sets the password hash and drops the account's open password-reset link.
    async fn set_password_hash(&self, user: &UserId, hash: &str) -> Result<()>;

    async fn password_hash(&self, user: &UserId) -> Result<Option<String>>;

    /// Stores `new` only while the stored hash is still `expected`; false otherwise.
    async fn replace_password_hash(&self, user: &UserId, expected: &str, new: &str)
    -> Result<bool>;

    /// The account's profile; empty when none was saved.
    async fn profile(&self, user: &UserId) -> Result<Profile>;

    /// Replaces the profile's text fields and, when given, the per-field visibility, atomically; the avatar is kept.
    /// The account must exist, else `UserNotFound` and nothing is written.
    async fn save_profile(
        &self,
        user: &UserId,
        fields: &ProfileFields,
        visibility: Option<&ProfileVisibility>,
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// Sets or clears the avatar, keeping the text fields. The account must exist.
    async fn set_avatar(
        &self,
        user: &UserId,
        avatar: Option<&Avatar>,
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// The organization's profile; empty when none was saved.
    async fn org_profile(&self, org: &UserId) -> Result<OrgProfile>;

    /// For each name, its account and the profile its kind keeps, read together; `None` where no account holds it.
    async fn owner_profiles(
        &self,
        owners: &[UserId],
    ) -> Result<Vec<Option<(AccountRecord, OwnerProfile)>>>;

    /// Replaces the organization's description, display name and url, keeping the avatar. The organization must exist.
    async fn set_org_fields(
        &self,
        org: &UserId,
        fields: &OrgProfileFields,
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// Sets or clears the organization's avatar, keeping the description. The organization must exist.
    async fn set_org_avatar(
        &self,
        org: &UserId,
        avatar: Option<&Avatar>,
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// Queues `removal`; queueing it again restarts its clock.
    async fn queue_removal(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()>;

    /// Up to `limit` queued removals, never attempted first, then the longest ago.
    async fn pending_removals(&self, limit: usize) -> Result<Vec<QueuedRemoval>>;

    async fn removal_attempted(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()>;

    /// When the entry was last queued; `None` when there is none.
    async fn removal_queued_at(&self, removal: &Removal) -> Result<Option<DateTime<Utc>>>;

    /// The avatar the account or organization with this id shows, read in one step so a rename cannot hide it.
    async fn account_avatar(&self, id: &AccountId) -> Result<Option<pyn_object::ObjectId>>;

    /// Drops the entry unless it was queued again since `queued_at`.
    async fn finish_removal(&self, removal: &Removal, queued_at: DateTime<Utc>) -> Result<()>;

    /// Every account and organization avatar as its account id and object id, each once and in no promised order.
    fn avatar_objects(
        &self,
    ) -> futures_util::stream::BoxStream<'_, Result<(AccountId, pyn_object::ObjectId)>>;

    /// Active user accounts ordered by name, strictly after `after`, whose name or visible display name contains
    /// `query` (lowercase, case-insensitive); none with a pending deletion. A hidden display name never matches.
    async fn search_people(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<UserId>>;

    /// Stores the invitation unless its creator already holds `cap` that were used or are still open at its creation.
    async fn create_invite(&self, invite: InviteRecord, cap: Option<u64>) -> Result<bool>;

    async fn get_invite(&self, id: &InviteId) -> Result<Option<InviteRecord>>;

    /// A repository's invitations, newest first.
    async fn list_invites(&self, repo: &RepoId) -> Result<Vec<InviteRecord>>;

    /// Marks the invitation revoked; false if there is none. Revoking twice is harmless.
    async fn revoke_invite(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool>;

    /// Marks the invitation used by `user` if it is still unused, unrevoked and unexpired; false otherwise.
    async fn use_invite(&self, id: &InviteId, user: &UserId, now: DateTime<Utc>) -> Result<bool>;

    /// Stores the invitation. One with a role in an organization is counted against `max_members` as in
    /// `create_org_invitation`, in the same atomic step; any other ignores it.
    async fn create_server_invitation(
        &self,
        invitation: ServerInvitation,
        max_members: Option<u64>,
    ) -> Result<()>;

    async fn get_server_invitation(&self, id: &InviteId) -> Result<Option<ServerInvitation>>;

    /// Every server invitation, newest first.
    async fn list_server_invitations(&self) -> Result<Vec<ServerInvitation>>;

    /// Marks the invitation revoked; false if there is none. Revoking twice is harmless.
    async fn revoke_server_invitation(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool>;

    /// Marks the invitation used by `user` if it is still unused, unrevoked and unexpired; false otherwise.
    async fn use_server_invitation(
        &self,
        id: &InviteId,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    /// Stores the announcement under the next id, above every earlier one.
    async fn create_announcement(&self, new: NewAnnouncement) -> Result<Announcement>;

    /// Announcements newest first (highest id first), only those below `before` when set, and only those without
    /// an expiry or expiring after `live_at` when set.
    async fn list_announcements(
        &self,
        before: Option<i64>,
        limit: usize,
        live_at: Option<DateTime<Utc>>,
    ) -> Result<Vec<Announcement>>;

    async fn announcement(&self, id: i64) -> Result<Option<Announcement>>;

    /// Applies the edit in one write and returns the result; none if there is no such announcement.
    async fn update_announcement(
        &self,
        id: i64,
        edit: &AnnouncementEdit,
    ) -> Result<Option<Announcement>>;

    /// Removes the announcement and returns it; none if there was none.
    async fn delete_announcement(&self, id: i64) -> Result<Option<Announcement>>;

    /// Marks the account's password as one the person must replace at their next sign-in, or clears the mark.
    async fn set_password_change_required(&self, user: &UserId, required: bool) -> Result<()>;

    async fn password_change_required(&self, user: &UserId) -> Result<bool>;

    /// Links a key to its account; false if another account (or this one) already has the same key.
    async fn add_ssh_key(&self, key: SshKeyRecord) -> Result<bool>;

    /// An account's keys, newest first.
    async fn list_ssh_keys(&self, user: &UserId) -> Result<Vec<SshKeyRecord>>;

    /// Removes one of the account's keys; false if it has no such key.
    async fn delete_ssh_key(&self, user: &UserId, id: &str) -> Result<bool>;

    async fn find_ssh_key(&self, fingerprint: &str) -> Result<Option<SshKeyRecord>>;

    async fn touch_ssh_key(&self, fingerprint: &str, now: DateTime<Utc>) -> Result<()>;

    async fn create_session(&self, session: SessionRecord) -> Result<()>;

    async fn get_session(&self, id_hash: &str) -> Result<Option<SessionRecord>>;

    /// Removes the session; false if there is none.
    async fn delete_session(&self, id_hash: &str) -> Result<bool>;

    /// Removes sessions past their lifetime or idle for `SESSION_IDLE`.
    async fn delete_expired_sessions(&self, now: DateTime<Utc>) -> Result<()>;

    /// The account's stored sessions, newest first.
    async fn sessions_of(&self, user: &UserId) -> Result<Vec<SessionRecord>>;

    /// Records a use, unless the stored one is within `LAST_USED_RESOLUTION`.
    async fn touch_session(&self, id_hash: &str, now: DateTime<Utc>) -> Result<()>;

    /// Stores the token. An agent token whose name (`access::agent_name_key`) a working one of the account has is
    /// `AgentTokenExists`, checked atomically.
    async fn create_token(&self, token: TokenRecord) -> Result<()>;

    /// Like `create_token`, only while `started_by` (`session:<id hash>` or `token:<id>`) of the token's account
    /// works at its creation time, checked atomically. A taken agent name is `NameTaken`.
    async fn create_token_from(
        &self,
        token: TokenRecord,
        started_by: &str,
    ) -> Result<CredentialInsert>;

    async fn get_token(&self, id: &TokenId) -> Result<Option<TokenRecord>>;

    /// A user's tokens, newest first.
    async fn list_tokens(&self, user: &UserId) -> Result<Vec<TokenRecord>>;

    /// Marks the token revoked; false if there is no such token. Revoking twice is harmless.
    async fn revoke_token(&self, id: &TokenId, now: DateTime<Utc>) -> Result<bool> {
        self.revoke_token_with_events(id, now, None).await
    }

    /// Like `revoke_token`, queueing an event for each lock of an agent token. Every way an agent token stops working
    /// (this one, `revoke_all`, a disabled or removed account) releases its live locks in the same transaction.
    async fn revoke_token_with_events(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<bool>;

    /// Releases the live locks of agent tokens that no longer work, as left by a server that ends a token without
    /// knowing of them; returns how many.
    async fn release_orphaned_agent_locks(
        &self,
        _now: DateTime<Utc>,
        _agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<u64> {
        Ok(0)
    }

    async fn touch_token(&self, id: &TokenId, now: DateTime<Utc>) -> Result<()>;
    /// Revokes every token the user's password sign-ins issued; created tokens stay valid.
    async fn revoke_sign_in_tokens(&self, user: &UserId, now: DateTime<Utc>) -> Result<()>;

    /// Stores the credential; false if its name is already taken, revoked or not.
    async fn create_service_credential(&self, record: ServiceCredentialRecord) -> Result<bool>;

    /// Like `create_service_credential`, only while `started_by` of its creator works, as `create_token_from`.
    async fn create_service_credential_from(
        &self,
        record: ServiceCredentialRecord,
        started_by: &str,
    ) -> Result<CredentialInsert>;

    async fn get_service_credential(&self, id: &TokenId)
    -> Result<Option<ServiceCredentialRecord>>;

    /// Every service credential, oldest first.
    async fn list_service_credentials(&self) -> Result<Vec<ServiceCredentialRecord>>;

    /// Marks the named credential revoked; false if there is none. Revoking twice is harmless.
    async fn revoke_service_credential(&self, name: &str, now: DateTime<Utc>) -> Result<bool>;

    async fn touch_service_credential(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        from: Option<&str>,
    ) -> Result<()>;

    /// The account with this stable id, whatever its name is now.
    async fn account_by_id(&self, id: &AccountId) -> Result<Option<AccountRecord>>;

    async fn create_access_session(&self, record: AccessSessionRecord) -> Result<()>;

    async fn get_access_session(&self, id: &TokenId) -> Result<Option<AccessSessionRecord>>;

    /// Sessions on one account, or on every account, newest first.
    async fn list_access_sessions(
        &self,
        account: Option<&AccountId>,
        limit: usize,
    ) -> Result<Vec<AccessSessionRecord>>;

    /// Stops a session that is still running at `now`; false when it had already stopped or does not exist.
    async fn end_access_session(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        end: AccessSessionEnd,
    ) -> Result<bool>;

    /// Every session not yet recorded as over.
    async fn open_access_sessions(&self) -> Result<Vec<AccessSessionRecord>>;

    /// Stops, as expired at their expiry time, every session whose hour has run out, and returns them: each is
    /// returned once, so the caller records each end once.
    async fn expire_access_sessions(&self, now: DateTime<Utc>) -> Result<Vec<AccessSessionRecord>>;

    /// Counts a call of the session to a route. At most `max_routes` distinct routes are itemised; the rest share
    /// the overflow row. Returns whether this row is new.
    async fn note_access_session_reach(
        &self,
        id: &TokenId,
        reach: AccessSessionReach,
        max_routes: usize,
    ) -> Result<ReachNote>;

    /// The routes a session called, in the order first reached.
    async fn access_session_reach(&self, id: &TokenId) -> Result<Vec<AccessSessionReach>>;

    /// Creates a self-registered account with its password; false if the name is already taken.
    async fn create_account(&self, new: NewAccount) -> Result<bool> {
        self.create_account_with_events(new, &[]).await
    }

    /// Like `create_account`, queueing `events` in the same transaction when the account was created.
    async fn create_account_with_events(
        &self,
        new: NewAccount,
        events: &[EventDraft],
    ) -> Result<bool>;

    async fn account(&self, user: &UserId) -> Result<Option<AccountRecord>>;

    /// The account whose verified address is `email`, if any.
    async fn verified_email_owner(&self, email: &str) -> Result<Option<UserId>>;

    /// Accounts still waiting to verify `email`.
    async fn pending_by_email(&self, email: &str) -> Result<Vec<AccountRecord>>;

    /// Every address the account holds, the primary first and then oldest first.
    async fn account_emails(&self, user: &UserId) -> Result<Vec<AccountEmail>>;

    /// Adds an unverified address. `Taken` when another account holds it, verified or pending; the check and the
    /// insert are one step.
    async fn add_email(&self, user: &UserId, address: &str, now: DateTime<Utc>)
    -> Result<EmailAdd>;

    /// Verifies an address added with `add_email`; it becomes the primary when the account has none. False when the
    /// account does not hold it unverified or another account has verified it meanwhile.
    async fn confirm_added_email(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    /// Makes a verified address the primary; the old primary stays on the account as an additional address.
    async fn set_primary_email(&self, user: &UserId, address: &str) -> Result<PrimaryChange>;

    /// Removes an address. Removing the primary promotes the oldest other verified address. With `keep_verified`, the
    /// last verified address stays (`LastVerified`).
    async fn remove_email(
        &self,
        user: &UserId,
        address: &str,
        keep_verified: bool,
    ) -> Result<EmailRemove>;

    /// The account's id and its chosen commit email, when that is still one of its verified addresses; `None` for no
    /// account.
    async fn commit_email(&self, user: &UserId) -> Result<Option<CommitEmailChoice>>;

    /// Chooses one of the account's verified addresses as its commit email, or with `None` keeps the email private.
    /// Removing the address with `remove_email` clears the choice.
    async fn set_commit_email(
        &self,
        user: &UserId,
        address: Option<&str>,
    ) -> Result<CommitEmailChange>;

    /// The account's preferences, defaults for those it never set; `None` for no user account.
    async fn preferences(&self, user: &UserId) -> Result<Option<Preferences>>;

    /// Applies `update` over the stored preferences in one step and returns the result; `None` for no user account.
    async fn update_preferences(
        &self,
        user: &UserId,
        update: &PreferencesUpdate,
    ) -> Result<Option<Preferences>>;

    /// The account's second factors, pending ones included, oldest first.
    async fn factors_of(&self, user: &UserId) -> Result<Vec<FactorRecord>>;

    /// Stores a pending factor, replacing any other pending one of the account.
    async fn create_factor(&self, factor: FactorRecord) -> Result<()>;

    /// Marks a pending factor confirmed; false when it is not the account's pending factor.
    async fn confirm_factor(&self, user: &UserId, id: &str, now: DateTime<Utc>) -> Result<bool>;

    /// Removes a factor. When no confirmed factor or passkey is left, the account's recovery codes, attempt state and fresh checks go
    /// too, in the same step.
    async fn remove_factor(&self, user: &UserId, id: &str) -> Result<FactorRemoval>;

    /// Records `step` as the latest accepted one of the factor; false when it is not newer than the recorded one.
    async fn accept_factor_step(&self, user: &UserId, id: &str, step: i64) -> Result<bool>;

    /// Replaces the account's recovery codes with these hashes.
    async fn replace_recovery_codes(
        &self,
        user: &UserId,
        hashes: &[String],
        now: DateTime<Utc>,
    ) -> Result<()>;

    /// Spends a recovery code; false when the account has no unused code with this hash.
    async fn use_recovery_code(
        &self,
        user: &UserId,
        hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    async fn unused_recovery_codes(&self, user: &UserId) -> Result<usize>;

    /// Counts a factor attempt before it is checked (see `two_factor::count_attempt`); `Err(until)` while a delay runs.
    async fn count_factor_attempt(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<(), DateTime<Utc>>>;

    /// Forgets the account's failed attempts after a success.
    async fn clear_factor_attempts(&self, user: &UserId) -> Result<()>;

    /// Notes that the credential named by `credential` (a session or sign-in token) passed a second factor until `until`.
    async fn mark_fresh(
        &self,
        credential: &str,
        user: &UserId,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()>;

    async fn fresh_until(&self, credential: &str) -> Result<Option<DateTime<Utc>>>;

    /// The account's passkeys, oldest first.
    async fn passkeys_of(&self, user: &UserId) -> Result<Vec<PasskeyRecord>>;

    /// The passkey with this credential id, whoever owns it.
    async fn passkey_by_credential(&self, credential_id: &[u8]) -> Result<Option<PasskeyRecord>>;

    /// Stores a passkey; false when its credential id is already registered.
    async fn create_passkey(&self, passkey: PasskeyRecord) -> Result<bool>;

    /// Renames a passkey; false when the account has none with this id.
    async fn rename_passkey(&self, user: &UserId, id: &str, name: &str) -> Result<bool>;

    /// Removes a passkey. As with `remove_factor`, the account's recovery codes, attempt state and fresh checks go in the
    /// same step when no second factor is left.
    async fn remove_passkey(&self, user: &UserId, id: &str) -> Result<FactorRemoval>;

    /// Records a use: sets the counter and backup state and the time, only while the stored counter is still
    /// `previous`, so two concurrent uses cannot both pass. False when it moved.
    async fn record_passkey_use(
        &self,
        user: &UserId,
        id: &str,
        previous: u32,
        sign_count: u32,
        backup_state: bool,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    /// Stores a challenge, replacing the account's earlier one of the same purpose.
    async fn put_challenge(&self, challenge: ChallengeRecord) -> Result<()>;

    /// Removes every challenge that expired at or before `now`.
    async fn delete_expired_challenges(&self, now: DateTime<Utc>) -> Result<()>;

    /// Takes a challenge: it is gone after this, whether or not it had expired. `None` when it is unknown or expired.
    async fn take_challenge(&self, id: &str, now: DateTime<Utc>)
    -> Result<Option<ChallengeRecord>>;

    /// Removes every factor, passkey, recovery code, attempt state and fresh check of the account; returns the
    /// confirmed factors and passkeys removed.
    async fn clear_two_factor(&self, user: &UserId) -> Result<usize>;

    /// Rewrites every stored seed through `reseal` in one atomic step, failing without a change when it fails.
    async fn reseal_factor_seeds(
        &self,
        reseal: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64>;

    /// Replaces every unencrypted seed and webhook secret with what its closure returns, in one atomic step;
    /// encrypted rows are untouched. Returns how many seeds and secrets were replaced.
    async fn seal_plaintext(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<(u64, u64)>;

    /// How many seeds and webhook secrets are stored unencrypted.
    async fn count_plaintext(&self) -> Result<(u64, u64)>;

    /// Rewrites every seed and webhook secret in one atomic step, failing without a change when either closure
    /// fails; a secret answered `None` is left alone. Returns how many seeds and secrets were rewritten.
    async fn reseal_all(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<Option<NewSecret>> + Send + Sync),
    ) -> Result<(u64, u64)>;

    /// Renames an account that is not an organization, with its memberships, tokens, keys, sessions and the other
    /// records that name it, and notes the old name's span. `NameTaken` changes nothing.
    async fn rename_account(
        &self,
        user: &UserId,
        new: &UserId,
        at: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<RenameOutcome>;

    /// For each author name and time, the name the account that held it then holds now; `None` when it is unchanged
    /// or no renamed account held it.
    async fn current_names(
        &self,
        authors: &[(UserId, DateTime<Utc>)],
    ) -> Result<Vec<Option<UserId>>>;

    /// Marks the account's address verified and moves it to `signup`; false if another account has already
    /// verified the same address, or there is no such account.
    async fn complete_verification(
        &self,
        user: &UserId,
        signup: SignupStage,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.complete_verification_with_events(user, signup, now, &[])
            .await
    }

    /// Like `complete_verification`, queueing `events` in the same transaction when it succeeded.
    async fn complete_verification_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Moves the account to `signup`; false if there is no such account.
    async fn set_signup(&self, user: &UserId, signup: SignupStage) -> Result<bool> {
        self.set_signup_with_events(user, signup, &[]).await
    }

    /// Like `set_signup`, queueing `events` in the same transaction when the account exists.
    async fn set_signup_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Disables the account with a reason, or enables it with `None`; false if there is no such account.
    async fn set_disabled(
        &self,
        user: &UserId,
        disabled: Option<(DateTime<Utc>, Option<String>)>,
    ) -> Result<bool> {
        self.set_disabled_with_events(user, disabled, &[]).await
    }

    /// Like `set_disabled`, queueing `events` in the same transaction when the account exists.
    async fn set_disabled_with_events(
        &self,
        user: &UserId,
        disabled: Option<(DateTime<Utc>, Option<String>)>,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Disables the account unless it is the only active administrator. Atomic against concurrent
    /// administrator revokes and disables.
    async fn disable_account(
        &self,
        user: &UserId,
        at: DateTime<Utc>,
        reason: Option<String>,
    ) -> Result<AccountDisable> {
        self.disable_account_with_events(user, at, reason, &[], None)
            .await
    }

    /// Like `disable_account`, queueing `events` in the same transaction when the account was disabled.
    async fn disable_account_with_events(
        &self,
        user: &UserId,
        at: DateTime<Utc>,
        reason: Option<String>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountDisable>;

    /// Freezes the owner with the time and reason, or unfreezes it with `None`; false if there is no such account.
    /// Queues `events` in the same transaction when the account exists.
    async fn set_frozen_with_events(
        &self,
        owner: &UserId,
        frozen: Option<(DateTime<Utc>, String)>,
        events: &[EventDraft],
    ) -> Result<bool>;

    async fn set_admin(&self, user: &UserId, admin: bool) -> Result<()>;

    /// Enabled administrator accounts: the ones the last-admin guards count.
    async fn active_admin_count(&self) -> Result<u64>;

    /// Removes the flag unless that leaves no other active administrator. Atomic against concurrent revokes.
    async fn revoke_admin(&self, user: &UserId) -> Result<AdminRevoke>;

    /// Accounts oldest first, optionally only those in `status`.
    async fn list_accounts(
        &self,
        status: Option<AccountStatus>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>>;

    /// Removes expired verifications, and the unverified accounts created before `created_before` that have
    /// none left to use.
    async fn delete_stale_pending(
        &self,
        now: DateTime<Utc>,
        created_before: DateTime<Utc>,
    ) -> Result<()>;

    /// Stores the verification, replacing any earlier one for the same account.
    async fn put_verification(&self, record: VerificationRecord) -> Result<()>;

    /// Removes and returns the verification; each can be taken once.
    async fn take_verification(&self, token_hash: &str) -> Result<Option<VerificationRecord>>;

    /// Stores a password-reset token, replacing any earlier one for the same account.
    async fn put_password_reset(&self, record: VerificationRecord) -> Result<()>;

    /// Removes and returns the password-reset token; each can be taken once.
    async fn take_password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>>;

    /// Reads the password-reset token without using it.
    async fn password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>>;

    /// In one step: uses the token, sets the password and ends the account's sessions and sign-in tokens.
    /// False, changing nothing, when the token is already gone.
    async fn complete_password_reset(
        &self,
        token_hash: &str,
        password_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool>;

    async fn delete_sessions_of(&self, user: &UserId) -> Result<()>;

    /// In one step: deletes every web session, revokes every sign-in token (with `include_tokens`, every token and
    /// service credential), revokes open invitations, deletes pending organization invitations, drops pending links, sign-in flows and fresh checks, replaces
    /// the device generation and leaves each user account the notice. Access sessions are not touched.
    async fn revoke_all(&self, revoke: &RevokeAll) -> Result<Revoked> {
        self.revoke_all_with_events(revoke, None).await
    }

    /// Like `revoke_all`, with the events of `revoke_token_with_events`.
    async fn revoke_all_with_events(
        &self,
        revoke: &RevokeAll,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<Revoked>;

    /// The value device proofs are authenticated with beside the password hash; none until the first revocation.
    async fn device_generation(&self) -> Result<Option<String>>;

    /// Deletes the user's sessions except the one with `keep_id_hash`.
    async fn delete_other_sessions(&self, user: &UserId, keep_id_hash: &str) -> Result<()>;

    /// Creates an account with no password from an external sign-in, verified by the provider, together with its
    /// link. All or nothing.
    async fn create_external_account(&self, new: NewExternalAccount) -> Result<ExternalCreate> {
        self.create_external_account_with_events(new, &[]).await
    }

    /// Like `create_external_account`, queueing `events` in the same transaction when the account was created.
    async fn create_external_account_with_events(
        &self,
        new: NewExternalAccount,
        events: &[EventDraft],
    ) -> Result<ExternalCreate>;

    async fn find_external_identity(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<ExternalIdentity>>;

    /// Links the identity to its account unless the subject is taken. With `started_by` (`session:<id hash>` or
    /// `token:<id>`), only while that credential of the account works at `created_at`, checked atomically.
    async fn link_external_identity(
        &self,
        identity: ExternalIdentity,
        started_by: Option<&str>,
    ) -> Result<IdentityLink>;

    /// An account's linked identities, oldest first.
    async fn list_external_identities(&self, user: &UserId) -> Result<Vec<ExternalIdentity>>;

    /// Removes one of the account's links unless it is the only way the account can sign in.
    async fn unlink_external_identity(&self, user: &UserId, id: &str) -> Result<IdentityUnlink>;

    /// Records a sign-in through the link and the address the provider last gave.
    async fn touch_external_identity(
        &self,
        id: &str,
        email: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()>;

    async fn put_oidc_flow(&self, flow: OidcFlow) -> Result<()>;

    /// Removes and returns the flow; each can be taken once.
    async fn take_oidc_flow(&self, state_hash: &str) -> Result<Option<OidcFlow>>;

    /// Removes every flow that expired at or before `now`.
    async fn delete_expired_oidc_flows(&self, now: DateTime<Utc>) -> Result<()>;

    /// The deletion scheduled for the account, if any.
    async fn account_deletion(&self, user: &UserId) -> Result<Option<AccountDeletion>>;

    /// Stores the schedule and, when `disable` is set, disables the account at `scheduled_at` with the schedule's
    /// reason in the same step, unless it is the only active administrator. Replaces an earlier schedule.
    async fn schedule_account_deletion_with_events(
        &self,
        deletion: AccountDeletion,
        disable: bool,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<DeletionSchedule>;

    /// Drops the schedule and the disable it came with, as one step; false if the account has no schedule.
    async fn restore_account_with_events(
        &self,
        user: &UserId,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Drops the schedule alone; false if there was none.
    async fn clear_account_deletion(&self, user: &UserId) -> Result<bool>;

    /// Schedules due at `now`, earliest first.
    async fn deletions_due(&self, now: DateTime<Utc>, limit: usize)
    -> Result<Vec<AccountDeletion>>;

    /// User accounts disabled at or before `cutoff` that have no schedule, longest disabled first.
    async fn disabled_accounts_before(
        &self,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>>;

    /// Removes a disabled user account with its sessions, tokens, keys, linked identities, invitations, memberships,
    /// team seats and schedule, and reserves its name until `reserved_until`, all or nothing.
    async fn purge_account_with_events(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
        reserved_until: DateTime<Utc>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountPurge>;

    /// The reservation on `name` (any case), if one exists.
    async fn name_reservation(&self, name: &str) -> Result<Option<NameReservation>>;

    /// Reservations whose time ran out at or before `now`, oldest first.
    async fn expired_name_reservations(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<NameReservation>>;

    /// Keeps the reservation for good; false if there is none.
    async fn make_name_reservation_permanent(&self, name: &str) -> Result<bool>;

    /// Removes the reservation; false if there was none.
    async fn release_name_reservation(&self, name: &str) -> Result<bool>;

    /// What setup recorded; `None` while the server is uninitialised.
    async fn server_settings(&self) -> Result<Option<ServerSettings>>;

    /// Creates `admin` as a server administrator and records `settings` in one step. False if setup already ran;
    /// `UserExists` if the name is taken.
    async fn complete_setup(&self, admin: NewAccount, settings: ServerSettings) -> Result<bool> {
        self.complete_setup_with_events(admin, settings, &[]).await
    }

    /// Like `complete_setup`, queueing `events` in the same transaction when setup ran.
    async fn complete_setup_with_events(
        &self,
        admin: NewAccount,
        settings: ServerSettings,
        events: &[EventDraft],
    ) -> Result<bool>;

    /// Stores the access mode and returns the one it replaced. `None` while the server is uninitialised
    /// (no settings row).
    async fn set_access_mode(&self, mode: AccessMode) -> Result<Option<AccessMode>>;

    /// Stores the registration mode and returns the stored one it replaced. `None` while the server is
    /// uninitialised (no settings row).
    async fn set_registration_mode(
        &self,
        mode: RegistrationMode,
    ) -> Result<Option<Option<RegistrationMode>>>;

    /// Stores the server-wide second-factor requirement (`None` lifts it). False while the server is uninitialised.
    async fn set_server_two_factor(&self, policy: Option<TwoFactorPolicy>) -> Result<bool>;

    async fn org_two_factor(&self, org: &UserId) -> Result<Option<TwoFactorPolicy>>;

    /// Sets or lifts an organization's requirement; returns the one it replaced.
    async fn set_org_two_factor(
        &self,
        org: &UserId,
        policy: Option<TwoFactorPolicy>,
    ) -> Result<Option<TwoFactorPolicy>>;

    /// The requirements of the organizations `user` belongs to.
    async fn member_two_factor(&self, user: &UserId) -> Result<Vec<(UserId, TwoFactorPolicy)>>;

    async fn add_notice(&self, notice: NoticeRecord) -> Result<()>;

    /// The account's notices, oldest first.
    async fn notices_of(&self, user: &UserId) -> Result<Vec<NoticeRecord>>;

    /// Removes one of the account's notices; false when it has none by that id.
    async fn dismiss_notice(&self, user: &UserId, id: &str) -> Result<bool>;
}

/// How many events one key may cause in a window before further ones are refused.
#[derive(Debug, Clone)]
pub struct RateLimits {
    /// Failed sign-ins per user name, existing or not, from one client address in 15 minutes; past this many across all
    /// addresses, every attempt on the name is delayed instead.
    pub sign_in_per_account: u32,
    /// Failed sign-ins per client address in 15 minutes.
    pub sign_in_per_client: u32,
    /// Failed sign-ins per user name in 15 minutes from devices that have not signed in to it, across all
    /// addresses; `0` means no cap.
    pub sign_in_unfamiliar: u32,
    /// Sign-up attempts per client address in an hour.
    pub register_per_client: u32,
    /// Verification emails per recipient address in an hour.
    pub mail_per_email: u32,
    /// People-directory requests per client address in a minute, signed-out callers only.
    pub people_per_client: u32,
    /// Requests per service credential in a minute, unless the credential sets its own; `0` means no limit.
    pub service_per_credential: u32,
    /// Archive downloads per account, or per client address when signed out, in a minute; `0` means no limit.
    pub archive_per_caller: u32,
    /// Text searches per account, or per client address when signed out, in a minute; `0` means no limit.
    pub search_per_caller: u32,
    /// Issues one account without a role opens in an hour; `0` means no limit, as for the three below.
    pub issues_per_outsider: u32,
    pub issues_per_member: u32,
    /// Issue comments of one account in an hour.
    pub comments_per_outsider: u32,
    pub comments_per_member: u32,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            sign_in_per_account: 5,
            sign_in_per_client: 30,
            sign_in_unfamiliar: 20,
            register_per_client: 10,
            mail_per_email: 3,
            people_per_client: 60,
            service_per_credential: 0,
            archive_per_caller: 10,
            search_per_caller: 120,
            issues_per_outsider: 10,
            issues_per_member: 60,
            comments_per_outsider: 60,
            comments_per_member: 300,
        }
    }
}

const MAX_KEY_PART: usize = 64;

/// A rate-limit key part kept to a fixed size: over-long values are replaced by their digest.
pub(crate) fn bounded_key(part: &str) -> String {
    if part.len() <= MAX_KEY_PART {
        part.to_string()
    } else {
        format!("~{}", token::hash_secret(part))
    }
}

/// Longest an invitation can be valid, in hours (one year).
pub const MAX_INVITE_HOURS: i64 = 8760;
/// How long a server invitation lasts when the administrator names no expiry, and the longest it can last.
pub const DEFAULT_SERVER_INVITE_DAYS: i64 = 7;
pub const MAX_SERVER_INVITE_DAYS: i64 = 90;
const SIGN_IN_WINDOW: Duration = Duration::minutes(15);
const REGISTER_WINDOW: Duration = Duration::hours(1);
const MAIL_WINDOW: Duration = Duration::hours(1);
const PEOPLE_WINDOW: Duration = Duration::minutes(1);
const SERVICE_WINDOW: Duration = Duration::minutes(1);
const ARCHIVE_WINDOW: Duration = Duration::minutes(1);
const SEARCH_WINDOW: Duration = Duration::minutes(1);
const VERIFY_WINDOW: Duration = Duration::minutes(1);
/// Audit-log verification steps per account in a minute; each scans up to a full step of events.
const VERIFY_PER_CALLER: u32 = 30;
const MAX_SERVICE_SOURCES: usize = 64;

/// Optional restrictions on a new service credential; the default is none.
#[derive(Debug, Clone, Default)]
pub struct ServiceCredentialLimits {
    pub expires_at: Option<DateTime<Utc>>,
    /// Addresses or CIDR blocks; empty means any address.
    pub allowed_sources: Vec<String>,
    /// Requests per minute, overriding the server default.
    pub rate_limit_per_minute: Option<u32>,
}

/// Server settings that shape who can join and how long a sign-in lasts.
/// What a registration code turned out to be.
enum Invitation {
    Repo(InviteRecord),
    Server(ServerInvitation),
}

#[derive(Debug, Clone)]
pub struct AccessConfig {
    pub registration: RegistrationMode,
    /// The access mode until setup stores one (`PYN_ACCESS`).
    pub access_mode: AccessMode,
    pub session_days: i64,
    /// Lifetime of a session started with "stay signed in"; never shorter than `session_days`.
    pub session_remember_days: i64,
    /// Open registration only: an account stays inactive until its email address is confirmed.
    pub require_email_verification: bool,
    /// Open registration only: an administrator approves each new account after it is verified.
    pub require_approval: bool,
    pub limits: RateLimits,
    /// Where the web app lives; verification links point at `{public_url}/verify-email`.
    pub public_url: String,
    /// Origins besides `public_url` that may send sign-in and cookie-authenticated writes, such as a dev server.
    pub allowed_origins: Vec<String>,
    /// The WebAuthn relying party id when it is not the public address's host: a parent domain of that host.
    pub webauthn_rp_id: Option<String>,
    /// How long a verification link works, and how long an unverified account keeps its name.
    pub verification_ttl: Duration,
    /// Whether a forgotten password can be reset by email; it also needs a mailer that sends and password sign-in.
    pub password_reset: bool,
    /// How long a password-reset link works.
    pub password_reset_ttl: Duration,
    /// Who may create organizations.
    pub org_creation: OrgCreation,
    /// Whether adding an organization member needs the user's consent, or a server administrator may skip it.
    pub org_member_add: OrgMemberAdd,
    /// How long an organization invitation stays open.
    pub org_invitation_ttl: Duration,
    /// Limits for owners that have none of their own; all unset (unlimited) unless the operator sets them.
    pub default_limits: Limits,
    /// Most repository invitation codes one account may have open or used; unset is unlimited.
    pub max_invites_per_account: Option<u64>,
    /// Whether the owned-organization limit also applies to server administrators.
    pub owned_orgs_cap_admins: bool,
    /// How external sign-in behaves; applies only when a provider is configured.
    pub external: ExternalPolicy,
    /// How long a self-service deletion can be undone, in days.
    pub deletion_window_days: i64,
    /// Days a disabled account is kept before the server deletes it; `0` turns that off.
    pub disabled_retention_days: i64,
}

/// The operator's choices about external (OpenID Connect) sign-in.
#[derive(Debug, Clone)]
pub struct ExternalPolicy {
    /// A first sign-in with no linked account creates one. Off: only people who link the provider to an
    /// existing account can use it.
    pub create_accounts: bool,
    /// Password sign-in works for everyone. Off: it still works for server administrators, so a broken
    /// provider cannot lock the operator out.
    pub password_sign_in: bool,
    /// Where the provider sends the browser back; default `{public_url}/v1/oidc/callback`.
    pub redirect_url: Option<String>,
}

impl Default for ExternalPolicy {
    fn default() -> Self {
        Self {
            create_accounts: false,
            password_sign_in: true,
            redirect_url: None,
        }
    }
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            registration: RegistrationMode::InviteOnly,
            access_mode: AccessMode::Private,
            session_days: 30,
            session_remember_days: 90,
            require_email_verification: true,
            require_approval: false,
            limits: RateLimits::default(),
            public_url: "http://localhost:5173".into(),
            allowed_origins: Vec::new(),
            webauthn_rp_id: None,
            verification_ttl: Duration::hours(24),
            password_reset: true,
            password_reset_ttl: Duration::minutes(30),
            org_creation: OrgCreation::Anyone,
            org_member_add: OrgMemberAdd::Invite,
            org_invitation_ttl: Duration::days(30),
            default_limits: Limits::default(),
            max_invites_per_account: None,
            owned_orgs_cap_admins: false,
            external: ExternalPolicy::default(),
            deletion_window_days: 30,
            disabled_retention_days: 90,
        }
    }
}

impl AccessConfig {
    /// What to tell the operator about an open server that lacks protection; empty for other modes.
    pub fn open_registration_warnings(
        &self,
        mode: RegistrationMode,
        email_delivers: bool,
    ) -> Vec<String> {
        if mode != RegistrationMode::Open {
            return Vec::new();
        }
        let mut out = vec![
            "registration is open: anyone who can reach this server can create an account"
                .to_string(),
        ];
        if !self.require_email_verification {
            out.push("email verification is off: sign-ups are not checked, so bots can create accounts freely".into());
        } else if !email_delivers {
            out.push("email verification is on but no email is delivered (verification links only reach the log): real people cannot finish signing up".into());
        }
        out
    }
}

/// A request to create an account for oneself.
#[derive(Debug, Clone, Copy)]
pub struct Registration<'a> {
    pub username: &'a str,
    pub password: &'a str,
    pub email: Option<&'a str>,
    pub invite: Option<&'a str>,
    /// The caller's network address, for rate limits.
    pub client: Option<&'a str>,
}

impl<'a> Registration<'a> {
    pub fn new(username: &'a str, password: &'a str) -> Self {
        Self {
            username,
            password,
            email: None,
            invite: None,
            client: None,
        }
    }

    pub fn email(mut self, email: &'a str) -> Self {
        self.email = Some(email);
        self
    }

    pub fn invite(mut self, code: &'a str) -> Self {
        self.invite = Some(code);
        self
    }

    pub fn client(mut self, address: &'a str) -> Self {
        self.client = Some(address);
        self
    }
}

/// The outcome of a sign-up: the account asked for, and what it must still do before it is usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignUp {
    pub user: UserId,
    pub status: AccountStatus,
}

/// A person with access to a repository, the role they effectively hold and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoMember {
    pub user: UserId,
    pub role: Role,
    pub source: RoleSource,
}

/// Authentication of tokens and passwords, and every rule about who may join and manage users, roles and tokens.
pub struct AccessService {
    store: Arc<dyn AccessStore>,
    clock: Arc<dyn Clock>,
    pub(crate) limit_events: Arc<dyn crate::LimitEvents>,
    config: AccessConfig,
    audit: Option<Arc<dyn AuditStore>>,
    audit_with_accounts: bool,
    limits: Arc<dyn RateLimitStore>,
    email: Arc<dyn EmailSender>,
    passwords: Arc<dyn PasswordWorker>,
    pause: Arc<dyn Pause>,
    registry: Option<Arc<dyn MetadataStore>>,
    objects: Option<Arc<dyn ObjectBackend>>,
    oidc: Option<Arc<dyn OidcProvider>>,
    setup: setup::SetupState,
    webhooks: Arc<dyn WebhookStore>,
    webhook_settings: WebhookSettings,
    webhook_caps: (u64, u64),
    org_webhook_cap: u64,
    #[cfg(any(feature = "test-support", feature = "contract"))]
    webhook_interleave: webhooks::Interleave,
    mail_health: Mutex<MailHealth>,
}

/// The newest mail outcomes, kept in memory for the administrator's status.
#[derive(Default)]
struct MailHealth {
    last_failure: Option<MailFailure>,
    last_sent_at: Option<DateTime<Utc>>,
    last_check: Option<MailCheck>,
}

/// The newest connection check of the mailer (sign-in without sending); `error` is set when it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailCheck {
    pub at: DateTime<Utc>,
    pub error: Option<String>,
}

/// The outcome of the test message an administrator asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestEmail {
    pub delivered: bool,
    /// The mailer's reason when it was not delivered; never carries the address.
    pub error: Option<String>,
}

/// A send the mailer refused; the error never carries the recipient address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailFailure {
    pub at: DateTime<Utc>,
    pub error: String,
}

/// Which mailer is configured, whether sign-up verifies addresses, and how the latest sends went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailStatus {
    pub mailer: MailerKind,
    pub verification: bool,
    pub last_failure: Option<MailFailure>,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub last_check: Option<MailCheck>,
}

fn stronger(
    current: Option<(Role, RoleSource)>,
    candidate: (Role, RoleSource),
) -> Option<(Role, RoleSource)> {
    match current {
        Some((role, source))
            if (role, std::cmp::Reverse(source))
                >= (candidate.0, std::cmp::Reverse(candidate.1)) =>
        {
            current
        }
        _ => Some(candidate),
    }
}

/// The first few items, then how many more; keeps an audit detail small for a token on many repositories.
fn join_bounded<T: ToString>(items: impl ExactSizeIterator<Item = T>) -> String {
    const SHOWN: usize = 8;
    let total = items.len();
    let shown = join(items.take(SHOWN));
    match total.saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn join<T: ToString>(items: impl Iterator<Item = T>) -> String {
    items.map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
}

/// Days a token lives when its creator names no expiry.
pub const DEFAULT_TOKEN_DAYS: i64 = 30;

/// When a new token expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenExpiry {
    At(DateTime<Utc>),
    Never,
    Default,
}

/// A request for a fine-grained token.
#[derive(Debug, Clone)]
pub struct NewToken {
    pub name: String,
    pub description: Option<String>,
    pub owner: UserId,
    pub expiry: TokenExpiry,
    pub repo_access: RepoAccess,
    /// Used only with `RepoAccess::Selected`.
    pub repos: Vec<RepoId>,
    pub grants: BTreeMap<TokenResource, GrantLevel>,
    /// Makes it an agent token, which no resource owner binds: `owner` is then the creator's own account.
    pub agent: Option<AgentAccess>,
}

struct IssuedToken<'a> {
    name: &'a str,
    description: Option<&'a str>,
    owner: UserId,
    owner_id: Option<AccountId>,
    repo_access: RepoAccess,
    repos: Vec<RepoId>,
    grants: BTreeMap<TokenResource, GrantLevel>,
    expires_at: Option<DateTime<Utc>>,
    sign_in: bool,
    agent: Option<AgentAccess>,
    /// The credential that asked, which must still work when the token is stored.
    started_by: Option<String>,
}

fn creator_ended() -> PynError {
    unauthenticated("the credential that asked for this has ended")
}

fn org_cannot_sign_in() -> PynError {
    unauthenticated("organizations cannot sign in; act as one of their owners")
}

fn unauthenticated(why: &str) -> PynError {
    PynError::Unauthenticated(why.to_string())
}

impl AccessService {
    pub fn new(
        store: Arc<dyn AccessStore>,
        clock: Arc<dyn Clock>,
        limit_events: Arc<dyn crate::LimitEvents>,
    ) -> Self {
        Self {
            store,
            clock,
            limit_events,
            config: AccessConfig::default(),
            audit: None,
            audit_with_accounts: false,
            limits: Arc::new(MemoryRateLimitStore::new()),
            email: Arc::new(NullEmailSender),
            passwords: Arc::new(InlinePasswords),
            pause: Arc::new(NoPause),
            registry: None,
            objects: None,
            oidc: None,
            setup: setup::SetupState::default(),
            webhooks: Arc::new(MemoryWebhookStore::new()),
            webhook_settings: WebhookSettings::default(),
            webhook_caps: (
                webhooks::DEFAULT_MAX_WEBHOOKS_PER_REPO,
                webhooks::DEFAULT_MAX_WEBHOOKS_PER_OWNER,
            ),
            org_webhook_cap: webhooks::DEFAULT_MAX_WEBHOOKS_PER_ORG,
            #[cfg(any(feature = "test-support", feature = "contract"))]
            webhook_interleave: Mutex::default(),
            mail_health: Mutex::default(),
        }
    }

    /// The repository registry, which tells who owns a repository so organization owners resolve to admin.
    pub fn with_registry(mut self, registry: Arc<dyn MetadataStore>) -> Self {
        self.registry = Some(registry);
        self
    }

    /// The store holding avatars, which a purged account or deleted organization takes with it.
    pub fn with_objects(mut self, objects: Arc<dyn ObjectBackend>) -> Self {
        self.objects = Some(objects);
        self
    }

    pub(crate) async fn queue_removal(&self, removal: &Removal) -> Result<()> {
        self.store.queue_removal(removal, self.clock.now()).await
    }

    /// Drops the avatar space of an owner that no longer exists, for an upload that outlived the deletion.
    pub(crate) async fn drop_orphaned_avatars(&self, owner: &AccountId) -> Result<()> {
        if self.store.account_by_id(owner).await?.is_none() {
            self.drop_avatars(owner).await;
        }
        Ok(())
    }

    pub(crate) fn store_handle(&self) -> &dyn AccessStore {
        self.store.as_ref()
    }

    /// Removes an owner's avatar space; a failure is logged and the queued removal retries it.
    pub(crate) async fn drop_avatars(&self, owner: &AccountId) {
        let Some(objects) = self.objects.clone() else {
            return;
        };
        let space = Space::Avatars(owner.clone());
        // Spawned so that a dropped request cannot leave the objects behind.
        let removed = tokio::spawn(crate::correlation::carry(async move {
            objects.delete_root(&space).await
        }))
        .await;
        if let Err(e) = removed
            .map_err(|e| PynError::Storage(e.to_string()))
            .and_then(|r| r)
        {
            tracing::warn!(%owner, error = %e, "the deleted owner's avatars could not be removed; it will be retried");
        }
    }

    /// Where rate-limit counters live; the default is in memory and resets on restart.
    pub fn with_rate_limits(mut self, store: Arc<dyn RateLimitStore>) -> Self {
        self.limits = store;
        self
    }

    pub fn with_email(mut self, sender: Arc<dyn EmailSender>) -> Self {
        self.email = sender;
        self
    }

    /// How a delayed sign-in waits; the default does not.
    pub fn with_pause(mut self, pause: Arc<dyn Pause>) -> Self {
        self.pause = pause;
        self
    }

    /// Where passwords are hashed and checked; the default runs on the calling task.
    pub fn with_passwords(mut self, worker: Arc<dyn PasswordWorker>) -> Self {
        self.passwords = worker;
        self
    }

    /// Warnings for the operator about how this server is set up.
    pub fn startup_warnings(&self) -> Vec<String> {
        self.config
            .open_registration_warnings(self.registration_mode(), self.email.delivers())
    }

    pub fn with_config(mut self, config: AccessConfig) -> Self {
        self.config = config;
        self
    }

    /// Records member, role and token changes in `store`, each under the repository it concerns.
    pub fn with_audit(mut self, store: Arc<dyn AuditStore>) -> Self {
        self.audit = Some(store);
        self
    }

    /// `with_audit` for a log kept by the account store, which can then write an entry with the change it records.
    pub fn with_account_audit(mut self, store: Arc<dyn AuditStore>) -> Self {
        self.audit_with_accounts = true;
        self.with_audit(store)
    }

    /// The queueable form of a change, to hand to the store that makes it.
    pub(crate) fn draft(&self, event: DomainEvent) -> Result<EventDraft> {
        self.limit_events.draft(event, self.clock.now())
    }

    async fn record(
        &self,
        scope: impl Into<AuditScope>,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        let Some(store) = &self.audit else {
            return Ok(());
        };
        let event = self.audit_entry(actor, action, detail);
        store.record(&scope.into(), event).await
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

    /// The builder of a repository's `member.changed` event for a store to run in the transaction of the change:
    /// `describe` gets the role replaced and answers the kind and text, or `None` for no event. `None` when there is
    /// no registry to name the repository.
    async fn member_event(
        &self,
        repo: &RepoId,
        actor: &UserId,
        describe: impl Fn(Option<MaybeKnown<Role>>) -> Option<(&'static str, String)>
        + Send
        + Sync
        + 'static,
    ) -> Result<
        Option<Box<dyn Fn(Option<MaybeKnown<Role>>) -> Result<Option<EventDraft>> + Send + Sync>>,
    > {
        let Some(registry) = &self.registry else {
            return Ok(None);
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(None);
        };
        let owner_id = self.account_id(&record.owner).await?;
        let events = self.limit_events.clone();
        let (now, actor) = (self.clock.now(), actor.clone());
        Ok(Some(Box::new(move |before| {
            let Some((change, detail)) = describe(before) else {
                return Ok(None);
            };
            let event = DomainEvent::MemberChanged {
                owner: record.owner.clone(),
                owner_id: owner_id.clone(),
                repo: record.name.clone(),
                repo_id: record.id.clone(),
                change: change.to_string(),
                detail,
                actor: actor.clone(),
            };
            events.draft(event, now).map(Some)
        })))
    }

    /// Gives `user` `role` in `repo` for a registration or an administrator's new account; `added` is the text of
    /// the `member_added` event.
    pub(crate) async fn grant_role(
        &self,
        repo: &RepoId,
        user: &UserId,
        role: Role,
        actor: &UserId,
        added: String,
    ) -> Result<()> {
        let who = user.clone();
        let events = self
            .member_event(repo, actor, move |before| match before {
                None => Some(("member_added", added.clone())),
                Some(old) if old != MaybeKnown::Known(role) => {
                    Some(("role_changed", format!("{who}: {old} -> {role}")))
                }
                Some(_) => None,
            })
            .await?;
        self.store
            .set_role_with_events(repo, user, role, events.as_deref())
            .await
    }

    pub fn registration_mode(&self) -> RegistrationMode {
        self.setup
            .settings()
            .and_then(|s| s.registration)
            .or_else(|| self.setup.unstored_registration())
            .unwrap_or(self.config.registration)
    }

    /// Where the web app lives: what setup recorded, else the configured default.
    pub fn public_url(&self) -> String {
        self.setup
            .settings()
            .and_then(|s| s.public_url)
            .unwrap_or_else(|| self.config.public_url.clone())
    }

    /// The configured extra origins allowed to send browser writes.
    pub fn allowed_origins(&self) -> &[String] {
        &self.config.allowed_origins
    }

    pub fn requires_email_verification(&self) -> bool {
        self.config.require_email_verification
    }

    pub fn requires_approval(&self) -> bool {
        self.config.require_approval
    }

    /// The role `user` holds in `repo`: the highest of a direct grant, the grants of their teams, the implicit admin
    /// of an owner of the owning organization and its base role for a member. Every role lookup goes through here.
    pub async fn effective_role(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        Ok(self.resolve_role(repo, user).await?.map(|(role, _)| role))
    }

    /// The effective role with the source that decides it; on a tie, direct beats team beats owner beats base.
    async fn resolve_role(
        &self,
        repo: &RepoId,
        user: &UserId,
    ) -> Result<Option<(Role, RoleSource)>> {
        let mut facts = RoleFacts {
            direct: self.store.role_of(repo, user).await?,
            ..RoleFacts::default()
        };
        if facts.direct == Some(Role::Admin) {
            return Ok(facts.resolve(false));
        }
        facts.team = self.store.team_role_of(repo, user).await?;
        let Some(registry) = &self.registry else {
            return Ok(facts.resolve(false));
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(facts.resolve(false));
        };
        if record.owner == *user && !self.is_org(&record.owner).await? {
            return Ok(facts.resolve(true));
        }
        facts.org_role = self.store.org_role(&record.owner, user).await?;
        if facts.org_role.is_some() {
            facts.base = self.store.base_role(repo).await?;
        }
        Ok(facts.resolve(false))
    }

    /// What `user`'s role grants in `repo`; nothing for a non-member.
    pub async fn role_permissions(
        &self,
        repo: &RepoId,
        user: &UserId,
    ) -> Result<BTreeSet<Permission>> {
        let Some(role) = self.effective_role(repo, user).await? else {
            return Ok(BTreeSet::new());
        };
        Ok(self.store.role_definitions(repo).await?.get(role).clone())
    }

    pub async fn principal(&self, repo: &RepoId, user: &UserId) -> Result<Principal> {
        Ok(Principal {
            user: user.clone(),
            permissions: self.role_permissions(repo, user).await?,
            email: self.commit_address(user).await?,
            acting_admin: None,
            outsider: false,
            narrowed: false,
            agent: None,
        })
    }

    /// Checks a bearer token and names its owner; the token's limits apply once a repository is chosen.
    pub async fn identify(&self, raw: &str) -> Result<Identity> {
        self.identify_from(raw, None).await
    }

    /// Like `identify`, with the address the request came from; a service credential restricted by source needs it.
    pub async fn identify_from(&self, raw: &str, source: Option<IpAddr>) -> Result<Identity> {
        self.identify_with(raw, false, source).await
    }

    /// Like `identify`, but an account scheduled for deletion by its owner is accepted, for restoring it.
    pub async fn identify_allowing_pending(&self, raw: &str) -> Result<Identity> {
        self.identify_with(raw, true, None).await
    }

    async fn identify_with(
        &self,
        raw: &str,
        allow_pending: bool,
        source: Option<IpAddr>,
    ) -> Result<Identity> {
        if service_credential::is_service(raw) {
            return self.identify_service(raw, source).await;
        }
        if session_credential::is_access_session(raw) {
            return Err(unauthenticated("an access session is not a bearer token"));
        }
        let (id, secret) = token::parse(raw).ok_or_else(|| unauthenticated("malformed token"))?;
        let presented = token::hash_secret(secret);
        let record = self.store.get_token(&id).await?;
        // Same hashing and comparison work whether or not the id exists.
        let stored = record
            .as_ref()
            .map_or(presented.as_str(), |r| &r.secret_hash);
        let matches = token::hashes_match(stored, &presented);
        let record = match record {
            Some(r) if matches => r,
            _ => return Err(unauthenticated("unknown token")),
        };
        let now = self.clock.now();
        if record.revoked_at.is_some() {
            return Err(unauthenticated("token revoked"));
        }
        if record.expires_at.is_some_and(|t| t <= now) {
            return Err(unauthenticated("token expired"));
        }
        if record.unusable {
            return Err(unauthenticated(
                "the token holds a value this server does not know",
            ));
        }
        if self.token_owner_gone(&record).await? {
            return Err(unauthenticated("the token's owner no longer exists"));
        }
        if allow_pending {
            self.require_may_sign_in(&record.user).await?;
        } else {
            self.require_active(&record.user).await?;
        }
        if last_use_is_stale(record.last_used_at, now) {
            self.store.touch_token(&id, now).await?;
        }
        let mut record = record;
        if record.agent.is_some() {
            record.agents_blocked_by = self
                .store
                .orgs_blocking_agents()
                .await?
                .into_iter()
                .collect();
        }
        Ok(Identity {
            user: record.user.clone(),
            credential: Credential::Token(record),
        })
    }

    /// `who` with the organizations that turned agent tokens off read afresh, for a request that outlives its check.
    pub async fn with_current_blocks(&self, who: &Identity) -> Result<Identity> {
        let mut who = who.clone();
        if let Credential::Token(record) = &mut who.credential
            && record.agent.is_some()
        {
            record.agents_blocked_by = self
                .store
                .orgs_blocking_agents()
                .await?
                .into_iter()
                .collect();
        }
        Ok(who)
    }

    async fn identify_service(&self, raw: &str, source: Option<IpAddr>) -> Result<Identity> {
        let (id, secret) = service_credential::parse(raw)
            .ok_or_else(|| unauthenticated("malformed credential"))?;
        let presented = token::hash_secret(secret);
        let record = self.store.get_service_credential(&id).await?;
        let stored = record
            .as_ref()
            .map_or(presented.as_str(), |r| &r.secret_hash);
        let matches = token::hashes_match(stored, &presented);
        let record = match record {
            Some(r) if matches => r,
            _ => return Err(unauthenticated("unknown credential")),
        };
        let now = self.clock.now();
        if record.revoked_at.is_some() {
            self.record_service_refusal(&record, "revoked", source)
                .await;
            return Err(unauthenticated("credential revoked"));
        }
        if record.is_expired(now) {
            self.record_service_refusal(&record, "expired", source)
                .await;
            return Err(unauthenticated("credential expired"));
        }
        if !record.allows_source(source) {
            self.record_service_refusal(&record, "source not allowed", source)
                .await;
            return Err(unauthenticated("credential not valid from this address"));
        }
        let max = record
            .rate_limit_per_minute
            .unwrap_or(self.config.limits.service_per_credential);
        if max > 0 {
            self.count_limited(&format!("svc:{}", record.id), max, SERVICE_WINDOW)
                .await?;
        }
        let from = source.map(|ip| source_range::unmap(ip).to_string());
        if last_use_is_stale(record.last_used_at, now) || record.last_used_from != from {
            self.store
                .touch_service_credential(&id, now, from.as_deref())
                .await?;
        }
        Ok(Identity {
            user: record.actor(),
            credential: Credential::Service(record),
        })
    }

    /// What the identity may do in `repo`: its role, further limited by a token's permissions and repositories.
    pub async fn principal_in(&self, repo: &RepoId, who: &Identity) -> Result<Principal> {
        match &who.credential {
            Credential::Unrestricted => Ok(Principal {
                email: self.commit_address(&who.user).await?,
                ..Principal::unrestricted(who.user.clone())
            }),
            Credential::Session => self.principal(repo, &who.user).await,
            Credential::AccessSession(_) => Ok(Principal {
                acting_admin: who.acting_admin().cloned(),
                narrowed: true,
                ..self.principal(repo, &who.user).await?
            }),
            Credential::Service(_) => Ok(Principal {
                user: who.user.clone(),
                permissions: BTreeSet::new(),
                email: None,
                acting_admin: None,
                outsider: false,
                narrowed: true,
                agent: None,
            }),
            Credential::Token(record) => {
                if let Some(refusal) = self.token_refusal(record, repo).await? {
                    return Err(refusal);
                }
                let role = self.role_permissions(repo, &who.user).await?;
                Ok(Principal {
                    user: who.user.clone(),
                    permissions: record.permissions().intersection(&role).copied().collect(),
                    email: self.commit_address(&who.user).await?,
                    acting_admin: None,
                    outsider: false,
                    narrowed: !record.sign_in,
                    agent: record.agent_view().map(AgentView::to_caller),
                })
            }
        }
    }

    /// Whether the token's owner owns `repo` and its repository access reaches it. Without a registry no
    /// repository has an owner, so only the access mode decides.
    async fn token_covers(&self, record: &TokenRecord, repo: &RepoId) -> Result<bool> {
        Ok(self.token_refusal(record, repo).await?.is_none())
    }

    /// Why the token does not reach `repo`; `None` when it does.
    async fn token_refusal(&self, record: &TokenRecord, repo: &RepoId) -> Result<Option<PynError>> {
        let owner = match &self.registry {
            Some(registry) => match registry.get_repo(repo).await? {
                Some(r) => r.owner,
                None if record.sign_in => return Ok(None),
                None => {
                    return Ok(Some(unauthenticated(
                        "token is not valid for this repository",
                    )));
                }
            },
            None => record.owner.clone(),
        };
        if record.covers(repo, &owner) {
            return Ok(None);
        }
        let blocked = record.agent_blocked_by(&AgentTarget::Repository {
            id: repo,
            owner: &owner,
        });
        Ok(Some(match blocked {
            Some(org) => PynError::AgentTokensBlocked(org),
            None => unauthenticated("token is not valid for this repository"),
        }))
    }

    /// Whether the credential may act in `repo`; see `Identity::covers_repo`.
    pub async fn covers(&self, repo: &RepoId, who: &Identity) -> Result<bool> {
        match &who.credential {
            Credential::Token(record) => self.token_covers(record, repo).await,
            _ => Ok(!matches!(who.credential, Credential::Service(_))),
        }
    }

    /// Like `principal_in`, but a token that does not cover `repo` holds nothing there instead of failing.
    pub async fn principal_or_none(&self, repo: &RepoId, who: &Identity) -> Result<Principal> {
        if self.covers(repo, who).await? {
            return self.principal_in(repo, who).await;
        }
        Ok(Principal {
            user: who.user.clone(),
            permissions: BTreeSet::new(),
            email: None,
            acting_admin: None,
            outsider: false,
            narrowed: !who.is_full_scope(),
            agent: who.agent().map(AgentView::to_caller),
        })
    }

    /// Resolves a bearer token to a principal limited to what both the token and the user's role allow in `repo`.
    pub async fn authenticate(&self, repo: &RepoId, raw: &str) -> Result<Principal> {
        let who = self.identify(raw).await?;
        self.principal_in(repo, &who).await
    }

    /// Creates a fine-grained token for the actor, capped by their role in each selected repository. Returns the
    /// record and the full token string, which is not stored and cannot be shown again.
    pub async fn create_token(
        &self,
        actor: &Identity,
        req: NewToken,
    ) -> Result<(TokenRecord, String)> {
        self.create_token_with_cookie(actor, None, req).await
    }

    /// Like `create_token`, refused if the asking credential (`cookie` for a web session) ends meanwhile.
    pub async fn create_token_with_cookie(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
        req: NewToken,
    ) -> Result<(TokenRecord, String)> {
        actor.require_full_scope()?;
        // Read before the rights checks, so a token is never tied to a later account of the name.
        let owner_id = self.store.account(&req.owner).await?.map(|a| a.id);
        let grants = match req.agent {
            Some(access) => self.agent_grants(actor, &req, access).await?,
            None => self.ordinary_grants(actor, &req).await?,
        };
        let now = self.clock.now();
        let expires_at = match req.expiry {
            TokenExpiry::At(t) => Some(t),
            TokenExpiry::Never => None,
            TokenExpiry::Default => Some(now + Duration::days(DEFAULT_TOKEN_DAYS)),
        };
        let expires_at = Self::within_creator(actor, &req, &grants, expires_at)?;
        let (record, full) = self
            .issue_token(
                &actor.user,
                IssuedToken {
                    name: &req.name,
                    description: req.description.as_deref(),
                    owner: req.owner,
                    owner_id,
                    repo_access: req.repo_access,
                    repos: req.repos,
                    grants,
                    expires_at,
                    sign_in: false,
                    agent: req.agent,
                    started_by: Self::fresh_key(actor, cookie),
                },
            )
            .await?;
        self.record_token_created(actor, &record).await?;
        Ok((record, full))
    }

    /// The grants of an ordinary token, with everything its resource owner and the creator's rights there decide.
    async fn ordinary_grants(
        &self,
        actor: &Identity,
        req: &NewToken,
    ) -> Result<BTreeMap<TokenResource, GrantLevel>> {
        self.require_token_owner(actor, &req.owner).await?;
        let grants = Self::token_grants(req)?;
        self.require_scope_owner(actor, &req.owner, &grants).await?;
        match req.repo_access {
            RepoAccess::Selected => {
                self.require_owned(&req.owner, &req.repos).await?;
                for repo in &req.repos {
                    let held = self.principal_in(repo, actor).await?;
                    if let Some(permission) = Self::grant_not_held(&grants, |p| held.has(p)) {
                        let place = format!("every selected repository of {}", req.owner);
                        return Err(PynError::GrantNotHeld { permission, place });
                    }
                }
            }
            RepoAccess::All => {
                self.require_grants_held_somewhere(actor, &req.owner, &grants)
                    .await?;
            }
            RepoAccess::Public => {}
        }
        Ok(grants)
    }

    async fn record_token_created(&self, actor: &Identity, record: &TokenRecord) -> Result<()> {
        let detail = format!(
            "token {} {:?} for {}: owner {}, access {}, grants [{}], repos [{}]{}",
            record.id,
            record.name,
            record.user,
            record.owner,
            record.repo_access.as_str(),
            join(
                record
                    .grants
                    .iter()
                    .map(|(r, l)| format!("{}:{}", r.as_str(), l.as_str()))
            ),
            join_bounded(record.repos.iter()),
            if record.expires_at.is_some() {
                ""
            } else {
                ", never expires"
            },
        );
        let mut detail = AuditDetail::from(detail);
        if let Some(t) = record.expires_at {
            detail = detail.time("expires_at", t);
        }
        self.record_token_event(record, actor.into(), AuditAction::TokenCreated, detail)
            .await
    }

    /// Every grant must add something the creator holds; the rest is cut off by their role at use time.
    fn require_grants_held(
        held: &Principal,
        grants: &BTreeMap<TokenResource, GrantLevel>,
    ) -> Result<()> {
        match Self::grant_not_held(grants, |p| held.has(p)) {
            Some(permission) => Err(PynError::Forbidden(permission)),
            None => Ok(()),
        }
    }

    /// The first permission of a grant none of whose own permissions are held.
    fn grant_not_held(
        grants: &BTreeMap<TokenResource, GrantLevel>,
        held: impl Fn(Permission) -> bool,
    ) -> Option<Permission> {
        grants.iter().find_map(|(resource, level)| {
            let delta = grant_delta(*resource, *level);
            let first = delta.first().copied()?;
            (!delta.into_iter().any(&held)).then_some(first)
        })
    }

    /// Organization grants need an organization as owner, account grants the creator's own account. The creator
    /// must hold the organization role each organization grant needs; the rest is cut off at use time.
    async fn require_scope_owner(
        &self,
        actor: &Identity,
        owner: &UserId,
        grants: &BTreeMap<TokenResource, GrantLevel>,
    ) -> Result<()> {
        let is_org = self.is_org(owner).await?;
        for (resource, level) in grants {
            match resource.scope() {
                GrantScope::Repository => {}
                GrantScope::Organization if !is_org => {
                    return Err(PynError::InvalidRequest(format!(
                        "{} is an organization permission: the resource owner must be an organization",
                        resource.as_str()
                    )));
                }
                GrantScope::Organization => {
                    let needed = resource.org_role_needed(*level);
                    let held = self.store.org_role(owner, &actor.user).await?;
                    if needed == OrgRole::Owner && held != Some(OrgRole::Owner) {
                        return Err(PynError::NotOrgOwner(owner.to_string()));
                    }
                }
                GrantScope::Account if is_org || owner != &actor.user => {
                    return Err(PynError::InvalidRequest(format!(
                        "{} is an account permission: the resource owner must be the account itself",
                        resource.as_str()
                    )));
                }
                GrantScope::Account => {}
            }
        }
        Ok(())
    }

    /// For an `all` token, every grant must add something the creator holds in at least one repository the owner has
    /// now; use-time intersection stays the guarantee. The account itself and an owner of the organization administer
    /// the repositories still to come too, so they need none yet.
    async fn require_grants_held_somewhere(
        &self,
        actor: &Identity,
        owner: &UserId,
        grants: &BTreeMap<TokenResource, GrantLevel>,
    ) -> Result<()> {
        let Some(registry) = &self.registry else {
            return Ok(());
        };
        if owner == &actor.user
            || self.store.org_role(owner, &actor.user).await? == Some(OrgRole::Owner)
        {
            return Ok(());
        }
        let mut held = Vec::new();
        for repo in registry.list_repos(Some(owner)).await? {
            held.push(self.principal_in(&repo.id, actor).await?);
        }
        match Self::grant_not_held(grants, |p| held.iter().any(|h| h.has(p))) {
            Some(permission) => Err(PynError::GrantNotHeld {
                permission,
                place: format!("at least one repository of {owner}"),
            }),
            None => Ok(()),
        }
    }

    /// The audit scopes of a token: each selected repository, else its owner's organization or the server.
    async fn record_token_event(
        &self,
        record: &TokenRecord,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        let detail = detail.into();
        if record.agent.is_some() {
            let scope = AuditScope::Account(self.account_id(&record.user).await?);
            return self.record(scope, actor, action, detail).await;
        }
        if !record.repos.is_empty() {
            for repo in &record.repos {
                self.record(repo, actor, action, detail.clone()).await?;
            }
            return Ok(());
        }
        // An organization's log only while that organization, not a later one of its name, is there.
        let org = record.owner != record.user
            && self.is_org(&record.owner).await?
            && !self.token_owner_gone(record).await?;
        let scope = if org {
            AuditScope::Org(record.owner.clone())
        } else {
            AuditScope::Server
        };
        self.record(scope, actor, action, detail).await
    }

    /// Whether the owner is no longer the account the token was made for: names are reused, account ids are not.
    async fn token_owner_gone(&self, record: &TokenRecord) -> Result<bool> {
        if record.owner == record.user {
            return Ok(false);
        }
        let held = self.store.account(&record.owner).await?;
        Ok(record.owner_id.is_none() || held.map(|a| a.id) != record.owner_id)
    }

    /// A token's owner is the creator's own account or an organization the creator belongs to.
    async fn require_token_owner(&self, actor: &Identity, owner: &UserId) -> Result<()> {
        if owner == &actor.user || self.store.org_role(owner, &actor.user).await?.is_some() {
            return Ok(());
        }
        Err(PynError::NotOrgMember(owner.to_string()))
    }

    /// Every repository in `repos` must exist and belong to `owner`.
    async fn require_owned(&self, owner: &UserId, repos: &[RepoId]) -> Result<()> {
        let Some(registry) = &self.registry else {
            return Ok(());
        };
        for repo in repos {
            match registry.get_repo(repo).await? {
                Some(r) if &r.owner == owner => {}
                Some(_) => {
                    return Err(PynError::InvalidRequest(format!(
                        "repository {repo} is not owned by {owner}"
                    )));
                }
                None => return Err(PynError::RepoNotFound(repo.to_string())),
            }
        }
        Ok(())
    }

    /// The request's grants normalised: each within its resource's top level, metadata read present exactly when
    /// the token reaches repositories beyond the public ones. Repository grants need such access; organization and
    /// account grants do not.
    fn token_grants(req: &NewToken) -> Result<BTreeMap<TokenResource, GrantLevel>> {
        let mut grants = req.grants.clone();
        for (resource, level) in &grants {
            if *level < resource.min_level() {
                return Err(PynError::InvalidRequest(format!(
                    "{} cannot be given at level {}",
                    resource.as_str(),
                    level.as_str()
                )));
            }
            if *level > resource.max_level() {
                return Err(PynError::InvalidRequest(format!(
                    "{} cannot be given at level {}",
                    resource.as_str(),
                    level.as_str()
                )));
            }
        }
        match req.repo_access {
            RepoAccess::Public => {
                if grants.keys().any(|r| r.scope() == GrantScope::Repository)
                    || !req.repos.is_empty()
                {
                    return Err(PynError::InvalidRequest(
                        "a token for public repositories takes no repository permissions or repositories"
                            .into(),
                    ));
                }
            }
            RepoAccess::All | RepoAccess::Selected => {
                if req.repo_access == RepoAccess::All && !req.repos.is_empty() {
                    return Err(PynError::InvalidRequest(
                        "access to all repositories takes no repository list".into(),
                    ));
                }
                if req.repo_access == RepoAccess::Selected && req.repos.is_empty() {
                    return Err(PynError::InvalidRequest(
                        "a token needs at least one repository".into(),
                    ));
                }
                grants.insert(TokenResource::Metadata, GrantLevel::Read);
                let repository = grants
                    .keys()
                    .filter(|r| r.scope() == GrantScope::Repository)
                    .count();
                if repository < 2 {
                    return Err(PynError::InvalidRequest(
                        "a token for repositories needs at least one repository permission".into(),
                    ));
                }
            }
        }
        Ok(grants)
    }

    /// A token credential mints nothing broader than itself: its grants and owner bound the new token's, and
    /// the expiry is capped at its own.
    fn within_creator(
        actor: &Identity,
        req: &NewToken,
        grants: &BTreeMap<TokenResource, GrantLevel>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Option<DateTime<Utc>>> {
        let Credential::Token(own) = &actor.credential else {
            return Ok(expires_at);
        };
        let held = Principal {
            user: actor.user.clone(),
            permissions: own.permissions(),
            email: None,
            acting_admin: None,
            outsider: false,
            narrowed: false,
            agent: None,
        };
        Self::require_grants_held(&held, grants)?;
        if !own.sign_in && own.owner != req.owner {
            return Err(PynError::Forbidden(Permission::ManageRoles));
        }
        Ok(match (expires_at, own.expires_at) {
            (Some(asked), Some(own)) => Some(asked.min(own)),
            (None, own) => own,
            (asked, None) => asked,
        })
    }

    /// Mints a token without an audit event.
    async fn issue_token(
        &self,
        user: &UserId,
        t: IssuedToken<'_>,
    ) -> Result<(TokenRecord, String)> {
        let name = validate_label("token name", t.name)?;
        let description = t
            .description
            .map(|d| validate_label("token description", d))
            .transpose()?;
        let now = self.clock.now();
        if t.expires_at.is_some_and(|e| e <= now) {
            return Err(PynError::InvalidRequest(
                "expiry must be in the future".into(),
            ));
        }
        let (id, full, secret_hash) = token::generate()?;
        let record = TokenRecord {
            id,
            user: user.clone(),
            name,
            description,
            secret_hash,
            owner: t.owner,
            owner_id: t.owner_id,
            repo_access: t.repo_access,
            repos: t.repos,
            grants: t.grants,
            created_at: now,
            expires_at: t.expires_at,
            revoked_at: None,
            last_used_at: None,
            sign_in: t.sign_in,
            agent: t.agent,
            agents_blocked_by: Default::default(),
            unusable: false,
        };
        match &t.started_by {
            None => self.store.create_token(record.clone()).await?,
            Some(key) => {
                let made = self.store.create_token_from(record.clone(), key).await?;
                match made {
                    CredentialInsert::Created => {}
                    CredentialInsert::NameTaken => {
                        return Err(PynError::AgentTokenExists(record.name));
                    }
                    CredentialInsert::CreatorEnded => return Err(creator_ended()),
                }
            }
        }
        Ok((record, full))
    }

    /// Allows the actor to act on `target`'s account: always for themselves, otherwise only with `manage_users`
    /// in a repository the target belongs to. A server admin's account, and a repository's owner there, are
    /// reachable only by a server admin.
    async fn require_manages(&self, actor: &Identity, target: &UserId) -> Result<()> {
        actor.require_full_scope()?;
        if &actor.user == target {
            return Ok(());
        }
        let by_admin = self.is_server_admin(actor).await?;
        if !by_admin
            && self
                .store
                .account(target)
                .await?
                .is_some_and(|a| a.is_admin)
        {
            return Err(PynError::Forbidden(Permission::ManageUsers));
        }
        for repo in self.repos_of(target).await? {
            if let Ok(held) = self.principal_in(&repo, actor).await
                && held.has(Permission::ManageUsers)
                && (by_admin || !self.owns_repo(&repo, target).await?)
            {
                return Ok(());
            }
        }
        Err(PynError::Forbidden(Permission::ManageUsers))
    }

    /// Whether `user` is the repository's owning account or an owner of the organization that owns it.
    async fn owns_repo(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let Some(registry) = &self.registry else {
            return Ok(false);
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(false);
        };
        Ok(&record.owner == user
            || self.store.org_role(&record.owner, user).await? == Some(OrgRole::Owner))
    }

    /// Whether the actor holds `manage_users` in every repository the token is scoped to; a token for all
    /// repositories, or only public ones, qualifies only for a server admin.
    async fn manages_token(&self, actor: &Identity, record: &TokenRecord) -> Result<bool> {
        if self.is_server_admin(actor).await? {
            return Ok(true);
        }
        if record.repo_access != RepoAccess::Selected {
            return Ok(false);
        }
        for repo in &record.repos {
            if !self
                .role_permissions(repo, &actor.user)
                .await?
                .contains(&Permission::ManageUsers)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The actor's own tokens. Another user's need `manage_users` in a repository that user belongs to, and only
    /// the tokens limited to repositories the actor manages are listed, an agent's as an ordinary one.
    pub async fn list_tokens(&self, actor: &Identity, user: &UserId) -> Result<Vec<TokenRecord>> {
        self.require_manages(actor, user).await?;
        let all = self.store.list_tokens(user).await?;
        if &actor.user == user {
            return Ok(all);
        }
        let mut out = Vec::new();
        for record in all {
            if record.agent.is_none() && self.manages_token(actor, &record).await? {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// Revokes the actor's own token. Another user's needs `manage_users` in every repository the token is
    /// limited to; any other token of theirs reads as not found.
    pub async fn revoke_token(&self, actor: &Identity, id: &TokenId) -> Result<()> {
        actor.require_full_scope()?;
        let found = self.store.get_token(id).await?;
        // A token the actor cannot manage reads the same as one that does not exist, with the same lookups.
        let owner = found.as_ref().map_or(&actor.user, |r| &r.user);
        let manages = match self.require_manages(actor, owner).await {
            Ok(()) => true,
            Err(PynError::Forbidden(_)) => false,
            Err(e) => return Err(e),
        };
        let record = match found {
            Some(r)
                if manages
                    && (r.user == actor.user
                        || (r.agent.is_none() && self.manages_token(actor, &r).await?)) =>
            {
                r
            }
            _ => return Err(PynError::TokenNotFound(id.to_string())),
        };
        let by = Actor::from(actor);
        let released = Mutex::new(Vec::new());
        self.store
            .revoke_token_with_events(
                id,
                self.clock.now(),
                Some(&self.agent_release_by_hand(by, &released)),
            )
            .await?;
        self.record_hand_releases(by, released).await?;
        let detail = format!("token {} {:?} of {}", record.id, record.name, record.user);
        self.record_token_event(&record, actor.into(), AuditAction::TokenRevoked, detail)
            .await?;
        Ok(())
    }

    /// A role can be given only by someone who already holds everything it grants.
    async fn require_can_grant(&self, actor: &Principal, repo: &RepoId, role: Role) -> Result<()> {
        let definitions = self.store.role_definitions(repo).await?;
        // No credential can be shown to hold what this release does not know, so a narrowed one is refused too.
        if definitions.holds_unknown(role)
            && (actor.narrowed || !self.above_rank(actor, repo).await?)
        {
            return Err(PynError::Forbidden(Permission::ManageRoles));
        }
        for p in definitions.get(role) {
            actor.require(*p)?;
        }
        Ok(())
    }

    /// Whether rank does not bind `actor` here: exempt from it, or the owner of a user-owned repository.
    async fn above_rank(&self, actor: &Principal, repo: &RepoId) -> Result<bool> {
        Ok(self.exempt_from_rank(actor, repo).await?
            || self.owns_personal_repo(repo, &actor.user).await?)
    }

    /// For an actor bound by rank: `current` may be taken away only if they could give it.
    async fn require_outranks(
        &self,
        actor: &Principal,
        repo: &RepoId,
        current: MaybeKnown<Role>,
    ) -> Result<()> {
        match current {
            MaybeKnown::Known(role) => self.require_can_grant(actor, repo, role).await,
            MaybeKnown::Unknown => Err(PynError::Forbidden(Permission::ManageRoles)),
        }
    }

    /// Whether `actor` is a server admin or an owner of the organization that owns `repo`.
    pub(super) async fn exempt_from_rank(&self, actor: &Principal, repo: &RepoId) -> Result<bool> {
        if self
            .store
            .account(&actor.user)
            .await?
            .is_some_and(|a| a.is_admin)
        {
            return Ok(true);
        }
        let Some(registry) = &self.registry else {
            return Ok(false);
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(false);
        };
        let held = self.store.org_role(&record.owner, &actor.user).await?;
        Ok(held == Some(OrgRole::Owner))
    }

    /// `user`'s direct role, `current`, changes only at the hands of someone who holds everything it grants. The account
    /// that owns a user-owned repository changes only for itself or a server admin.
    async fn require_can_change(
        &self,
        actor: &Principal,
        repo: &RepoId,
        user: &UserId,
        current: Option<MaybeKnown<Role>>,
    ) -> Result<()> {
        if actor.user == *user || self.exempt_from_rank(actor, repo).await? {
            return Ok(());
        }
        if let Some(registry) = &self.registry
            && let Some(record) = registry.get_repo(repo).await?
            && record.owner == *user
            && !self.is_org(&record.owner).await?
        {
            return Err(PynError::Forbidden(Permission::ManageUsers));
        }
        match current {
            None => Ok(()),
            Some(current) if self.owns_personal_repo(repo, &actor.user).await? => {
                if let MaybeKnown::Known(role) = current {
                    for p in self.store.role_definitions(repo).await?.get(role) {
                        actor.require(*p)?;
                    }
                }
                Ok(())
            }
            Some(current) => self.require_outranks(actor, repo, current).await,
        }
    }

    /// Gives an existing account `role`; an unknown name is `UserNotFound` and nothing is written. A role another request
    /// gave them meanwhile is a success when it is this one.
    pub async fn set_user_role(
        &self,
        actor: &Principal,
        repo: &RepoId,
        user: &UserId,
        role: Role,
    ) -> Result<()> {
        actor.require(Permission::ManageUsers)?;
        self.ensure_repo_writable(repo).await?;
        self.require_can_grant(actor, repo, role).await?;
        let before = self.store.direct_role(repo, user).await?;
        self.require_can_change(actor, repo, user, before).await?;
        let org = self.require_grantable(repo, user).await?;
        if !self.store.user_exists(user).await? {
            return Err(PynError::UserNotFound(user.to_string()));
        }
        if role != Role::Admin && self.owns_personal_repo(repo, user).await? {
            return Err(PynError::LastAdmin(user.to_string()));
        }
        let who = user.clone();
        let events = self
            .member_event(repo, &actor.user, move |before| match before {
                None => Some(("member_added", format!("{who} added as {role}"))),
                Some(old) if old != MaybeKnown::Known(role) => {
                    Some(("role_changed", format!("{who}: {old} -> {role}")))
                }
                Some(_) => None,
            })
            .await?;
        let replaced = self
            .store
            .replace_role_with_events(repo, user, org.as_ref(), before, role, events.as_deref())
            .await?;
        match (replaced, org) {
            (RoleReplace::Done, _) => {}
            (RoleReplace::NotMember, Some(org)) => {
                return Err(organizations::not_org_member(&org, user));
            }
            (RoleReplace::NotMember | RoleReplace::Changed, _) => {
                return match self.store.role_of(repo, user).await? {
                    Some(now) if now == role => Ok(()),
                    _ => Err(PynError::RoleChanged),
                };
            }
        }
        self.record_role(repo, actor.into(), user, before, role)
            .await
    }

    /// Takes `user`'s direct role away; a role through a team or the organization stays, and so do their live locks.
    /// Nothing changes when they hold none. Removing a role needs every permission it grants.
    pub async fn remove_user_role(
        &self,
        actor: &Principal,
        repo: &RepoId,
        user: &UserId,
    ) -> Result<()> {
        actor.require(Permission::ManageUsers)?;
        self.ensure_repo_writable(repo).await?;
        let current = self.store.direct_role(repo, user).await?;
        self.require_can_change(actor, repo, user, current).await?;
        if self.owns_personal_repo(repo, user).await? {
            return Err(PynError::LastAdmin(user.to_string()));
        }
        let Some(old) = current else {
            // Answers as giving the role would, so an outsider's account reads like an unknown one.
            self.require_grantable(repo, user).await?;
            return match self.store.user_exists(user).await? {
                true => Ok(()),
                false => Err(PynError::UserNotFound(user.to_string())),
            };
        };
        let who = user.clone();
        let events = self
            .member_event(repo, &actor.user, move |before| {
                before.map(|old| ("member_removed", format!("{who} removed (was {old})")))
            })
            .await?;
        if !self
            .store
            .remove_role_with_events(repo, user, old, events.as_deref())
            .await?
        {
            return Err(PynError::RoleChanged);
        }
        let detail = format!("{user} removed (was {old})");
        self.record(repo, actor.into(), AuditAction::MemberRemoved, detail)
            .await
    }

    async fn owns_personal_repo(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let Some(registry) = &self.registry else {
            return Ok(false);
        };
        let Some(record) = registry.get_repo(repo).await? else {
            return Ok(false);
        };
        Ok(record.owner == *user && !self.is_org(&record.owner).await?)
    }

    async fn record_role(
        &self,
        repo: &RepoId,
        actor: Actor<'_>,
        user: &UserId,
        before: Option<MaybeKnown<Role>>,
        role: Role,
    ) -> Result<()> {
        match before {
            None => {
                let detail = format!("{user} added as {role}");
                self.record(repo, actor, AuditAction::MemberAdded, detail)
                    .await
            }
            Some(old) if old != MaybeKnown::Known(role) => {
                let detail = format!("{user}: {old} -> {role}");
                self.record(repo, actor, AuditAction::RoleChanged, detail)
                    .await
            }
            Some(_) => Ok(()),
        }
    }

    /// Everyone with a role in the repository, ordered by user name: direct grants, members of granted teams, owners
    /// of the owning organization and, with a base role, its members, each with the effective role and its source.
    pub async fn members(&self, actor: &Principal, repo: &RepoId) -> Result<Vec<RepoMember>> {
        actor.require(Permission::ManageUsers)?;
        Ok(self
            .role_holders(repo)
            .await?
            .into_iter()
            .map(|(user, (role, source))| RepoMember { user, role, source })
            .collect())
    }

    async fn role_holders(&self, repo: &RepoId) -> Result<BTreeMap<UserId, (Role, RoleSource)>> {
        let mut best: BTreeMap<UserId, (Role, RoleSource)> = BTreeMap::new();
        let mut add = |user: UserId, candidate: (Role, RoleSource)| {
            let current = best.get(&user).copied();
            if let Some(winner) = stronger(current, candidate) {
                best.insert(user, winner);
            }
        };
        for (user, role) in self.store.members(repo).await? {
            add(user, (role, RoleSource::Direct));
        }
        let owner = match &self.registry {
            Some(registry) => registry.get_repo(repo).await?.map(|r| r.owner),
            None => None,
        };
        if let Some(personal) = &owner
            && !self.is_org(personal).await?
        {
            add(personal.clone(), (Role::Admin, RoleSource::Direct));
        }
        if let Some(org) = owner {
            for (slug, role) in self.store.team_grants(repo).await? {
                for user in self.store.team_members(&org, &slug).await? {
                    add(user, (role, RoleSource::Team));
                }
            }
            let base = self.store.base_role(repo).await?;
            for (user, role) in self.store.org_members(&org).await? {
                if role == OrgRole::Owner {
                    add(user.clone(), (Role::Admin, RoleSource::OrgOwner));
                }
                if let Some(base) = base {
                    add(user, (base, RoleSource::Base));
                }
            }
        }
        Ok(best)
    }

    /// One page of `members`, after the user named `after`, and the name to pass back for the next page.
    pub async fn members_page(
        &self,
        actor: &Principal,
        repo: &RepoId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<RepoMember>, Option<String>)> {
        let mut all = self.members(actor, repo).await?;
        all.retain(|m| after.is_none_or(|a| m.user.as_str() > a));
        Ok(crate::paging::cut(all, limit, |m| m.user.to_string()))
    }

    /// What each role grants. Members only: reading a public repository is not membership.
    pub async fn role_definitions(
        &self,
        actor: &Principal,
        repo: &RepoId,
        address: &str,
    ) -> Result<RoleDefinitions> {
        if !actor.has(Permission::ManageRoles) && self.role_in(repo, &actor.user).await?.is_none() {
            return Err(PynError::NotRepoMember(address.to_string()));
        }
        self.store.role_definitions(repo).await
    }

    /// Changes what a role grants. The admin role must keep the permissions that manage access.
    pub async fn set_role_permissions(
        &self,
        actor: &Principal,
        repo: &RepoId,
        role: Role,
        permissions: BTreeSet<Permission>,
    ) -> Result<()> {
        actor.require(Permission::ManageRoles)?;
        self.ensure_repo_writable(repo).await?;
        if role == Role::Admin
            && !(permissions.contains(&Permission::ManageUsers)
                && permissions.contains(&Permission::ManageRoles))
        {
            return Err(PynError::InvalidRequest(
                "admin must keep manage_users and manage_roles".into(),
            ));
        }
        let definitions = self.store.role_definitions(repo).await?;
        let before = definitions.get(role).clone();
        if before == permissions {
            return Ok(());
        }
        let exempt = self.above_rank(actor, repo).await?;
        if definitions.holds_unknown(role) && !exempt {
            return Err(PynError::Forbidden(Permission::ManageRoles));
        }
        // What it holds now covers rank, what it gains covers granting; a narrowed token is exempt from rank only.
        for p in before.union(&permissions) {
            if !exempt || (actor.narrowed && !before.contains(p)) {
                actor.require(*p)?;
            }
        }
        let detail = format!(
            "{role}: added [{}], removed [{}]",
            join(permissions.difference(&before)),
            join(before.difference(&permissions)),
        );
        let text = detail.clone();
        let events = self
            .member_event(repo, &actor.user, move |_| {
                Some(("role_permissions_changed", text.clone()))
            })
            .await?;
        if !self
            .store
            .set_role_permissions_with_events(
                repo,
                role,
                &before,
                permissions.clone(),
                events.as_deref(),
            )
            .await?
        {
            return Err(PynError::RoleChanged);
        }
        self.record(
            repo,
            actor.into(),
            AuditAction::RolePermissionsChanged,
            detail,
        )
        .await
    }

    /// Counts an event against `key` and refuses it once the window already holds `max`.
    /// Counts an archive download against the account, or the client address when signed out. No address, no limit.
    pub async fn limit_archive(&self, user: Option<&UserId>, client: Option<&str>) -> Result<()> {
        let max = self.config.limits.archive_per_caller;
        let key = match (user, client) {
            _ if max == 0 => return Ok(()),
            (Some(user), _) => format!("archive:user:{}", bounded_key(user.as_str())),
            (None, Some(client)) => format!("archive:client:{}", bounded_key(client)),
            (None, None) => return Ok(()),
        };
        self.count_limited(&key, max, ARCHIVE_WINDOW).await
    }

    /// Counts a text search as `limit_archive` counts a download.
    pub async fn limit_search(&self, user: Option<&UserId>, client: Option<&str>) -> Result<()> {
        let max = self.config.limits.search_per_caller;
        let key = match (user, client) {
            _ if max == 0 => return Ok(()),
            (Some(user), _) => format!("search:user:{}", bounded_key(user.as_str())),
            (None, Some(client)) => format!("search:client:{}", bounded_key(client)),
            (None, None) => return Ok(()),
        };
        self.count_limited(&key, max, SEARCH_WINDOW).await
    }

    /// Counts an audit-log verification step against the account.
    pub(crate) async fn limit_verify(&self, actor: &Identity) -> Result<()> {
        let key = format!("verify:user:{}", bounded_key(actor.user.as_str()));
        self.count_limited(&key, VERIFY_PER_CALLER, VERIFY_WINDOW)
            .await
    }

    async fn count_limited(&self, key: &str, max: u32, window: Duration) -> Result<()> {
        let now = self.clock.now();
        let state = self.limits.hit(key, window, now).await?;
        if state.count > max {
            return Err(PynError::TooManyAttempts {
                retry_after_secs: (state.resets_at - now).num_seconds().max(1),
            });
        }
        Ok(())
    }

    /// Refuses unless the account is active; an account with no record is a development identity.
    async fn require_active(&self, user: &UserId) -> Result<()> {
        match self.store.account(user).await? {
            Some(account) if account.kind == AccountKind::Org => Err(org_cannot_sign_in()),
            Some(account) if account.status() == AccountStatus::Disabled => {
                match self.owner_deletion(&account).await? {
                    Some(d) => Err(PynError::AccountPendingDeletion {
                        purge_at: d.purge_at.to_rfc3339(),
                    }),
                    None => Err(PynError::AccountInactive(account.status())),
                }
            }
            Some(account) if account.status() != AccountStatus::Active => {
                Err(PynError::AccountInactive(account.status()))
            }
            _ => Ok(()),
        }
    }

    /// Like `require_active`, but an account its owner scheduled for deletion passes: it may sign in to restore.
    async fn require_may_sign_in(&self, user: &UserId) -> Result<()> {
        match self.store.account(user).await? {
            Some(account)
                if account.kind == AccountKind::User
                    && account.status() == AccountStatus::Disabled
                    && self.owner_deletion(&account).await?.is_some() =>
            {
                Ok(())
            }
            _ => self.require_active(user).await,
        }
    }

    /// Refuses an organization name as a signed-in identity, for credentials that skip the account store.
    pub async fn reject_org(&self, user: &UserId) -> Result<()> {
        match self.store.account(user).await? {
            Some(account) if account.kind == AccountKind::Org => Err(org_cannot_sign_in()),
            _ => Ok(()),
        }
    }

    /// A hash to check against when the user does not exist, so both cases cost the same.
    async fn dummy_hash(&self) -> String {
        static DUMMY: OnceLock<String> = OnceLock::new();
        if let Some(hash) = DUMMY.get() {
            return hash.clone();
        }
        let hash = self
            .passwords
            .hash("not-a-real-password")
            .await
            .unwrap_or_default();
        DUMMY.get_or_init(|| hash).clone()
    }

    /// Removes what unauthenticated traffic leaves behind: ended rate-limit windows, lapsed sign-ups and expired
    /// passkey challenges. For the background pass; a request sweeps nothing but the lapsed sign-up it may claim.
    pub async fn sweep_expired(&self) -> Result<()> {
        let now = self.clock.now();
        self.limits.sweep(now).await?;
        self.store
            .delete_stale_pending(now, now - self.config.verification_ttl)
            .await?;
        self.store.delete_expired_challenges(now).await
    }

    /// Checks a password. Attempts are counted first and refused unverified past a limit. A `device` proof for the
    /// account stands outside the delay and the cap that all other devices share.
    async fn verify_sign_in(
        &self,
        username: &str,
        password: &str,
        client: Option<&str>,
        device: Option<&str>,
    ) -> Result<(UserId, String)> {
        let limits = &self.config.limits;
        let name = bounded_key(&account::normalize_name(username));
        let client = client.map(bounded_key);
        let account_key = format!("sign-in:account:{name}");
        // Client first, so the name leads nowhere: no address holds a `|`.
        let pair_key = format!("sign-in:pair:{}|{name}", client.as_deref().unwrap_or("-"));
        let client_key = client.map(|c| format!("sign-in:client:{c}"));
        // A refused client creates no per-name row, and a refused attempt adds nothing to the name's delay.
        if let Some(key) = &client_key {
            self.count_limited(key, limits.sign_in_per_client, SIGN_IN_WINDOW)
                .await?;
        }
        self.count_limited(&pair_key, limits.sign_in_per_account, SIGN_IN_WINDOW)
            .await?;
        let user = UserId::new(account::normalize_name(username));
        let stored = self.store.password_hash(&user).await?;
        let known = match (&stored, device) {
            (Some(hash), Some(proof)) => {
                let generation = self.store.device_generation().await?;
                let secret = device_proof::secret(hash, generation.as_deref());
                device_proof::verify(&secret, &user, proof, self.clock.now())
            }
            _ => None,
        };
        // A known device is counted by its proof, so a copied one is no way round the limits.
        let unfamiliar_key = format!("sign-in:unfamiliar:{name}");
        let device_key = known.map(|nonce| format!("sign-in:device:{}", bounded_key(nonce)));
        if let Some(key) = &device_key {
            self.count_limited(key, limits.sign_in_per_account, SIGN_IN_WINDOW)
                .await?;
        } else {
            if limits.sign_in_unfamiliar > 0 {
                self.count_limited(&unfamiliar_key, limits.sign_in_unfamiliar, SIGN_IN_WINDOW)
                    .await?;
            }
            let attempts = self
                .limits
                .hit(&account_key, SIGN_IN_WINDOW, self.clock.now())
                .await?
                .count;
            let delay = sign_in_delay(attempts, limits.sign_in_per_account);
            if !delay.is_zero() {
                self.pause.pause(delay).await;
            }
        }

        // Read again: the password may have changed during the delay.
        let current = self.store.password_hash(&user).await?;
        let verified = match current {
            Some(hash) => self
                .password_matches(&user, password, &hash)
                .await?
                .then_some(hash),
            None => {
                self.passwords
                    .verify(password, &self.dummy_hash().await)
                    .await?;
                None
            }
        };
        let Some(verified) = verified else {
            return Err(PynError::Unauthenticated(
                "wrong user name or password".into(),
            ));
        };
        self.limits.reset(&pair_key).await?;
        match &device_key {
            Some(key) => self.limits.reset(key).await?,
            None => {
                self.limits.refund(&account_key, self.clock.now()).await?;
                self.limits
                    .refund(&unfamiliar_key, self.clock.now())
                    .await?;
            }
        }
        if let Some(key) = &client_key {
            self.limits.refund(key, self.clock.now()).await?;
        }
        self.require_may_sign_in(&user).await?;
        self.require_password_sign_in(&user).await?;
        let hash = self.upgrade_password_hash(&user, password, verified).await;
        Ok((user, hash))
    }

    /// Checks a password against the account's stored hash, logging one that cannot be read.
    pub(super) async fn password_matches(
        &self,
        user: &UserId,
        password: &str,
        hash: &str,
    ) -> Result<bool> {
        let matches = self.passwords.verify(password, hash).await?;
        if !matches && !account::is_readable_hash(hash) {
            tracing::error!(%user, "the stored password hash is corrupt");
        }
        Ok(matches)
    }

    /// Rehashes an outdated hash and returns the one now stored; a failure is logged and keeps the old one.
    async fn upgrade_password_hash(&self, user: &UserId, password: &str, hash: String) -> String {
        if !account::needs_rehash(&hash) {
            return hash;
        }
        let replaced = async {
            let new = self.passwords.hash(password).await?;
            let stored = self.store.replace_password_hash(user, &hash, &new).await?;
            Ok::<_, PynError>(stored.then_some(new))
        };
        match replaced.await {
            Ok(Some(new)) => new,
            Ok(None) => hash,
            Err(error) => {
                tracing::warn!(%error, %user, "could not rehash the password");
                hash
            }
        }
    }

    /// Checks a password and returns a token for every repository the user can reach, capped by their roles at
    /// use time, that expires after the configured number of days. An account with a second factor needs
    /// `login_with`.
    pub async fn login(
        &self,
        username: &str,
        password: &str,
        client: Option<&str>,
    ) -> Result<(TokenRecord, String)> {
        self.login_with(username, password, None, client).await
    }

    async fn issue_sign_in_token(&self, user: &UserId) -> Result<(TokenRecord, String)> {
        let expires =
            clock::saturating_add(self.clock.now(), clock::days(self.config.session_days));
        self.issue_token(
            user,
            IssuedToken {
                name: "sign-in",
                description: None,
                owner: user.clone(),
                owner_id: None,
                repo_access: RepoAccess::All,
                repos: Vec::new(),
                grants: TokenRecord::full_grants(),
                expires_at: Some(expires),
                sign_in: true,
                agent: None,
                started_by: None,
            },
        )
        .await
    }

    /// Checks a password and starts a web session. Returns the record and the cookie value, which is not stored.
    pub async fn start_session(
        &self,
        username: &str,
        password: &str,
        client: Option<&str>,
    ) -> Result<(SessionRecord, String)> {
        self.start_session_with(username, password, None, false, client)
            .await
    }

    /// A fresh proof for a device that signed in to `user` without a password; none for an account that has
    /// none. A failure only leaves the device unfamiliar, so it is logged.
    pub async fn device_proof(&self, user: &UserId) -> Option<String> {
        match self.store.password_hash(user).await {
            Ok(hash) => self.device_proof_for(user, &hash?).await,
            Err(error) => {
                tracing::warn!(%error, "could not issue a device proof");
                None
            }
        }
    }

    /// The proof tied to `hash`, the password the device has just shown or set.
    pub(super) async fn device_proof_for(&self, user: &UserId, hash: &str) -> Option<String> {
        let issued = match self.store.device_generation().await {
            Ok(generation) => {
                let secret = device_proof::secret(hash, generation.as_deref());
                device_proof::issue(&secret, user, self.clock.now())
            }
            Err(error) => Err(error),
        };
        issued.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not issue a device proof");
            None
        })
    }

    async fn open_session(&self, user: UserId, remember: bool) -> Result<(SessionRecord, String)> {
        let now = self.clock.now();
        self.store.delete_expired_sessions(now).await?;
        let (cookie, csrf_token, id_hash) = session::generate()?;
        let record = SessionRecord {
            id_hash,
            user,
            csrf_token,
            created_at: now,
            expires_at: clock::saturating_add(now, self.session_lifetime(remember)),
            last_used_at: now,
        };
        self.store.create_session(record.clone()).await?;
        Ok((record, cookie))
    }

    /// The session behind a cookie value, if it exists and is neither expired nor idle. Not a use of it.
    pub async fn find_session(&self, cookie: &str) -> Result<Option<SessionRecord>> {
        let Some(record) = self.store.get_session(&session::hash(cookie)).await? else {
            return Ok(None);
        };
        Ok(record.is_live(self.clock.now()).then_some(record))
    }

    /// Resolves a session cookie to its account; roles are read per repository on each request, so a change applies at once.
    pub async fn authenticate_session(&self, cookie: &str) -> Result<(Identity, SessionRecord)> {
        self.authenticate_session_with(cookie, false).await
    }

    /// Like `authenticate_session`, but an account scheduled for deletion by its owner is accepted, for restoring it.
    pub async fn authenticate_session_allowing_pending(
        &self,
        cookie: &str,
    ) -> Result<(Identity, SessionRecord)> {
        self.authenticate_session_with(cookie, true).await
    }

    async fn authenticate_session_with(
        &self,
        cookie: &str,
        allow_pending: bool,
    ) -> Result<(Identity, SessionRecord)> {
        let record = self
            .find_session(cookie)
            .await?
            .ok_or_else(|| unauthenticated("not signed in"))?;
        if allow_pending {
            self.require_may_sign_in(&record.user).await?;
        } else {
            self.require_active(&record.user).await?;
        }
        let now = self.clock.now();
        if last_use_is_stale(Some(record.last_used_at), now) {
            self.store.touch_session(&record.id_hash, now).await?;
        }
        let who = Identity {
            user: record.user.clone(),
            credential: Credential::Session,
        };
        Ok((who, record))
    }

    /// Ends the session; ending one that is already gone is harmless.
    pub async fn end_session(&self, cookie: &str) -> Result<()> {
        self.store.delete_session(&session::hash(cookie)).await?;
        Ok(())
    }

    /// The actor's live web sessions, newest first; `cookie` marks the one asking.
    pub async fn list_sessions(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
    ) -> Result<Vec<SessionView>> {
        actor.require_full_scope()?;
        let now = self.clock.now();
        let current = Self::own_session(actor, cookie);
        Ok(self
            .store
            .sessions_of(&actor.user)
            .await?
            .into_iter()
            .filter(|s| s.is_live(now))
            .map(|s| SessionView {
                id: s.id().to_string(),
                current: current.as_deref() == Some(&s.id_hash),
                created_at: s.created_at,
                last_used_at: s.last_used_at,
                expires_at: s.expires_at,
            })
            .collect())
    }

    /// Ends one of the actor's sessions; true when it was the one asking.
    pub async fn end_own_session(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
        id: &str,
    ) -> Result<bool> {
        actor.require_full_scope()?;
        let missing = || PynError::SessionNotFound(id.to_string());
        let session = self
            .store
            .sessions_of(&actor.user)
            .await?
            .into_iter()
            .find(|s| s.id() == id)
            .ok_or_else(missing)?;
        if !self.store.delete_session(&session.id_hash).await? {
            return Err(missing());
        }
        Ok(Self::own_session(actor, cookie).as_deref() == Some(&session.id_hash))
    }

    /// Ends every web session of the actor, the one asking included.
    pub async fn end_all_sessions(&self, actor: &Identity) -> Result<()> {
        actor.require_full_scope()?;
        self.store.delete_sessions_of(&actor.user).await
    }

    /// The hash of the web session the actor is calling with, if it is one.
    fn own_session(actor: &Identity, cookie: Option<&str>) -> Option<String> {
        matches!(actor.credential, Credential::Session)
            .then(|| cookie.map(session::hash))
            .flatten()
    }

    /// After a change to how the account signs in: ends its sessions, keeping the one that made the change.
    pub(super) async fn end_other_sessions(&self, user: &UserId, keep: Option<&str>) -> Result<()> {
        match keep {
            Some(id_hash) => self.store.delete_other_sessions(user, id_hash).await,
            None => self.store.delete_sessions_of(user).await,
        }
    }

    /// `end_other_sessions` for the caller's own account.
    pub(super) async fn end_sessions_but_callers(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
    ) -> Result<()> {
        let keep = Self::own_session(actor, cookie);
        self.end_other_sessions(&actor.user, keep.as_deref()).await
    }

    /// A session's longest lifetime; use never extends it, and `SESSION_IDLE` without use ends it sooner.
    pub fn session_lifetime(&self, remember: bool) -> Duration {
        let days = if remember {
            self.config
                .session_remember_days
                .max(self.config.session_days)
        } else {
            self.config.session_days
        };
        clock::days(days)
    }

    /// Creates an account on the server's terms: open (after any verification and approval), with an invitation
    /// that also gives its role, or never when closed.
    pub async fn register(&self, request: Registration<'_>) -> Result<SignUp> {
        let user = account::validate_username(request.username)?;
        account::validate_password(request.password)?;
        let open = match self.registration_mode() {
            RegistrationMode::Closed => return Err(PynError::RegistrationClosed),
            RegistrationMode::Open => true,
            RegistrationMode::InviteOnly => false,
        };
        if let Some(client) = request.client {
            self.count_limited(
                &format!("register:client:{}", bounded_key(client)),
                self.config.limits.register_per_client,
                REGISTER_WINDOW,
            )
            .await?;
        }
        let invite = if open {
            None
        } else {
            let invite = self.check_any_invitation(request.invite).await?;
            if let Invitation::Repo(record) = &invite {
                self.require_grantable(&record.repo, &user).await?;
            }
            Some(invite)
        };
        let email = request.email.map(account::normalize_email).transpose()?;
        let verify = open && self.config.require_email_verification;
        let email_required = || {
            PynError::InvalidRequest(
                "an email address is required to sign up on this server".into(),
            )
        };
        if verify && email.is_none() {
            return Err(email_required());
        }
        let now = self.clock.now();
        self.store
            .delete_stale_pending(now, now - self.config.verification_ttl)
            .await?;
        if self.store.user_exists(&user).await? {
            return Err(PynError::UserExists(user));
        }
        self.ensure_name_free(&user).await?;
        let password_hash = self.passwords.hash(request.password).await?;

        let email = match (verify, email) {
            (true, Some(email)) => {
                return self.register_unverified(user, email, password_hash).await;
            }
            (true, None) => return Err(email_required()),
            (false, email) => email,
        };
        if let Some(Invitation::Server(r)) = &invite {
            self.check_server_grant_fits(r).await?;
        }
        let used = match &invite {
            Some(Invitation::Repo(r)) => Some(self.store.use_invite(&r.id, &user, now).await?),
            Some(Invitation::Server(r)) => {
                Some(self.store.use_server_invitation(&r.id, &user, now).await?)
            }
            None => None,
        };
        if used == Some(false) {
            return Err(PynError::InvalidInvite("it has already been used".into()));
        }
        let signup = if open && self.config.require_approval {
            SignupStage::PendingApproval
        } else {
            SignupStage::Complete
        };
        let welcome_to = email.clone();
        let new = NewAccount {
            id: AccountId::generate(AccountKind::User)?,
            user: user.clone(),
            email,
            password_hash,
            signup,
            created_at: now,
        };
        let created = self.draft(DomainEvent::AccountCreated {
            user: user.clone(),
            user_id: new.id.clone(),
            pending_approval: signup == SignupStage::PendingApproval,
        })?;
        if !self
            .store
            .create_account_with_events(new, &[created])
            .await?
        {
            return Err(PynError::UserExists(user));
        }
        match invite {
            Some(Invitation::Repo(invite)) => {
                let detail = format!("{user} registered as {}", invite.role);
                let skipped = self
                    .grant_new_account(&invite.repo, &user, invite.role, (&user).into(), detail)
                    .await?;
                if let Some(note) = skipped {
                    self.record_server(
                        (&user).into(),
                        AuditAction::ServerInvitationUsed,
                        format!("{user} registered with invitation {}{note}", invite.id),
                    )
                    .await?;
                }
            }
            Some(Invitation::Server(invite)) => {
                self.accept_server_invitation(&invite, &user).await?
            }
            None => {}
        }
        let status = match signup {
            SignupStage::PendingApproval => AccountStatus::PendingApproval,
            _ => AccountStatus::Active,
        };
        if let Some(address) = welcome_to {
            self.send_welcome(
                &address,
                &user,
                false,
                signup == SignupStage::PendingApproval,
            )
            .await;
        }
        Ok(SignUp { user, status })
    }

    /// Open sign-up with email verification. An address that already belongs to a verified account gets a
    /// notice instead and the caller sees the same answer, so the response never says which addresses are taken.
    async fn register_unverified(
        &self,
        user: UserId,
        email: String,
        password_hash: String,
    ) -> Result<SignUp> {
        let signup = SignUp {
            user: user.clone(),
            status: AccountStatus::PendingVerification,
        };
        let mail_allowed = self
            .count_limited(
                &format!("mail:{}", bounded_key(&email)),
                self.config.limits.mail_per_email,
                MAIL_WINDOW,
            )
            .await
            .is_ok();
        if self.store.verified_email_owner(&email).await?.is_some() {
            if mail_allowed {
                self.deliver(address_taken_message(&email)).await;
            }
            return Ok(signup);
        }
        let new = NewAccount {
            id: AccountId::generate(AccountKind::User)?,
            user: user.clone(),
            email: Some(email.clone()),
            password_hash,
            signup: SignupStage::PendingVerification,
            created_at: self.clock.now(),
        };
        if !self.store.create_account(new).await? {
            return Err(PynError::UserExists(user));
        }
        if mail_allowed {
            self.send_verification(&user, &email).await?;
        }
        Ok(signup)
    }

    async fn send_verification(&self, user: &UserId, email: &str) -> Result<()> {
        let (raw, token_hash) = verification::generate()?;
        self.store
            .put_verification(VerificationRecord {
                token_hash,
                user: user.clone(),
                email: email.to_string(),
                expires_at: self.clock.now() + self.config.verification_ttl,
            })
            .await?;
        let link = format!(
            "{}/verify-email?token={raw}",
            self.public_url().trim_end_matches('/')
        );
        self.deliver(sign_up_confirmation_message(
            email,
            user.as_str(),
            &link,
            self.config.verification_ttl.num_hours(),
        ))
        .await;
        Ok(())
    }

    /// Sends one message; a failure is logged and kept for the status, and never fails the action that asked
    /// for it. True when it was sent.
    pub(crate) async fn deliver(&self, message: EmailMessage) -> bool {
        let to = message.to.clone();
        let domain = to
            .rsplit_once('@')
            .map_or("unknown", |(_, d)| d)
            .to_string();
        let result = self.email.send(message).await;
        let mut health = self.mail_health.locked();
        match result {
            Ok(()) => {
                health.last_sent_at = Some(self.clock.now());
                true
            }
            Err(e) => {
                let error: String = e
                    .to_string()
                    .replace(&to, "<recipient>")
                    .chars()
                    .take(300)
                    .collect();
                tracing::warn!(to_domain = %domain, %error, "email delivery failed; the person needs an administrator's help");
                health.last_failure = Some(MailFailure {
                    at: self.clock.now(),
                    error,
                });
                false
            }
        }
    }

    /// Mails the welcome whenever a mailer is configured, whatever the verification setting.
    pub(crate) async fn send_welcome(
        &self,
        address: &str,
        user: &UserId,
        confirmed: bool,
        pending_approval: bool,
    ) {
        if self.email.kind() == MailerKind::None {
            return;
        }
        self.deliver(welcome_message(
            address,
            user.as_str(),
            &self.public_url(),
            confirmed,
            pending_approval,
        ))
        .await;
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn email_status(&self) -> EmailStatus {
        let health = self.mail_health.locked();
        EmailStatus {
            mailer: self.email.kind(),
            verification: self.config.require_email_verification,
            last_failure: health.last_failure.clone(),
            last_sent_at: health.last_sent_at,
            last_check: health.last_check.clone(),
        }
    }

    /// Tries the mailer's connection and sign-in, keeps the outcome for the status and returns the error, if any.
    pub async fn check_mailer(&self) -> std::result::Result<(), String> {
        let result = self.email.check().await;
        self.mail_health.locked().last_check = Some(MailCheck {
            at: self.clock.now(),
            error: result.clone().err(),
        });
        result
    }

    /// Sends a test message to the administrator's primary address and reports how it went; the outcome also lands
    /// in the status. A mailer that sends nothing is `invalid_request`.
    pub async fn send_test_email(&self, actor: &Identity) -> Result<TestEmail> {
        self.require_server_admin(actor).await?;
        if !self.email.delivers() {
            return Err(PynError::InvalidRequest(
                "the server's mailer sends nothing (PYN_MAILER is none or log)".into(),
            ));
        }
        let to = self
            .store
            .account_emails(&actor.user)
            .await?
            .into_iter()
            .find(|e| e.verified_at.is_some())
            .map(|e| e.address)
            .ok_or_else(|| {
                PynError::InvalidRequest(
                    "the account has no verified address to send the test to".into(),
                )
            })?;
        let delivered = self.deliver(test_message(&to)).await;
        let error = if delivered {
            None
        } else {
            self.mail_health
                .locked()
                .last_failure
                .as_ref()
                .map(|f| f.error.clone())
        };
        Ok(TestEmail { delivered, error })
    }

    /// Confirms an address from the token in its email. The account then becomes active, or waits for
    /// approval. Every failure looks the same.
    pub async fn verify_email(&self, raw_token: &str) -> Result<SignUp> {
        let bad = |why: &str| PynError::InvalidVerification(why.to_string());
        let record = self
            .store
            .take_verification(&verification::hash(raw_token))
            .await?
            .ok_or_else(|| bad("the link is not valid or has already been used"))?;
        if record.expires_at <= self.clock.now() {
            return Err(bad("the link has expired; ask for a new one"));
        }
        let account = self
            .store
            .account(&record.user)
            .await?
            .ok_or_else(|| bad("the link is not valid or has already been used"))?;
        if account.signup != SignupStage::PendingVerification {
            return self.confirm_added_email(&account, &record).await;
        }
        let next = if self.config.require_approval {
            SignupStage::PendingApproval
        } else {
            SignupStage::Complete
        };
        let created = self.draft(DomainEvent::AccountCreated {
            user: account.user.clone(),
            user_id: account.id.clone(),
            pending_approval: next == SignupStage::PendingApproval,
        })?;
        if !self
            .store
            .complete_verification_with_events(&account.user, next, self.clock.now(), &[created])
            .await?
        {
            return Err(bad("that address already belongs to another account"));
        }
        let status = match next {
            SignupStage::PendingApproval => AccountStatus::PendingApproval,
            _ => AccountStatus::Active,
        };
        self.send_welcome(
            &record.email,
            &account.user,
            true,
            next == SignupStage::PendingApproval,
        )
        .await;
        Ok(SignUp {
            user: account.user,
            status,
        })
    }

    /// Sends a fresh verification email to accounts still waiting on `email`. Always succeeds from the
    /// caller's point of view, whether or not anything was sent.
    pub async fn resend_verification(&self, email: &str, client: Option<&str>) -> Result<()> {
        if let Some(client) = client {
            self.count_limited(
                &format!("register:client:{}", bounded_key(client)),
                self.config.limits.register_per_client,
                REGISTER_WINDOW,
            )
            .await?;
        }
        let Ok(email) = account::normalize_email(email) else {
            return Ok(());
        };
        if self.registration_mode() != RegistrationMode::Open
            || !self.config.require_email_verification
        {
            return Ok(());
        }
        let pending = self.store.pending_by_email(&email).await?;
        if pending.is_empty() {
            return Ok(());
        }
        let allowed = self
            .count_limited(
                &format!("mail:{}", bounded_key(&email)),
                self.config.limits.mail_per_email,
                MAIL_WINDOW,
            )
            .await
            .is_ok();
        if allowed {
            for account in pending {
                self.send_verification(&account.user, &email).await?;
            }
        }
        Ok(())
    }

    async fn check_any_invitation(&self, code: Option<&str>) -> Result<Invitation> {
        match code {
            Some(c) if server_invite::parse(c).is_some() => {
                Ok(Invitation::Server(self.check_server_invitation(c).await?))
            }
            other => Ok(Invitation::Repo(self.check_invitation(other).await?)),
        }
    }

    async fn check_invitation(&self, code: Option<&str>) -> Result<InviteRecord> {
        let bad = |why: &str| PynError::InvalidInvite(why.to_string());
        let (id, secret) =
            invite::parse(code.ok_or_else(|| bad("this server needs an invitation"))?)
                .ok_or_else(|| bad("the code is not valid"))?;
        let record = self
            .store
            .get_invite(&id)
            .await?
            .ok_or_else(|| bad("the code is not valid"))?;
        if !token::hashes_match(&record.secret_hash, &token::hash_secret(secret)) {
            return Err(bad("the code is not valid"));
        }
        let now = self.clock.now();
        if record.revoked_at.is_some() {
            return Err(bad("it has been revoked"));
        }
        if record.used_at.is_some() {
            return Err(bad("it has already been used"));
        }
        if record.expires_at <= now {
            return Err(bad("it has expired"));
        }
        self.ensure_repo_writable(&record.repo).await?;
        Ok(record)
    }

    /// Adds an account with an initial password. Needs a full-scope credential; only a server admin may do so
    /// unless registration is open without approval or email verification, and then it is rate limited like sign-up.
    pub async fn add_user(
        &self,
        who: &Identity,
        repo: &RepoId,
        username: &str,
        password: &str,
        role: Role,
    ) -> Result<UserId> {
        who.require_full_scope()?;
        let actor = &self.principal_in(repo, who).await?;
        actor.require(Permission::ManageUsers)?;
        self.ensure_repo_writable(repo).await?;
        self.require_can_grant(actor, repo, role).await?;
        if !self.is_server_admin(who).await? {
            let open = self.registration_mode() == RegistrationMode::Open
                && !self.config.require_approval
                && !self.config.require_email_verification;
            if !open {
                return Err(PynError::Forbidden(Permission::ManageUsers));
            }
            self.count_limited(
                &format!(
                    "register:client:add_user:{}",
                    bounded_key(actor.user.as_str())
                ),
                self.config.limits.register_per_client,
                REGISTER_WINDOW,
            )
            .await?;
        }
        let user = account::validate_username(username)?;
        account::validate_password(password)?;
        self.ensure_name_free(&user).await?;
        self.require_grantable(repo, &user).await?;
        let hash = self.passwords.hash(password).await?;
        let id = AccountId::generate(AccountKind::User)?;
        let created = self.draft(DomainEvent::AccountCreated {
            user: user.clone(),
            user_id: id.clone(),
            pending_approval: false,
        })?;
        if !self
            .store
            .create_user_with_events(&user, &id, self.clock.now(), &[created])
            .await?
        {
            return Err(PynError::UserExists(user));
        }
        self.store.set_password_hash(&user, &hash).await?;
        let detail = format!("{user} added as {role}");
        let skipped = self
            .grant_new_account(repo, &user, role, actor.into(), detail)
            .await?;
        if let Some(note) = skipped {
            self.record_server(
                actor.into(),
                AuditAction::AccountAddedByAdmin,
                format!("{user} added{note}"),
            )
            .await?;
        }
        Ok(user)
    }

    /// Checks the actor's current password against `hash`: five wrong guesses per window, counted before the check
    /// and cleared by a right one.
    async fn check_current_password(
        &self,
        actor: &Identity,
        hash: &str,
        current: Option<&str>,
    ) -> Result<()> {
        let key = format!(
            "password:account:{}",
            bounded_key(&actor.user.as_str().to_lowercase())
        );
        self.count_limited(&key, self.config.limits.sign_in_per_account, SIGN_IN_WINDOW)
            .await?;
        let ok = match current {
            Some(current) => self.password_matches(&actor.user, current, hash).await?,
            None => false,
        };
        if !ok {
            return Err(PynError::Unauthenticated(
                "the current password is wrong".into(),
            ));
        }
        self.limits.reset(&key).await
    }

    /// Changes the actor's own password, ends their other sessions (keeping `keep_session`, a cookie) and
    /// their sign-in tokens. Returns a new device proof. An existing password must be given; with none yet, only a web session may set one.
    pub async fn change_password(
        &self,
        actor: &Identity,
        current: Option<&str>,
        new: &str,
        keep_session: Option<&str>,
    ) -> Result<Option<String>> {
        actor.require_full_scope()?;
        account::validate_password(new)?;
        if let Some(hash) = self.store.password_hash(&actor.user).await? {
            self.check_current_password(actor, &hash, current).await?;
        } else if !matches!(actor.credential, Credential::Session) {
            return Err(PynError::Unauthenticated(
                "a first password can be set only from a signed-in web session".into(),
            ));
        }
        let hash = self.passwords.hash(new).await?;
        self.store.set_password_hash(&actor.user, &hash).await?;
        self.store
            .set_password_change_required(&actor.user, false)
            .await?;
        self.store
            .revoke_sign_in_tokens(&actor.user, self.clock.now())
            .await?;
        match keep_session {
            Some(cookie) => {
                self.store
                    .delete_other_sessions(&actor.user, &session::hash(cookie))
                    .await?
            }
            None => self.store.delete_sessions_of(&actor.user).await?,
        }
        // The change revoked every proof; the device that made it gets a new one.
        Ok(self.device_proof_for(&actor.user, &hash).await)
    }

    /// Creates a one-time invitation for `role`. The code is returned once and not stored.
    /// An invitation creates accounts server-wide, so it needs a full-scope credential.
    pub async fn create_invite(
        &self,
        who: &Identity,
        repo: &RepoId,
        role: Role,
        valid_for: Duration,
    ) -> Result<(InviteRecord, String)> {
        who.require_full_scope()?;
        let actor = &self.principal_in(repo, who).await?;
        actor.require(Permission::ManageUsers)?;
        self.ensure_repo_writable(repo).await?;
        self.require_can_grant(actor, repo, role).await?;
        if self.is_org_repo(repo).await? {
            return Err(PynError::InvalidInvite(
                "an organization's repository cannot be shared by invitation; add the person to the organization first"
                    .into(),
            ));
        }
        if valid_for < Duration::hours(1) || valid_for > Duration::hours(MAX_INVITE_HOURS) {
            return Err(PynError::InvalidRequest(format!(
                "an invitation is valid for 1 to {MAX_INVITE_HOURS} hours"
            )));
        }
        let (id, code, secret_hash) = invite::generate()?;
        let now = self.clock.now();
        let expires_at = now
            .checked_add_signed(valid_for)
            .ok_or_else(|| PynError::InvalidRequest("the expiry is out of range".into()))?;
        let record = InviteRecord {
            id,
            secret_hash,
            repo: repo.clone(),
            role,
            created_by: actor.user.clone(),
            created_at: now,
            expires_at,
            used_at: None,
            used_by: None,
            revoked_at: None,
        };
        let cap = self.config.max_invites_per_account;
        if !self.store.create_invite(record.clone(), cap).await? {
            return Err(PynError::InviteLimitReached {
                user: actor.user.to_string(),
                limit: cap.unwrap_or_default(),
            });
        }
        let detail = format!("invitation {} for role {}", record.id, record.role.as_str());
        let detail = AuditDetail::from(detail).time("expires_at", record.expires_at);
        self.record(repo, actor.into(), AuditAction::InviteCreated, detail)
            .await?;
        Ok((record, code))
    }

    pub async fn list_invites(
        &self,
        actor: &Principal,
        repo: &RepoId,
    ) -> Result<Vec<InviteRecord>> {
        actor.require(Permission::ManageUsers)?;
        self.store.list_invites(repo).await
    }

    pub async fn revoke_invite(
        &self,
        actor: &Principal,
        repo: &RepoId,
        id: &InviteId,
    ) -> Result<()> {
        actor.require(Permission::ManageUsers)?;
        self.ensure_repo_writable(repo).await?;
        let no_such = || PynError::InvalidInvite("there is no such invitation".into());
        match self.store.get_invite(id).await? {
            Some(invite) if &invite.repo == repo => {}
            _ => return Err(no_such()),
        }
        if self.store.revoke_invite(id, self.clock.now()).await? {
            self.record(
                repo,
                actor.into(),
                AuditAction::InviteRevoked,
                format!("invitation {id}"),
            )
            .await
        } else {
            Err(no_such())
        }
    }

    /// Links a public key to the actor's account. The title defaults to the key's own comment.
    pub async fn add_ssh_key(
        &self,
        actor: &Identity,
        title: Option<&str>,
        key: &str,
    ) -> Result<SshKeyRecord> {
        actor.require_account_grant(ACCOUNT_SSH_KEYS_WRITE)?;
        let parsed = ssh::parse(key)?;
        let derived = |text: &str| {
            let mut out = String::new();
            for c in text.chars().filter(|c| !c.is_control()) {
                if out.len() + c.len_utf8() > MAX_LABEL_BYTES {
                    break;
                }
                out.push(c);
            }
            out.trim().to_string()
        };
        let title = match title.map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => validate_label("key title", t)?,
            None => Some(derived(&parsed.comment))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| parsed.algorithm.clone()),
        };
        self.store
            .ensure_user(&actor.user, self.clock.now())
            .await?;
        let (id, _, _) = token::random_parts()?;
        let record = SshKeyRecord {
            id,
            user: actor.user.clone(),
            title,
            algorithm: parsed.algorithm,
            public_key: parsed.public_key,
            fingerprint: parsed.fingerprint,
            created_at: self.clock.now(),
            last_used_at: None,
        };
        if !self.store.add_ssh_key(record.clone()).await? {
            return Err(PynError::KeyInUse);
        }
        Ok(record)
    }

    /// Keys are account-wide: only their account and a server administrator reach them, never a repository role.
    async fn require_key_access(
        &self,
        actor: &Identity,
        target: &UserId,
        need: GrantNeed,
    ) -> Result<()> {
        match &actor.credential {
            Credential::Token(t)
                if !t.sign_in && t.owner == actor.user && actor.require_grant(need).is_ok() =>
            {
                if &actor.user == target {
                    Ok(())
                } else {
                    Err(PynError::ServerAdminRequired)
                }
            }
            _ => {
                actor.require_full_scope()?;
                if &actor.user == target || self.is_server_admin(actor).await? {
                    Ok(())
                } else {
                    Err(PynError::ServerAdminRequired)
                }
            }
        }
    }

    /// The actor's own keys; another user's only for a server administrator.
    pub async fn list_ssh_keys(
        &self,
        actor: &Identity,
        user: &UserId,
    ) -> Result<Vec<SshKeyRecord>> {
        self.require_key_access(actor, user, ACCOUNT_SSH_KEYS_READ)
            .await?;
        self.store.list_ssh_keys(user).await
    }

    pub async fn delete_ssh_key(&self, actor: &Identity, user: &UserId, id: &str) -> Result<()> {
        self.require_key_access(actor, user, ACCOUNT_SSH_KEYS_WRITE)
            .await?;
        if self.store.delete_ssh_key(user, id).await? {
            Ok(())
        } else {
            Err(PynError::KeyNotFound(id.to_string()))
        }
    }

    /// Who a presented key belongs to, with what they may do in `repo`. Used when a connection authenticates by key.
    pub async fn authenticate_ssh_key(
        &self,
        repo: &RepoId,
        fingerprint: &str,
    ) -> Result<Principal> {
        let record = self.store.find_ssh_key(fingerprint).await?.ok_or_else(|| {
            PynError::Unauthenticated("this key is not linked to an account".into())
        })?;
        self.require_active(&record.user).await?;
        self.store
            .touch_ssh_key(fingerprint, self.clock.now())
            .await?;
        self.principal(repo, &record.user).await
    }

    /// Gives an existing user a password without needing the old one, for the person running the server.
    /// Their sessions and sign-in tokens end.
    pub async fn set_password_for_operator(&self, user: &UserId, password: &str) -> Result<()> {
        account::validate_password(password)?;
        let hash = self.passwords.hash(password).await?;
        self.store.set_password_hash(user, &hash).await?;
        self.store
            .revoke_sign_in_tokens(user, self.clock.now())
            .await?;
        self.store.delete_sessions_of(user).await
    }

    /// Creates a server administrator and a token reaching every repository it belongs to, skipping setup.
    #[cfg(feature = "test-support")]
    pub async fn admin_for_tests(&self, user: &UserId) -> Result<String> {
        self.store.ensure_user(user, self.clock.now()).await?;
        self.store.set_admin(user, true).await?;
        let (_, full) = self
            .issue_token(
                user,
                IssuedToken {
                    name: "test",
                    description: None,
                    owner: user.clone(),
                    owner_id: None,
                    repo_access: RepoAccess::All,
                    repos: Vec::new(),
                    grants: TokenRecord::full_grants(),
                    expires_at: None,
                    sign_in: true,
                    agent: None,
                    started_by: None,
                },
            )
            .await?;
        Ok(full)
    }

    /// Mints a token of `owner` for `user` on `repos` from internal permissions, skipping every creation check.
    #[cfg(feature = "test-support")]
    pub async fn token_for_tests(
        &self,
        user: &UserId,
        owner: &UserId,
        permissions: impl IntoIterator<Item = Permission>,
        repos: Vec<RepoId>,
    ) -> Result<String> {
        let permissions: Vec<_> = permissions.into_iter().collect();
        self.store.ensure_user(owner, self.clock.now()).await?;
        let owner_id = self.store.account(owner).await?.map(|a| a.id);
        let (_, full) = self
            .issue_token(
                user,
                IssuedToken {
                    name: "test",
                    description: None,
                    owner: owner.clone(),
                    owner_id,
                    repo_access: if repos.is_empty() {
                        RepoAccess::All
                    } else {
                        RepoAccess::Selected
                    },
                    repos,
                    grants: crate::fixtures::grants_for(&permissions),
                    expires_at: None,
                    sign_in: false,
                    agent: None,
                    started_by: None,
                },
            )
            .await?;
        Ok(full)
    }

    /// Creates a plain account without a password, the way a registered person exists before getting a role.
    #[cfg(feature = "test-support")]
    pub async fn account_for_tests(&self, user: &UserId) -> Result<()> {
        self.store.ensure_user(user, self.clock.now()).await
    }

    /// A web session of `user` without a password: the cookie and its CSRF token.
    #[cfg(feature = "test-support")]
    pub async fn session_for_tests(&self, user: &UserId) -> Result<(String, String)> {
        let (record, cookie) = self.open_session(user.clone(), false).await?;
        Ok((cookie, record.csrf_token))
    }

    /// Makes the user the admin of a repository they just created.
    pub async fn add_creator(&self, repo: &RepoId, user: &UserId) -> Result<()> {
        self.store.ensure_user(user, self.clock.now()).await?;
        self.store.set_role(repo, user, Role::Admin).await?;
        let detail = format!("{user} added as admin (creator)");
        self.record(repo, user.into(), AuditAction::MemberAdded, detail)
            .await
    }

    /// The repositories where the user has a role: direct grants, team grants, every repository owned by an
    /// organization they own and those with a base role in an organization they belong to.
    pub async fn repos_of(&self, user: &UserId) -> Result<Vec<RepoId>> {
        let mut repos = self.store.repos_of(user).await?;
        repos.extend(self.store.team_repos_of(user).await?);
        if let Some(registry) = &self.registry {
            for (org, role) in self.store.orgs_of(user).await? {
                if role == OrgRole::Owner {
                    let owned = registry.list_repos(Some(&org)).await?;
                    repos.extend(owned.into_iter().map(|r| r.id));
                } else {
                    let based = self.store.org_base_roles(&org).await?;
                    repos.extend(based.into_iter().map(|(r, _)| r));
                }
            }
        }
        repos.sort();
        repos.dedup();
        Ok(repos)
    }

    /// The user's role in the repository, if any.
    pub async fn role_in(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        self.effective_role(repo, user).await
    }

    /// The caller's role in `repo`, absent for a repository the credential does not cover.
    pub async fn role_for(&self, repo: &RepoId, who: Option<&Identity>) -> Result<Option<Role>> {
        match who {
            Some(who) if self.covers(repo, who).await? => {
                self.effective_role(repo, &who.user).await
            }
            _ => Ok(None),
        }
    }

    /// Removes a deleted repository's memberships, role overrides and invitations. Its audit log stays.
    pub async fn forget_repo(&self, repo: &RepoId) -> Result<()> {
        self.store.delete_repo_access(repo).await
    }

    /// Whether the identity runs the server: the development identity, or an admin account behind a
    /// full-scope credential.
    pub async fn is_server_admin(&self, who: &Identity) -> Result<bool> {
        if matches!(who.credential, Credential::Unrestricted) {
            return Ok(true);
        }
        if !who.is_full_scope() {
            return Ok(false);
        }
        Ok(self
            .store
            .account(&who.user)
            .await?
            .is_some_and(|a| a.is_admin))
    }

    async fn require_server_admin(&self, who: &Identity) -> Result<()> {
        if self.is_server_admin(who).await? {
            Ok(())
        } else {
            Err(PynError::ServerAdminRequired)
        }
    }

    /// No scope lets a service credential act on a server administrator's account or namespace.
    fn refuse_service_on_admin(who: &Identity, account: &AccountRecord) -> Result<()> {
        match who.credential {
            Credential::Service(_) if account.is_admin => Err(PynError::ServerAdminRequired),
            _ => Ok(()),
        }
    }

    /// `refuse_service_on_admin` by name; an owner with no account passes.
    async fn refuse_service_on_admin_owner(&self, who: &Identity, owner: &UserId) -> Result<()> {
        match self.store.account(owner).await? {
            Some(account) => Self::refuse_service_on_admin(who, &account),
            None => Ok(()),
        }
    }

    /// Server administrators pass; a service credential passes only with `scope`.
    async fn require_admin_scope(&self, who: &Identity, scope: ServiceScope) -> Result<()> {
        match &who.credential {
            Credential::Service(c) if c.scopes.contains(&scope) => Ok(()),
            Credential::Service(_) => Err(PynError::ServiceScopeRequired(scope)),
            _ => self.require_server_admin(who).await,
        }
    }

    async fn record_server(
        &self,
        actor: Actor<'_>,
        action: AuditAction,
        detail: impl Into<AuditDetail>,
    ) -> Result<()> {
        self.record(AuditScope::Server, actor, action, detail).await
    }

    /// Accounts oldest first, optionally only those in `status`. Server administrators only.
    pub async fn list_accounts(
        &self,
        actor: &Identity,
        status: Option<AccountStatus>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>> {
        self.require_admin_scope(actor, ServiceScope::ManageAccounts)
            .await?;
        self.store.list_accounts(status, limit).await
    }

    /// `list_accounts`, each with the deletion scheduled for it.
    pub async fn list_accounts_with_deletions(
        &self,
        actor: &Identity,
        status: Option<AccountStatus>,
        limit: usize,
    ) -> Result<Vec<(AccountRecord, Option<AccountDeletion>)>> {
        let mut listed = Vec::new();
        for account in self.list_accounts(actor, status, limit).await? {
            let deletion = match account.disabled_at {
                Some(_) => self.store.account_deletion(&account.user).await?,
                None => None,
            };
            listed.push((account, deletion));
        }
        Ok(listed)
    }

    /// The recovery window, in days, an account's own deletion waits.
    pub fn deletion_window_days(&self) -> i64 {
        self.config.deletion_window_days
    }

    /// The effective account-deletion settings.
    pub async fn account_deletion_settings(&self, actor: &Identity) -> Result<(i64, i64)> {
        self.require_server_admin(actor).await?;
        Ok((
            self.config.deletion_window_days,
            self.config.disabled_retention_days,
        ))
    }

    async fn existing_account(&self, user: &UserId) -> Result<AccountRecord> {
        self.store
            .account(user)
            .await?
            .filter(|a| a.kind == AccountKind::User)
            .ok_or_else(|| PynError::UserNotFound(user.to_string()))
    }

    /// Lets a verified account that is waiting for approval in. Server administrators only.
    pub async fn approve_account(&self, actor: &Identity, user: &UserId) -> Result<AccountRecord> {
        self.require_admin_scope(actor, ServiceScope::ManageAccounts)
            .await?;
        let account = self.existing_account(user).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        if account.signup != SignupStage::PendingApproval {
            return Err(PynError::InvalidRequest(
                "that account is not waiting for approval".into(),
            ));
        }
        let approved = self.draft(DomainEvent::AccountApproved {
            user: user.clone(),
            user_id: account.id,
            actor: actor.user.clone(),
        })?;
        self.store
            .set_signup_with_events(user, SignupStage::Complete, &[approved])
            .await?;
        self.record_server(
            actor.into(),
            AuditAction::AccountApproved,
            format!("{user} approved"),
        )
        .await?;
        self.existing_account(user).await
    }

    /// Blocks the account from signing in and ends its sessions; its tokens and keys stop working too.
    /// Server administrators only, and never one's own account.
    pub async fn disable_account(
        &self,
        actor: &Identity,
        user: &UserId,
        reason: Option<&str>,
    ) -> Result<AccountRecord> {
        self.require_admin_scope(actor, ServiceScope::ManageAccounts)
            .await?;
        if &actor.user == user {
            return Err(PynError::InvalidRequest(
                "you cannot disable your own account".into(),
            ));
        }
        let account = self.existing_account(user).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        let reason = reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        let disabled = self.draft(DomainEvent::AccountDisabled {
            user: user.clone(),
            user_id: account.id,
            actor: actor.user.clone(),
            reason: reason.clone(),
        })?;
        match self
            .store
            .disable_account_with_events(
                user,
                self.clock.now(),
                reason.clone(),
                &[disabled],
                Some(&self.agent_release_event()),
            )
            .await?
        {
            AccountDisable::Disabled => {}
            AccountDisable::NoAccount => return Err(PynError::UserNotFound(user.to_string())),
            AccountDisable::LastAdmin => return Err(PynError::LastServerAdmin),
        }
        self.store.delete_sessions_of(user).await?;
        let detail = match &reason {
            Some(reason) => format!("{user} disabled: {reason}"),
            None => format!("{user} disabled"),
        };
        self.record_server(actor.into(), AuditAction::AccountDisabled, detail)
            .await?;
        self.existing_account(user).await
    }

    /// Lifts a disable. Server administrators only.
    pub async fn enable_account(&self, actor: &Identity, user: &UserId) -> Result<AccountRecord> {
        self.require_admin_scope(actor, ServiceScope::ManageAccounts)
            .await?;
        let account = self.existing_account(user).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        if account.disabled_at.is_none() {
            return Err(PynError::InvalidRequest(
                "that account is not disabled".into(),
            ));
        }
        let enabled = self.draft(DomainEvent::AccountEnabled {
            user: user.clone(),
            user_id: account.id,
            actor: actor.user.clone(),
        })?;
        self.store
            .set_disabled_with_events(user, None, &[enabled])
            .await?;
        self.store.clear_account_deletion(user).await?;
        self.record_server(
            actor.into(),
            AuditAction::AccountEnabled,
            format!("{user} enabled"),
        )
        .await?;
        self.existing_account(user).await
    }

    /// Makes an active account a server administrator. Server administrators only; granting again changes nothing.
    pub async fn grant_admin(&self, actor: &Identity, user: &UserId) -> Result<AccountRecord> {
        self.require_server_admin(actor).await?;
        let account = self.existing_account(user).await?;
        if account.is_admin {
            return Ok(account);
        }
        if account.status() != AccountStatus::Active {
            return Err(PynError::InvalidRequest(
                "only an active account can become an administrator".into(),
            ));
        }
        self.store.set_admin(user, true).await?;
        self.record_server(
            actor.into(),
            AuditAction::AdminGranted,
            format!("{user} made an administrator"),
        )
        .await?;
        self.existing_account(user).await
    }

    /// Removes the administrator flag, one's own included. The last active administrator cannot be removed.
    /// Server administrators only; revoking from a non-administrator changes nothing.
    pub async fn revoke_admin(&self, actor: &Identity, user: &UserId) -> Result<AccountRecord> {
        self.require_server_admin(actor).await?;
        self.existing_account(user).await?;
        match self.store.revoke_admin(user).await? {
            AdminRevoke::Revoked => {
                self.record_server(
                    actor.into(),
                    AuditAction::AdminRevoked,
                    format!("{user} no longer an administrator"),
                )
                .await?
            }
            AdminRevoke::NotAdmin => {}
            AdminRevoke::LastAdmin => return Err(PynError::LastServerAdmin),
        }
        self.existing_account(user).await
    }

    /// The server-wide audit log (account approvals and disables), newest first. Server administrators only.
    pub async fn server_audit(
        &self,
        actor: &Identity,
        query: &AuditQuery,
    ) -> Result<Vec<AuditEvent>> {
        self.require_server_admin(actor).await?;
        match &self.audit {
            Some(store) => crate::integrity::check_events(
                &AuditScope::Server,
                store.list(&AuditScope::Server, query).await?,
            ),
            None => Ok(Vec::new()),
        }
    }

    /// One step of checking the server log's hashes and links. Server administrators only.
    pub async fn verify_server_audit(
        &self,
        actor: &Identity,
        cursor: Option<&str>,
        budget: usize,
    ) -> Result<VerifyReport> {
        self.require_server_admin(actor).await?;
        self.limit_verify(actor).await?;
        self.verify_log(&AuditScope::Server, LogStart::Whole, cursor, budget)
            .await
    }

    async fn verify_log(
        &self,
        scope: &AuditScope,
        start: LogStart,
        cursor: Option<&str>,
        budget: usize,
    ) -> Result<VerifyReport> {
        match &self.audit {
            Some(store) => verify_log_step(&**store, scope, start, cursor, budget).await,
            None => Ok(VerifyReport {
                audit_events: Some(0),
                ..VerifyReport::default()
            }),
        }
    }

    /// Creates a service credential with `scopes`. Server administrators only; the secret is not stored and
    /// cannot be shown again.
    pub async fn create_service_credential(
        &self,
        actor: &Identity,
        name: &str,
        scopes: BTreeSet<ServiceScope>,
    ) -> Result<(ServiceCredentialRecord, String)> {
        self.create_service_credential_with(actor, name, scopes, ServiceCredentialLimits::default())
            .await
    }

    /// Like `create_service_credential`, with an optional expiry, source restriction and rate limit.
    pub async fn create_service_credential_with(
        &self,
        actor: &Identity,
        name: &str,
        scopes: BTreeSet<ServiceScope>,
        limits: ServiceCredentialLimits,
    ) -> Result<(ServiceCredentialRecord, String)> {
        self.create_service_credential_with_cookie(actor, None, name, scopes, limits)
            .await
    }

    /// Like `create_service_credential_with`, refused if the asking credential ends meanwhile.
    pub async fn create_service_credential_with_cookie(
        &self,
        actor: &Identity,
        cookie: Option<&str>,
        name: &str,
        scopes: BTreeSet<ServiceScope>,
        limits: ServiceCredentialLimits,
    ) -> Result<(ServiceCredentialRecord, String)> {
        self.require_server_admin(actor).await?;
        let name = service_credential::validate_name(name)?;
        if scopes.is_empty() {
            return Err(PynError::InvalidRequest(
                "a service credential needs at least one scope".into(),
            ));
        }
        let now = self.clock.now();
        if limits.expires_at.is_some_and(|t| t <= now) {
            return Err(PynError::InvalidRequest(
                "expires_at must be in the future".into(),
            ));
        }
        if limits
            .rate_limit_per_minute
            .is_some_and(|n| n == 0 || i32::try_from(n).is_err())
        {
            return Err(PynError::InvalidRequest(
                "rate_limit_per_minute must be a positive number".into(),
            ));
        }
        if limits.allowed_sources.len() > MAX_SERVICE_SOURCES {
            return Err(PynError::InvalidRequest(format!(
                "at most {MAX_SERVICE_SOURCES} allowed sources"
            )));
        }
        let allowed_sources = source_range::parse_all(&limits.allowed_sources)?;
        let (id, full, secret_hash) = service_credential::generate()?;
        let record = ServiceCredentialRecord {
            id,
            name: name.clone(),
            secret_hash,
            scopes,
            created_by: actor.user.clone(),
            created_at: now,
            revoked_at: None,
            last_used_at: None,
            last_used_from: None,
            expires_at: limits.expires_at,
            allowed_sources,
            rate_limit_per_minute: limits.rate_limit_per_minute,
        };
        let made = match Self::fresh_key(actor, cookie) {
            Some(key) => {
                self.store
                    .create_service_credential_from(record.clone(), &key)
                    .await?
            }
            None if self.store.create_service_credential(record.clone()).await? => {
                CredentialInsert::Created
            }
            None => CredentialInsert::NameTaken,
        };
        match made {
            CredentialInsert::Created => {}
            CredentialInsert::NameTaken => return Err(PynError::ServiceCredentialExists(name)),
            CredentialInsert::CreatorEnded => return Err(creator_ended()),
        }
        let mut detail = format!(
            "service credential {name} ({}): scopes [{}]",
            record.id,
            join(record.scopes.iter())
        );
        if !record.allowed_sources.is_empty() {
            detail.push_str(&format!(", from [{}]", record.allowed_sources.join(", ")));
        }
        if let Some(n) = record.rate_limit_per_minute {
            detail.push_str(&format!(", {n} requests per minute"));
        }
        let mut detail = AuditDetail::from(detail);
        if let Some(t) = record.expires_at {
            detail = detail.time("expires_at", t);
        }
        self.record_server(actor.into(), AuditAction::ServiceCredentialCreated, detail)
            .await?;
        Ok((record, full))
    }

    /// Writes the audit entry for a refused service-credential request. It names the credential, the reason and the
    /// address, never the secret; a failure to write is logged and does not change the refusal.
    pub async fn record_service_refusal(
        &self,
        credential: &ServiceCredentialRecord,
        reason: &str,
        source: Option<IpAddr>,
    ) {
        let from = source.map_or_else(|| "unknown address".to_string(), |ip| ip.to_string());
        let detail = format!(
            "service credential {} refused: {reason}, from {from}",
            credential.name
        );
        if let Err(e) = self
            .record_server(
                (&credential.actor()).into(),
                AuditAction::ServiceCredentialRefused,
                detail,
            )
            .await
        {
            tracing::warn!(error = %e, "could not record a refused service credential request");
        }
    }

    /// Every service credential, oldest first. Server administrators only.
    pub async fn list_service_credentials(
        &self,
        actor: &Identity,
    ) -> Result<Vec<ServiceCredentialRecord>> {
        self.require_server_admin(actor).await?;
        self.store.list_service_credentials().await
    }

    /// Revokes the named credential at once. Server administrators only.
    pub async fn revoke_service_credential(&self, actor: &Identity, name: &str) -> Result<()> {
        self.require_server_admin(actor).await?;
        let now = self.clock.now();
        if !self.store.revoke_service_credential(name, now).await? {
            return Err(PynError::ServiceCredentialNotFound(name.to_string()));
        }
        self.record_server(
            actor.into(),
            AuditAction::ServiceCredentialRevoked,
            format!("service credential {name} revoked"),
        )
        .await
    }
}
