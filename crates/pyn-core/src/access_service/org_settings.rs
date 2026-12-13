//! An organization's repository defaults, read and changed by its owners.

use super::*;
use crate::org_settings::{OrgSettingsChange, ReadOnlyDefault};

impl AccessService {
    /// The organization's repository defaults. Owners only.
    pub async fn org_settings(&self, actor: &Identity, org: &UserId) -> Result<OrgSettings> {
        actor.require_org_grant(org, ORG_ADMINISTRATION_READ)?;
        self.org(org).await?;
        self.require_org_owner(org, &actor.user).await?;
        self.store.org_settings(org).await
    }

    /// Replaces the organization's repository defaults. Owners only; a change is recorded in the organization log.
    pub async fn set_org_settings(
        &self,
        actor: &Identity,
        org: &UserId,
        change: impl Into<OrgSettingsChange>,
    ) -> Result<OrgSettings> {
        actor.refuse_agent()?;
        actor.require_org_grant(org, ORG_ADMINISTRATION_WRITE)?;
        self.org(org).await?;
        self.require_org_owner(org, &actor.user).await?;
        self.ensure_owner_writable(org).await?;
        let (old, settings) = self
            .store
            .set_org_settings(
                org,
                change.into(),
                self.clock.now(),
                Some(&self.agent_release_event()),
            )
            .await?;
        let show = |v: Option<String>| v.unwrap_or_else(|| "unset".to_string());
        let mut changes = Vec::new();
        if old.exclusive_read_only != settings.exclusive_read_only {
            changes.push(format!(
                "exclusive_read_only: {} -> {}",
                show(old.exclusive_read_only.map(|b| b.to_string())),
                show(settings.exclusive_read_only.map(|b| b.to_string()))
            ));
        }
        if old.base_role != settings.base_role {
            changes.push(format!(
                "base_role: {} -> {}",
                show(old.base_role.map(|r| r.to_string())),
                show(settings.base_role.map(|r| r.to_string()))
            ));
        }
        if old.agent_tokens != settings.agent_tokens {
            let word = |on: bool| if on { "on" } else { "off" };
            changes.push(format!(
                "agent_tokens: {} -> {}",
                word(old.agent_tokens),
                word(settings.agent_tokens)
            ));
        }
        for detail in changes {
            self.record(
                AuditScope::Org(org.clone()),
                actor.into(),
                AuditAction::OrgSettingChanged,
                detail,
            )
            .await?;
        }
        Ok(settings)
    }

    /// The effective read-only default for a repository owned by `owner`, given its policy file's setting.
    pub async fn read_only_default(
        &self,
        owner: &UserId,
        file: Option<bool>,
    ) -> Result<ReadOnlyDefault> {
        let org = match file {
            Some(_) => None,
            None => self.store.org_settings(owner).await?.exclusive_read_only,
        };
        Ok(ReadOnlyDefault::resolve(file, org))
    }
}
