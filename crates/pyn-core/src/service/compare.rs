//! How far one branch is from another: commits ahead and behind, and the paths the head changes (docs/concepts/branches.md).

use pyn_object::ObjectId;

use super::RepoService;
use super::fetch::FETCH_MAX_EXAMINED;
use super::tree_walk::Version;
use crate::error::Result;
use crate::types::{LinkChange, RepoPath};

/// Most commits each side of a comparison counts; past it the count stops here and `counts_capped` is set.
pub const COMPARE_MAX_COMMITS: usize = 1_000;
/// Most changed paths a comparison lists; past it `changes_truncated` is set.
pub const COMPARE_MAX_PATHS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    pub path: RepoPath,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    pub base: String,
    pub base_commit: ObjectId,
    pub head: String,
    pub head_commit: ObjectId,
    /// The first of the commits' lowest common ancestors (ordered by id); the changes are measured from it.
    pub merge_base: Option<ObjectId>,
    pub ahead: u32,
    pub behind: u32,
    pub counts_capped: bool,
    pub changes: Vec<PathChange>,
    /// The submodules the head changes, which `changes` does not list.
    pub submodules: Vec<LinkChange>,
    pub changes_truncated: bool,
}

/// A changed path with what it holds on each side.
pub(super) struct Changed {
    pub path: RepoPath,
    pub kind: ChangeKind,
    pub before: Version,
    pub now: Version,
}

impl RepoService {
    /// Compares `head` with `base` (the default branch when `None`); each is a branch or a commit id or abbreviation.
    /// A history that makes a walk examine more than `FETCH_MAX_EXAMINED` commits is `invalid_request`.
    pub async fn compare(&self, base: Option<&str>, head: &str) -> Result<Comparison> {
        let (base_commit, base_name) = match base {
            Some(spec) => self.resolve_ref(spec).await?,
            None => self.resolve_ref(&self.default_branch_name().await?).await?,
        };
        let (head_commit, head_name) = self.resolve_ref(head).await?;
        let merge_base = self
            .meta
            .merge_bases(&self.repo, &base_commit, &head_commit)
            .await?
            .into_iter()
            .next();
        let ahead = self.commits_between(head_commit, base_commit).await?;
        let behind = self.commits_between(base_commit, head_commit).await?;
        let counts_capped = ahead.len() > COMPARE_MAX_COMMITS || behind.len() > COMPARE_MAX_COMMITS;
        let (changed, changes_truncated) = self
            .changed_paths(merge_base.as_ref(), &head_commit)
            .await?;
        let (submodules, links_truncated) = self
            .link_diff(merge_base.as_ref(), &head_commit, COMPARE_MAX_PATHS)
            .await?;
        let changes_truncated = changes_truncated || links_truncated;
        let changes = changed
            .into_iter()
            .map(|c| PathChange {
                path: c.path,
                kind: c.kind,
            })
            .collect();
        Ok(Comparison {
            base: base_name,
            base_commit,
            head: head_name,
            head_commit,
            merge_base,
            ahead: crate::types::count_u32(ahead.len().min(COMPARE_MAX_COMMITS)),
            behind: crate::types::count_u32(behind.len().min(COMPARE_MAX_COMMITS)),
            counts_capped,
            changes,
            submodules,
            changes_truncated,
        })
    }

    /// The commits reachable from `tip` and not from `have`, at most `COMPARE_MAX_COMMITS` and one more.
    pub(super) async fn commits_between(
        &self,
        tip: ObjectId,
        have: ObjectId,
    ) -> Result<Vec<crate::types::Commit>> {
        self.meta
            .missing_commits(
                &self.repo,
                &[tip],
                &[have],
                None,
                COMPARE_MAX_COMMITS + 1,
                FETCH_MAX_EXAMINED,
            )
            .await
    }

    /// Every commit reachable from `tip`, at most `COMPARE_MAX_COMMITS` and one more.
    pub(super) async fn commits_between_none(
        &self,
        tip: ObjectId,
    ) -> Result<Vec<crate::types::Commit>> {
        self.meta
            .missing_commits(
                &self.repo,
                &[tip],
                &[],
                None,
                COMPARE_MAX_COMMITS + 1,
                FETCH_MAX_EXAMINED,
            )
            .await
    }

    /// The paths whose file differs from `from` (nothing when `None`) to `head`, by path.
    pub(super) async fn changed_paths(
        &self,
        from: Option<&ObjectId>,
        head: &ObjectId,
    ) -> Result<(Vec<Changed>, bool)> {
        let (found, truncated) = self.tree_diff(from, head, COMPARE_MAX_PATHS).await?;
        let changes = found
            .into_iter()
            .filter_map(|d| {
                let kind = match (d.old, d.new) {
                    (None, Some(_)) => ChangeKind::Added,
                    (Some(_), None) => ChangeKind::Deleted,
                    (Some(a), Some(b)) if a != b => ChangeKind::Modified,
                    _ => return None,
                };
                Some(Changed {
                    path: d.path,
                    kind,
                    before: d.old,
                    now: d.new,
                })
            })
            .collect();
        Ok((changes, truncated))
    }
}
