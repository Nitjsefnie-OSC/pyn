//! The content a push says its exclusive edits were made from (decision #2868). A claim can only refuse a push.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use pyn_object::ObjectId;

use super::RepoService;
use crate::error::{PynError, Result};
use crate::rules::{Mode, Rules};
use crate::types::RepoPath;

/// By path, the blob a change was made from, `None` for no file.
pub type EditedFrom = HashMap<RepoPath, Option<ObjectId>>;

impl RepoService {
    /// `StaleEdit` for an exclusive path the push changes from `tip` to `tree` whose claim is neither what `tip` has
    /// nor a stored version made after it.
    pub(super) async fn check_edited_from(
        &self,
        claims: &EditedFrom,
        (tip, tree): (Option<ObjectId>, ObjectId),
        pushed_trees: &HashMap<ObjectId, Vec<u8>>,
        (written, rules): (&[RepoPath], &Rules),
    ) -> Result<()> {
        let written: HashSet<&RepoPath> = written.iter().collect();
        let mut paths: Vec<RepoPath> = claims
            .keys()
            .filter(|p| written.contains(p) || rules.mode_for(p) == Mode::Exclusive)
            .cloned()
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        paths.sort();
        let held: HashMap<RepoPath, ObjectId> = match &tip {
            Some(tip) => self
                .tree_files_at(tip, &paths)
                .await?
                .into_iter()
                .map(|f| (f.path, f.content))
                .collect(),
            None => HashMap::new(),
        };
        let mut trees = HashMap::new();
        for path in paths {
            let replaced = held.get(&path).copied();
            let Some(&claim) = claims.get(&path) else {
                continue;
            };
            if claim == replaced {
                continue;
            }
            if self.blob_in(tree, &path, pushed_trees, &mut trees).await? == replaced {
                continue;
            }
            let newer = match claim {
                Some(claim) => self.made_after(&path, claim, replaced, tip).await?,
                None => false,
            };
            if !newer {
                return Err(PynError::StaleEdit(path));
            }
        }
        Ok(())
    }

    /// Whether a stored version of `path` with content `claim` follows every addition and removal of it that `tip` has,
    /// and every version of `replaced`. Ancestry only: revision numbers can be given out again.
    async fn made_after(
        &self,
        path: &RepoPath,
        claim: ObjectId,
        replaced: Option<ObjectId>,
        tip: Option<ObjectId>,
    ) -> Result<bool> {
        let past = match &tip {
            Some(tip) => {
                let (roots, paths) = (std::slice::from_ref(tip), std::slice::from_ref(path));
                self.meta.path_history(&self.repo, roots, paths).await?
            }
            None => Default::default(),
        };
        if !past.unindexed.is_empty() {
            return Ok(false);
        }
        let versions = self.meta.history(&self.repo, path, None).await?;
        versions.iter().try_for_each(|r| r.verify())?;
        let of_replaced: Vec<ObjectId> = versions
            .iter()
            .filter(|r| !r.deleted && replaced == Some(r.content))
            .map(|r| r.commit)
            .collect();
        let mut before: HashSet<ObjectId> = match &tip {
            Some(tip) => {
                self.meta
                    .ancestors_among(&self.repo, &of_replaced, tip)
                    .await?
            }
            None => HashSet::new(),
        };
        // Content the history does not record a version of has nothing to come after.
        if replaced.is_some() && before.is_empty() {
            return Ok(false);
        }
        before.extend(past.paths.values().flat_map(|p| &p.changes));
        let before: Vec<ObjectId> = before.into_iter().collect();
        for version in versions.iter().filter(|r| !r.deleted && r.content == claim) {
            let found = self
                .meta
                .ancestors_among(&self.repo, &before, &version.commit)
                .await?;
            if found.len() == before.len() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The blob `tree` holds at `path`, reading pushed trees before stored ones; `read` keeps the trees already parsed.
    async fn blob_in(
        &self,
        tree: ObjectId,
        path: &RepoPath,
        pushed: &HashMap<ObjectId, Vec<u8>>,
        read: &mut HashMap<ObjectId, Vec<pyn_object::TreeEntry>>,
    ) -> Result<Option<ObjectId>> {
        let mut at = tree;
        let mut names = path.as_str().split('/').peekable();
        while let Some(name) = names.next() {
            let entries = match read.entry(at) {
                Entry::Occupied(found) => found.into_mut(),
                Entry::Vacant(empty) => empty.insert(self.load_tree(&at, pushed).await?.0),
            };
            let entry = entries.iter().find(|e| e.name == name.as_bytes());
            let Some(entry) = entry else {
                return Ok(None);
            };
            match (names.peek(), entry.mode.is_tree()) {
                (Some(_), true) => at = entry.id,
                (None, false) => return Ok(Some(entry.id)),
                _ => return Ok(None),
            }
        }
        Ok(None)
    }
}
