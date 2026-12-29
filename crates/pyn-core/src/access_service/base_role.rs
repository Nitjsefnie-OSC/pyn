//! A repository's base role: the role every member of the owning organization holds on it.

use super::*;
use crate::repo::RepoRecord;

fn shown(role: Option<MaybeKnown<Role>>) -> String {
    role.map_or("none".to_string(), |r| r.to_string())
}

impl AccessService {
    /// The repository's base role; `None` when it has none or a user owns it.
    pub async fn base_role(&self, actor: &Principal, repo: &RepoId) -> Result<Option<Role>> {
        actor.require(Permission::ManageUsers)?;
        self.store.base_role(repo).await
    }

    /// Sets or clears the base role of an organization's repository. The actor must be able to grant both the old
    /// and the new role; a user-owned repository is `NotOrgRepo`.
    pub async fn set_base_role(
        &self,
        actor: &Principal,
        repo: &RepoId,
        role: Option<Role>,
    ) -> Result<Option<Role>> {
        actor.require(Permission::ManageUsers)?;
        let (org, _) = self.repo_org(repo).await?;
        self.ensure_repo_writable(repo).await?;
        if let Some(role) = role {
            self.require_can_grant(actor, repo, role).await?;
        }
        if let Some(current) = self.store.stored_base_role(repo).await?
            && !self.exempt_from_rank(actor, repo).await?
        {
            self.require_outranks(actor, repo, current).await?;
        }
        let new = role.map(MaybeKnown::Known);
        let events = self
            .member_event(repo, &actor.user, move |before| {
                (before != new).then(|| {
                    (
                        "base_role_changed",
                        format!("base role: {} -> {}", shown(before), shown(new)),
                    )
                })
            })
            .await?;
        let before = self
            .store
            .set_base_role_with_events(repo, &org, role, events.as_deref())
            .await?;
        if before != new {
            let detail = format!("base role: {} -> {}", shown(before), shown(new));
            self.record(repo, actor.into(), AuditAction::BaseRoleChanged, detail)
                .await?;
        }
        Ok(role)
    }

    /// Gives a new repository of an organization the organization's default base role, if it has one.
    pub(crate) async fn apply_default_base_role(
        &self,
        record: &RepoRecord,
        actor: Actor<'_>,
    ) -> Result<()> {
        let Some(role) = self.store.org_settings(&record.owner).await?.base_role else {
            return Ok(());
        };
        self.store
            .set_base_role(&record.id, &record.owner, Some(role))
            .await?;
        let detail = format!("base role: none -> {role} (organization default)");
        self.record(&record.id, actor, AuditAction::BaseRoleChanged, detail)
            .await
    }
}
