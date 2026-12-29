//! Locks across one owner's repositories: the owner-wide list and the forced release of what it selects.

use super::*;
use crate::access::needs::LOCKS_READ;
use crate::access::{GrantLevel, GrantNeed, TokenResource};

const LOCKS_ADMIN: GrantNeed = GrantNeed::new(TokenResource::Locks, GrantLevel::Admin);

/// How soon a lease must end to count as expiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiringWithin {
    /// The server's `lock.expiring` lead.
    Lead,
    Within(Duration),
}

/// Narrows the locks of an owner's repositories; every field set must hold.
#[derive(Debug, Clone, Default)]
pub struct OwnerLockFilter {
    pub holder: Option<UserId>,
    /// A repository name of the owner, matched without regard to case.
    pub repo: Option<String>,
    /// Held at least this long.
    pub older_than: Option<Duration>,
    pub expiring: Option<ExpiringWithin>,
}

impl OwnerLockFilter {
    /// Whether it selects by holder or lease time, which an outsider is never shown.
    fn on_people(&self) -> bool {
        self.holder.is_some() || self.older_than.is_some() || self.expiring.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.on_people() && self.repo.is_none()
    }
}

/// A live lock in one of the owner's repositories. For an outsider only the path may be shown.
#[derive(Debug, Clone)]
pub struct OwnerLock {
    pub repo: RepoRecord,
    pub lock: Lock,
    pub outsider: bool,
}

/// A selected lock the forced release left in place, and why.
#[derive(Debug)]
pub struct OwnerLockRefusal {
    pub repo: RepoRecord,
    pub path: RepoPath,
    pub error: PynError,
}

#[derive(Debug, Default)]
pub struct ForcedReleases {
    pub released: Vec<OwnerLock>,
    pub refused: Vec<OwnerLockRefusal>,
}

/// An `owner/name/path` cursor as the repository address and the path.
type Readers = HashMap<crate::RepoId, Option<(RepoRecord, Principal)>>;

impl Repositories {
    /// One page of the live locks in `owner`'s repositories the caller may read, by address then path after `after`
    /// (`owner/name/path`), and the next cursor. A holder or time filter skips repositories where they are an outsider.
    pub async fn owner_locks(
        &self,
        who: &Identity,
        owner: &UserId,
        filter: &OwnerLockFilter,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<OwnerLock>, Option<String>)> {
        let after = after.map(crate::paging::repo_path_cursor).transpose()?;
        let (mut found, _) = self.select_locks(who, owner, filter, false).await?;
        if let Some((address, path)) = &after {
            found.retain(|l| {
                (l.repo.address().as_str(), l.lock.path.as_str()) > (address.as_str(), *path)
            });
        }
        Ok(crate::paging::cut(found, limit, |l| {
            format!("{}/{}", l.repo.address(), l.lock.path)
        }))
    }

    /// Removes each lock the filter selects where the caller holds a role, on its own and audited there with `reason`.
    /// A lock without `force_unlock` (or a token's `locks` admin) or gone by then is refused; the others still go.
    pub async fn force_unlock_owner_locks(
        &self,
        who: &Identity,
        owner: &UserId,
        filter: &OwnerLockFilter,
        reason: &str,
    ) -> Result<ForcedReleases> {
        // An agent without the grant is refused as a whole, not lock by lock.
        if who.agent().is_some() {
            who.require_grant(LOCKS_ADMIN)?;
        }
        if reason.trim().is_empty() {
            return Err(PynError::InvalidRequest(
                "a reason is required to force an unlock".into(),
            ));
        }
        if filter.is_empty() {
            return Err(PynError::InvalidRequest(
                "select the locks to release by holder, age, expiry or repository".into(),
            ));
        }
        let (found, readers) = self.select_locks(who, owner, filter, true).await?;
        let mut out = ForcedReleases::default();
        for OwnerLock { repo, lock, .. } in found {
            let Some(Some((_, principal))) = readers.get(&repo.id) else {
                continue;
            };
            let refusal = |error| OwnerLockRefusal {
                repo: repo.clone(),
                path: lock.path.clone(),
                error,
            };
            if let Err(e) = who
                .require_grant(LOCKS_ADMIN)
                .and_then(|()| principal.require_need(LOCKS_ADMIN))
            {
                out.refused.push(refusal(e));
                continue;
            }
            let service = self.service_for(&repo).await?;
            match service.force_unlock(&lock.path, principal, reason).await {
                Ok(removed) => out.released.push(OwnerLock {
                    repo,
                    lock: removed,
                    outsider: false,
                }),
                Err(e @ PynError::NotLocked(_)) => out.refused.push(refusal(e)),
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// The live locks the filter selects, sorted by address then path, and the caller's standing in each repository
    /// looked at. `members_only` skips the repositories where the caller is an outsider.
    async fn select_locks(
        &self,
        who: &Identity,
        owner: &UserId,
        filter: &OwnerLockFilter,
        members_only: bool,
    ) -> Result<(Vec<OwnerLock>, Readers)> {
        let mut readers = Readers::new();
        if matches!(who.credential, Credential::Service(_)) {
            return Ok((Vec::new(), readers));
        }
        let now = self.clock.now();
        let expiring = filter.expiring.map(|e| match e {
            ExpiringWithin::Lead => self.lock_expiring_lead(),
            ExpiringWithin::Within(d) => d,
        });
        let hide_outsiders = members_only || filter.on_people();
        let mut out = Vec::new();
        for (id, lock) in self.meta.list_locks_in_namespace(owner, now).await? {
            let selected = filter.holder.as_ref().is_none_or(|h| {
                lock.holder
                    .account()
                    .as_str()
                    .eq_ignore_ascii_case(h.as_str())
            }) && filter
                .older_than
                .is_none_or(|d| lock.acquired_at <= now - d)
                && expiring.is_none_or(|d| lock.expires_at <= now + d);
            if !selected {
                continue;
            }
            if !readers.contains_key(&id) {
                let reader = self
                    .lock_reader(&id, who, filter.repo.as_deref(), hide_outsiders)
                    .await?;
                readers.insert(id.clone(), reader);
            }
            if let Some(Some((record, principal))) = readers.get(&id) {
                out.push(OwnerLock {
                    repo: record.clone(),
                    lock,
                    outsider: principal.outsider,
                });
            }
        }
        out.sort_by_cached_key(|l| (l.repo.address(), l.lock.path.clone()));
        Ok((out, readers))
    }

    /// The repository and the caller's standing there when its locks may be listed to them.
    async fn lock_reader(
        &self,
        id: &crate::RepoId,
        who: &Identity,
        name: Option<&str>,
        hide_outsiders: bool,
    ) -> Result<Option<(RepoRecord, Principal)>> {
        let Some(record) = self.meta.get_repo(id).await? else {
            return Ok(None);
        };
        if name.is_some_and(|n| !record.name.eq_ignore_ascii_case(&repo::normalize_name(n)))
            || !self.access.covers(id, who).await?
        {
            return Ok(None);
        }
        let Some(principal) = self.principal_for(&record, Some(who)).await? else {
            return Ok(None);
        };
        if !may_list_locks(&record, who, &principal) || (hide_outsiders && principal.outsider) {
            return Ok(None);
        }
        Ok(Some((record, principal)))
    }
}

/// Whether the caller may list the repository's locks: a private one asks the credential for locks read.
pub(super) fn may_list_locks(record: &RepoRecord, who: &Identity, held: &Principal) -> bool {
    (record.visibility == Visibility::Public || who.require_grant(LOCKS_READ).is_ok())
        && held.require_need(LOCKS_READ).is_ok()
}
