use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pyn_core::{
    AccessService, AccountKind, BranchAction, DomainEvent, EventDraft, LimitEvents, LimitKind,
    LimitReached, PullAction, PynError, Result, RevisionKind, Visibility, WebhookStore,
};
use pyn_proto::{
    AccountApprovedData, AccountCreatedData, AccountDeletedData, AccountDeletionRestoredData,
    AccountDeletionScheduledData, AccountDisabledData, AccountEnabledData, AccountRenamedData,
    BranchEventData, Event, EventData, LimitKind as WireLimitKind, Limits, LockAcquiredData,
    LockExpiredData, LockExpiringData, LockForcedData, LockReleasedData, MemberChangedData,
    OrganizationCreatedData, OrganizationDeletedData, OwnerFrozenData, OwnerKind,
    OwnerLimitReachedData, OwnerLimitsChangedData, OwnerUnfrozenData, PingData, PolicyChangedData,
    PullRequestEventData, PullReviewedData, RepositoryCreatedData, RepositoryDeletedData,
    RepositoryRenamedData, RepositoryStorageCapChangedData, RevisionCreatedData,
};

/// Builds webhook envelopes for the domain's limit refusals.
pub struct WebhookLimitEvents {
    store: Arc<dyn WebhookStore>,
    public_url: String,
    access: OnceLock<Weak<AccessService>>,
}

impl WebhookLimitEvents {
    pub fn new(store: Arc<dyn WebhookStore>, public_url: String) -> Self {
        Self {
            store,
            public_url,
            access: OnceLock::new(),
        }
    }

    /// Names the server as `access` does (the address recorded at setup, else the configured one) from here on.
    pub fn follow(&self, access: &Arc<AccessService>) {
        let _ = self.access.set(Arc::downgrade(access));
    }

    fn server(&self) -> String {
        self.access
            .get()
            .and_then(Weak::upgrade)
            .map_or_else(|| self.public_url.clone(), |a| a.public_url())
    }
}

impl WebhookLimitEvents {
    fn envelope(&self, data: EventData, now: DateTime<Utc>) -> Result<EventDraft> {
        let event_type = data.event_type().to_string();
        let mut event = Event::new(pyn_core::webhook::event_id()?, now, self.server(), data);
        (event.request_id, event.operation_id) = pyn_core::correlation::outbound_ids();
        let payload =
            serde_json::to_string(&event).map_err(|e| PynError::Storage(e.to_string()))?;
        Ok(EventDraft {
            event_type,
            payload,
            at: now,
            repo_id: None,
            owner_id: None,
        })
    }
}

fn owner_kind(kind: AccountKind) -> OwnerKind {
    match kind {
        AccountKind::User => OwnerKind::User,
        AccountKind::Org => OwnerKind::Org,
    }
}

fn name(user: pyn_core::UserId) -> String {
    user.to_string()
}

#[async_trait]
impl LimitEvents for WebhookLimitEvents {
    async fn record(&self, fact: LimitReached, now: DateTime<Utc>) -> Result<()> {
        let (limit, kind) = match fact.kind {
            LimitKind::Repositories => ("repositories", WireLimitKind::Repositories),
            LimitKind::Members => ("members", WireLimitKind::Members),
            LimitKind::StorageBytes => ("storage_bytes", WireLimitKind::StorageBytes),
            LimitKind::Locks => ("locks", WireLimitKind::Locks),
        };
        let draft = self.envelope(
            EventData::OwnerLimitReached(OwnerLimitReachedData {
                owner: fact.owner.to_string(),
                owner_id: fact.owner_id.to_string(),
                limit: kind,
                value: fact.value,
            }),
            now,
        )?;
        self.store
            .append_limit_reached(&fact.owner, &fact.owner_id, limit, &draft.payload, now)
            .await?;
        Ok(())
    }

    fn draft(&self, event: DomainEvent, now: DateTime<Utc>) -> Result<EventDraft> {
        let repo_id = event.repo_id().map(|r| r.to_string());
        let org_owner = event.org_event_owner().map(|o| o.to_string());
        let data = match event {
            DomainEvent::AccountCreated {
                user,
                user_id,
                pending_approval,
            } => EventData::AccountCreated(AccountCreatedData {
                user: name(user),
                user_id: user_id.to_string(),
                pending_approval,
            }),
            DomainEvent::AccountApproved {
                user,
                user_id,
                actor,
            } => EventData::AccountApproved(AccountApprovedData {
                user: name(user),
                user_id: user_id.to_string(),
                actor: name(actor),
            }),
            DomainEvent::AccountDisabled {
                user,
                user_id,
                actor,
                reason,
            } => EventData::AccountDisabled(AccountDisabledData {
                user: name(user),
                user_id: user_id.to_string(),
                actor: name(actor),
                reason,
            }),
            DomainEvent::AccountEnabled {
                user,
                user_id,
                actor,
            } => EventData::AccountEnabled(AccountEnabledData {
                user: name(user),
                user_id: user_id.to_string(),
                actor: name(actor),
            }),
            DomainEvent::AccountDeletionScheduled {
                user,
                user_id,
                actor,
                by_owner,
                reason,
                purge_at,
            } => EventData::AccountDeletionScheduled(AccountDeletionScheduledData {
                user: name(user),
                user_id: user_id.to_string(),
                actor: name(actor),
                by_owner,
                reason,
                purge_at,
            }),
            DomainEvent::AccountDeletionRestored { user, user_id } => {
                EventData::AccountDeletionRestored(AccountDeletionRestoredData {
                    user: name(user),
                    user_id: user_id.to_string(),
                })
            }
            DomainEvent::AccountDeleted {
                user,
                user_id,
                actor,
                reason,
            } => EventData::AccountDeleted(AccountDeletedData {
                user: name(user),
                user_id: user_id.to_string(),
                actor: name(actor),
                reason,
            }),
            DomainEvent::AccountRenamed {
                old_name,
                new_name,
                user_id,
                actor,
            } => EventData::AccountRenamed(AccountRenamedData {
                old_name: name(old_name),
                new_name: name(new_name),
                user_id: user_id.to_string(),
                actor: name(actor),
            }),
            DomainEvent::OrganizationCreated {
                name: org,
                org_id,
                owner,
                owner_id,
                actor,
            } => EventData::OrganizationCreated(OrganizationCreatedData {
                name: name(org),
                org_id: org_id.to_string(),
                owner: name(owner),
                owner_id: owner_id.to_string(),
                actor: name(actor),
            }),
            DomainEvent::OrganizationDeleted {
                name: org,
                org_id,
                actor,
            } => EventData::OrganizationDeleted(OrganizationDeletedData {
                name: name(org),
                org_id: org_id.to_string(),
                actor: name(actor),
            }),
            DomainEvent::RepositoryCreated {
                repo_id,
                owner,
                owner_id,
                name: repo,
                visibility,
                actor,
            } => EventData::RepositoryCreated(RepositoryCreatedData {
                repo_id: repo_id.to_string(),
                owner: name(owner),
                owner_id: owner_id.to_string(),
                name: repo,
                visibility: match visibility {
                    Visibility::Public => pyn_proto::Visibility::Public,
                    Visibility::Private => pyn_proto::Visibility::Private,
                },
                actor: name(actor),
            }),
            DomainEvent::RepositoryRenamed {
                repo_id,
                owner,
                owner_id,
                name: repo,
                previous_name,
                actor,
            } => EventData::RepositoryRenamed(RepositoryRenamedData {
                repo_id: repo_id.to_string(),
                owner: name(owner),
                owner_id: owner_id.to_string(),
                name: repo,
                previous_name,
                actor: name(actor),
            }),
            DomainEvent::RepositoryDeleted {
                repo_id,
                owner,
                owner_id,
                name: repo,
                actor,
            } => EventData::RepositoryDeleted(RepositoryDeletedData {
                repo_id: repo_id.to_string(),
                owner: name(owner),
                owner_id: owner_id.to_string(),
                name: repo,
                actor: name(actor),
            }),
            DomainEvent::RepositoryStorageCapChanged {
                repo_id,
                owner,
                owner_id,
                name: repo,
                storage_cap,
                actor,
            } => EventData::RepositoryStorageCapChanged(RepositoryStorageCapChangedData {
                repo_id: repo_id.to_string(),
                owner: name(owner),
                owner_id: owner_id.to_string(),
                name: repo,
                storage_cap,
                actor: name(actor),
            }),
            DomainEvent::OwnerLimitsChanged {
                owner,
                owner_id,
                kind,
                limits,
                actor,
            } => EventData::OwnerLimitsChanged(OwnerLimitsChangedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                kind: owner_kind(kind),
                limits: Limits {
                    repositories: limits.repositories,
                    members: limits.members,
                    owned_orgs: limits.owned_orgs,
                    storage_bytes: limits.storage_bytes,
                },
                actor: name(actor),
            }),
            DomainEvent::OwnerFrozen {
                owner,
                owner_id,
                kind,
                reason,
                actor,
            } => EventData::OwnerFrozen(OwnerFrozenData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                kind: owner_kind(kind),
                reason,
                actor: name(actor),
            }),
            DomainEvent::OwnerUnfrozen {
                owner,
                owner_id,
                kind,
                actor,
            } => EventData::OwnerUnfrozen(OwnerUnfrozenData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                kind: owner_kind(kind),
                actor: name(actor),
            }),
            DomainEvent::LockAcquired {
                owner,
                owner_id,
                repo,
                repo_id,
                path,
                holder,
                expires_at,
                acting_admin,
            } => EventData::LockAcquired(LockAcquiredData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                path: path.to_string(),
                holder: Some(name(holder)),
                expires_at,
                acting_admin: acting_admin.map(name),
            }),
            DomainEvent::LockReleased {
                owner,
                owner_id,
                repo,
                repo_id,
                path,
                holder,
                reason,
                acting_admin,
            } => EventData::LockReleased(LockReleasedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                path: path.to_string(),
                holder: Some(name(holder)),
                reason,
                acting_admin: acting_admin.map(name),
            }),
            DomainEvent::LockExpiring {
                owner,
                owner_id,
                repo,
                repo_id,
                path,
                holder,
                expires_at,
                renewable_until,
            } => EventData::LockExpiring(LockExpiringData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                path: path.to_string(),
                holder: Some(name(holder)),
                expires_at,
                renewable_until,
            }),
            DomainEvent::LockExpired {
                owner,
                owner_id,
                repo,
                repo_id,
                path,
                holder,
                expires_at,
            } => EventData::LockExpired(LockExpiredData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                path: path.to_string(),
                holder: Some(name(holder)),
                expires_at,
            }),
            DomainEvent::LockForced {
                owner,
                owner_id,
                repo,
                repo_id,
                path,
                holder,
                actor,
                reason,
                acting_admin,
            } => EventData::LockForced(LockForcedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                path: path.to_string(),
                holder: Some(name(holder)),
                actor: Some(name(actor)),
                reason,
                acting_admin: acting_admin.map(name),
            }),
            DomainEvent::RevisionCreated {
                owner,
                owner_id,
                repo,
                repo_id,
                branch,
                kind,
                head,
                previous,
                actor,
            } => EventData::RevisionCreated(RevisionCreatedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                branch,
                kind: match kind {
                    RevisionKind::Checkin => pyn_proto::RevisionKind::Checkin,
                    RevisionKind::Restore => pyn_proto::RevisionKind::Restore,
                    RevisionKind::Push => pyn_proto::RevisionKind::Push,
                    RevisionKind::Merge => pyn_proto::RevisionKind::Merge,
                    RevisionKind::FastForward => pyn_proto::RevisionKind::FastForward,
                },
                head: head.to_string(),
                previous: previous.map(|p| p.to_string()),
                actor: name(actor),
            }),
            DomainEvent::PolicyChanged {
                owner,
                owner_id,
                repo,
                repo_id,
                revision,
                commit,
                actor,
            } => EventData::PolicyChanged(PolicyChangedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                revision: Some(revision),
                commit: commit.to_string(),
                actor: name(actor),
            }),
            DomainEvent::MemberChanged {
                owner,
                owner_id,
                repo,
                repo_id,
                change,
                detail,
                actor,
            } => EventData::MemberChanged(MemberChangedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                change,
                detail,
                actor: name(actor),
            }),
            DomainEvent::BranchChanged {
                owner,
                owner_id,
                repo,
                repo_id,
                kind,
                branch,
                previous_name,
                head,
                actor,
            } => {
                let data = BranchEventData {
                    owner: name(owner),
                    owner_id: owner_id.to_string(),
                    repo,
                    repo_id: repo_id.to_string(),
                    branch,
                    previous_name,
                    head: head.map(|h| h.to_string()),
                    actor: name(actor),
                };
                match kind {
                    BranchAction::Created => EventData::BranchCreated(data),
                    BranchAction::Deleted => EventData::BranchDeleted(data),
                    BranchAction::Renamed => EventData::BranchRenamed(data),
                }
            }
            DomainEvent::PullChanged {
                owner,
                owner_id,
                repo,
                repo_id,
                kind,
                number,
                title,
                base,
                head,
                author,
                merge_commit,
                actor,
            } => {
                let data = PullRequestEventData {
                    owner: name(owner),
                    owner_id: owner_id.to_string(),
                    repo,
                    repo_id: repo_id.to_string(),
                    number,
                    title,
                    base,
                    head,
                    author: name(author),
                    merge_commit: merge_commit.map(|c| c.to_string()),
                    actor: name(actor),
                };
                match kind {
                    PullAction::Opened => EventData::PullOpened(data),
                    PullAction::Closed => EventData::PullClosed(data),
                    PullAction::Reopened => EventData::PullReopened(data),
                    PullAction::Merged => EventData::PullMerged(data),
                }
            }
            DomainEvent::PullReviewed {
                owner,
                owner_id,
                repo,
                repo_id,
                number,
                review,
                state,
                commit,
                reviewer,
            } => EventData::PullReviewed(PullReviewedData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo,
                repo_id: repo_id.to_string(),
                number,
                review,
                state,
                commit: commit.to_string(),
                reviewer: name(reviewer),
            }),
            DomainEvent::WebhookPing {
                owner,
                owner_id,
                repo,
                webhook_id,
                actor,
            } => EventData::Ping(PingData {
                owner: name(owner),
                owner_id: owner_id.to_string(),
                repo_id: repo.as_ref().map(|(_, id)| id.to_string()),
                repo: repo.map(|(name, _)| name),
                webhook_id,
                actor: name(actor),
            }),
        };
        Ok(EventDraft {
            repo_id,
            owner_id: org_owner,
            ..self.envelope(data, now)?
        })
    }
}
