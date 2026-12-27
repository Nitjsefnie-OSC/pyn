//! Changes to a path that sit on other branches, for a warning when the path is locked.

use pyn_object::ObjectId;
use std::collections::HashSet;

use chrono::{DateTime, Utc};

use super::RepoService;
use super::file_states::FileAt;
use super::pending::Pending;
use crate::error::Result;
use crate::types::{RepoPath, RevisionId, UserId};

/// Commits searched for the one that removed a path, to name it.
const REMOVAL_LOOKUP: usize = 100;

/// A version of a path on another branch that the locking branch does not contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmergedChange {
    pub branch: String,
    /// `None` for a version no revision names.
    pub revision: Option<RevisionId>,
    pub commit: ObjectId,
    pub author: UserId,
    pub at: DateTime<Utc>,
}

impl RepoService {
    /// Other branches whose current version of `path` is not in `branch`'s history of it, ordered by branch name.
    pub async fn unmerged_changes(
        &self,
        branch: &str,
        path: &RepoPath,
    ) -> Result<Vec<UnmergedChange>> {
        // Branches at the same head hold nothing this one lacks, so no history has to be read.
        let all = self.meta.list_branches(&self.repo).await?;
        if let Some(mine) = all.iter().find(|b| b.name == branch)
            && all.iter().all(|b| b.head == mine.head)
        {
            return Ok(Vec::new());
        }
        let mine = self.head_of(branch).await?;
        let held = match &mine {
            Some(head) => self.head_file(head, path).await?,
            None => None,
        };
        let held_revision = held.as_ref().and_then(|h| h.revision.as_ref());
        let mut branches = self.meta.list_branches(&self.repo).await?;
        branches.sort_by(|a, b| a.name.cmp(&b.name));
        let mut theirs = Vec::new();
        for other in branches.iter().filter(|b| b.name != branch) {
            let Some(head) = &other.head else { continue };
            if Some(head) == mine.as_ref() {
                continue;
            }
            let mut file = self.file_state(head, path).await?;
            // A removal no revision records is one the two branches split over.
            if file.is_none()
                && held.is_some()
                && let Some(mine) = &mine
            {
                let bases = self.meta.merge_bases(&self.repo, mine, head).await?;
                let mut had = false;
                for base in &bases {
                    had |= self.head_file(base, path).await?.is_some();
                }
                if had {
                    let lost = [path.clone()];
                    let none = Pending::default();
                    let found = self.removals_since(&none, head, &bases, &lost).await?;
                    file = { found }.remove(path);
                    if let Some(gone) = file.as_mut().filter(|f| f.made.is_none()) {
                        gone.made = self.removed_by(head, path).await.unwrap_or_default();
                    }
                }
            }
            let Some(file) = file else { continue };
            // The version this branch is at needs no history read.
            if !file.deleted
                && file.number().is_some()
                && file.number() == held_revision.map(|r| r.id)
            {
                continue;
            }
            theirs.push((other, head, file));
        }
        let numbered: Vec<ObjectId> = theirs
            .iter()
            .filter_map(|(_, _, f)| f.revision.as_ref().map(|r| r.commit))
            .collect();
        let contained = match &mine {
            Some(mine) if !numbered.is_empty() => {
                self.meta
                    .ancestors_among(&self.repo, &numbered, mine)
                    .await?
            }
            _ => HashSet::new(),
        };
        let mut found = Vec::new();
        for (other, head, mut file) in theirs {
            if !self
                .lacks(&mine, &held, &contained, head, &mut file)
                .await?
            {
                continue;
            }
            let Some(commit) = file.made else { continue };
            let (author, at) = self.made_by(&file).await?;
            found.push(UnmergedChange {
                branch: other.name.clone(),
                revision: file.number(),
                commit,
                author,
                at,
            });
        }
        Ok(found)
    }

    /// The commit that removed `path` on the way to `head`, if it is among the last `REMOVAL_LOOKUP`.
    async fn removed_by(&self, head: &ObjectId, path: &RepoPath) -> Result<Option<ObjectId>> {
        let mut at = *head;
        'walk: for _ in 0..REMOVAL_LOOKUP {
            let Some(commit) = self.meta.get_commit(&self.repo, &at).await? else {
                break;
            };
            // A parent that already lacks it is where the removal came from.
            for parent in &commit.parents {
                if self.head_file(parent, path).await?.is_none() {
                    at = *parent;
                    continue 'walk;
                }
            }
            return Ok((!commit.parents.is_empty()).then_some(at));
        }
        Ok(None)
    }

    /// Whether the branch at `mine`, holding `held`, is without `file`, the version at the head `theirs`.
    async fn lacks(
        &self,
        mine: &Option<ObjectId>,
        held: &Option<crate::types::HeadFile>,
        contained: &HashSet<ObjectId>,
        theirs: &ObjectId,
        file: &mut FileAt,
    ) -> Result<bool> {
        if let Some(r) = &file.revision {
            return Ok(!contained.contains(&r.commit));
        }
        if !file.deleted {
            let same = held
                .as_ref()
                .is_some_and(|h| h.content == file.content && h.file_mode == file.file_mode);
            if same {
                return Ok(false);
            }
            self.fill_made(&Pending::default(), theirs, file).await?;
        }
        Ok(match (mine, file.made) {
            (Some(mine), Some(made)) => {
                !self
                    .is_ancestor_in(&Pending::default(), &made, mine)
                    .await?
            }
            _ => true,
        })
    }
}
