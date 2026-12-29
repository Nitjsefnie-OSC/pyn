use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pyn_core::access::agent_name_key;
use pyn_core::two_factor::{
    ChallengeRecord, FactorRecord, FactorRemoval, NOTICE_SESSIONS_REVOKED, NoticeRecord,
    PasskeyRecord, TwoFactorPolicy,
};
use pyn_core::{
    AccessMode, AccessSessionEnd, AccessSessionReach, AccessSessionReason, AccessSessionRecord,
    AccessStore, AccountDeletion, AccountDisable, AccountEmail, AccountId, AccountKind,
    AccountPurge, AccountRecord, AccountStatus, AdminRevoke, AgentAccess, AgentReleaseBuilder,
    Announcement, AnnouncementEdit, AuditScope, Avatar, CommitEmailChange, CommitEmailChoice,
    CreationEffect, CreationRule, CreationScope, CreationSubject, CredentialInsert,
    DeletionSchedule, EmailAdd, EmailRemove, EventDraft, ExternalCreate, ExternalIdentity,
    GrantLevel, HashScheme, IdentityLink, IdentityUnlink, InvitationAccept, InvitationCreate,
    InvitationGrant, InviteId, InviteRecord, LAST_USED_RESOLUTION, Limits, LimitsChange,
    LimitsEvent, MaybeKnown, MemberCreation, MembershipEvent, NameReservation, NewAccount,
    NewAnnouncement, NewAuditEvent, NewExternalAccount, NewSecret, OVERFLOW_ROUTE, OidcFlow,
    OrgDeleteMark, OrgInvitation, OrgMemberChange, OrgProfile, OrgProfileFields, OrgRole,
    OrgSettings, OrgSettingsChange, OwnerProfile, Permission, Preferences, PreferencesUpdate,
    PrimaryChange, Profile, ProfileFields, ProfileVisibility, PynError, QueuedRemoval,
    RateLimitStore, RateState, ReachNote, RegistrationMode, Removal, RenameOutcome, RepoAccess,
    RepoId, RepoPolicy, Result, RevokeAll, Revoked, Role, RoleDefinitions, RoleFacts, RoleReplace,
    SESSION_IDLE, ServerInvitation, ServerSettings, ServiceCredentialRecord, SessionRecord,
    SignupStage, SocialFacts, SshKeyRecord, TeamId, TeamRecord, TokenId, TokenRecord,
    TokenResource, UserId, VerificationRecord, WatchLevel, WebhookSecret,
};
use pyn_core::{Notification, OutboxEvent, ResourceOwner, ResourceOwnerDelete, ResourceOwnerMove};
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Row};

use crate::agents::{Ended, hold_account_locks};
use crate::newer_values::known;
use crate::num::{column, column_i32, row_limit, stored};
use crate::schemes;
use crate::{PgMetadataStore, db, hold_repo};

/// Whether `key` (`session:<id hash>` or `token:<id>`) is a working credential of `user`. The row lock holds off
/// an end or a revoke until the transaction commits.
async fn credential_live(
    tx: &mut sqlx::PgConnection,
    key: &str,
    user: &UserId,
    now: DateTime<Utc>,
) -> Result<bool> {
    let live = match key.split_once(':') {
        Some(("session", id_hash)) => sqlx::query(
            "SELECT 1 FROM sessions WHERE id_hash = $1 AND user_id = $2
             AND expires_at > $3 AND last_used_at > $4 FOR UPDATE",
        )
        .bind(id_hash)
        .bind(user.as_str())
        .bind(now)
        .bind(now - SESSION_IDLE),
        Some(("token", id)) => sqlx::query(
            "SELECT 1 FROM tokens WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL
             AND (expires_at IS NULL OR expires_at > $3) FOR UPDATE",
        )
        .bind(id)
        .bind(user.as_str())
        .bind(now),
        _ => return Ok(false),
    };
    Ok(live.fetch_optional(tx).await.map_err(db)?.is_some())
}

/// `tokens.secret_hash` of an agent token, which a server of the previous release compares and never matches.
const AGENT_SECRET: &str = "agent";

/// Whether a working agent token of the account has the name of the agent token `new`. The advisory lock serializes the
/// creations of one account's agents until `tx` is done.
async fn agent_name_taken(tx: &mut sqlx::PgConnection, new: &TokenRecord) -> Result<bool> {
    if new.agent.is_none() {
        return Ok(false);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("pyn:agents:{}", new.user))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM tokens WHERE user_id = $1 AND agent_access IS NOT NULL AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > $2)",
    )
    .bind(new.user.as_str())
    .bind(new.created_at)
    .fetch_all(tx)
    .await
    .map_err(db)?;
    let key = agent_name_key(&new.name);
    Ok(names.iter().any(|n| agent_name_key(n) == key))
}

fn insert_token(
    token: &TokenRecord,
) -> Result<sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>> {
    Ok(sqlx::query(
            "INSERT INTO tokens (id, user_id, name, secret_hash, description, owner, repo_access, grants, repos, created_at, expires_at, revoked_at, last_used_at, sign_in, hash_scheme, agent_access, agent_secret_hash, owner_account_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
        )
        .bind(&token.id.0)
        .bind(token.user.as_str())
        .bind(&token.name)
        .bind(match token.agent {
            Some(_) => AGENT_SECRET,
            None => &token.secret_hash,
        })
        .bind(&token.description)
        .bind(token.owner.as_str())
        .bind(token.repo_access.as_str())
        .bind(grant_names(&token.grants))
        .bind(token.repos.iter().map(|r| r.as_str().to_string()).collect::<Vec<_>>())
        .bind(token.created_at)
        .bind(token.expires_at)
        .bind(token.revoked_at)
        .bind(token.last_used_at)
        .bind(token.sign_in)
        .bind(HashScheme::CURRENT.as_str())
        .bind(token.agent.map(AgentAccess::as_str))
        .bind(token.agent.map(|_| &token.secret_hash))
        .bind(token.owner_id.as_ref().map(AccountId::as_str)))
}

fn insert_service_credential(
    record: &ServiceCredentialRecord,
) -> Result<sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>> {
    Ok(sqlx::query(
            "INSERT INTO service_credentials (id, name, secret_hash, scopes, created_by, created_at, revoked_at, last_used_at,
                                          last_used_from, expires_at, allowed_sources, rate_limit_per_minute, hash_scheme)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) ON CONFLICT (name) DO NOTHING",
        )
        .bind(&record.id.0)
        .bind(&record.name)
        .bind(&record.secret_hash)
        .bind(
            record
                .scopes
                .iter()
                .map(|s| s.as_str().to_string())
                .collect::<Vec<_>>(),
        )
        .bind(record.created_by.as_str())
        .bind(record.created_at)
        .bind(record.revoked_at)
        .bind(record.last_used_at)
        .bind(&record.last_used_from)
        .bind(record.expires_at)
        .bind(&record.allowed_sources)
        .bind(
            record
                .rate_limit_per_minute
                .map(|n| column_i32(n, "rate limit"))
                .transpose()?,
        )
        .bind(HashScheme::CURRENT.as_str()))
}

fn permissions(names: Vec<String>) -> BTreeSet<Permission> {
    names
        .iter()
        .filter_map(|n| known("permission", n, "the role without it"))
        .collect()
}

/// Sets a role's stored permissions, noting any this release does not know.
fn define(definitions: &mut RoleDefinitions, role: Role, stored: Vec<String>) {
    let stored: BTreeSet<String> = stored.into_iter().collect();
    let total = stored.len();
    let held = permissions(stored.into_iter().collect());
    if held.len() < total {
        definitions.mark_unknown(role);
    }
    definitions.set(role, held);
}

/// A stored role; `None`, which gives no access, for one this release does not know.
fn role_from(stored: &str) -> Option<Role> {
    known("role", stored, "no access from it")
}

fn org_role_from(stored: &str) -> Option<OrgRole> {
    known("organization role", stored, "no access from it")
}

/// A role whose record is there, whether or not this release knows it.
fn stored_role(stored: String) -> MaybeKnown<Role> {
    role_from(&stored).map_or(MaybeKnown::Unknown, MaybeKnown::Known)
}

fn role_names() -> Vec<&'static str> {
    Role::ALL.map(Role::as_str).to_vec()
}

fn names(permissions: &BTreeSet<Permission>) -> Vec<String> {
    permissions.iter().map(|p| p.as_str().to_string()).collect()
}

fn grants(names: Vec<String>) -> BTreeMap<TokenResource, GrantLevel> {
    let without = "the token without that grant";
    names
        .iter()
        .filter_map(|n| {
            let (resource, level) = n.split_once(':').unwrap_or((n, ""));
            Some((
                known("token resource", resource, without)?,
                known("grant level", level, without)?,
            ))
        })
        .collect()
}

fn grant_names(grants: &BTreeMap<TokenResource, GrantLevel>) -> Vec<String> {
    grants
        .iter()
        .map(|(r, l)| format!("{}:{}", r.as_str(), l.as_str()))
        .collect()
}

fn identity_from(row: &PgRow) -> ExternalIdentity {
    ExternalIdentity {
        id: row.get("id"),
        user: UserId::new(row.get::<String, _>("user_id")),
        issuer: row.get("issuer"),
        subject: row.get("subject"),
        email: row.get("email"),
        created_at: row.get("created_at"),
        last_sign_in_at: row.get("last_sign_in_at"),
    }
}

fn insert_identity(
    i: &ExternalIdentity,
) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(
        "INSERT INTO external_identities (id, user_id, issuer, subject, email, created_at, last_sign_in_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (issuer, subject) DO NOTHING",
    )
    .bind(&i.id)
    .bind(i.user.as_str())
    .bind(&i.issuer)
    .bind(&i.subject)
    .bind(&i.email)
    .bind(i.created_at)
    .bind(i.last_sign_in_at)
}

/// The stored sign-up mode; closed when a newer release wrote one this release does not know.
fn registration_from(stored: String) -> RegistrationMode {
    known("registration mode", &stored, "closed").unwrap_or(RegistrationMode::Closed)
}

/// The stored access mode; private when a newer release wrote one this release does not know.
fn access_mode_from(stored: String) -> AccessMode {
    known("access mode", &stored, "private").unwrap_or(AccessMode::Private)
}

fn service_credential_from(row: &PgRow) -> Result<ServiceCredentialRecord> {
    schemes::check_hash_scheme(row)?;
    Ok(ServiceCredentialRecord {
        id: TokenId(row.get("id")),
        name: row.get("name"),
        secret_hash: row.get("secret_hash"),
        scopes: row
            .get::<Vec<String>, _>("scopes")
            .iter()
            .filter_map(|n| known("service credential scope", n, "the credential without it"))
            .collect(),
        created_by: UserId::new(row.get::<String, _>("created_by")),
        created_at: row.get("created_at"),
        revoked_at: row.get("revoked_at"),
        last_used_at: row.get("last_used_at"),
        last_used_from: row.get("last_used_from"),
        expires_at: row.get("expires_at"),
        allowed_sources: row.get("allowed_sources"),
        rate_limit_per_minute: row
            .get::<Option<i32>, _>("rate_limit_per_minute")
            .map(|n| stored(n, "rate_limit_per_minute"))
            .transpose()?,
    })
}

fn access_session_from(row: &PgRow) -> Result<AccessSessionRecord> {
    Ok(AccessSessionRecord {
        id: TokenId(row.get("id")),
        secret_hash: row.get("secret_hash"),
        admin_session: row.get("admin_session"),
        admin_id: AccountId::new(row.get::<String, _>("admin_id")),
        admin: UserId::new(row.get::<String, _>("admin")),
        account_id: AccountId::new(row.get::<String, _>("account_id")),
        user: UserId::new(row.get::<String, _>("username")),
        reason: AccessSessionReason::from_str(row.get("reason"))?,
        notes: row.get("notes"),
        started_at: row.get("started_at"),
        expires_at: row.get("expires_at"),
        ended_at: row.get("ended_at"),
        end: row
            .get::<Option<String>, _>("ended_how")
            .map(|h| AccessSessionEnd::from_str(&h))
            .transpose()?,
    })
}

fn invitation_with(row: &PgRow, role: OrgRole) -> OrgInvitation {
    OrgInvitation {
        org: UserId::new(row.get::<String, _>("org")),
        user: UserId::new(row.get::<String, _>("user_id")),
        role,
        invited_by: UserId::new(row.get::<String, _>("invited_by")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
    }
}

/// An open invitation; `None` for a role this release does not know, which cannot be accepted.
fn invitation_from(row: &PgRow) -> Option<OrgInvitation> {
    Some(invitation_with(row, org_role_from(row.get("role"))?))
}

/// A deleted invitation, which is still reported whatever its role.
fn removed_invitation(row: &PgRow) -> OrgInvitation {
    invitation_with(
        row,
        org_role_from(row.get("role")).unwrap_or(OrgRole::Member),
    )
}

/// Refuses with `OwnedOrgLimitReached` when `user` already owns `max_owned` organizations. The user's row is
/// locked first so concurrent grants of ownership to one user cannot both pass the count.
async fn check_owned_cap(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &UserId,
    max_owned: Option<u64>,
) -> Result<()> {
    let Some(limit) = max_owned else {
        return Ok(());
    };
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(user.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    let owned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM org_members WHERE user_id = $1 AND role = 'owner'",
    )
    .bind(user.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    if stored::<_, u64>(owned, "owned organizations")? >= limit {
        return Err(PynError::OwnedOrgLimitReached {
            user: user.to_string(),
            limit,
        });
    }
    Ok(())
}

/// Refuses with `MemberLimitReached` an invitation made at `now` when members plus open invitations of both kinds
/// reach `limit`. The caller holds the organization's row lock.
async fn check_free_seat(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &UserId,
    limit: u64,
    now: DateTime<Utc>,
) -> Result<()> {
    let (members, pending): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM org_members WHERE org = $1),
                (SELECT count(*) FROM org_invitations WHERE org = $1 AND expires_at > $2)
                + (SELECT count(*) FROM server_invitations
                   WHERE org = $1 AND org_account_id = (SELECT account_id FROM users WHERE id = $1)
                     AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $2)",
    )
    .bind(org.as_str())
    .bind(now)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let pending: u64 = stored(pending, "invitations")?;
    if stored::<_, u64>(members, "members")? + pending >= limit {
        return Err(PynError::MemberLimitReached {
            org: org.to_string(),
            limit,
            pending,
        });
    }
    Ok(())
}

/// Inserts the member, counting against `max_members` (and `max_owned` for an owner); false if they already belong.
async fn insert_member(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &UserId,
    user: &UserId,
    role: OrgRole,
    max_members: Option<u64>,
    max_owned: Option<u64>,
) -> Result<bool> {
    if let Some(limit) = max_members {
        // The organization row serializes concurrent adds so the count cannot go stale.
        sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
            .bind(org.as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(db)?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM org_members WHERE org = $1 AND user_id = $2)",
        )
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM org_members WHERE org = $1")
            .bind(org.as_str())
            .fetch_one(&mut **tx)
            .await
            .map_err(db)?;
        if !taken && stored::<_, u64>(count, "members")? >= limit {
            return Err(PynError::MemberLimitReached {
                org: org.to_string(),
                limit,
                pending: 0,
            });
        }
    }
    if role == OrgRole::Owner && max_owned.is_some() {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM org_members WHERE org = $1 AND user_id = $2)",
        )
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
        if !taken {
            check_owned_cap(tx, user, max_owned).await?;
        }
    }
    let added = sqlx::query(
        "INSERT INTO org_members (org, user_id, role) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(org.as_str())
    .bind(user.as_str())
    .bind(role.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(added.rows_affected() == 1)
}

fn limits_from(row: &PgRow) -> Result<Limits> {
    let get = |name: &str| {
        row.get::<Option<i64>, _>(name)
            .map(|n| stored(n, name))
            .transpose()
    };
    Ok(Limits {
        repositories: get("max_repositories")?,
        members: get("max_members")?,
        owned_orgs: get("max_owned_orgs")?,
        storage_bytes: get("max_storage_bytes")?,
    })
}

fn resource_owner_from(row: &PgRow) -> Result<ResourceOwner> {
    Ok(ResourceOwner {
        id: row.get("id"),
        name: row.get("name"),
        storage_bytes: row
            .get::<Option<i64>, _>("max_storage_bytes")
            .map(|n| stored(n, "max_storage_bytes"))
            .transpose()?,
        created_at: row.get("created_at"),
    })
}

/// Waits for capped writes of grouped owners in flight and holds new ones off until the transaction ends.
async fn lock_membership(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(crate::MEMBERSHIP_LOCK)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

const RESOURCE_OWNER_COLUMNS: &str = "id, name, max_storage_bytes, created_at";

fn team_from(row: &PgRow) -> TeamRecord {
    TeamRecord {
        id: TeamId::new(row.get::<String, _>("team_id")),
        org: UserId::new(row.get::<String, _>("org")),
        slug: row.get("slug"),
        name: row.get("name"),
        description: row.get("description"),
        created_at: row.get("created_at"),
    }
}

async fn drop_rules(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &UserId,
    kind: &str,
    subject: &str,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM org_repo_creation_rules WHERE org = $1 AND kind = $2 AND subject = $3",
    )
    .bind(org.as_str())
    .bind(kind)
    .bind(subject)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

fn fold_roles(roles: Vec<String>) -> Option<Role> {
    roles.iter().filter_map(|r| role_from(r)).max()
}

fn invite_from(row: &PgRow) -> Option<InviteRecord> {
    Some(InviteRecord {
        id: InviteId(row.get("id")),
        secret_hash: row.get("secret_hash"),
        repo: RepoId::new(row.get::<String, _>("repo")),
        role: role_from(row.get("role"))?,
        created_by: UserId::new(row.get::<String, _>("created_by")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        used_at: row.get("used_at"),
        used_by: row.get::<Option<String>, _>("used_by").map(UserId::new),
        revoked_at: row.get("revoked_at"),
    })
}

fn announcement_from(row: &PgRow) -> Announcement {
    Announcement {
        id: row.get("id"),
        title: row.get("title"),
        body: row.get("body"),
        link: row.get("link"),
        created_by: UserId::new(row.get::<String, _>("created_by")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
    }
}

const ANNOUNCEMENT_COLUMNS: &str = "id, title, body, link, created_by, created_at, expires_at";

fn server_invitation_from(row: &PgRow) -> Option<ServerInvitation> {
    let repo: Option<String> = row.get("repo");
    let org: Option<String> = row.get("org");
    let grant = match (repo, org) {
        (Some(repo), _) => Some(InvitationGrant::Repository {
            repo: RepoId::new(repo),
            role: role_from(row.get("repo_role"))?,
        }),
        (None, Some(org)) => Some(InvitationGrant::Organization {
            org: UserId::new(org),
            role: org_role_from(row.get("org_role"))?,
        }),
        (None, None) => None,
    };
    Some(ServerInvitation {
        id: InviteId(row.get("id")),
        secret_hash: row.get("secret_hash"),
        email: row.get("email"),
        grant,
        org_id: row
            .get::<Option<String>, _>("org_account_id")
            .map(AccountId::new),
        created_by: UserId::new(row.get::<String, _>("created_by")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        used_at: row.get("used_at"),
        used_by: row.get::<Option<String>, _>("used_by").map(UserId::new),
        revoked_at: row.get("revoked_at"),
    })
}

fn ssh_key_from(row: &PgRow) -> SshKeyRecord {
    SshKeyRecord {
        id: row.get("id"),
        user: UserId::new(row.get::<String, _>("user_id")),
        title: row.get("title"),
        algorithm: row.get("algorithm"),
        public_key: row.get("public_key"),
        fingerprint: row.get("fingerprint"),
        created_at: row.get("created_at"),
        last_used_at: row.get("last_used_at"),
    }
}

fn session_from(row: &PgRow) -> Result<SessionRecord> {
    schemes::check_hash_scheme(row)?;
    Ok(SessionRecord {
        id_hash: row.get("id_hash"),
        user: UserId::new(row.get::<String, _>("user_id")),
        csrf_token: row.get("csrf_token"),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        last_used_at: row.get("last_used_at"),
    })
}

pub(crate) fn account_from(row: &PgRow) -> Result<AccountRecord> {
    Ok(AccountRecord {
        id: AccountId::new(row.get::<String, _>("account_id")),
        user: UserId::new(row.get::<String, _>("id")),
        kind: AccountKind::from_str(row.get("kind"))?,
        email: row.get("email"),
        email_verified_at: row.get("email_verified_at"),
        signup: SignupStage::from_str(row.get("signup"))?,
        disabled_at: row.get("disabled_at"),
        disabled_reason: row.get("disabled_reason"),
        is_admin: row.get("is_admin"),
        created_at: row.get("created_at"),
        deleting_since: row.get("deleting_since"),
        frozen_at: row.get("frozen_at"),
        frozen_reason: row.get("frozen_reason"),
    })
}

fn deletion_from(row: &PgRow) -> AccountDeletion {
    AccountDeletion {
        user: UserId::new(row.get::<String, _>("user_id")),
        requested_by: UserId::new(row.get::<String, _>("requested_by")),
        by_owner: row.get("by_owner"),
        reason: row.get("reason"),
        scheduled_at: row.get("scheduled_at"),
        purge_at: row.get("purge_at"),
    }
}

impl PgMetadataStore {
    /// Queues the membership event `events` builds from the replaced role, in `tx`.
    async fn queue_membership(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        events: Option<MembershipEvent<'_>>,
        before: Option<String>,
    ) -> Result<()> {
        let Some(build) = events else {
            return Ok(());
        };
        let before = before.map(stored_role);
        match build(before)? {
            Some(draft) => self.queue_events(tx, &[draft]).await,
            None => Ok(()),
        }
    }
}

/// Disables the webhooks `user` created; they stay off until an administrator enables them.
async fn disable_webhooks_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &UserId,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "UPDATE webhook_subscriptions SET enabled = false, updated_at = $2
         WHERE created_by = $1 AND enabled AND repo_id IS NULL AND org_id IS NULL",
    )
    .bind(user.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Revokes the open server invitations `user` created and drops the organization invitations they sent.
async fn revoke_invitations_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &UserId,
    now: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "UPDATE server_invitations SET revoked_at = $2
         WHERE created_by = $1 AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(user.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    sqlx::query("DELETE FROM org_invitations WHERE invited_by = $1")
        .bind(user.as_str())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

fn reservation_from(row: &PgRow) -> NameReservation {
    NameReservation {
        name: row.get("name"),
        reserved_at: row.get("reserved_at"),
        until: row.get("reserved_until"),
    }
}

fn token_from(row: &PgRow) -> Result<TokenRecord> {
    schemes::check_hash_scheme(row)?;
    // An unknown value here narrows the token in a way this release cannot apply, so the token is refused.
    let refused = "a refused token";
    let mut unusable = false;
    let agent = row.get::<Option<String>, _>("agent_access").map(|a| {
        known("agent access", &a, refused).unwrap_or_else(|| {
            unusable = true;
            AgentAccess::Granted
        })
    });
    let repo_access = known("repository access", row.get("repo_access"), refused);
    unusable |= repo_access.is_none();
    Ok(TokenRecord {
        id: TokenId(row.get("id")),
        user: UserId::new(row.get::<String, _>("user_id")),
        name: row.get("name"),
        secret_hash: match agent {
            Some(_) => row.get("agent_secret_hash"),
            None => row.get("secret_hash"),
        },
        agent,
        description: row.get("description"),
        owner: UserId::new(row.get::<String, _>("owner")),
        owner_id: row
            .get::<Option<String>, _>("owner_account_id")
            .map(AccountId::new),
        repo_access: repo_access.unwrap_or(RepoAccess::Public),
        grants: grants(row.get("grants")),
        repos: row
            .get::<Vec<String>, _>("repos")
            .into_iter()
            .map(RepoId::new)
            .collect(),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
        revoked_at: row.get("revoked_at"),
        last_used_at: row.get("last_used_at"),
        sign_in: row.get("sign_in"),
        agents_blocked_by: Default::default(),
        unusable,
    })
}

impl PgMetadataStore {
    async fn update_limits(
        &self,
        owner: &UserId,
        change: LimitsChange,
        event: Option<LimitsEvent<'_>>,
    ) -> Result<Limits> {
        let big = |v: Option<Option<u64>>| v.flatten().map(|n| column(n, "limit")).transpose();
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query(
            "INSERT INTO owner_limits (owner, max_repositories, max_members, max_storage_bytes, max_owned_orgs)
             VALUES ($1, CASE WHEN $2::boolean THEN $3::bigint END, CASE WHEN $4::boolean THEN $5::bigint END, CASE WHEN $6::boolean THEN $7::bigint END, CASE WHEN $8::boolean THEN $9::bigint END)
             ON CONFLICT (owner) DO UPDATE SET
                 max_repositories = CASE WHEN $2::boolean THEN $3::bigint ELSE owner_limits.max_repositories END,
                 max_members = CASE WHEN $4::boolean THEN $5::bigint ELSE owner_limits.max_members END,
                 max_storage_bytes = CASE WHEN $6::boolean THEN $7::bigint ELSE owner_limits.max_storage_bytes END,
                 max_owned_orgs = CASE WHEN $8::boolean THEN $9::bigint ELSE owner_limits.max_owned_orgs END
             RETURNING max_repositories, max_members, max_storage_bytes, max_owned_orgs",
        )
        .bind(owner.as_str())
        .bind(change.repositories.is_some())
        .bind(big(change.repositories)?)
        .bind(change.members.is_some())
        .bind(big(change.members)?)
        .bind(change.storage_bytes.is_some())
        .bind(big(change.storage_bytes)?)
        .bind(change.owned_orgs.is_some())
        .bind(big(change.owned_orgs)?)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let limits = limits_from(&row)?;
        if let Some(event) = event {
            self.queue_events(&mut tx, &[event(&limits)?]).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(limits)
    }
}

/// The `kind`, `owner_id` and `repo_id` columns of a queued removal.
fn removal_key(removal: &Removal) -> (&'static str, &str, &str) {
    match removal {
        Removal::Repo(scope) => ("repo", scope.owner.as_str(), scope.repo.as_str()),
        Removal::Avatars(owner) => ("avatars", owner.as_str(), ""),
    }
}

impl PgMetadataStore {
    #[allow(
        clippy::too_many_arguments,
        reason = "the creation and its entry are one write"
    )]
    async fn insert_org(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
        entry: Option<&NewAuditEvent>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let created = sqlx::query(
            "INSERT INTO users (id, account_id, created_at, kind) VALUES ($1, $2, $3, 'org') ON CONFLICT (id) DO NOTHING",
        )
        .bind(org.as_str())
        .bind(id.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected()
            == 1;
        if !created {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO users (id, created_at) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
        )
        .bind(owner.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        check_owned_cap(&mut tx, owner, max_owned).await?;
        sqlx::query("INSERT INTO org_members (org, user_id, role) VALUES ($1, $2, 'owner')")
            .bind(org.as_str())
            .bind(owner.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if let Some(entry) = entry {
            let scope = AuditScope::Org(org.clone());
            crate::audit::append(&mut tx, &scope, vec![entry.clone()]).await?;
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }
}

#[async_trait]
impl AccessStore for PgMetadataStore {
    async fn ensure_user(&self, user: &UserId, now: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "INSERT INTO users (id, created_at) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
        )
        .bind(user.as_str())
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn set_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let before: Option<String> = sqlx::query_scalar(
            "SELECT role FROM memberships WHERE repo = $1 AND user_id = $2 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO memberships (repo, user_id, role) VALUES ($1, $2, $3)
             ON CONFLICT (repo, user_id) DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .bind(role.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_membership(&mut tx, events, before).await?;
        tx.commit().await.map_err(db)
    }

    async fn replace_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        member_of: Option<&UserId>,
        expected: Option<MaybeKnown<Role>>,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<RoleReplace> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        if let Some(org) = member_of
            && !hold_membership(&mut tx, org, user).await?
        {
            return Ok(RoleReplace::NotMember);
        }
        // An unknown role is matched as any this release cannot read, and reported as none it knows.
        let stored = match expected {
            Some(expected) => sqlx::query_scalar::<_, String>(
                "SELECT role FROM memberships WHERE repo = $1 AND user_id = $2 FOR UPDATE",
            )
            .bind(repo.as_str())
            .bind(user.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?
            .filter(|r| stored_role(r.clone()) == expected),
            None => None,
        };
        if expected.is_some() && stored.is_none() {
            return Ok(RoleReplace::Changed);
        }
        let query = match stored.as_deref() {
            Some(old) => sqlx::query(
                "UPDATE memberships SET role = $3 WHERE repo = $1 AND user_id = $2 AND role = $4",
            )
            .bind(repo.as_str())
            .bind(user.as_str())
            .bind(role.as_str())
            .bind(old),
            None => sqlx::query(
                "INSERT INTO memberships (repo, user_id, role) VALUES ($1, $2, $3)
                 ON CONFLICT (repo, user_id) DO NOTHING",
            )
            .bind(repo.as_str())
            .bind(user.as_str())
            .bind(role.as_str()),
        };
        if query.execute(&mut *tx).await.map_err(db)?.rows_affected() == 0 {
            return Ok(RoleReplace::Changed);
        }
        self.queue_membership(&mut tx, events, stored).await?;
        tx.commit().await.map_err(db)?;
        Ok(RoleReplace::Done)
    }

    async fn remove_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        expected: MaybeKnown<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let removed: Option<String> = sqlx::query_scalar(
            "DELETE FROM memberships WHERE repo = $1 AND user_id = $2
             AND CASE WHEN $3::text IS NULL THEN role <> ALL($4) ELSE role = $3 END
             RETURNING role",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .bind(match expected {
            MaybeKnown::Known(role) => Some(role.as_str()),
            MaybeKnown::Unknown => None,
        })
        .bind(role_names())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if removed.is_none() {
            return Ok(false);
        }
        self.queue_membership(&mut tx, events, removed).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn direct_role(&self, repo: &RepoId, user: &UserId) -> Result<Option<MaybeKnown<Role>>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM memberships WHERE repo = $1 AND user_id = $2")
                .bind(repo.as_str())
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.map(stored_role))
    }

    async fn role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM memberships WHERE repo = $1 AND user_id = $2")
                .bind(repo.as_str())
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.and_then(|r| role_from(&r)))
    }

    async fn members(&self, repo: &RepoId) -> Result<Vec<(UserId, Role)>> {
        let rows =
            sqlx::query("SELECT user_id, role FROM memberships WHERE repo = $1 ORDER BY user_id")
                .bind(repo.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    UserId::new(r.get::<String, _>("user_id")),
                    role_from(r.get("role"))?,
                ))
            })
            .collect())
    }

    async fn repos_of(&self, user: &UserId) -> Result<Vec<RepoId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT repo FROM memberships WHERE user_id = $1 AND role = ANY($2) ORDER BY repo",
        )
        .bind(user.as_str())
        .bind(role_names())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(RepoId::new).collect())
    }

    async fn role_facts(
        &self,
        user: &UserId,
        repos: &[(RepoId, UserId)],
    ) -> Result<Vec<RoleFacts>> {
        let ids: Vec<&str> = repos.iter().map(|(r, _)| r.as_str()).collect();
        let owners: Vec<&str> = repos.iter().map(|(_, o)| o.as_str()).collect();
        let rows = sqlx::query(
            "SELECT (SELECT role FROM memberships WHERE repo = t.repo AND user_id = $3) AS direct,
                    ARRAY(SELECT g.role FROM team_repo_roles g
                          JOIN team_members m ON m.org = g.org AND m.team = g.team
                          WHERE g.repo = t.repo AND m.user_id = $3) AS teams,
                    (SELECT role FROM org_members WHERE org = t.owner AND user_id = $3) AS org_role,
                    (SELECT role FROM repo_base_roles WHERE repo = t.repo) AS base
             FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS t(repo, owner, n)
             ORDER BY t.n",
        )
        .bind(&ids)
        .bind(&owners)
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let role = |r: Option<String>| r.and_then(|r| role_from(&r));
        Ok(rows
            .iter()
            .map(|row| RoleFacts {
                direct: role(row.get("direct")),
                team: fold_roles(row.get("teams")),
                org_role: row
                    .get::<Option<String>, _>("org_role")
                    .and_then(|r| org_role_from(&r)),
                base: role(row.get("base")),
            })
            .collect())
    }

    async fn role_definitions_many(&self, repos: &[RepoId]) -> Result<Vec<RoleDefinitions>> {
        let ids: Vec<&str> = repos.iter().map(RepoId::as_str).collect();
        let rows = sqlx::query(
            "SELECT repo, role, permissions FROM role_permissions WHERE repo = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut changed: BTreeMap<&str, RoleDefinitions> = BTreeMap::new();
        for row in &rows {
            let Some(role) = role_from(row.get("role")) else {
                continue;
            };
            let definitions = changed
                .entry(row.get("repo"))
                .or_insert_with(RoleDefinitions::defaults);
            define(definitions, role, row.get("permissions"));
        }
        Ok(ids
            .iter()
            .map(|id| {
                changed
                    .get(id)
                    .cloned()
                    .unwrap_or_else(RoleDefinitions::defaults)
            })
            .collect())
    }

    async fn social_facts(
        &self,
        repos: &[RepoId],
        viewer: Option<&UserId>,
    ) -> Result<Vec<SocialFacts>> {
        let ids: Vec<&str> = repos.iter().map(RepoId::as_str).collect();
        let rows = sqlx::query(
            "SELECT (SELECT count(*) FROM repo_stars WHERE repo = t.repo) AS stars,
                    EXISTS (SELECT 1 FROM repo_stars WHERE repo = t.repo AND user_id = $2) AS starred,
                    (SELECT level FROM repo_watches WHERE repo = t.repo AND user_id = $2) AS watch,
                    (SELECT count(*) FROM repo_watches
                     WHERE repo = t.repo AND level <> 'ignore') AS watchers
             FROM unnest($1::text[]) WITH ORDINALITY AS t(repo, n)
             ORDER BY t.n",
        )
        .bind(&ids)
        .bind(viewer.map(UserId::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|row| {
                Ok(SocialFacts {
                    stars: stored(row.get::<i64, _>("stars"), "stars")?,
                    starred: row.get("starred"),
                    watch: row
                        .get::<Option<String>, _>("watch")
                        .and_then(|l| known("watch level", &l, "no watch")),
                    watchers: stored(row.get::<i64, _>("watchers"), "watchers")?,
                })
            })
            .collect()
    }

    async fn add_star(&self, repo: &RepoId, user: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let done = sqlx::query(
            "INSERT INTO repo_stars (repo, user_id, created_at) VALUES ($1, $2, $3)
             ON CONFLICT (repo, user_id) DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn remove_star(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let done = sqlx::query("DELETE FROM repo_stars WHERE repo = $1 AND user_id = $2")
            .bind(repo.as_str())
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn has_star(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM repo_stars WHERE repo = $1 AND user_id = $2)",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    async fn star_count(&self, repo: &RepoId) -> Result<u64> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM repo_stars WHERE repo = $1")
            .bind(repo.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        stored(n, "stars")
    }

    async fn stars_of(&self, user: &UserId) -> Result<Vec<(RepoId, DateTime<Utc>)>> {
        let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT repo, created_at FROM repo_stars WHERE user_id = $1
             ORDER BY created_at DESC, repo",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|(r, at)| (RepoId::new(r), at))
            .collect())
    }

    async fn set_watch(
        &self,
        repo: &RepoId,
        user: &UserId,
        level: WatchLevel,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        sqlx::query(
            "INSERT INTO repo_watches (repo, user_id, level, updated_at) VALUES ($1, $2, $3, $4)
             ON CONFLICT (repo, user_id) DO UPDATE SET level = $3, updated_at = $4",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .bind(level.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn clear_watch(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let done = sqlx::query("DELETE FROM repo_watches WHERE repo = $1 AND user_id = $2")
            .bind(repo.as_str())
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn watch_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<WatchLevel>> {
        let level: Option<String> =
            sqlx::query_scalar("SELECT level FROM repo_watches WHERE repo = $1 AND user_id = $2")
                .bind(repo.as_str())
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(level.and_then(|l| known("watch level", &l, "no watch")))
    }

    async fn watcher_count(&self, repo: &RepoId) -> Result<u64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM repo_watches WHERE repo = $1 AND level <> 'ignore'",
        )
        .bind(repo.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(n, "watchers")
    }

    async fn watches_of(&self, user: &UserId) -> Result<Vec<(RepoId, WatchLevel, DateTime<Utc>)>> {
        let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT repo, level, updated_at FROM repo_watches WHERE user_id = $1
             ORDER BY updated_at DESC, repo",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .filter_map(|(r, l, at)| {
                Some((RepoId::new(r), known("watch level", &l, "no watch")?, at))
            })
            .collect())
    }

    async fn notifications_of(
        &self,
        user: &UserId,
        after: i64,
        limit: u32,
    ) -> Result<Vec<Notification>> {
        let rows = sqlx::query(
            "SELECT n.id, n.repo, e.id AS event_id, e.event_type, e.payload::text AS payload, e.created_at
             FROM watch_notifications n JOIN webhook_events e ON e.id = n.event_id
             WHERE n.user_id = $1 AND n.id > $2 ORDER BY n.id LIMIT $3",
        )
        .bind(user.as_str())
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|row| Notification {
                id: row.get("id"),
                user: user.clone(),
                repo: RepoId::new(row.get::<String, _>("repo")),
                event: OutboxEvent {
                    id: row.get("event_id"),
                    event_type: row.get("event_type"),
                    payload: row.get("payload"),
                    created_at: row.get("created_at"),
                },
            })
            .collect())
    }

    async fn delete_repo_access(&self, repo: &RepoId) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        for stmt in [
            "DELETE FROM watch_notifications WHERE repo = $1",
            "DELETE FROM repo_watches WHERE repo = $1",
            "DELETE FROM repo_stars WHERE repo = $1",
            "DELETE FROM memberships WHERE repo = $1",
            "DELETE FROM team_repo_roles WHERE repo = $1",
            "DELETE FROM repo_base_roles WHERE repo = $1",
            "DELETE FROM role_permissions WHERE repo = $1",
            "DELETE FROM invites WHERE repo = $1",
        ] {
            sqlx::query(stmt)
                .bind(repo.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)
    }

    async fn role_definitions(&self, repo: &RepoId) -> Result<RoleDefinitions> {
        let rows = sqlx::query("SELECT role, permissions FROM role_permissions WHERE repo = $1")
            .bind(repo.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        let mut defs = RoleDefinitions::defaults();
        for row in rows {
            if let Some(role) = role_from(row.get("role")) {
                define(&mut defs, role, row.get("permissions"));
            }
        }
        Ok(defs)
    }

    async fn set_role_permissions_with_events(
        &self,
        repo: &RepoId,
        role: Role,
        expected: &BTreeSet<Permission>,
        granted: BTreeSet<Permission>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        // A role with no row grants its default; the row is rolled back if the comparison fails.
        sqlx::query(
            "INSERT INTO role_permissions (repo, role, permissions) VALUES ($1, $2, $3)
             ON CONFLICT (repo, role) DO NOTHING",
        )
        .bind(repo.as_str())
        .bind(role.as_str())
        .bind(names(RoleDefinitions::defaults().get(role)))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // Permissions this release does not know are neither compared nor dropped.
        let done = sqlx::query(
            "UPDATE role_permissions
             SET permissions = $3 || ARRAY(SELECT p FROM unnest(permissions) AS p WHERE p <> ALL($5))
             WHERE repo = $1 AND role = $2 AND permissions @> $4
               AND permissions <@ ($4 || ARRAY(SELECT p FROM unnest(permissions) AS p WHERE p <> ALL($5)))",
        )
        .bind(repo.as_str())
        .bind(role.as_str())
        .bind(names(&granted))
        .bind(names(expected))
        .bind(names(&Permission::ALL.into()))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        self.queue_membership(&mut tx, events, None).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn create_user_with_events(
        &self,
        user: &UserId,
        id: &AccountId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query(
            "INSERT INTO users (id, account_id, created_at) VALUES ($1, $2, $3) ON CONFLICT (id) DO NOTHING",
        )
        .bind(user.as_str())
        .bind(id.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn user_exists(&self, user: &UserId) -> Result<bool> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
            .bind(user.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(db)
    }

    async fn create_org_with_events(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
    ) -> Result<bool> {
        self.insert_org(org, id, owner, now, max_owned, events, None)
            .await
    }

    async fn create_org_logged(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
        entry: &NewAuditEvent,
    ) -> Result<Option<bool>> {
        let created = self
            .insert_org(org, id, owner, now, max_owned, events, Some(entry))
            .await?;
        Ok(created.then_some(true))
    }

    async fn org_role(&self, org: &UserId, user: &UserId) -> Result<Option<OrgRole>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM org_members WHERE org = $1 AND user_id = $2")
                .bind(org.as_str())
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.and_then(|r| org_role_from(&r)))
    }

    async fn orgs_of(&self, user: &UserId) -> Result<Vec<(UserId, OrgRole)>> {
        let rows = sqlx::query("SELECT org, role FROM org_members WHERE user_id = $1 ORDER BY org")
            .bind(user.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(db)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    UserId::new(r.get::<String, _>("org")),
                    org_role_from(r.get("role"))?,
                ))
            })
            .collect())
    }

    async fn delete_org_with_events(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let deleted = sqlx::query("DELETE FROM users WHERE id = $1 AND kind = 'org'")
            .bind(org.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if deleted.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, $2) WHERE owner = $1 AND user_id <> owner",
        )
        .bind(org.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn mark_org_deleting(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Result<OrgDeleteMark> {
        let marked = sqlx::query(
            "UPDATE users SET deleting_since = $2 WHERE id = $1 AND kind = 'org' AND (deleting_since IS NULL OR deleting_since <= $3)",
        )
        .bind(org.as_str())
        .bind(now)
        .bind(stale_before)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        if marked.rows_affected() == 1 {
            return Ok(OrgDeleteMark::Set);
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND kind = 'org')",
        )
        .bind(org.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok(if exists {
            OrgDeleteMark::Held
        } else {
            OrgDeleteMark::NotFound
        })
    }

    async fn clear_org_deleting(&self, org: &UserId) -> Result<()> {
        sqlx::query("UPDATE users SET deleting_since = NULL WHERE id = $1")
            .bind(org.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn base_role(&self, repo: &RepoId) -> Result<Option<Role>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM repo_base_roles WHERE repo = $1")
                .bind(repo.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.and_then(|r| role_from(&r)))
    }

    async fn stored_base_role(&self, repo: &RepoId) -> Result<Option<MaybeKnown<Role>>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM repo_base_roles WHERE repo = $1")
                .bind(repo.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.map(stored_role))
    }

    async fn set_base_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        role: Option<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let old: Option<String> =
            sqlx::query_scalar("SELECT role FROM repo_base_roles WHERE repo = $1 FOR UPDATE")
                .bind(repo.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        match role {
            Some(role) => sqlx::query(
                "INSERT INTO repo_base_roles (repo, org, role) VALUES ($1, $2, $3)
                 ON CONFLICT (repo) DO UPDATE SET org = EXCLUDED.org, role = EXCLUDED.role",
            )
            .bind(repo.as_str())
            .bind(org.as_str())
            .bind(role.as_str()),
            None => sqlx::query("DELETE FROM repo_base_roles WHERE repo = $1").bind(repo.as_str()),
        }
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_membership(&mut tx, events, old.clone()).await?;
        tx.commit().await.map_err(db)?;
        Ok(old.map(stored_role))
    }

    async fn org_base_roles(&self, org: &UserId) -> Result<Vec<(RepoId, Role)>> {
        let rows =
            sqlx::query("SELECT repo, role FROM repo_base_roles WHERE org = $1 ORDER BY repo")
                .bind(org.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    RepoId::new(r.get::<String, _>("repo")),
                    role_from(r.get("role"))?,
                ))
            })
            .collect())
    }

    async fn org_settings(&self, org: &UserId) -> Result<OrgSettings> {
        let row = sqlx::query(
            "SELECT exclusive_read_only, base_role, agent_tokens FROM org_settings WHERE org = $1",
        )
        .bind(org.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(org_settings_row).unwrap_or_default())
    }

    async fn set_org_settings(
        &self,
        org: &UserId,
        change: OrgSettingsChange,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<(OrgSettings, OrgSettings)> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Held against every agent write in the organization's repositories, which share-lock this row first.
        sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
            .bind(org.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let old = sqlx::query(
            "SELECT exclusive_read_only, base_role, agent_tokens FROM org_settings WHERE org = $1 FOR UPDATE",
        )
        .bind(org.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let old = old.as_ref().map(org_settings_row).unwrap_or_default();
        let settings = change.applied(old);
        sqlx::query(
            "INSERT INTO org_settings (org, exclusive_read_only, base_role, agent_tokens) VALUES ($1, $2, $3, $4)
             ON CONFLICT (org) DO UPDATE SET exclusive_read_only = EXCLUDED.exclusive_read_only,
                                             base_role = COALESCE(EXCLUDED.base_role,
                                                 CASE WHEN org_settings.base_role <> ALL($5) THEN org_settings.base_role END),
                                             agent_tokens = EXCLUDED.agent_tokens",
        )
        .bind(org.as_str())
        .bind(settings.exclusive_read_only)
        .bind(settings.base_role.map(Role::as_str))
        .bind(settings.agent_tokens)
        .bind(Role::ALL.map(Role::as_str).to_vec())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if !settings.agent_tokens {
            self.release_agent_locks(&mut tx, Ended::Org(org), now, agents)
                .await?;
        }
        tx.commit().await.map_err(db)?;
        Ok((old, settings))
    }

    async fn orgs_blocking_agents(&self) -> Result<Vec<UserId>> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT org FROM org_settings WHERE NOT agent_tokens ORDER BY org")
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows.into_iter().map(UserId::new).collect())
    }

    async fn repo_policy(&self, org: &UserId) -> Result<RepoPolicy> {
        let base: Option<String> =
            sqlx::query_scalar("SELECT member_creation FROM org_repo_policy WHERE org = $1")
                .bind(org.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        let rows = sqlx::query(
            "SELECT kind, subject, effect, scope FROM org_repo_creation_rules
             WHERE org = $1 ORDER BY kind, subject, effect",
        )
        .bind(org.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(policy_from(base, &rows))
    }

    async fn set_member_creation(
        &self,
        org: &UserId,
        base: MemberCreation,
    ) -> Result<MemberCreation> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let old: Option<String> = sqlx::query_scalar(
            "SELECT member_creation FROM org_repo_policy WHERE org = $1 FOR UPDATE",
        )
        .bind(org.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO org_repo_policy (org, member_creation) VALUES ($1, $2)
             ON CONFLICT (org) DO UPDATE SET member_creation = EXCLUDED.member_creation",
        )
        .bind(org.as_str())
        .bind(base.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(old.map_or(MemberCreation::None, |o| member_creation_from(&o)))
    }

    async fn set_creation_rule(&self, org: &UserId, rule: &CreationRule) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let subject = rule.subject.name();
        let present: Option<i32> = match &rule.subject {
            CreationSubject::Team(slug) => {
                sqlx::query_scalar("SELECT 1 FROM teams WHERE org = $1 AND slug = $2 FOR SHARE")
                    .bind(org.as_str())
                    .bind(slug)
                    .fetch_optional(&mut *tx)
                    .await
            }
            CreationSubject::User(user) => {
                sqlx::query_scalar(
                    "SELECT 1 FROM org_members WHERE org = $1 AND user_id = $2 FOR SHARE",
                )
                .bind(org.as_str())
                .bind(user.as_str())
                .fetch_optional(&mut *tx)
                .await
            }
            CreationSubject::Role(_) => Ok(Some(1)),
        }
        .map_err(db)?;
        if present.is_none() {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO org_repo_creation_rules (org, kind, subject, effect, scope)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (org, kind, subject, effect) DO UPDATE SET scope = EXCLUDED.scope",
        )
        .bind(org.as_str())
        .bind(rule.subject.kind().as_str())
        .bind(subject)
        .bind(rule.effect.as_str())
        .bind(rule.scope.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn remove_creation_rule(
        &self,
        org: &UserId,
        subject: &CreationSubject,
        effect: CreationEffect,
    ) -> Result<Option<CreationScope>> {
        let old: Option<String> = sqlx::query_scalar(
            "DELETE FROM org_repo_creation_rules
             WHERE org = $1 AND kind = $2 AND subject = $3 AND effect = $4 RETURNING scope",
        )
        .bind(org.as_str())
        .bind(subject.kind().as_str())
        .bind(subject.name())
        .bind(effect.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(old.map(|s| {
            known("creation scope", &s, "both visibilities").unwrap_or(CreationScope::Both)
        }))
    }

    async fn set_password_hash(&self, user: &UserId, hash: &str) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Same lock order as complete_password_reset: reset rows before the user row.
        sqlx::query("DELETE FROM password_resets WHERE user_id = $1")
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(hash)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    async fn replace_password_hash(
        &self,
        user: &UserId,
        expected: &str,
        new: &str,
    ) -> Result<bool> {
        let done =
            sqlx::query("UPDATE users SET password_hash = $3 WHERE id = $1 AND password_hash = $2")
                .bind(user.as_str())
                .bind(expected)
                .bind(new)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn profile(&self, user: &UserId) -> Result<Profile> {
        self.profile_row(user).await
    }

    async fn save_profile(
        &self,
        user: &UserId,
        fields: &ProfileFields,
        visibility: Option<&ProfileVisibility>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_profile(user, fields, visibility, now).await
    }

    async fn org_profile(&self, org: &UserId) -> Result<OrgProfile> {
        self.org_profile_row(org).await
    }

    async fn owner_profiles(
        &self,
        owners: &[UserId],
    ) -> Result<Vec<Option<(AccountRecord, OwnerProfile)>>> {
        self.owner_profile_rows(owners).await
    }

    async fn set_org_fields(
        &self,
        org: &UserId,
        fields: &OrgProfileFields,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_org_fields(org, fields, now).await
    }

    async fn set_org_avatar(
        &self,
        org: &UserId,
        avatar: Option<&Avatar>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_org_avatar(org, avatar, now).await
    }

    async fn queue_removal(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()> {
        let (kind, owner, repo) = removal_key(removal);
        sqlx::query(
            "INSERT INTO pending_removals (kind, owner_id, repo_id, queued_at) VALUES ($1, $2, $3, $4)
             ON CONFLICT (kind, owner_id, repo_id) DO UPDATE SET queued_at = $4, attempted_at = NULL",
        )
        .bind(kind)
        .bind(owner)
        .bind(repo)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn pending_removals(&self, limit: usize) -> Result<Vec<QueuedRemoval>> {
        let rows = sqlx::query_as::<_, (String, String, String, DateTime<Utc>)>(
            "SELECT kind, owner_id, repo_id, queued_at FROM pending_removals
             ORDER BY attempted_at NULLS FIRST, queued_at LIMIT $1",
        )
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .into_iter()
            .map(|(kind, owner, repo, queued_at)| {
                let owner = pyn_core::AccountId::new(owner);
                let removal = if kind == "repo" {
                    Removal::Repo(pyn_core::RepoScope::new(owner, pyn_core::RepoId::new(repo)))
                } else {
                    Removal::Avatars(owner)
                };
                QueuedRemoval { removal, queued_at }
            })
            .collect())
    }

    async fn removal_attempted(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()> {
        let (kind, owner, repo) = removal_key(removal);
        sqlx::query(
            "UPDATE pending_removals SET attempted_at = $4
             WHERE kind = $1 AND owner_id = $2 AND repo_id = $3",
        )
        .bind(kind)
        .bind(owner)
        .bind(repo)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn removal_queued_at(&self, removal: &Removal) -> Result<Option<DateTime<Utc>>> {
        let (kind, owner, repo) = removal_key(removal);
        sqlx::query_scalar(
            "SELECT queued_at FROM pending_removals
             WHERE kind = $1 AND owner_id = $2 AND repo_id = $3",
        )
        .bind(kind)
        .bind(owner)
        .bind(repo)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }

    async fn account_avatar(&self, id: &pyn_core::AccountId) -> Result<Option<pyn_core::ObjectId>> {
        let hex: Option<Option<String>> = sqlx::query_scalar(
            "SELECT CASE WHEN u.kind = 'org' THEN o.avatar_content ELSE p.avatar_content END
               FROM users u
               LEFT JOIN account_profiles p ON p.user_id = u.id
               LEFT JOIN org_profiles o ON o.org_id = u.id
              WHERE u.account_id = $1",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        hex.flatten()
            .map(|hex| crate::object_id(&hex, "an avatar"))
            .transpose()
    }

    async fn finish_removal(&self, removal: &Removal, queued_at: DateTime<Utc>) -> Result<()> {
        let (kind, owner, repo) = removal_key(removal);
        sqlx::query(
            "DELETE FROM pending_removals
             WHERE kind = $1 AND owner_id = $2 AND repo_id = $3 AND queued_at = $4",
        )
        .bind(kind)
        .bind(owner)
        .bind(repo)
        .bind(queued_at)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    fn avatar_objects(
        &self,
    ) -> futures_util::stream::BoxStream<'_, Result<(pyn_core::AccountId, pyn_core::ObjectId)>>
    {
        use futures_util::TryStreamExt as _;
        Box::pin(
            sqlx::query_as::<_, (String, String)>(
                "SELECT u.account_id, p.avatar_content FROM account_profiles p
                   JOIN users u ON u.id = p.user_id WHERE p.avatar_content IS NOT NULL
                 UNION SELECT u.account_id, p.avatar_content FROM org_profiles p
                   JOIN users u ON u.id = p.org_id WHERE p.avatar_content IS NOT NULL",
            )
            .fetch(&self.pool)
            .map_err(db)
            .and_then(|(account, hex)| {
                futures_util::future::ready(
                    crate::object_id(&hex, "an avatar")
                        .map(|id| (pyn_core::AccountId::new(account), id)),
                )
            }),
        )
    }

    async fn set_avatar(
        &self,
        user: &UserId,
        avatar: Option<&Avatar>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_avatar(user, avatar, now).await
    }

    async fn search_people(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<UserId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT u.id FROM users u LEFT JOIN account_profiles p ON p.user_id = u.id
             WHERE u.kind = 'user' AND u.disabled_at IS NULL AND u.signup = 'active'
               AND NOT EXISTS (SELECT 1 FROM account_deletions d WHERE d.user_id = u.id)
               AND ($1::text IS NULL OR u.id COLLATE \"C\" > $1)
               AND ($2::text IS NULL OR strpos(lower(u.id), $2) > 0
                    OR (COALESCE(p.show_display_name, true) AND strpos(lower(COALESCE(p.display_name, '')), $2) > 0))
             ORDER BY u.id COLLATE \"C\" LIMIT $3",
        )
        .bind(after.map(UserId::as_str))
        .bind(query)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(UserId::new).collect())
    }

    async fn password_hash(&self, user: &UserId) -> Result<Option<String>> {
        let hash: Option<Option<String>> =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(hash.flatten())
    }

    async fn create_invite(&self, invite: InviteRecord, cap: Option<u64>) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, &invite.repo).await?;
        if let Some(cap) = cap {
            // Serializes one creator's invitations, so two requests cannot both take the last place.
            sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
                .bind(invite.created_by.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            let held: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM invites WHERE created_by = $1
                  AND (used_at IS NOT NULL OR (revoked_at IS NULL AND expires_at > $2))",
            )
            .bind(invite.created_by.as_str())
            .bind(invite.created_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if u64::try_from(held).unwrap_or(u64::MAX) >= cap {
                return Ok(false);
            }
        }
        sqlx::query(
            "INSERT INTO invites (id, secret_hash, repo, role, created_by, created_at, expires_at, used_at, used_by, revoked_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&invite.id.0)
        .bind(&invite.secret_hash)
        .bind(invite.repo.as_str())
        .bind(invite.role.as_str())
        .bind(invite.created_by.as_str())
        .bind(invite.created_at)
        .bind(invite.expires_at)
        .bind(invite.used_at)
        .bind(invite.used_by.as_ref().map(UserId::as_str))
        .bind(invite.revoked_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn get_invite(&self, id: &InviteId) -> Result<Option<InviteRecord>> {
        let row = sqlx::query(
            "SELECT id, secret_hash, repo, role, created_by, created_at, expires_at, used_at, used_by, revoked_at
             FROM invites WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().and_then(invite_from))
    }

    async fn list_invites(&self, repo: &RepoId) -> Result<Vec<InviteRecord>> {
        let rows = sqlx::query(
            "SELECT id, secret_hash, repo, role, created_by, created_at, expires_at, used_at, used_by, revoked_at
             FROM invites WHERE repo = $1 ORDER BY created_at DESC, id",
        )
        .bind(repo.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().filter_map(invite_from).collect())
    }

    async fn revoke_invite(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool> {
        let done =
            sqlx::query("UPDATE invites SET revoked_at = COALESCE(revoked_at, $2) WHERE id = $1")
                .bind(&id.0)
                .bind(now)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn use_invite(&self, id: &InviteId, user: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE invites SET used_at = $3, used_by = $2
             WHERE id = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $3",
        )
        .bind(&id.0)
        .bind(user.as_str())
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn create_server_invitation(
        &self,
        invitation: ServerInvitation,
        max_members: Option<u64>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if let (Some(InvitationGrant::Organization { org, .. }), Some(limit)) =
            (&invitation.grant, max_members)
        {
            // Same lock as `insert_member` and `create_org_invitation`, so the count and the insert are one step.
            sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(org.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
            check_free_seat(&mut tx, org, limit, invitation.created_at).await?;
        }
        let (repo, repo_role, org, org_role) = match &invitation.grant {
            Some(InvitationGrant::Repository { repo, role }) => {
                (Some(repo.as_str()), Some(role.as_str()), None, None)
            }
            Some(InvitationGrant::Organization { org, role }) => {
                (None, None, Some(org.as_str()), Some(role.as_str()))
            }
            None => (None, None, None, None),
        };
        sqlx::query(
            "INSERT INTO server_invitations (id, secret_hash, email, repo, repo_role, org, org_role, created_by, created_at, expires_at, used_at, used_by, revoked_at, org_account_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(&invitation.id.0)
        .bind(&invitation.secret_hash)
        .bind(&invitation.email)
        .bind(repo)
        .bind(repo_role)
        .bind(org)
        .bind(org_role)
        .bind(invitation.created_by.as_str())
        .bind(invitation.created_at)
        .bind(invitation.expires_at)
        .bind(invitation.used_at)
        .bind(invitation.used_by.as_ref().map(UserId::as_str))
        .bind(invitation.revoked_at)
        .bind(invitation.org_id.as_ref().map(AccountId::as_str))
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn get_server_invitation(&self, id: &InviteId) -> Result<Option<ServerInvitation>> {
        let row = sqlx::query(
            "SELECT id, secret_hash, email, repo, repo_role, org, org_role, created_by, created_at, expires_at, used_at, used_by, revoked_at, org_account_id
             FROM server_invitations WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().and_then(server_invitation_from))
    }

    async fn list_server_invitations(&self) -> Result<Vec<ServerInvitation>> {
        let rows = sqlx::query(
            "SELECT id, secret_hash, email, repo, repo_role, org, org_role, created_by, created_at, expires_at, used_at, used_by, revoked_at, org_account_id
             FROM server_invitations ORDER BY created_at DESC, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().filter_map(server_invitation_from).collect())
    }

    async fn revoke_server_invitation(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE server_invitations SET revoked_at = COALESCE(revoked_at, $2) WHERE id = $1",
        )
        .bind(&id.0)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn use_server_invitation(
        &self,
        id: &InviteId,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE server_invitations SET used_at = $3, used_by = $2
             WHERE id = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $3",
        )
        .bind(&id.0)
        .bind(user.as_str())
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn create_announcement(&self, new: NewAnnouncement) -> Result<Announcement> {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO announcements (title, body, link, created_by, created_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
        )
        .bind(&new.title)
        .bind(&new.body)
        .bind(&new.link)
        .bind(new.created_by.as_str())
        .bind(new.created_at)
        .bind(new.expires_at)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok(Announcement {
            id,
            title: new.title,
            body: new.body,
            link: new.link,
            created_by: new.created_by,
            created_at: new.created_at,
            expires_at: new.expires_at,
        })
    }

    async fn list_announcements(
        &self,
        before: Option<i64>,
        limit: usize,
        live_at: Option<DateTime<Utc>>,
    ) -> Result<Vec<Announcement>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ANNOUNCEMENT_COLUMNS} FROM announcements
             WHERE ($1::bigint IS NULL OR id < $1)
               AND ($3::timestamptz IS NULL OR expires_at IS NULL OR expires_at > $3)
             ORDER BY id DESC LIMIT $2"
        )))
        .bind(before)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(live_at)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(announcement_from).collect())
    }

    async fn announcement(&self, id: i64) -> Result<Option<Announcement>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {ANNOUNCEMENT_COLUMNS} FROM announcements WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(announcement_from))
    }

    async fn update_announcement(
        &self,
        id: i64,
        edit: &AnnouncementEdit,
    ) -> Result<Option<Announcement>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE announcements SET
                 title = COALESCE($2, title),
                 body = CASE WHEN $3 THEN $4 ELSE body END,
                 link = CASE WHEN $5 THEN $6 ELSE link END,
                 expires_at = CASE WHEN $7 THEN $8 ELSE expires_at END
             WHERE id = $1 RETURNING {ANNOUNCEMENT_COLUMNS}"
        )))
        .bind(id)
        .bind(&edit.title)
        .bind(edit.body.is_some())
        .bind(edit.body.clone().flatten())
        .bind(edit.link.is_some())
        .bind(edit.link.clone().flatten())
        .bind(edit.expires_at.is_some())
        .bind(edit.expires_at.flatten())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(announcement_from))
    }

    async fn delete_announcement(&self, id: i64) -> Result<Option<Announcement>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM announcements WHERE id = $1 RETURNING {ANNOUNCEMENT_COLUMNS}"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(announcement_from))
    }

    async fn set_password_change_required(&self, user: &UserId, required: bool) -> Result<()> {
        sqlx::query("UPDATE users SET password_change_required = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(required)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn password_change_required(&self, user: &UserId) -> Result<bool> {
        let required: Option<bool> =
            sqlx::query_scalar("SELECT password_change_required FROM users WHERE id = $1")
                .bind(user.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(required.unwrap_or(false))
    }

    async fn add_ssh_key(&self, key: SshKeyRecord) -> Result<bool> {
        let done = sqlx::query(
            "INSERT INTO ssh_keys (id, user_id, title, algorithm, public_key, fingerprint, created_at, last_used_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (fingerprint) DO NOTHING",
        )
        .bind(&key.id)
        .bind(key.user.as_str())
        .bind(&key.title)
        .bind(&key.algorithm)
        .bind(&key.public_key)
        .bind(&key.fingerprint)
        .bind(key.created_at)
        .bind(key.last_used_at)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn list_ssh_keys(&self, user: &UserId) -> Result<Vec<SshKeyRecord>> {
        let rows = sqlx::query(
            "SELECT id, user_id, title, algorithm, public_key, fingerprint, created_at, last_used_at
             FROM ssh_keys WHERE user_id = $1 ORDER BY created_at DESC, id",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(ssh_key_from).collect())
    }

    async fn delete_ssh_key(&self, user: &UserId, id: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM ssh_keys WHERE user_id = $1 AND id = $2")
            .bind(user.as_str())
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn find_ssh_key(&self, fingerprint: &str) -> Result<Option<SshKeyRecord>> {
        let row = sqlx::query(
            "SELECT id, user_id, title, algorithm, public_key, fingerprint, created_at, last_used_at
             FROM ssh_keys WHERE fingerprint = $1",
        )
        .bind(fingerprint)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(ssh_key_from))
    }

    async fn touch_ssh_key(&self, fingerprint: &str, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("UPDATE ssh_keys SET last_used_at = $2 WHERE fingerprint = $1")
            .bind(fingerprint)
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn create_session(&self, session: SessionRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO sessions (id_hash, user_id, csrf_token, created_at, expires_at, last_used_at, hash_scheme)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&session.id_hash)
        .bind(session.user.as_str())
        .bind(&session.csrf_token)
        .bind(session.created_at)
        .bind(session.expires_at)
        .bind(session.last_used_at)
        .bind(HashScheme::CURRENT.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn get_session(&self, id_hash: &str) -> Result<Option<SessionRecord>> {
        let row = sqlx::query(
            "SELECT id_hash, user_id, csrf_token, created_at, expires_at, last_used_at, hash_scheme
             FROM sessions WHERE id_hash = $1",
        )
        .bind(id_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(session_from).transpose()
    }

    async fn delete_session(&self, id_hash: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM sessions WHERE id_hash = $1")
            .bind(id_hash)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn delete_expired_sessions(&self, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE expires_at <= $1 OR last_used_at <= $2")
            .bind(now)
            .bind(now - SESSION_IDLE)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn sessions_of(&self, user: &UserId) -> Result<Vec<SessionRecord>> {
        let rows = sqlx::query(
            "SELECT id_hash, user_id, csrf_token, created_at, expires_at, last_used_at, hash_scheme
             FROM sessions WHERE user_id = $1 ORDER BY created_at DESC, id_hash DESC",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(session_from).collect()
    }

    async fn touch_session(&self, id_hash: &str, now: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE sessions SET last_used_at = $2 WHERE id_hash = $1 AND last_used_at <= $3",
        )
        .bind(id_hash)
        .bind(now)
        .bind(now - LAST_USED_RESOLUTION)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn create_token(&self, token: TokenRecord) -> Result<()> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if agent_name_taken(&mut tx, &token).await? {
            return Err(PynError::AgentTokenExists(token.name));
        }
        insert_token(&token)?.execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }

    async fn get_token(&self, id: &TokenId) -> Result<Option<TokenRecord>> {
        let row = sqlx::query(
            "SELECT id, user_id, name, secret_hash, description, owner, repo_access, grants, repos, created_at, expires_at, revoked_at, last_used_at, sign_in, hash_scheme, agent_access, agent_secret_hash, owner_account_id
             FROM tokens WHERE id = $1",
        )
            .bind(&id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.as_ref().map(token_from).transpose()
    }

    async fn list_tokens(&self, user: &UserId) -> Result<Vec<TokenRecord>> {
        let rows = sqlx::query(
            "SELECT id, user_id, name, secret_hash, description, owner, repo_access, grants, repos, created_at, expires_at, revoked_at, last_used_at, sign_in, hash_scheme, agent_access, agent_secret_hash, owner_account_id
             FROM tokens WHERE user_id = $1 ORDER BY created_at DESC, id",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(token_from).collect()
    }

    async fn revoke_token_with_events(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done =
            sqlx::query("UPDATE tokens SET revoked_at = COALESCE(revoked_at, $2) WHERE id = $1")
                .bind(&id.0)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        self.release_agent_locks(&mut tx, Ended::Token(&id.0), now, agents)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn release_orphaned_agent_locks(
        &self,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let released = self
            .release_agent_locks(&mut tx, Ended::Orphaned, now, agents)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(released)
    }

    async fn create_token_from(
        &self,
        token: TokenRecord,
        started_by: &str,
    ) -> Result<CredentialInsert> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if !credential_live(&mut tx, started_by, &token.user, token.created_at).await? {
            return Ok(CredentialInsert::CreatorEnded);
        }
        if agent_name_taken(&mut tx, &token).await? {
            return Ok(CredentialInsert::NameTaken);
        }
        insert_token(&token)?.execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(CredentialInsert::Created)
    }

    async fn create_service_credential_from(
        &self,
        record: ServiceCredentialRecord,
        started_by: &str,
    ) -> Result<CredentialInsert> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let (by, at) = (&record.created_by, record.created_at);
        if !credential_live(&mut tx, started_by, by, at).await? {
            return Ok(CredentialInsert::CreatorEnded);
        }
        let done = insert_service_credential(&record)?
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(if done.rows_affected() > 0 {
            CredentialInsert::Created
        } else {
            CredentialInsert::NameTaken
        })
    }

    async fn revoke_all_with_events(
        &self,
        revoke: &RevokeAll,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<Revoked> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let now = revoke.now;
        // Waits for creations holding a sign-in token, so the update below sees what they stored.
        sqlx::query("SELECT 1 FROM tokens WHERE sign_in AND revoked_at IS NULL FOR UPDATE")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let web_sessions = sqlx::query("DELETE FROM sessions")
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        let ended: Vec<(bool, bool)> = sqlx::query_as(
            "UPDATE tokens SET revoked_at = $1 WHERE revoked_at IS NULL AND (sign_in OR $2)
             RETURNING sign_in, agent_access IS NOT NULL",
        )
        .bind(now)
        .bind(revoke.include_tokens)
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        if revoke.include_tokens {
            self.release_agent_locks(&mut tx, Ended::All, now, agents)
                .await?;
        }
        let sign_in_tokens = ended.iter().filter(|(sign_in, _)| *sign_in).count() as u64;
        let service_credentials = sqlx::query(
            "UPDATE service_credentials SET revoked_at = $1 WHERE revoked_at IS NULL AND $2",
        )
        .bind(now)
        .bind(revoke.include_tokens)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        let mut invitations = 0;
        for statement in [
            "UPDATE invites SET revoked_at = $1 WHERE used_at IS NULL AND revoked_at IS NULL",
            "UPDATE server_invitations SET revoked_at = $1 WHERE used_at IS NULL AND revoked_at IS NULL",
        ] {
            invitations += sqlx::query(statement)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(db)?
                .rows_affected();
        }
        invitations += sqlx::query("DELETE FROM org_invitations")
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        let verification_links = sqlx::query("DELETE FROM email_verifications")
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
        for statement in [
            "DELETE FROM oidc_flows",
            "DELETE FROM password_resets",
            "DELETE FROM webauthn_challenges",
            "DELETE FROM fresh_checks",
        ] {
            sqlx::query(statement).execute(&mut *tx).await.map_err(db)?;
        }
        sqlx::query("DELETE FROM account_notices WHERE kind = $1")
            .bind(NOTICE_SESSIONS_REVOKED)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "INSERT INTO account_notices (id, user_id, kind, detail, created_at)
             SELECT substr(md5(id || $1), 1, 12), id, $2, $3, $4 FROM users WHERE kind = 'user'",
        )
        .bind(&revoke.device_generation)
        .bind(NOTICE_SESSIONS_REVOKED)
        .bind(&revoke.notice)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO device_generation (generation) VALUES ($1)
             ON CONFLICT (singleton) DO UPDATE SET generation = EXCLUDED.generation",
        )
        .bind(&revoke.device_generation)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(Revoked {
            web_sessions,
            sign_in_tokens,
            tokens: ended
                .iter()
                .filter(|(sign_in, agent)| !sign_in && !agent)
                .count() as u64,
            service_credentials,
            access_sessions: 0,
            invitations,
            verification_links,
        })
    }

    async fn device_generation(&self) -> Result<Option<String>> {
        sqlx::query_scalar("SELECT generation FROM device_generation")
            .fetch_optional(&self.pool)
            .await
            .map_err(db)
    }

    async fn revoke_sign_in_tokens(&self, user: &UserId, now: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, $2) WHERE user_id = $1 AND sign_in",
        )
        .bind(user.as_str())
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn touch_token(&self, id: &TokenId, now: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "UPDATE tokens SET last_used_at = $2
             WHERE id = $1 AND (last_used_at IS NULL OR last_used_at <= $3)",
        )
        .bind(&id.0)
        .bind(now)
        .bind(now - LAST_USED_RESOLUTION)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn create_service_credential(&self, record: ServiceCredentialRecord) -> Result<bool> {
        let done = insert_service_credential(&record)?
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn get_service_credential(
        &self,
        id: &TokenId,
    ) -> Result<Option<ServiceCredentialRecord>> {
        let row = sqlx::query(
            "SELECT id, name, secret_hash, scopes, created_by, created_at, revoked_at, last_used_at,
                    last_used_from, expires_at, allowed_sources, rate_limit_per_minute, hash_scheme
             FROM service_credentials WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(service_credential_from).transpose()
    }

    async fn list_service_credentials(&self) -> Result<Vec<ServiceCredentialRecord>> {
        let rows = sqlx::query(
            "SELECT id, name, secret_hash, scopes, created_by, created_at, revoked_at, last_used_at,
                    last_used_from, expires_at, allowed_sources, rate_limit_per_minute, hash_scheme
             FROM service_credentials ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(service_credential_from).collect()
    }

    async fn revoke_service_credential(&self, name: &str, now: DateTime<Utc>) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE service_credentials SET revoked_at = COALESCE(revoked_at, $2) WHERE name = $1",
        )
        .bind(name)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn touch_service_credential(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        from: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE service_credentials SET last_used_at = $2, last_used_from = $3
             WHERE id = $1 AND (last_used_at IS NULL OR last_used_at <= $4
                                OR last_used_from IS DISTINCT FROM $3)",
        )
        .bind(&id.0)
        .bind(now)
        .bind(from)
        .bind(now - LAST_USED_RESOLUTION)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn account_by_id(&self, id: &AccountId) -> Result<Option<AccountRecord>> {
        let row = sqlx::query("SELECT id, account_id, kind, email, email_verified_at, signup, disabled_at, disabled_reason, is_admin, created_at, deleting_since, frozen_at, frozen_reason FROM users WHERE account_id = $1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        row.as_ref().map(account_from).transpose()
    }

    async fn create_access_session(&self, record: AccessSessionRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO access_sessions (id, secret_hash, admin_session, admin_id, admin, account_id, username, reason, notes,
                                          started_at, expires_at, ended_at, ended_how)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(&record.id.0)
        .bind(&record.secret_hash)
        .bind(&record.admin_session)
        .bind(record.admin_id.as_str())
        .bind(record.admin.as_str())
        .bind(record.account_id.as_str())
        .bind(record.user.as_str())
        .bind(record.reason.as_str())
        .bind(&record.notes)
        .bind(record.started_at)
        .bind(record.expires_at)
        .bind(record.ended_at)
        .bind(record.end.map(AccessSessionEnd::as_str))
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn get_access_session(&self, id: &TokenId) -> Result<Option<AccessSessionRecord>> {
        let row = sqlx::query(
            "SELECT id, secret_hash, admin_session, admin_id, admin, account_id, username, reason, notes, started_at, expires_at, ended_at, ended_how FROM access_sessions WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(access_session_from).transpose()
    }

    async fn list_access_sessions(
        &self,
        account: Option<&AccountId>,
        limit: usize,
    ) -> Result<Vec<AccessSessionRecord>> {
        let rows = sqlx::query(
            "SELECT id, secret_hash, admin_session, admin_id, admin, account_id, username, reason, notes, started_at, expires_at, ended_at, ended_how FROM access_sessions WHERE ($1::text IS NULL OR account_id = $1)
             ORDER BY started_at DESC, id DESC LIMIT $2",
        )
        .bind(account.map(AccountId::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(access_session_from).collect()
    }

    async fn end_access_session(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        end: AccessSessionEnd,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE access_sessions SET ended_at = $2, ended_how = $3 WHERE id = $1 AND ended_at IS NULL",
        )
        .bind(&id.0)
        .bind(now)
        .bind(end.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn open_access_sessions(&self) -> Result<Vec<AccessSessionRecord>> {
        let rows = sqlx::query(
            "SELECT id, secret_hash, admin_session, admin_id, admin, account_id, username, reason, notes, started_at, expires_at, ended_at, ended_how FROM access_sessions WHERE ended_at IS NULL ORDER BY started_at",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(access_session_from).collect()
    }

    async fn expire_access_sessions(&self, now: DateTime<Utc>) -> Result<Vec<AccessSessionRecord>> {
        let rows = sqlx::query(
            "UPDATE access_sessions SET ended_at = expires_at, ended_how = 'expired'
             WHERE ended_at IS NULL AND expires_at <= $1 RETURNING id, secret_hash, admin_session, admin_id, admin, account_id, username, reason, notes, started_at, expires_at, ended_at, ended_how",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut expired = rows
            .iter()
            .map(access_session_from)
            .collect::<Result<Vec<_>>>()?;
        expired.sort_by(|a, b| {
            a.expires_at
                .cmp(&b.expires_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(expired)
    }

    async fn note_access_session_reach(
        &self,
        id: &TokenId,
        reach: AccessSessionReach,
        max_routes: usize,
    ) -> Result<ReachNote> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Serializes the calls of one session so the bound on itemised routes holds.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 1))")
            .bind(&id.0)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let bump = "UPDATE access_session_reach SET count = count + 1, last_at = $6
                    WHERE session_id = $1 AND method = $2 AND route = $3 AND target = $4 AND refused = $5";
        let hit = sqlx::query(bump)
            .bind(&id.0)
            .bind(&reach.method)
            .bind(&reach.route)
            .bind(&reach.target)
            .bind(reach.refused)
            .bind(reach.last_at)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if hit.rows_affected() > 0 {
            tx.commit().await.map_err(db)?;
            return Ok(ReachNote::Again);
        }
        let itemised: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM access_session_reach WHERE session_id = $1 AND NOT (method = $2 AND route = $3)",
        )
        .bind(&id.0)
        .bind(OVERFLOW_ROUTE.0)
        .bind(OVERFLOW_ROUTE.1)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let (row, note) = if stored::<_, usize>(itemised, "itemised routes")? < max_routes {
            (reach, ReachNote::First)
        } else {
            let overflow = AccessSessionReach {
                method: OVERFLOW_ROUTE.0.into(),
                route: OVERFLOW_ROUTE.1.into(),
                target: String::new(),
                refused: false,
                ..reach
            };
            let hit = sqlx::query(bump)
                .bind(&id.0)
                .bind(&overflow.method)
                .bind(&overflow.route)
                .bind(&overflow.target)
                .bind(overflow.refused)
                .bind(overflow.last_at)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            if hit.rows_affected() > 0 {
                tx.commit().await.map_err(db)?;
                return Ok(ReachNote::Again);
            }
            (overflow, ReachNote::Overflowed)
        };
        sqlx::query(
            "INSERT INTO access_session_reach (session_id, method, route, target, refused, count, first_at, last_at)
             VALUES ($1, $2, $3, $4, $5, 1, $6, $6)",
        )
        .bind(&id.0)
        .bind(&row.method)
        .bind(&row.route)
        .bind(&row.target)
        .bind(row.refused)
        .bind(row.first_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(note)
    }

    async fn access_session_reach(&self, id: &TokenId) -> Result<Vec<AccessSessionReach>> {
        let rows = sqlx::query(
            "SELECT method, route, target, refused, count, first_at, last_at
             FROM access_session_reach WHERE session_id = $1 ORDER BY seq",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| {
                Ok(AccessSessionReach {
                    method: r.get("method"),
                    route: r.get("route"),
                    target: r.get("target"),
                    refused: r.get("refused"),
                    count: stored(r.get::<i64, _>("count"), "count")?,
                    first_at: r.get("first_at"),
                    last_at: r.get("last_at"),
                })
            })
            .collect()
    }

    async fn list_orgs(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<(AccountRecord, u64)>> {
        let rows = sqlx::query(
            "SELECT u.id, u.account_id, u.kind, u.email, u.email_verified_at, u.signup, u.disabled_at, u.disabled_reason, u.is_admin, u.created_at, u.deleting_since, u.frozen_at, u.frozen_reason,
                    (SELECT count(*) FROM org_members m WHERE m.org = u.id) AS members
             FROM users u
             WHERE u.kind = 'org'
               AND ($1::text IS NULL OR u.id COLLATE \"C\" > $1)
               AND ($2::text IS NULL OR strpos(lower(u.id), $2) > 0)
             ORDER BY u.id COLLATE \"C\" LIMIT $3",
        )
        .bind(after.map(UserId::as_str))
        .bind(query)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| {
                Ok((
                    account_from(r)?,
                    stored(r.get::<i64, _>("members"), "members")?,
                ))
            })
            .collect()
    }

    async fn org_members(&self, org: &UserId) -> Result<Vec<(UserId, OrgRole)>> {
        let rows =
            sqlx::query("SELECT user_id, role FROM org_members WHERE org = $1 ORDER BY user_id")
                .bind(org.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    UserId::new(r.get::<String, _>("user_id")),
                    org_role_from(r.get("role"))?,
                ))
            })
            .collect())
    }

    async fn add_org_member_capped(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let added = insert_member(&mut tx, org, user, role, max_members, max_owned).await?;
        tx.commit().await.map_err(db)?;
        Ok(added)
    }

    async fn join_org_of_id(
        &self,
        org: &UserId,
        org_id: &AccountId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<Option<bool>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // The row lock keeps the organization from being deleted until the member is in.
        let held = sqlx::query(
            "SELECT 1 FROM users WHERE id = $1 AND account_id = $2 AND kind = 'org' FOR UPDATE",
        )
        .bind(org.as_str())
        .bind(org_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if held.is_none() {
            return Ok(None);
        }
        let added = insert_member(&mut tx, org, user, role, max_members, max_owned).await?;
        tx.commit().await.map_err(db)?;
        Ok(Some(added))
    }

    async fn create_org_invitation(
        &self,
        invitation: &OrgInvitation,
        max_members: Option<u64>,
    ) -> Result<InvitationCreate> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if max_members.is_some() {
            // Same lock as `insert_member`, so invites and joins cannot pass the cap together.
            sqlx::query("SELECT id FROM users WHERE id = $1 FOR UPDATE")
                .bind(invitation.org.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        }
        let member: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM org_members WHERE org = $1 AND user_id = $2)",
        )
        .bind(invitation.org.as_str())
        .bind(invitation.user.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if member {
            return Ok(InvitationCreate::AlreadyMember);
        }
        if let Some(limit) = max_members {
            let invited: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM org_invitations WHERE org = $1 AND user_id = $2)",
            )
            .bind(invitation.org.as_str())
            .bind(invitation.user.as_str())
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if invited {
                return Ok(InvitationCreate::AlreadyInvited);
            }
            check_free_seat(&mut tx, &invitation.org, limit, invitation.created_at).await?;
        }
        let inserted = sqlx::query(
            "INSERT INTO org_invitations (org, user_id, role, invited_by, created_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(invitation.org.as_str())
        .bind(invitation.user.as_str())
        .bind(invitation.role.as_str())
        .bind(invitation.invited_by.as_str())
        .bind(invitation.created_at)
        .bind(invitation.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(if inserted.rows_affected() == 1 {
            InvitationCreate::Created
        } else {
            InvitationCreate::AlreadyInvited
        })
    }

    async fn org_invitations(&self, org: &UserId) -> Result<Vec<OrgInvitation>> {
        let rows = sqlx::query("SELECT org, user_id, role, invited_by, created_at, expires_at FROM org_invitations WHERE org = $1 ORDER BY user_id")
        .bind(org.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().filter_map(invitation_from).collect())
    }

    async fn org_invitations_for(&self, user: &UserId) -> Result<Vec<OrgInvitation>> {
        let rows = sqlx::query("SELECT org, user_id, role, invited_by, created_at, expires_at FROM org_invitations WHERE user_id = $1 ORDER BY org")
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().filter_map(invitation_from).collect())
    }

    async fn delete_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
    ) -> Result<Option<OrgInvitation>> {
        let row = sqlx::query("DELETE FROM org_invitations WHERE org = $1 AND user_id = $2 RETURNING org, user_id, role, invited_by, created_at, expires_at")
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(removed_invitation))
    }

    async fn take_expired_org_invitations(
        &self,
        org: Option<&UserId>,
        user: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<OrgInvitation>> {
        let rows = sqlx::query(
            "DELETE FROM org_invitations WHERE expires_at <= $1 \
             AND ($2::text IS NULL OR org = $2) AND ($3::text IS NULL OR user_id = $3) \
             RETURNING org, user_id, role, invited_by, created_at, expires_at",
        )
        .bind(now)
        .bind(org.map(UserId::as_str))
        .bind(user.map(UserId::as_str))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut out: Vec<_> = rows.iter().map(removed_invitation).collect();
        out.sort_by(|a, b| (&a.org, &a.user).cmp(&(&b.org, &b.user)));
        Ok(out)
    }

    async fn accept_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
        now: DateTime<Utc>,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<InvitationAccept> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query(
            "DELETE FROM org_invitations WHERE org = $1 AND user_id = $2 RETURNING role, expires_at",
        )
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            return Ok(InvitationAccept::Missing);
        };
        // Dropping the transaction keeps an invitation whose role this release cannot grant.
        let Some(role) = org_role_from(row.get("role")) else {
            return Ok(InvitationAccept::Missing);
        };
        if row.get::<DateTime<Utc>, _>("expires_at") <= now {
            tx.commit().await.map_err(db)?;
            return Ok(InvitationAccept::Missing);
        }
        let joined = insert_member(&mut tx, org, user, role, max_members, max_owned).await?;
        tx.commit().await.map_err(db)?;
        Ok(if joined {
            InvitationAccept::Joined(role)
        } else {
            InvitationAccept::Missing
        })
    }

    async fn owner_limits(&self, owner: &UserId) -> Result<Limits> {
        let row = sqlx::query(
            "SELECT max_repositories, max_members, max_storage_bytes, max_owned_orgs FROM owner_limits WHERE owner = $1",
        )
        .bind(owner.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row
            .as_ref()
            .map(limits_from)
            .transpose()?
            .unwrap_or_default())
    }

    async fn update_owner_limits(&self, owner: &UserId, change: LimitsChange) -> Result<Limits> {
        self.update_limits(owner, change, None).await
    }

    async fn update_owner_limits_with_events(
        &self,
        owner: &UserId,
        change: LimitsChange,
        event: LimitsEvent<'_>,
    ) -> Result<Limits> {
        self.update_limits(owner, change, Some(event)).await
    }

    async fn list_owner_limits(&self) -> Result<Vec<(UserId, Limits)>> {
        let rows = sqlx::query(
            "SELECT owner, max_repositories, max_members, max_storage_bytes, max_owned_orgs FROM owner_limits
             WHERE max_repositories IS NOT NULL OR max_members IS NOT NULL OR max_storage_bytes IS NOT NULL OR max_owned_orgs IS NOT NULL
             ORDER BY owner COLLATE \"C\"",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter()
            .map(|r| Ok((UserId::new(r.get::<String, _>("owner")), limits_from(r)?)))
            .collect()
    }

    async fn create_resource_owner(&self, record: &ResourceOwner) -> Result<bool> {
        let done = sqlx::query(
            "INSERT INTO resource_owners (id, name, max_storage_bytes, created_at)
             VALUES ($1, $2, $3, $4) ON CONFLICT (name) DO NOTHING",
        )
        .bind(&record.id)
        .bind(&record.name)
        .bind(
            record
                .storage_bytes
                .map(|n| column(n, "storage limit"))
                .transpose()?,
        )
        .bind(record.created_at)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn resource_owner(&self, name: &str) -> Result<Option<ResourceOwner>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {RESOURCE_OWNER_COLUMNS} FROM resource_owners WHERE name = $1"
        )))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(resource_owner_from).transpose()
    }

    async fn list_resource_owners(&self) -> Result<Vec<ResourceOwner>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {RESOURCE_OWNER_COLUMNS} FROM resource_owners ORDER BY name COLLATE \"C\""
        )))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(resource_owner_from).collect()
    }

    async fn resource_owner_of(&self, owner: &UserId) -> Result<Option<ResourceOwner>> {
        let row = sqlx::query(
            "SELECT g.id, g.name, g.max_storage_bytes, g.created_at FROM resource_owner_members m
             JOIN resource_owners g ON g.id = m.resource_owner WHERE m.owner = $1",
        )
        .bind(owner.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(resource_owner_from).transpose()
    }

    async fn resource_owner_members(&self, id: &str) -> Result<Vec<UserId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT owner FROM resource_owner_members WHERE resource_owner = $1 ORDER BY owner COLLATE \"C\"",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(UserId::new).collect())
    }

    async fn set_resource_owner_limit(
        &self,
        id: &str,
        storage_bytes: Option<u64>,
    ) -> Result<Option<ResourceOwner>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "UPDATE resource_owners SET max_storage_bytes = $2 WHERE id = $1 RETURNING {RESOURCE_OWNER_COLUMNS}"
        )))
        .bind(id)
        .bind(storage_bytes.map(|n| column(n, "storage limit")).transpose()?)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(resource_owner_from).transpose()
    }

    async fn move_into_resource_owner(
        &self,
        owner: &UserId,
        id: &str,
    ) -> Result<ResourceOwnerMove> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        lock_membership(&mut tx).await?;
        let target = sqlx::query("SELECT id FROM resource_owners WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        if target.is_none() {
            return Ok(ResourceOwnerMove::NoResourceOwner);
        }
        let previous = sqlx::query(
            "SELECT g.id, g.name, g.max_storage_bytes, g.created_at FROM resource_owner_members m
             JOIN resource_owners g ON g.id = m.resource_owner WHERE m.owner = $1",
        )
        .bind(owner.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .as_ref()
        .map(resource_owner_from)
        .transpose()?;
        sqlx::query(
            "INSERT INTO resource_owner_members (owner, resource_owner) VALUES ($1, $2)
             ON CONFLICT (owner) DO UPDATE SET resource_owner = EXCLUDED.resource_owner",
        )
        .bind(owner.as_str())
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(ResourceOwnerMove::Moved(previous))
    }

    async fn leave_resource_owner(
        &self,
        owner: &UserId,
        id: &str,
    ) -> Result<Option<ResourceOwner>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        lock_membership(&mut tx).await?;
        let row = sqlx::query(
            "DELETE FROM resource_owner_members m USING resource_owners g
             WHERE m.owner = $1 AND m.resource_owner = $2 AND g.id = m.resource_owner
             RETURNING g.id, g.name, g.max_storage_bytes, g.created_at",
        )
        .bind(owner.as_str())
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        row.as_ref().map(resource_owner_from).transpose()
    }

    async fn delete_resource_owner(&self, id: &str) -> Result<ResourceOwnerDelete> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        lock_membership(&mut tx).await?;
        let members: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM resource_owner_members WHERE resource_owner = $1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if members > 0 {
            return Ok(ResourceOwnerDelete::NotEmpty);
        }
        let done = sqlx::query("DELETE FROM resource_owners WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(if done.rows_affected() == 1 {
            ResourceOwnerDelete::Deleted
        } else {
            ResourceOwnerDelete::NotFound
        })
    }

    async fn set_org_role(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_owned: Option<u64>,
    ) -> Result<OrgMemberChange> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some((old, owners)) = locked_member(&mut tx, org, user).await? else {
            return Ok(OrgMemberChange::NotMember);
        };
        if old == MaybeKnown::Known(OrgRole::Owner) && role != OrgRole::Owner && owners == 1 {
            return Ok(OrgMemberChange::LastOwner);
        }
        if role == OrgRole::Owner && old != MaybeKnown::Known(OrgRole::Owner) {
            check_owned_cap(&mut tx, user, max_owned).await?;
        }
        sqlx::query("UPDATE org_members SET role = $3 WHERE org = $1 AND user_id = $2")
            .bind(org.as_str())
            .bind(user.as_str())
            .bind(role.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(OrgMemberChange::Done(old))
    }

    async fn remove_org_member(
        &self,
        org: &UserId,
        user: &UserId,
        repos: &[RepoId],
    ) -> Result<OrgMemberChange> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some((old, owners)) = locked_member(&mut tx, org, user).await? else {
            return Ok(OrgMemberChange::NotMember);
        };
        if old == MaybeKnown::Known(OrgRole::Owner) && owners == 1 {
            return Ok(OrgMemberChange::LastOwner);
        }
        sqlx::query("DELETE FROM org_members WHERE org = $1 AND user_id = $2")
            .bind(org.as_str())
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        drop_rules(&mut tx, org, "user", user.as_str()).await?;
        let repos: Vec<String> = repos.iter().map(|r| r.as_str().to_string()).collect();
        sqlx::query("DELETE FROM memberships WHERE user_id = $1 AND repo = ANY($2)")
            .bind(user.as_str())
            .bind(&repos)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(OrgMemberChange::Done(old))
    }

    async fn create_team(&self, team: TeamRecord) -> Result<bool> {
        let done = sqlx::query(
            "INSERT INTO teams (team_id, org, slug, name, description, created_at) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT DO NOTHING",
        )
        .bind(team.id.as_str())
        .bind(team.org.as_str())
        .bind(&team.slug)
        .bind(&team.name)
        .bind(&team.description)
        .bind(team.created_at)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn team(&self, org: &UserId, slug: &str) -> Result<Option<TeamRecord>> {
        let row = sqlx::query(
            "SELECT team_id, org, slug, name, description, created_at FROM teams WHERE org = $1 AND slug = $2",
        )
        .bind(org.as_str())
        .bind(slug)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(team_from))
    }

    async fn teams(&self, org: &UserId) -> Result<Vec<TeamRecord>> {
        let rows = sqlx::query(
            "SELECT team_id, org, slug, name, description, created_at FROM teams WHERE org = $1 ORDER BY slug",
        )
        .bind(org.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(team_from).collect())
    }

    async fn update_team(&self, team: &TeamRecord) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE teams SET name = $3, description = $4 WHERE org = $1 AND slug = $2",
        )
        .bind(team.org.as_str())
        .bind(&team.slug)
        .bind(&team.name)
        .bind(&team.description)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn delete_team_with_events(
        &self,
        org: &UserId,
        slug: &str,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query("DELETE FROM teams WHERE org = $1 AND slug = $2")
            .bind(org.as_str())
            .bind(slug)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        drop_rules(&mut tx, org, "team", slug).await?;
        if done.rows_affected() == 1 {
            self.queue_events(&mut tx, events).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn team_members(&self, org: &UserId, slug: &str) -> Result<Vec<UserId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT user_id FROM team_members WHERE org = $1 AND team = $2 ORDER BY user_id",
        )
        .bind(org.as_str())
        .bind(slug)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(UserId::new).collect())
    }

    async fn add_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool> {
        let done = sqlx::query(
            "INSERT INTO team_members (org, team, user_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(org.as_str())
        .bind(slug)
        .bind(user.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn remove_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM team_members WHERE org = $1 AND team = $2 AND user_id = $3")
                .bind(org.as_str())
                .bind(slug)
                .bind(user.as_str())
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    async fn teams_of(&self, org: &UserId, user: &UserId) -> Result<Vec<String>> {
        sqlx::query_scalar(
            "SELECT team FROM team_members WHERE org = $1 AND user_id = $2 ORDER BY team",
        )
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }

    async fn set_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let old: Option<String> = sqlx::query_scalar(
            "SELECT role FROM team_repo_roles WHERE repo = $1 AND org = $2 AND team = $3 FOR UPDATE",
        )
        .bind(repo.as_str())
        .bind(org.as_str())
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO team_repo_roles (repo, org, team, role) VALUES ($1, $2, $3, $4)
             ON CONFLICT (repo, org, team) DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(repo.as_str())
        .bind(org.as_str())
        .bind(slug)
        .bind(role.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_membership(&mut tx, events, old.clone()).await?;
        tx.commit().await.map_err(db)?;
        Ok(old.map(stored_role))
    }

    async fn remove_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        hold_repo(&mut tx, repo).await?;
        let old: Option<String> = sqlx::query_scalar(
            "DELETE FROM team_repo_roles WHERE repo = $1 AND org = $2 AND team = $3 RETURNING role",
        )
        .bind(repo.as_str())
        .bind(org.as_str())
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if old.is_some() {
            self.queue_membership(&mut tx, events, old.clone()).await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(old.map(stored_role))
    }

    async fn team_role(&self, repo: &RepoId, slug: &str) -> Result<Option<MaybeKnown<Role>>> {
        let role: Option<String> =
            sqlx::query_scalar("SELECT role FROM team_repo_roles WHERE repo = $1 AND team = $2")
                .bind(repo.as_str())
                .bind(slug)
                .fetch_optional(&self.pool)
                .await
                .map_err(db)?;
        Ok(role.map(stored_role))
    }

    async fn team_grants(&self, repo: &RepoId) -> Result<Vec<(String, Role)>> {
        let rows =
            sqlx::query("SELECT team, role FROM team_repo_roles WHERE repo = $1 ORDER BY team")
                .bind(repo.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows
            .iter()
            .filter_map(|r| Some((r.get::<String, _>("team"), role_from(r.get("role"))?)))
            .collect())
    }

    async fn team_repos(
        &self,
        org: &UserId,
        slug: &str,
    ) -> Result<Vec<(RepoId, MaybeKnown<Role>)>> {
        let rows = sqlx::query(
            "SELECT repo, role FROM team_repo_roles WHERE org = $1 AND team = $2 ORDER BY repo",
        )
        .bind(org.as_str())
        .bind(slug)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    RepoId::new(r.get::<String, _>("repo")),
                    stored_role(r.get("role")),
                )
            })
            .collect())
    }

    async fn team_role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        let roles: Vec<String> = sqlx::query_scalar(
            "SELECT g.role FROM team_repo_roles g
             JOIN team_members m ON m.org = g.org AND m.team = g.team
             WHERE g.repo = $1 AND m.user_id = $2",
        )
        .bind(repo.as_str())
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(fold_roles(roles))
    }

    async fn team_repos_of(&self, user: &UserId) -> Result<Vec<RepoId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT g.repo FROM team_repo_roles g
             JOIN team_members m ON m.org = g.org AND m.team = g.team
             WHERE m.user_id = $1 AND g.role = ANY($2) ORDER BY g.repo",
        )
        .bind(user.as_str())
        .bind(role_names())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.into_iter().map(RepoId::new).collect())
    }

    async fn create_account_with_events(
        &self,
        new: NewAccount,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query(
            "INSERT INTO users (id, account_id, created_at, email, password_hash, signup) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(new.user.as_str())
        .bind(new.id.as_str())
        .bind(new.created_at)
        .bind(new.email)
        .bind(new.password_hash)
        .bind(new.signup.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn account(&self, user: &UserId) -> Result<Option<AccountRecord>> {
        let row = sqlx::query("SELECT id, account_id, kind, email, email_verified_at, signup, disabled_at, disabled_reason, is_admin, created_at, deleting_since, frozen_at, frozen_reason FROM users WHERE id = $1")
        .bind(user.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(account_from).transpose()
    }

    async fn verified_email_owner(&self, email: &str) -> Result<Option<UserId>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM users WHERE email = $1 AND email_verified_at IS NOT NULL
             UNION ALL SELECT user_id FROM account_emails WHERE address = $1 AND verified_at IS NOT NULL
             LIMIT 1",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(id.map(UserId::new))
    }

    async fn account_emails(&self, user: &UserId) -> Result<Vec<AccountEmail>> {
        self.emails_of(user).await
    }

    async fn add_email(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<EmailAdd> {
        self.add_email_row(user, address, now).await
    }

    async fn confirm_added_email(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.confirm_email_row(user, address, now).await
    }

    async fn set_primary_email(&self, user: &UserId, address: &str) -> Result<PrimaryChange> {
        self.set_primary_row(user, address).await
    }

    async fn remove_email(
        &self,
        user: &UserId,
        address: &str,
        keep_verified: bool,
    ) -> Result<EmailRemove> {
        self.remove_email_row(user, address, keep_verified).await
    }

    async fn commit_email(&self, user: &UserId) -> Result<Option<CommitEmailChoice>> {
        self.commit_email_of(user).await
    }

    async fn set_commit_email(
        &self,
        user: &UserId,
        address: Option<&str>,
    ) -> Result<CommitEmailChange> {
        self.set_commit_email_row(user, address).await
    }

    async fn preferences(&self, user: &UserId) -> Result<Option<Preferences>> {
        self.preferences_of(user).await
    }

    async fn update_preferences(
        &self,
        user: &UserId,
        update: &PreferencesUpdate,
    ) -> Result<Option<Preferences>> {
        self.update_preferences_row(user, update).await
    }

    async fn rename_account(
        &self,
        user: &UserId,
        new: &UserId,
        at: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<RenameOutcome> {
        self.rename_account_row(user, new, at, events).await
    }

    async fn current_names(
        &self,
        authors: &[(UserId, DateTime<Utc>)],
    ) -> Result<Vec<Option<UserId>>> {
        self.current_names_of(authors).await
    }

    async fn pending_by_email(&self, email: &str) -> Result<Vec<AccountRecord>> {
        let rows = sqlx::query("SELECT id, account_id, kind, email, email_verified_at, signup, disabled_at, disabled_reason, is_admin, created_at, deleting_since, frozen_at, frozen_reason FROM users WHERE email = $1 AND signup = 'pending_verification' ORDER BY created_at, id")
        .bind(email)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(account_from).collect()
    }

    async fn complete_verification_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query(
            "UPDATE users SET email_verified_at = $3, signup = $2 WHERE id = $1 AND email IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM account_emails a
                                WHERE a.address = users.email AND a.verified_at IS NOT NULL AND a.user_id <> users.id)",
        )
        .bind(user.as_str())
        .bind(signup.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await;
        match done {
            Ok(done) if done.rows_affected() > 0 => {
                self.queue_events(&mut tx, events).await?;
                tx.commit().await.map_err(db)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation()) =>
            {
                Ok(false)
            }
            Err(e) => Err(db(e)),
        }
    }

    async fn set_signup_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query("UPDATE users SET signup = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(signup.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn set_disabled_with_events(
        &self,
        user: &UserId,
        disabled: Option<(DateTime<Utc>, Option<String>)>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let (at, reason) = match disabled {
            Some((at, reason)) => (Some(at), reason),
            None => (None, None),
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done =
            sqlx::query("UPDATE users SET disabled_at = $2, disabled_reason = $3 WHERE id = $1")
                .bind(user.as_str())
                .bind(at)
                .bind(reason)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(at) = at {
            revoke_invitations_of(&mut tx, user, at).await?;
            disable_webhooks_of(&mut tx, user, at).await?;
            self.release_agent_locks(&mut tx, Ended::Account(user), at, None)
                .await?;
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn set_frozen_with_events(
        &self,
        owner: &UserId,
        frozen: Option<(DateTime<Utc>, String)>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let (at, reason) = match frozen {
            Some((at, reason)) => (Some(at), Some(reason)),
            None => (None, None),
        };
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query("UPDATE users SET frozen_at = $2, frozen_reason = $3 WHERE id = $1")
            .bind(owner.as_str())
            .bind(at)
            .bind(reason)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn disable_account_with_events(
        &self,
        user: &UserId,
        at: DateTime<Utc>,
        reason: Option<String>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountDisable> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Same lock order as `revoke_admin`, so the two serialise.
        let rows = sqlx::query(
            "SELECT id, disabled_at IS NULL AS active FROM users
             WHERE is_admin AND kind = 'user' ORDER BY id FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let is_target = |r: &PgRow| r.get::<String, _>("id") == user.as_str();
        let target_active = rows
            .iter()
            .any(|r| is_target(r) && r.get::<bool, _>("active"));
        if target_active
            && !rows
                .iter()
                .any(|r| !is_target(r) && r.get::<bool, _>("active"))
        {
            return Ok(AccountDisable::LastAdmin);
        }
        let done =
            sqlx::query("UPDATE users SET disabled_at = $2, disabled_reason = $3 WHERE id = $1")
                .bind(user.as_str())
                .bind(at)
                .bind(reason)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        if done.rows_affected() == 0 {
            return Ok(AccountDisable::NoAccount);
        }
        revoke_invitations_of(&mut tx, user, at).await?;
        disable_webhooks_of(&mut tx, user, at).await?;
        self.queue_events(&mut tx, events).await?;
        self.release_agent_locks(&mut tx, Ended::Account(user), at, agents)
            .await?;
        tx.commit().await.map_err(db)?;
        Ok(AccountDisable::Disabled)
    }

    async fn set_admin(&self, user: &UserId, admin: bool) -> Result<()> {
        sqlx::query("UPDATE users SET is_admin = $2 WHERE id = $1")
            .bind(user.as_str())
            .bind(admin)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn active_admin_count(&self) -> Result<u64> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM users WHERE is_admin AND kind = 'user' AND disabled_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        stored(count, "admins")
    }

    async fn revoke_admin(&self, user: &UserId) -> Result<AdminRevoke> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Locking every administrator row (in id order) serialises concurrent revokes.
        let rows = sqlx::query(
            "SELECT id, disabled_at IS NULL AS active FROM users
             WHERE is_admin AND kind = 'user' ORDER BY id FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let is_target = |r: &PgRow| r.get::<String, _>("id") == user.as_str();
        if !rows.iter().any(is_target) {
            return Ok(AdminRevoke::NotAdmin);
        }
        if !rows
            .iter()
            .any(|r| !is_target(r) && r.get::<bool, _>("active"))
        {
            return Ok(AdminRevoke::LastAdmin);
        }
        sqlx::query("UPDATE users SET is_admin = false WHERE id = $1")
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(AdminRevoke::Revoked)
    }

    async fn list_accounts(
        &self,
        status: Option<AccountStatus>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>> {
        let rows = sqlx::query("SELECT id, account_id, kind, email, email_verified_at, signup, disabled_at, disabled_reason, is_admin, created_at, deleting_since, frozen_at, frozen_reason FROM users
             WHERE kind = 'user'
               AND ($1::text IS NULL
                OR CASE WHEN $1 = 'disabled' THEN disabled_at IS NOT NULL
                        ELSE disabled_at IS NULL AND signup = $1 END)
             ORDER BY created_at, id LIMIT $2")
        .bind(status.map(AccountStatus::as_str))
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(account_from).collect()
    }

    async fn delete_stale_pending(
        &self,
        now: DateTime<Utc>,
        created_before: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query("DELETE FROM email_verifications WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM password_resets WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        sqlx::query(
            "DELETE FROM users
             WHERE signup = 'pending_verification' AND disabled_at IS NULL AND created_at < $1
               AND NOT EXISTS (SELECT 1 FROM email_verifications v WHERE v.user_id = users.id)",
        )
        .bind(created_before)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn put_verification(&self, record: VerificationRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO email_verifications (token_hash, user_id, email, expires_at, hash_scheme) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, email) DO UPDATE SET
                token_hash = EXCLUDED.token_hash, email = EXCLUDED.email, expires_at = EXCLUDED.expires_at,
                hash_scheme = EXCLUDED.hash_scheme",
        )
        .bind(record.token_hash)
        .bind(record.user.as_str())
        .bind(record.email)
        .bind(record.expires_at)
        .bind(HashScheme::CURRENT.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn take_verification(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        let row = sqlx::query(
            "DELETE FROM email_verifications WHERE token_hash = $1
             RETURNING token_hash, user_id, email, expires_at, hash_scheme",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|r| {
            schemes::check_hash_scheme(&r)?;
            Ok(VerificationRecord {
                token_hash: r.get("token_hash"),
                user: UserId::new(r.get::<String, _>("user_id")),
                email: r.get("email"),
                expires_at: r.get("expires_at"),
            })
        })
        .transpose()
    }

    async fn put_password_reset(&self, record: VerificationRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO password_resets (user_id, token_hash, email, expires_at, hash_scheme) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id) DO UPDATE SET
                token_hash = EXCLUDED.token_hash, email = EXCLUDED.email, expires_at = EXCLUDED.expires_at,
                hash_scheme = EXCLUDED.hash_scheme",
        )
        .bind(record.user.as_str())
        .bind(record.token_hash)
        .bind(record.email)
        .bind(record.expires_at)
        .bind(HashScheme::CURRENT.as_str())
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn take_password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        let row = sqlx::query(
            "DELETE FROM password_resets WHERE token_hash = $1
             RETURNING token_hash, user_id, email, expires_at, hash_scheme",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|r| {
            schemes::check_hash_scheme(&r)?;
            Ok(VerificationRecord {
                token_hash: r.get("token_hash"),
                user: UserId::new(r.get::<String, _>("user_id")),
                email: r.get("email"),
                expires_at: r.get("expires_at"),
            })
        })
        .transpose()
    }

    async fn password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        let row = sqlx::query(
            "SELECT token_hash, user_id, email, expires_at, hash_scheme FROM password_resets WHERE token_hash = $1",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|r| {
            schemes::check_hash_scheme(&r)?;
            Ok(VerificationRecord {
                token_hash: r.get("token_hash"),
                user: UserId::new(r.get::<String, _>("user_id")),
                email: r.get("email"),
                expires_at: r.get("expires_at"),
            })
        })
        .transpose()
    }

    async fn complete_password_reset(
        &self,
        token_hash: &str,
        password_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let user: Option<String> = sqlx::query_scalar(
            "DELETE FROM password_resets WHERE token_hash = $1 RETURNING user_id",
        )
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(user) = user else {
            return Ok(false);
        };
        sqlx::query(
            "UPDATE users SET password_hash = $2, password_change_required = false WHERE id = $1",
        )
        .bind(&user)
        .bind(password_hash)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, $2) WHERE user_id = $1 AND sign_in",
        )
        .bind(&user)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query("DELETE FROM sessions WHERE user_id = $1")
            .bind(&user)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn delete_sessions_of(&self, user: &UserId) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE user_id = $1")
            .bind(user.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn delete_other_sessions(&self, user: &UserId, keep_id_hash: &str) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND id_hash <> $2")
            .bind(user.as_str())
            .bind(keep_id_hash)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn create_external_account_with_events(
        &self,
        new: NewExternalAccount,
        events: &[EventDraft],
    ) -> Result<ExternalCreate> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let verified_at = new.email.is_some().then_some(new.identity.created_at);
        let created = sqlx::query(
            "INSERT INTO users (id, account_id, created_at, email, email_verified_at) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(new.user.as_str())
        .bind(new.id.as_str())
        .bind(new.identity.created_at)
        .bind(&new.email)
        .bind(verified_at)
        .execute(&mut *tx)
        .await;
        match created {
            Ok(done) if done.rows_affected() == 0 => return Ok(ExternalCreate::NameTaken),
            Ok(_) => {}
            Err(e)
                if e.as_database_error()
                    .is_some_and(|d| d.is_unique_violation()) =>
            {
                return Ok(ExternalCreate::EmailTaken);
            }
            Err(e) => return Err(db(e)),
        }
        let linked = insert_identity(&new.identity)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if linked.rows_affected() == 0 {
            return Ok(ExternalCreate::IdentityTaken);
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(ExternalCreate::Created)
    }

    async fn find_external_identity(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<ExternalIdentity>> {
        let row = sqlx::query(
            "SELECT id, user_id, issuer, subject, email, created_at, last_sign_in_at
             FROM external_identities WHERE issuer = $1 AND subject = $2",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.as_ref().map(identity_from))
    }

    async fn link_external_identity(
        &self,
        identity: ExternalIdentity,
        started_by: Option<&str>,
    ) -> Result<IdentityLink> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        if let Some(key) = started_by
            && !credential_live(&mut tx, key, &identity.user, identity.created_at).await?
        {
            return Ok(IdentityLink::CredentialEnded);
        }
        let done = insert_identity(&identity)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(if done.rows_affected() > 0 {
            IdentityLink::Linked
        } else {
            IdentityLink::Taken
        })
    }

    async fn list_external_identities(&self, user: &UserId) -> Result<Vec<ExternalIdentity>> {
        let rows = sqlx::query(
            "SELECT id, user_id, issuer, subject, email, created_at, last_sign_in_at
             FROM external_identities WHERE user_id = $1 ORDER BY created_at, id",
        )
        .bind(user.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(identity_from).collect())
    }

    async fn unlink_external_identity(&self, user: &UserId, id: &str) -> Result<IdentityUnlink> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query(
            "SELECT password_hash IS NOT NULL AS has_password FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(user.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let Some(row) = row else {
            return Ok(IdentityUnlink::NotFound);
        };
        let links: i64 =
            sqlx::query_scalar("SELECT count(*) FROM external_identities WHERE user_id = $1")
                .bind(user.as_str())
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        let owned: Option<String> =
            sqlx::query_scalar("SELECT id FROM external_identities WHERE id = $1 AND user_id = $2")
                .bind(id)
                .bind(user.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if owned.is_none() {
            return Ok(IdentityUnlink::NotFound);
        }
        if links == 1 && !row.get::<bool, _>("has_password") {
            return Ok(IdentityUnlink::LastCredential);
        }
        sqlx::query("DELETE FROM external_identities WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(IdentityUnlink::Removed)
    }

    async fn touch_external_identity(
        &self,
        id: &str,
        email: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE external_identities SET last_sign_in_at = $2, email = COALESCE($3, email) WHERE id = $1",
        )
        .bind(id)
        .bind(now)
        .bind(email)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn put_oidc_flow(&self, flow: OidcFlow) -> Result<()> {
        sqlx::query(
            "INSERT INTO oidc_flows (state_hash, binding_hash, nonce, code_verifier, link_user, return_to, expires_at, link_credential)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&flow.state_hash)
        .bind(&flow.binding_hash)
        .bind(&flow.nonce)
        .bind(&flow.code_verifier)
        .bind(flow.link_user.as_ref().map(UserId::as_str))
        .bind(&flow.return_to)
        .bind(flow.expires_at)
        .bind(&flow.link_credential)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn take_oidc_flow(&self, state_hash: &str) -> Result<Option<OidcFlow>> {
        let row = sqlx::query(
            "DELETE FROM oidc_flows WHERE state_hash = $1
             RETURNING state_hash, binding_hash, nonce, code_verifier, link_user, return_to, expires_at, link_credential",
        )
        .bind(state_hash)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|r| OidcFlow {
            state_hash: r.get("state_hash"),
            binding_hash: r.get("binding_hash"),
            nonce: r.get("nonce"),
            code_verifier: r.get("code_verifier"),
            link_user: r.get::<Option<String>, _>("link_user").map(UserId::new),
            return_to: r.get("return_to"),
            expires_at: r.get("expires_at"),
            link_credential: r.get("link_credential"),
        }))
    }

    async fn delete_expired_oidc_flows(&self, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("DELETE FROM oidc_flows WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn account_deletion(&self, user: &UserId) -> Result<Option<AccountDeletion>> {
        let row = sqlx::query("SELECT * FROM account_deletions WHERE user_id = $1")
            .bind(user.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        Ok(row.as_ref().map(deletion_from))
    }

    async fn schedule_account_deletion_with_events(
        &self,
        deletion: AccountDeletion,
        disable: bool,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<DeletionSchedule> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        // Same lock order as `disable_account_with_events` and `revoke_admin`.
        let rows = sqlx::query(
            "SELECT id, disabled_at IS NULL AS active FROM users
             WHERE is_admin AND kind = 'user' ORDER BY id FOR UPDATE",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db)?;
        let is_target = |r: &PgRow| r.get::<String, _>("id") == deletion.user.as_str();
        let target_active = rows
            .iter()
            .any(|r| is_target(r) && r.get::<bool, _>("active"));
        if disable
            && target_active
            && !rows
                .iter()
                .any(|r| !is_target(r) && r.get::<bool, _>("active"))
        {
            return Ok(DeletionSchedule::LastAdmin);
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND kind = 'user')",
        )
        .bind(deletion.user.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !exists {
            return Ok(DeletionSchedule::NoAccount);
        }
        if disable {
            revoke_invitations_of(&mut tx, &deletion.user, deletion.scheduled_at).await?;
            disable_webhooks_of(&mut tx, &deletion.user, deletion.scheduled_at).await?;
            sqlx::query(
                "UPDATE users SET disabled_at = $2, disabled_reason = 'account deletion requested' WHERE id = $1",
            )
            .bind(deletion.user.as_str())
            .bind(deletion.scheduled_at)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        sqlx::query(
            "INSERT INTO account_deletions (user_id, requested_by, by_owner, reason, scheduled_at, purge_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (user_id) DO UPDATE SET requested_by = $2, by_owner = $3, reason = $4,
                 scheduled_at = $5, purge_at = $6",
        )
        .bind(deletion.user.as_str())
        .bind(deletion.requested_by.as_str())
        .bind(deletion.by_owner)
        .bind(&deletion.reason)
        .bind(deletion.scheduled_at)
        .bind(deletion.purge_at)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        let disabled: bool = sqlx::query_scalar(
            "SELECT disabled_at IS NOT NULL FROM users WHERE id = $1 FOR UPDATE",
        )
        .bind(deletion.user.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if disabled {
            let ended = Ended::Account(&deletion.user);
            self.release_agent_locks(&mut tx, ended, deletion.scheduled_at, agents)
                .await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(DeletionSchedule::Scheduled)
    }

    async fn restore_account_with_events(
        &self,
        user: &UserId,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let removed = sqlx::query("DELETE FROM account_deletions WHERE user_id = $1")
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        if removed.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("UPDATE users SET disabled_at = NULL, disabled_reason = NULL WHERE id = $1")
            .bind(user.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn clear_account_deletion(&self, user: &UserId) -> Result<bool> {
        let removed = sqlx::query("DELETE FROM account_deletions WHERE user_id = $1")
            .bind(user.as_str())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(removed.rows_affected() > 0)
    }

    async fn deletions_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<AccountDeletion>> {
        let rows = sqlx::query(
            "SELECT * FROM account_deletions WHERE purge_at <= $1 ORDER BY purge_at, user_id LIMIT $2",
        )
        .bind(now)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(deletion_from).collect())
    }

    async fn disabled_accounts_before(
        &self,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM users u
             WHERE u.kind = 'user' AND u.disabled_at IS NOT NULL AND u.disabled_at <= $1
               AND NOT EXISTS (SELECT 1 FROM account_deletions d WHERE d.user_id = u.id)
             ORDER BY u.disabled_at, u.id LIMIT $2",
        )
        .bind(cutoff)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(account_from).collect()
    }

    async fn factors_of(&self, user: &UserId) -> Result<Vec<FactorRecord>> {
        self.factors_rows(user).await
    }

    async fn create_factor(&self, factor: FactorRecord) -> Result<()> {
        self.create_factor_row(&factor).await
    }

    async fn confirm_factor(&self, user: &UserId, id: &str, now: DateTime<Utc>) -> Result<bool> {
        self.confirm_factor_row(user, id, now).await
    }

    async fn remove_factor(&self, user: &UserId, id: &str) -> Result<FactorRemoval> {
        self.remove_factor_row(user, id).await
    }

    async fn accept_factor_step(&self, user: &UserId, id: &str, step: i64) -> Result<bool> {
        self.accept_step_row(user, id, step).await
    }

    async fn replace_recovery_codes(
        &self,
        user: &UserId,
        hashes: &[String],
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.replace_codes_rows(user, hashes, now).await
    }

    async fn use_recovery_code(
        &self,
        user: &UserId,
        hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.use_code_row(user, hash, now).await
    }

    async fn unused_recovery_codes(&self, user: &UserId) -> Result<usize> {
        self.unused_codes_count(user).await
    }

    async fn count_factor_attempt(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<(), DateTime<Utc>>> {
        self.count_attempt_row(user, now).await
    }

    async fn clear_factor_attempts(&self, user: &UserId) -> Result<()> {
        self.clear_attempt_row(user).await
    }

    async fn mark_fresh(
        &self,
        credential: &str,
        user: &UserId,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.mark_fresh_row(credential, user, until, now).await
    }

    async fn fresh_until(&self, credential: &str) -> Result<Option<DateTime<Utc>>> {
        self.fresh_until_row(credential).await
    }

    async fn passkeys_of(&self, user: &UserId) -> Result<Vec<PasskeyRecord>> {
        self.passkeys_rows(user).await
    }

    async fn passkey_by_credential(&self, credential_id: &[u8]) -> Result<Option<PasskeyRecord>> {
        self.passkey_by_credential_row(credential_id).await
    }

    async fn create_passkey(&self, passkey: PasskeyRecord) -> Result<bool> {
        self.create_passkey_row(&passkey).await
    }

    async fn rename_passkey(&self, user: &UserId, id: &str, name: &str) -> Result<bool> {
        self.rename_passkey_row(user, id, name).await
    }

    async fn remove_passkey(&self, user: &UserId, id: &str) -> Result<FactorRemoval> {
        self.remove_passkey_row(user, id).await
    }

    async fn record_passkey_use(
        &self,
        user: &UserId,
        id: &str,
        previous: u32,
        sign_count: u32,
        backup_state: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.record_passkey_use_row(user, id, previous, sign_count, backup_state, now)
            .await
    }

    async fn put_challenge(&self, challenge: ChallengeRecord) -> Result<()> {
        self.put_challenge_row(&challenge).await
    }

    async fn delete_expired_challenges(&self, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("DELETE FROM webauthn_challenges WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn take_challenge(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<ChallengeRecord>> {
        self.take_challenge_row(id, now).await
    }

    async fn clear_two_factor(&self, user: &UserId) -> Result<usize> {
        self.clear_two_factor_rows(user).await
    }

    async fn seal_plaintext(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<(u64, u64)> {
        // Row locks only: a second copy waits, then finds the rows no longer match.
        let mut tx = self.pool.begin().await.map_err(db)?;
        let seeds = crate::two_factor::seal_plaintext_seeds_in(&mut tx, seed).await?;
        let secrets = crate::webhook::seal_plaintext_secrets_in(&mut tx, secret).await?;
        tx.commit().await.map_err(db)?;
        Ok((seeds, secrets))
    }

    async fn count_plaintext(&self) -> Result<(u64, u64)> {
        let (seeds, secrets): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM account_factors WHERE NOT encrypted),
                    (SELECT count(*) FROM webhook_secrets WHERE NOT encrypted)",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok((
            stored(seeds, "unencrypted seeds")?,
            stored(secrets, "unencrypted secrets")?,
        ))
    }

    async fn reseal_all(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<Option<NewSecret>> + Send + Sync),
    ) -> Result<(u64, u64)> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let seeds = crate::two_factor::reseal_seeds_in(&mut tx, seed).await?;
        let secrets = crate::webhook::reseal_secrets_in(&mut tx, secret).await?;
        tx.commit().await.map_err(db)?;
        Ok((seeds, secrets))
    }

    async fn reseal_factor_seeds(
        &self,
        reseal: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64> {
        self.reseal_seed_rows(reseal).await
    }

    async fn purge_account_with_events(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
        reserved_until: DateTime<Utc>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountPurge> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query("SELECT * FROM users WHERE id = $1 AND kind = 'user' FOR UPDATE")
            .bind(user.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
        let Some(row) = row else {
            return Ok(AccountPurge::NoAccount);
        };
        let record = account_from(&row)?;
        if record.disabled_at.is_none() {
            return Ok(AccountPurge::NotDisabled);
        }
        self.queue_events(&mut tx, events).await?;
        hold_account_locks(&mut tx, user).await?;
        // Before the tokens go: the locks are found through them.
        self.release_agent_locks(&mut tx, Ended::Account(user), now, agents)
            .await?;
        revoke_invitations_of(&mut tx, user, now).await?;
        // Before the delete: it cascades to account_emails.
        sqlx::query(
            "UPDATE server_invitations SET email = NULL
             WHERE used_by = $1 OR email IN (
                 SELECT email FROM users WHERE id = $1
                 UNION ALL SELECT address FROM account_emails WHERE user_id = $1)",
        )
        .bind(user.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        for statement in [
            "DELETE FROM memberships WHERE user_id = $1",
            "DELETE FROM tokens WHERE user_id = $1",
            "DELETE FROM invites WHERE created_by = $1",
            "DELETE FROM ssh_keys WHERE user_id = $1",
            "DELETE FROM sessions WHERE user_id = $1",
            "DELETE FROM org_repo_creation_rules WHERE kind = 'user' AND subject = $1",
            "DELETE FROM users WHERE id = $1",
        ] {
            sqlx::query(statement)
                .bind(user.as_str())
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        sqlx::query(
            "INSERT INTO name_reservations (name, reserved_at, reserved_until) VALUES ($1, $2, $3)
             ON CONFLICT (name) DO UPDATE SET reserved_at = $2, reserved_until = $3",
        )
        .bind(user.as_str().to_lowercase())
        .bind(now)
        .bind(reserved_until)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(AccountPurge::Purged(record))
    }

    async fn name_reservation(&self, name: &str) -> Result<Option<NameReservation>> {
        let row = sqlx::query("SELECT * FROM name_reservations WHERE name = $1")
            .bind(name.to_lowercase())
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        Ok(row.as_ref().map(reservation_from))
    }

    async fn expired_name_reservations(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<NameReservation>> {
        let rows = sqlx::query(
            "SELECT * FROM name_reservations WHERE reserved_until <= $1
             ORDER BY reserved_until, name LIMIT $2",
        )
        .bind(now)
        .bind(row_limit(limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows.iter().map(reservation_from).collect())
    }

    async fn make_name_reservation_permanent(&self, name: &str) -> Result<bool> {
        let done =
            sqlx::query("UPDATE name_reservations SET reserved_until = NULL WHERE name = $1")
                .bind(name.to_lowercase())
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn release_name_reservation(&self, name: &str) -> Result<bool> {
        let done = sqlx::query("DELETE FROM name_reservations WHERE name = $1")
            .bind(name.to_lowercase())
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn server_settings(&self) -> Result<Option<ServerSettings>> {
        let row = sqlx::query(
            "SELECT initialised_at, server_name, public_url, registration, access_mode, two_factor_since, two_factor_grace_days FROM server_settings",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|row| {
            Ok(ServerSettings {
                initialised_at: row.get("initialised_at"),
                server_name: row.get("server_name"),
                public_url: row.get("public_url"),
                registration: row
                    .get::<Option<String>, _>("registration")
                    .map(registration_from),
                access_mode: access_mode_from(row.get("access_mode")),
                two_factor: crate::two_factor::server_two_factor(&row),
            })
        })
        .transpose()
    }

    async fn complete_setup_with_events(
        &self,
        admin: NewAccount,
        settings: ServerSettings,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let claimed = sqlx::query(
            "INSERT INTO server_settings (initialised_at, server_name, public_url, registration, access_mode, two_factor_since, two_factor_grace_days)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (singleton) DO NOTHING",
        )
        .bind(settings.initialised_at)
        .bind(settings.server_name)
        .bind(settings.public_url)
        .bind(settings.registration.map(RegistrationMode::as_str))
        .bind(settings.access_mode.as_str())
        .bind(settings.two_factor.map(|p| p.since))
        .bind(
            settings
                .two_factor
                .map(|p| column_i32(p.grace_days, "grace days"))
                .transpose()?,
        )
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if claimed.rows_affected() == 0 {
            return Ok(false);
        }
        let created = sqlx::query(
            "INSERT INTO users (id, account_id, created_at, email, password_hash, signup, is_admin)
             VALUES ($1, $2, $3, $4, $5, $6, true) ON CONFLICT (id) DO NOTHING",
        )
        .bind(admin.user.as_str())
        .bind(admin.id.as_str())
        .bind(admin.created_at)
        .bind(admin.email)
        .bind(admin.password_hash)
        .bind(admin.signup.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if created.rows_affected() == 0 {
            return Err(PynError::UserExists(admin.user));
        }
        self.queue_events(&mut tx, events).await?;
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn set_access_mode(&self, mode: AccessMode) -> Result<Option<AccessMode>> {
        let row = sqlx::query(
            "UPDATE server_settings s SET access_mode = $1
             FROM (SELECT singleton, access_mode FROM server_settings FOR UPDATE) old
             WHERE s.singleton = old.singleton RETURNING old.access_mode",
        )
        .bind(mode.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|row| access_mode_from(row.get("access_mode"))))
    }

    async fn set_registration_mode(
        &self,
        mode: RegistrationMode,
    ) -> Result<Option<Option<RegistrationMode>>> {
        let row = sqlx::query(
            "UPDATE server_settings s SET registration = $1
             FROM (SELECT singleton, registration FROM server_settings FOR UPDATE) old
             WHERE s.singleton = old.singleton RETURNING old.registration",
        )
        .bind(mode.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(row.map(|row| {
            row.get::<Option<String>, _>("registration")
                .map(registration_from)
        }))
    }

    async fn set_server_two_factor(&self, policy: Option<TwoFactorPolicy>) -> Result<bool> {
        self.set_server_two_factor_row(policy).await
    }

    async fn org_two_factor(&self, org: &UserId) -> Result<Option<TwoFactorPolicy>> {
        self.org_two_factor_row(org).await
    }

    async fn set_org_two_factor(
        &self,
        org: &UserId,
        policy: Option<TwoFactorPolicy>,
    ) -> Result<Option<TwoFactorPolicy>> {
        self.set_org_two_factor_row(org, policy).await
    }

    async fn member_two_factor(&self, user: &UserId) -> Result<Vec<(UserId, TwoFactorPolicy)>> {
        self.member_two_factor_rows(user).await
    }

    async fn add_notice(&self, notice: NoticeRecord) -> Result<()> {
        self.add_notice_row(notice).await
    }

    async fn notices_of(&self, user: &UserId) -> Result<Vec<NoticeRecord>> {
        self.notices_rows(user).await
    }

    async fn dismiss_notice(&self, user: &UserId, id: &str) -> Result<bool> {
        self.dismiss_notice_row(user, id).await
    }
}

#[async_trait]
impl RateLimitStore for PgMetadataStore {
    async fn hit(&self, key: &str, window: Duration, now: DateTime<Utc>) -> Result<RateState> {
        let row = sqlx::query(
            "INSERT INTO rate_limits (key, count, resets_at)
             VALUES ($1, 1, COALESCE($2::timestamptz, now()) + make_interval(secs => $3))
             ON CONFLICT (key) DO UPDATE SET
                count = CASE WHEN rate_limits.resets_at <= COALESCE($2::timestamptz, now()) THEN 1 ELSE rate_limits.count + 1 END,
                resets_at = CASE WHEN rate_limits.resets_at <= COALESCE($2::timestamptz, now()) THEN EXCLUDED.resets_at ELSE rate_limits.resets_at END
             RETURNING count, resets_at",
        )
        .bind(key)
        .bind(self.bound_now(now))
        .bind(window.num_seconds() as f64)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        Ok(RateState {
            count: stored(row.get::<i32, _>("count"), "count")?,
            resets_at: row.get("resets_at"),
        })
    }

    async fn state(&self, key: &str, now: DateTime<Utc>) -> Result<Option<RateState>> {
        let row = sqlx::query(
            "SELECT count, resets_at FROM rate_limits WHERE key = $1 AND resets_at > COALESCE($2, now())",
        )
        .bind(key)
        .bind(self.bound_now(now))
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.map(|r| {
            Ok(RateState {
                count: stored(r.get::<i32, _>("count"), "count")?,
                resets_at: r.get("resets_at"),
            })
        })
        .transpose()
    }

    async fn refund(&self, key: &str, now: DateTime<Utc>) -> Result<()> {
        let now = self.bound_now(now);
        sqlx::query(
            "DELETE FROM rate_limits
             WHERE key = $1 AND count <= 1 AND resets_at > COALESCE($2::timestamptz, now())",
        )
        .bind(key)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        sqlx::query(
            "UPDATE rate_limits SET count = count - 1
             WHERE key = $1 AND count > 1 AND resets_at > COALESCE($2::timestamptz, now())",
        )
        .bind(key)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn reset(&self, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM rate_limits WHERE key = $1")
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn sweep(&self, now: DateTime<Utc>) -> Result<()> {
        sqlx::query("DELETE FROM rate_limits WHERE resets_at <= COALESCE($1, now())")
            .bind(self.bound_now(now))
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }
}

/// Whether the user belongs to the organization; the share lock keeps `remove_org_member` out until the transaction ends.
async fn hold_membership(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &UserId,
    user: &UserId,
) -> Result<bool> {
    sqlx::query("SELECT 1 FROM org_members WHERE org = $1 AND user_id = $2 FOR SHARE")
        .bind(org.as_str())
        .bind(user.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map(|row| row.is_some())
        .map_err(db)
}

/// Locks the organization's member rows; returns the user's role and the number of owners.
async fn locked_member(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &UserId,
    user: &UserId,
) -> Result<Option<(MaybeKnown<OrgRole>, usize)>> {
    let rows = sqlx::query("SELECT user_id, role FROM org_members WHERE org = $1 FOR UPDATE")
        .bind(org.as_str())
        .fetch_all(&mut **tx)
        .await
        .map_err(db)?;
    let mut found = None;
    let mut owners = 0;
    for r in &rows {
        let role = org_role_from(r.get("role")).map_or(MaybeKnown::Unknown, MaybeKnown::Known);
        owners += usize::from(role == MaybeKnown::Known(OrgRole::Owner));
        if r.get::<String, _>("user_id") == user.as_str() {
            found = Some(role);
        }
    }
    Ok(found.map(|role| (role, owners)))
}

fn member_creation_from(stored: &str) -> MemberCreation {
    known("member creation setting", stored, "none").unwrap_or(MemberCreation::None)
}

/// The creation policy as far as this release reads it. What it cannot read never allows: an allow is skipped,
/// anything else denies, and a deny for an unknown subject leaves creating to the owners.
fn policy_from(base: Option<String>, rows: &[PgRow]) -> RepoPolicy {
    let mut base = base.map_or(MemberCreation::None, |b| member_creation_from(&b));
    let mut rules = Vec::new();
    let mut owners_only = false;
    for row in rows {
        let instead = "a rule that allows nothing";
        let effect: Option<CreationEffect> = known("creation effect", row.get("effect"), instead);
        let scope = known("creation scope", row.get("scope"), instead);
        let subject = known("subject kind", row.get("kind"), instead)
            .and_then(|kind| CreationSubject::parse(kind, row.get("subject")).ok());
        match (effect, subject, scope) {
            (Some(CreationEffect::Allow), Some(subject), Some(scope)) => rules.push(CreationRule {
                subject,
                effect: CreationEffect::Allow,
                scope,
            }),
            (Some(CreationEffect::Allow), ..) => {}
            (_, Some(subject), scope) => rules.push(CreationRule {
                subject,
                effect: CreationEffect::Deny,
                scope: scope.unwrap_or(CreationScope::Both),
            }),
            (_, None, _) => owners_only = true,
        }
    }
    if owners_only {
        base = MemberCreation::None;
        rules.retain(|r| r.effect == CreationEffect::Deny);
    }
    RepoPolicy { base, rules }
}

fn org_settings_row(row: &PgRow) -> OrgSettings {
    OrgSettings {
        exclusive_read_only: row.get("exclusive_read_only"),
        base_role: row
            .get::<Option<String>, _>("base_role")
            .and_then(|r| role_from(&r)),
        agent_tokens: row.get("agent_tokens"),
    }
}
