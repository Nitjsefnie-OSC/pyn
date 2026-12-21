//! Per-owner limits: set by server administrators and service credentials, visible to the owner.

use super::*;

/// An owner's own limits and the ones in force once the server default fills the gaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerLimits {
    pub id: AccountId,
    pub kind: AccountKind,
    pub own: Limits,
    pub effective: Limits,
    /// The resource owner whose storage budget the owner shares; `None` while it is in no group.
    pub resource_owner: Option<ResourceOwner>,
}

fn show(value: Option<u64>) -> String {
    value.map_or_else(|| "default".to_string(), |v| v.to_string())
}

impl AccessService {
    pub fn default_limits(&self) -> Limits {
        self.config.default_limits
    }

    /// The limits in force for the owner: its own, else the server default; all unset means unlimited.
    pub async fn effective_limits(&self, owner: &UserId) -> Result<Limits> {
        Ok(self
            .store
            .owner_limits(owner)
            .await?
            .or(self.config.default_limits))
    }

    /// The most organizations `user` may own: their limit, else the server default. Server administrators
    /// are exempt unless the server applies the limit to them; organizations have none.
    pub(super) async fn owned_org_cap(&self, user: &UserId) -> Result<Option<u64>> {
        if let Some(account) = self.store.account(user).await?
            && (account.kind == AccountKind::Org
                || (account.is_admin && !self.config.owned_orgs_cap_admins))
        {
            return Ok(None);
        }
        Ok(self.effective_limits(user).await?.owned_orgs)
    }

    /// The number of organizations `user` owns.
    pub async fn owned_org_count(&self, user: &UserId) -> Result<u64> {
        Ok(self
            .store
            .orgs_of(user)
            .await?
            .iter()
            .filter(|(_, role)| *role == OrgRole::Owner)
            .count() as u64)
    }

    /// The number of members of an organization.
    pub async fn member_count(&self, org: &UserId) -> Result<u64> {
        Ok(self.store.org_members(org).await?.len() as u64)
    }

    async fn limits_of(&self, account: &AccountRecord) -> Result<OwnerLimits> {
        let own = self.store.owner_limits(&account.user).await?;
        let mut effective = own.or(self.config.default_limits);
        match account.kind {
            AccountKind::User => effective.members = None,
            AccountKind::Org => effective.owned_orgs = None,
        }
        Ok(OwnerLimits {
            id: account.id.clone(),
            kind: account.kind,
            own,
            effective,
            resource_owner: self.store.resource_owner_of(&account.user).await?,
        })
    }

    /// The stable id of `user`, adding the account first if it was never seen.
    pub async fn account_id(&self, user: &UserId) -> Result<AccountId> {
        if let Some(account) = self.store.account(user).await? {
            return Ok(account.id);
        }
        self.store.ensure_user(user, self.clock.now()).await?;
        self.limits_account(user).await.map(|a| a.id)
    }

    pub(super) async fn limits_account(&self, owner: &UserId) -> Result<AccountRecord> {
        self.store
            .account(owner)
            .await?
            .ok_or_else(|| PynError::UserNotFound(owner.to_string()))
    }

    /// Server administrators and service credentials with `manage_limits` may see any owner; otherwise only the
    /// user themself or an owner of the organization, with a full-scope credential. The caller is authorized before the owner is
    /// looked up, so a missing, a user and an organization owner answer alike to someone who may not see them.
    pub async fn require_limits_view(
        &self,
        actor: &Identity,
        owner: &UserId,
    ) -> Result<AccountRecord> {
        if matches!(actor.credential, Credential::Service(_)) {
            self.require_admin_scope(actor, ServiceScope::ManageLimits)
                .await?;
        } else if !self.is_server_admin(actor).await? {
            actor.require_full_scope()?;
            if &actor.user == owner {
                return self.limits_account(owner).await;
            }
            return Err(match self.store.org_role(owner, &actor.user).await? {
                Some(OrgRole::Owner) => return self.limits_account(owner).await,
                Some(_) => PynError::NotOrgOwner(owner.to_string()),
                None => PynError::NotNamespaceOwner(owner.to_string()),
            });
        }
        self.limits_account(owner).await
    }

    /// Whether `actor` may set the storage cap of a repository under `owner`: the owner (an owner of the
    /// organization), a server administrator or a `manage_limits` credential. True when they act as an operator.
    pub async fn require_repo_cap_setter(&self, actor: &Identity, owner: &UserId) -> Result<bool> {
        let account = self.require_limits_view(actor, owner).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        let operator = matches!(actor.credential, Credential::Service(_))
            || self.is_server_admin(actor).await?;
        if !operator {
            actor.require_namespace_management()?;
        }
        Ok(operator)
    }

    /// Whether `actor` may see the space on disk: a server administrator or a `manage_limits` credential.
    pub async fn sees_disk_usage(&self, actor: &Identity) -> Result<bool> {
        match actor.credential {
            Credential::Service(_) => Ok(self
                .require_admin_scope(actor, ServiceScope::ManageLimits)
                .await
                .is_ok()),
            _ => self.is_server_admin(actor).await,
        }
    }

    /// The owner's limits, for the owner or an administrator.
    pub async fn owner_limits(&self, actor: &Identity, owner: &UserId) -> Result<OwnerLimits> {
        let account = self.require_limits_view(actor, owner).await?;
        self.limits_of(&account).await
    }

    /// Every owner with limits of their own. Server administrators and `manage_limits` only.
    pub async fn list_owner_limits(&self, actor: &Identity) -> Result<Vec<(UserId, OwnerLimits)>> {
        self.require_admin_scope(actor, ServiceScope::ManageLimits)
            .await?;
        let mut out = Vec::new();
        for (owner, _) in self.store.list_owner_limits().await? {
            if let Some(account) = self.store.account(&owner).await? {
                out.push((owner, self.limits_of(&account).await?));
            }
        }
        Ok(out)
    }

    /// Changes the owner's own limits. Lowering one below current use deletes nothing; it only stops growth.
    /// Server administrators and `manage_limits` only; an organization's log and the server's record it.
    pub async fn set_owner_limits(
        &self,
        actor: &Identity,
        owner: &UserId,
        change: LimitsChange,
    ) -> Result<OwnerLimits> {
        self.require_admin_scope(actor, ServiceScope::ManageLimits)
            .await?;
        let account = self.limits_account(owner).await?;
        Self::refuse_service_on_admin(actor, &account)?;
        if account.kind == AccountKind::User && change.members.is_some_and(|m| m.is_some()) {
            return Err(PynError::InvalidRequest(
                "only an organization has a member limit".into(),
            ));
        }
        if account.kind == AccountKind::Org && change.owned_orgs.is_some_and(|m| m.is_some()) {
            return Err(PynError::InvalidRequest(
                "only a user has an owned-organization limit".into(),
            ));
        }
        let change = change.validate()?;
        let own = self
            .store
            .update_owner_limits_with_events(owner, change, &|limits| {
                self.draft(DomainEvent::OwnerLimitsChanged {
                    owner: owner.clone(),
                    owner_id: account.id.clone(),
                    kind: account.kind,
                    limits: *limits,
                    actor: actor.user.clone(),
                })
            })
            .await?;
        let detail = format!(
            "{owner}: repositories {}, members {}, owned organizations {}, storage bytes {}",
            show(own.repositories),
            show(own.members),
            show(own.owned_orgs),
            show(own.storage_bytes)
        );
        if account.kind == AccountKind::Org {
            self.record(
                AuditScope::Org(owner.clone()),
                actor.into(),
                AuditAction::OwnerLimitsChanged,
                detail.clone(),
            )
            .await?;
        }
        self.record_server(actor.into(), AuditAction::OwnerLimitsChanged, detail)
            .await?;
        self.limits_of(&account).await
    }
}

#[async_trait]
impl StorageCaps for AccessService {
    async fn storage_cap(&self, owner: &UserId) -> Result<Option<u64>> {
        Ok(self.effective_limits(owner).await?.storage_bytes)
    }

    async fn group_cap(&self, owner: &UserId) -> Result<Option<GroupCap>> {
        let Some(group) = self.store.resource_owner_of(owner).await? else {
            return Ok(None);
        };
        let Some(max_bytes) = group.storage_bytes else {
            return Ok(None);
        };
        Ok(Some(GroupCap {
            owners: self.store.resource_owner_members(&group.id).await?,
            id: group.id,
            name: group.name,
            max_bytes,
        }))
    }
}
