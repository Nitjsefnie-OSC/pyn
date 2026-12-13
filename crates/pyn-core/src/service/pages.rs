//! Pages of a repository's branches and locks, filtered before the cut so a page is a page of the filtered list.

use chrono::Duration;
use pyn_object::{FoldGroup, fold_groups};

use super::branch_status::BranchStatus;
use super::{RepoService, TREE_PAGE};
use crate::branch::Branch;
use crate::error::{PynError, Result};
use crate::holder::Holder;
use crate::paging::cut;
use crate::read_at::ReadAt;
use crate::tree::TREE_MAX_PATHS;
use crate::types::{Lock, RepoPath};

/// Which branches a branch list keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchView {
    All,
    /// Made by the caller or last updated by them.
    Yours,
    Active,
    Stale,
}

impl BranchView {
    /// `caller` is the signed-in account, if any; without one no branch is `Yours`.
    pub fn keeps(self, branch: &Branch, status: &BranchStatus, caller: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Yours => caller.is_some_and(|me| {
                branch.created_by.as_str() == me || status.updated_by.as_deref() == Some(me)
            }),
            Self::Active => !status.stale,
            Self::Stale => status.stale,
        }
    }
}

/// Which live locks a lock list keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockView {
    All,
    HeldBy(Holder),
    /// Leases that end within this long.
    ExpiringWithin(Duration),
    /// Leases that ran out and are not yet swept, instead of live locks.
    Stale,
}

impl RepoService {
    /// How many live locks the repository has.
    pub async fn lock_count(&self) -> Result<u64> {
        self.meta.count_locks(&self.repo, self.clock.now()).await
    }

    /// One page of the live paths at `at` that share a fold key (decision #1827), by key after `after`, and the key
    /// to pass back for the next page. Every page reads all the paths, at most `TREE_MAX_PATHS`.
    pub async fn collision_page(
        &self,
        at: &ReadAt,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<FoldGroup>, Option<String>)> {
        let mut paths: Vec<RepoPath> = Vec::new();
        loop {
            let page = self
                .heads_page(at.commit.as_ref(), None, paths.last(), TREE_PAGE)
                .await?;
            let full = page.len() == TREE_PAGE;
            paths.extend(page.into_iter().map(|r| r.path));
            if paths.len() > TREE_MAX_PATHS {
                return Err(PynError::InvalidRequest(format!(
                    "a collision listing reads at most {TREE_MAX_PATHS} files"
                )));
            }
            if !full {
                break;
            }
        }
        let mut groups =
            tokio::task::spawn_blocking(move || fold_groups(paths.iter().map(RepoPath::as_str)))
                .await
                .map_err(|e| PynError::Storage(e.to_string()))?;
        groups.retain(|g| after.is_none_or(|a| g.key.as_str() > a));
        Ok(cut(groups, limit, |g| g.key.clone()))
    }

    /// One page of the branches `view` keeps, in `branches` order, after the branch named `after`, each with its status
    /// against `stale_after`, and the name to pass back for the next page.
    pub async fn branch_page(
        &self,
        view: BranchView,
        caller: Option<&str>,
        stale_after: Duration,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<(Branch, BranchStatus)>, Option<String>)> {
        let limit = limit.max(1);
        let mut from = match after {
            None => None,
            Some(a) => Some(match self.meta.get_branch(&self.repo, a).await? {
                Some(b) if b.default => String::new(),
                None if self.default_branch_name().await? == a => String::new(),
                _ => a.to_string(),
            }),
        };
        let mut first = after.is_none();
        let mut out = Vec::new();
        while out.len() <= limit {
            let mut batch = self
                .meta
                .list_branches_page(&self.repo, from.as_deref(), limit + 1)
                .await?;
            let done = batch.len() <= limit;
            if std::mem::take(&mut first) && !batch.first().is_some_and(|b| b.default) {
                batch.insert(0, self.empty_default());
            }
            from = batch.last().map(|b| {
                if b.default {
                    String::new()
                } else {
                    b.name.clone()
                }
            });
            for b in batch {
                let status = self.branch_status(&b, stale_after).await?;
                if view.keeps(&b, &status, caller) {
                    out.push((b, status));
                    if out.len() > limit {
                        break;
                    }
                }
            }
            if done {
                break;
            }
        }
        Ok(cut(out, limit, |(b, _)| b.name.clone()))
    }

    /// One page of the live locks `view` keeps, only the one on `path` when given, ordered by path, after `after`, and
    /// the path to pass back for the next page.
    pub async fn lock_page(
        &self,
        view: &LockView,
        path: Option<&RepoPath>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<(Vec<Lock>, Option<String>)> {
        let limit = limit.max(1);
        let now = self.clock.now();
        let keeps = |l: &Lock| match view {
            LockView::All | LockView::Stale => true,
            LockView::HeldBy(holder) => holder.lists(l),
            LockView::ExpiringWithin(lead) => l.expires_at - now < *lead,
        };
        let past = |l: &Lock| after.is_none_or(|a| &l.path > a);
        if *view == LockView::Stale {
            let mut stale = self.meta.list_lapsed_locks(&self.repo, now).await?;
            stale.retain(|l| past(l) && path.is_none_or(|p| &l.path == p));
            return Ok(cut(stale, limit, |l| l.path.to_string()));
        }
        if let Some(p) = path {
            let one = self.meta.get_lock(&self.repo, p, now).await?;
            return Ok((
                one.filter(|l| keeps(l) && past(l)).into_iter().collect(),
                None,
            ));
        }
        let mut from = after.cloned();
        let mut out = Vec::new();
        while out.len() <= limit {
            let batch = self
                .meta
                .list_locks_page(&self.repo, now, from.as_ref(), limit + 1)
                .await?;
            let done = batch.len() <= limit;
            from = batch.last().map(|l| l.path.clone());
            out.extend(batch.into_iter().filter(|l| keeps(l)));
            if done {
                break;
            }
        }
        Ok(cut(out, limit, |l| l.path.to_string()))
    }
}
