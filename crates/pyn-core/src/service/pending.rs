//! The side commits of a push, the second parents of its merges that the repository does not hold yet. They are judged
//! before anything is stored, so what the merges ask about them is answered from here; their revision ids are
//! provisional, above any stored one, and the store replaces them with the ids it gives.

use std::collections::{BTreeMap, HashMap, HashSet};

use pyn_object::ObjectId;

use super::RepoService;
use crate::error::Result;
use crate::types::{Commit, NewRevision, RepoPath, Revision, RevisionId};

const PROVISIONAL: u64 = u64::MAX / 2;

#[derive(Default)]
pub(super) struct Pending {
    /// Each side commit with the paths it points anew.
    commits: HashMap<ObjectId, (Commit, BTreeMap<RepoPath, Revision>)>,
    revisions: HashMap<(RepoPath, RevisionId), Revision>,
    /// The stored commit each side commit's first parents lead to.
    bases: HashMap<ObjectId, ObjectId>,
    /// Every path a side commit points anew.
    paths: HashSet<RepoPath>,
    made: u64,
}

impl Pending {
    pub(super) fn contains(&self, commit: &ObjectId) -> bool {
        self.commits.contains_key(commit)
    }

    /// The stored commits `commit` builds on, itself when it is stored.
    pub(super) fn stored_roots(&self, commit: &ObjectId) -> Vec<ObjectId> {
        let (mut roots, mut queue) = (Vec::new(), vec![*commit]);
        let mut seen = HashSet::new();
        while let Some(id) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            match self.commits.get(&id) {
                Some((record, _)) => queue.extend(record.parents.iter().copied()),
                None => roots.push(id),
            }
        }
        roots
    }

    /// Whether the side commit `commit` made this revision.
    pub(super) fn made(&self, rev: &Revision) -> bool {
        self.contains(&rev.commit)
    }
}

impl RepoService {
    /// Records the side commit `record`: the revisions of `items`, each based on the pointer of its first parent, and
    /// the stored or pending revisions a merge adopts.
    pub(super) async fn add_pending(
        &self,
        pending: &mut Pending,
        record: &Commit,
        items: &[NewRevision],
        adopted: &[Revision],
    ) -> Result<()> {
        let mut points = BTreeMap::new();
        for rev in adopted {
            points.insert(rev.path.clone(), rev.clone());
        }
        for item in items {
            let base = match record.parents.first() {
                Some(parent) => self.pointer_in(pending, parent, &item.path).await?,
                None => None,
            };
            pending.made += 1;
            let id = RevisionId(PROVISIONAL + pending.made);
            let rev = item.clone().create(id, None, base.map(|b| b.id), record.id);
            pending
                .revisions
                .insert((item.path.clone(), id), rev.clone());
            points.insert(item.path.clone(), rev);
        }
        if let Some(parent) = record.parents.first() {
            let base = pending.bases.get(parent).unwrap_or(parent);
            pending.bases.insert(record.id, *base);
        }
        pending.paths.extend(points.keys().cloned());
        pending.commits.insert(record.id, (record.clone(), points));
        Ok(())
    }

    pub(super) async fn commit_in(
        &self,
        pending: &Pending,
        id: &ObjectId,
    ) -> Result<Option<Commit>> {
        match pending.commits.get(id) {
            Some((c, _)) => Ok(Some(c.clone())),
            None => self.meta.get_commit(&self.repo, id).await,
        }
    }

    /// The path's pointer at `commit`.
    pub(super) async fn pointer_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<Revision>> {
        let mut at = *commit;
        // No walk back for a path no side commit points anew.
        if !pending.paths.contains(path) {
            at = pending.bases.get(commit).copied().unwrap_or(at);
        }
        while let Some((record, points)) = pending.commits.get(&at) {
            if let Some(rev) = points.get(path) {
                return Ok(Some(rev.clone()));
            }
            let Some(parent) = record.parents.first() else {
                return Ok(None);
            };
            at = *parent;
        }
        self.meta.revision_at(&self.repo, &at, path).await
    }

    /// The files at `commit`, with whether each is still to be verified as stored.
    pub(super) async fn snapshot_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
    ) -> Result<Vec<Revision>> {
        let mut at = *commit;
        let mut over: BTreeMap<RepoPath, Revision> = BTreeMap::new();
        while let Some((record, points)) = pending.commits.get(&at) {
            for (path, rev) in points {
                over.entry(path.clone()).or_insert_with(|| rev.clone());
            }
            let Some(parent) = record.parents.first() else {
                return Ok(over.into_values().filter(|r| !r.deleted).collect());
            };
            at = *parent;
        }
        let stored = self.meta.snapshot(&self.repo, &at).await?;
        stored.iter().try_for_each(Revision::verify)?;
        let mut files: BTreeMap<RepoPath, Revision> =
            stored.into_iter().map(|r| (r.path.clone(), r)).collect();
        files.extend(over);
        Ok(files.into_values().filter(|r| !r.deleted).collect())
    }

    pub(super) async fn revision_in(
        &self,
        pending: &Pending,
        path: &RepoPath,
        id: RevisionId,
    ) -> Result<Option<Revision>> {
        match pending.revisions.get(&(path.clone(), id)) {
            Some(rev) => Ok(Some(rev.clone())),
            None => self.meta.get_revision(&self.repo, path, id).await,
        }
    }

    /// Those of `commits` in the history of any of `tips`, with one walk for each stored commit the tips lead to.
    pub(super) async fn ancestors_in(
        &self,
        pending: &Pending,
        commits: &HashSet<ObjectId>,
        tips: &[ObjectId],
    ) -> Result<HashSet<ObjectId>> {
        let (mut found, mut roots) = (HashSet::new(), Vec::new());
        let (mut queue, mut seen) = (tips.to_vec(), HashSet::new());
        while let Some(id) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            if commits.contains(&id) {
                found.insert(id);
            }
            match pending.commits.get(&id) {
                Some((record, _)) => queue.extend(record.parents.iter().copied()),
                None => roots.push(id),
            }
        }
        for root in roots {
            let left: Vec<ObjectId> = commits
                .iter()
                .filter(|c| !found.contains(*c) && !pending.contains(c))
                .copied()
                .collect();
            if left.is_empty() {
                break;
            }
            found.extend(self.meta.ancestors_among(&self.repo, &left, &root).await?);
        }
        Ok(found)
    }

    /// Whether `ancestor` is `descendant` or one of the commits it comes from.
    pub(super) async fn is_ancestor_in(
        &self,
        pending: &Pending,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Result<bool> {
        let mut queue = vec![*descendant];
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = queue.pop() {
            if id == *ancestor {
                return Ok(true);
            }
            if !seen.insert(id) {
                continue;
            }
            match pending.commits.get(&id) {
                Some((record, _)) => queue.extend(record.parents.iter().copied()),
                None => {
                    if !pending.contains(ancestor)
                        && self.meta.is_ancestor(&self.repo, ancestor, &id).await?
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}
