//! Agent tokens: how one is made, what others are told of one, and the release of its locks when it ends.

use std::sync::{Mutex, PoisonError};

use chrono::SubsecRound;

use super::*;
use crate::RepoPath;
use crate::access::{AgentAccess, GrantScope};
use crate::limit_events::{AgentRelease, AgentReleased};

fn invalid(why: impl Into<String>) -> PynError {
    PynError::InvalidRequest(why.into())
}

impl AccessService {
    /// The grants of a requested agent token. It has no resource owner, so each grant must add something its person
    /// holds in at least one chosen repository; what they may do in each is the ceiling at use time.
    pub(super) async fn agent_grants(
        &self,
        actor: &Identity,
        req: &NewToken,
        access: AgentAccess,
    ) -> Result<BTreeMap<TokenResource, GrantLevel>> {
        if req.name != req.name.trim() || req.name.chars().any(char::is_control) {
            return Err(invalid(
                "an agent's name has no control characters or surrounding spaces",
            ));
        }
        if req.owner != actor.user {
            return Err(invalid(
                "an agent token has no resource owner: it reaches the repositories its account can use",
            ));
        }
        if req.repo_access == RepoAccess::Public {
            return Err(invalid(
                "an agent token reaches selected repositories or all of them, not public",
            ));
        }
        let grants = match access {
            AgentAccess::Full if !req.grants.is_empty() => {
                return Err(invalid("full_access takes no list of permissions"));
            }
            AgentAccess::Full => Self::token_grants(&NewToken {
                grants: TokenRecord::full_grants(),
                ..req.clone()
            })?,
            AgentAccess::Granted => Self::token_grants(req)?,
        };
        if let Some(other) = grants.keys().find(|r| r.scope() != GrantScope::Repository) {
            return Err(invalid(format!(
                "{} is not a repository permission: an agent token takes only those",
                other.as_str()
            )));
        }
        let selected = req.repo_access == RepoAccess::Selected;
        let repos = match selected {
            true => req.repos.clone(),
            false => self.repos_of(&actor.user).await?,
        };
        let mut held = BTreeSet::new();
        if selected && let Some(registry) = &self.registry {
            let blocking = self.store.orgs_blocking_agents().await?;
            for repo in &repos {
                if let Some(owner) = registry.get_repo(repo).await?.map(|r| r.owner)
                    && blocking.contains(&owner)
                {
                    return Err(PynError::AgentTokensBlocked(owner));
                }
            }
        }
        for repo in &repos {
            let here = self.principal_in(repo, actor).await?.permissions;
            if selected && here.is_empty() {
                return Err(PynError::Forbidden(Permission::Read));
            }
            held.extend(here);
        }
        // Every repository means the ones still to come too, so having none yet is no reason to refuse.
        if access == AgentAccess::Granted && !repos.is_empty() {
            let somewhere = Principal {
                permissions: held,
                ..Principal::unrestricted(actor.user.clone())
            };
            Self::require_grants_held(&somewhere, &grants)?;
        }
        Ok(grants)
    }

    /// Builds `lock.expired` for each lock released with an agent token, as for a lapsed lease but timed at the release, in the
    /// microseconds a stored lease has: no audit entry.
    pub(super) fn agent_release_event(
        &self,
    ) -> impl Fn(AgentRelease<'_>) -> Result<AgentReleased> + Send + Sync + '_ {
        move |r| {
            Ok(self
                .draft(DomainEvent::LockExpired {
                    owner: r.owner.clone(),
                    owner_id: r.owner_id.clone(),
                    repo: r.repo.to_string(),
                    repo_id: r.repo_id.clone(),
                    path: r.lock.path.clone(),
                    holder: r.lock.holder.account().clone(),
                    expires_at: self.clock.now().trunc_subsecs(6),
                })?
                .into())
        }
    }

    /// Builds `lock.released` for each lock released as `by` does by hand, noting where for its audit entry.
    pub(super) fn agent_release_by_hand<'a>(
        &'a self,
        by: Actor<'a>,
        released: &'a Mutex<Vec<(RepoId, RepoPath)>>,
    ) -> impl Fn(AgentRelease<'_>) -> Result<AgentReleased> + Send + Sync + 'a {
        let in_store = self.log_in_store();
        move |r| {
            let draft = self.draft(DomainEvent::LockReleased {
                owner: r.owner.clone(),
                owner_id: r.owner_id.clone(),
                repo: r.repo.to_string(),
                repo_id: r.repo_id.clone(),
                path: r.lock.path.clone(),
                holder: r.lock.holder.account().clone(),
                reason: None,
                acting_admin: by.acting_admin.cloned(),
            })?;
            released
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((r.repo_id.clone(), r.lock.path.clone()));
            Ok(AgentReleased {
                event: draft,
                audit: in_store.then(|| self.hand_release_entry(by, &r.lock.path)),
            })
        }
    }

    fn hand_release_entry(&self, by: Actor<'_>, path: &RepoPath) -> NewAuditEvent {
        NewAuditEvent {
            at: self.clock.now(),
            actor: by.user.clone(),
            acting_admin: by.acting_admin.cloned(),
            action: AuditAction::Release,
            path: Some(path.clone()),
            detail: "released".to_string(),
            times: BTreeMap::new(),
        }
    }

    /// Whether the audit log is kept by the access store itself, which then wrote the entries with the release.
    fn log_in_store(&self) -> bool {
        let Some(audit) = &self.audit else {
            return false;
        };
        let mut log: &dyn AuditStore = audit.as_ref();
        while let Some(inner) = log.inner() {
            log = inner;
        }
        std::ptr::addr_eq(std::ptr::from_ref(log), Arc::as_ptr(&self.store))
    }

    /// The audit entry of each lock `by` released by hand, unless the store wrote it with the release.
    pub(super) async fn record_hand_releases(
        &self,
        by: Actor<'_>,
        released: Mutex<Vec<(RepoId, RepoPath)>>,
    ) -> Result<()> {
        let Some(store) = &self.audit else {
            return Ok(());
        };
        let in_store = self.log_in_store();
        let released = released
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for (repo, path) in released {
            let scope = AuditScope::Repo(repo);
            let entry = self.hand_release_entry(by, &path);
            if !in_store {
                store.record(&scope, entry).await?;
            } else if store.inner().is_some() {
                store.appended(&scope, &[entry]);
            }
        }
        Ok(())
    }

    /// Releases locks of agent tokens a server of the previous release ended, which knows nothing of them.
    pub async fn release_orphaned_agent_locks(&self) -> Result<u64> {
        self.store
            .release_orphaned_agent_locks(self.clock.now(), Some(&self.agent_release_event()))
            .await
    }
}
