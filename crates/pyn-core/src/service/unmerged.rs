//! Changes to a path that sit on other branches, for a warning when the path is locked.

use pyn_object::ObjectId;
use std::collections::HashSet;

use chrono::{DateTime, Utc};

use super::RepoService;
use crate::error::Result;
use crate::types::{RepoPath, RevisionId, UserId};

/// A revision of a path on another branch that the locking branch does not contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmergedChange {
    pub branch: String,
    pub revision: RevisionId,
    pub commit: ObjectId,
    pub author: UserId,
    pub at: DateTime<Utc>,
}

impl RepoService {
    /// Other branches whose current revision of `path` is not in `branch`'s history of it, ordered by branch name.
    pub async fn unmerged_changes(
        &self,
        branch: &str,
        path: &RepoPath,
    ) -> Result<Vec<UnmergedChange>> {
        let contained: HashSet<RevisionId> = self
            .history_on(branch, path)
            .await?
            .into_iter()
            .map(|r| r.id)
            .collect();
        let mut branches = self.meta.list_branches(&self.repo).await?;
        branches.sort_by(|a, b| a.name.cmp(&b.name));
        let mut found = Vec::new();
        for other in branches.iter().filter(|b| b.name != branch) {
            let Some(rev) = self.pointer_at(other.head.as_ref(), path).await? else {
                continue;
            };
            if !contained.contains(&rev.id) {
                found.push(UnmergedChange {
                    branch: other.name.clone(),
                    revision: rev.id,
                    commit: rev.commit,
                    author: rev.author,
                    at: rev.created_at,
                });
            }
        }
        Ok(found)
    }
}
