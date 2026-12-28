//! The commits of a push, judged before anything is stored: an overlay of the store that answers for them by the
//! store's own definitions and falls through at stored commits. Their revision ids and places are above any stored one.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use pyn_object::{FileMode, ObjectId};

use super::RepoService;
use super::file_states::FileAt;
use crate::commit_record::TreeChange;
use crate::error::Result;
use crate::rules::Mode;
use crate::types::{Commit, NewRevision, RepoPath, Revision, RevisionId};

const PROVISIONAL: u64 = u64::MAX / 2;

/// The mode and id a tree holds at a path, `None` for none.
type Entry = Option<(FileMode, ObjectId)>;

struct Overlaid {
    record: Commit,
    /// What it changes against its first parent.
    tree: HashMap<RepoPath, Entry>,
    /// The pointers it records, `RevisionId::NONE` where a path's numbers end.
    pointers: HashMap<RepoPath, RevisionId>,
    /// Its line rows.
    lines: HashMap<RepoPath, RevisionId>,
    seq: u64,
}

#[derive(Default)]
pub(super) struct Pending {
    commits: HashMap<ObjectId, Overlaid>,
    revisions: HashMap<(RepoPath, RevisionId), Revision>,
    made: u64,
}

/// What the overlay knows of a path without the store: its tree entry and its pointer.
#[derive(Default)]
struct Found {
    entry: Option<Entry>,
    pointer: Option<RevisionId>,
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
                Some(c) => queue.extend(c.record.parents.iter().copied()),
                None => roots.push(id),
            }
        }
        roots
    }

    /// Whether a commit of the push made this revision.
    pub(super) fn made(&self, rev: &Revision) -> bool {
        self.contains(&rev.commit)
    }

    /// The stored commit `commit`'s first parents lead to, itself when it is stored, and every path changed on the way.
    fn over(&self, commit: &ObjectId) -> (Option<ObjectId>, BTreeSet<&RepoPath>) {
        let (mut at, mut paths) = (*commit, BTreeSet::new());
        while let Some(c) = self.commits.get(&at) {
            paths.extend(c.tree.keys().chain(c.pointers.keys()));
            let Some(parent) = c.record.parents.first() else {
                return (None, paths);
            };
            at = *parent;
        }
        (Some(at), paths)
    }

    /// The newest commit of the push in `tip`'s history that removed `path`.
    pub(super) fn removal(&self, tip: &ObjectId, path: &RepoPath) -> Option<ObjectId> {
        let mut newest: Option<(u64, ObjectId)> = None;
        let (mut queue, mut seen) = (vec![*tip], HashSet::new());
        while let Some(id) = queue.pop() {
            let Some(c) = self.commits.get(&id).filter(|_| seen.insert(id)) else {
                continue;
            };
            queue.extend(c.record.parents.iter().copied());
            if c.tree.get(path) == Some(&None) && newest.is_none_or(|(seq, _)| c.seq > seq) {
                newest = Some((c.seq, id));
            }
        }
        newest.map(|n| n.1)
    }

    /// The path along `commit`'s first parents, and the stored commit to ask for the rest.
    fn find(&self, commit: &ObjectId, path: &RepoPath) -> (Found, Option<ObjectId>) {
        let (mut at, mut found) = (*commit, Found::default());
        while let Some(c) = self.commits.get(&at) {
            found.entry = found.entry.or_else(|| c.tree.get(path).copied());
            found.pointer = found.pointer.or_else(|| c.pointers.get(path).copied());
            if found.entry.is_some() && found.pointer.is_some() {
                return (found, None);
            }
            let Some(parent) = c.record.parents.first() else {
                return (found, None);
            };
            at = *parent;
        }
        (found, Some(at))
    }
}

impl RepoService {
    /// Records `record`, changing `changes` against its first parent: the revisions of `items`, each based on the pointer
    /// there, and what a merge adopts and takes.
    pub(super) async fn add_pending(
        &self,
        pending: &mut Pending,
        record: &Commit,
        changes: &[TreeChange],
        items: &[NewRevision],
        (adopted, lines, taken): (&[Revision], &[Revision], &[TreeChange]),
    ) -> Result<()> {
        let tree = changes
            .iter()
            .map(|c| (c.path.clone(), (!c.removed).then_some((c.mode, c.id))))
            .collect();
        let mut pointers: HashMap<RepoPath, RevisionId> = taken
            .iter()
            .map(|c| (c.path.clone(), RevisionId::NONE))
            .collect();
        for rev in adopted {
            let id = if rev.numbered() {
                rev.id
            } else {
                RevisionId::NONE
            };
            pointers.insert(rev.path.clone(), id);
        }
        for item in items {
            let mut id = RevisionId::NONE;
            if item.numbered() {
                let base = match record.parents.first() {
                    Some(parent) => self.pointer_in(pending, parent, &item.path).await?,
                    None => None,
                };
                pending.made += 1;
                id = RevisionId(PROVISIONAL + pending.made);
                let rev = item.clone().create(id, None, base.map(|b| b.id), record.id);
                pending.revisions.insert((item.path.clone(), id), rev);
            }
            pointers.insert(item.path.clone(), id);
        }
        let seq = PROVISIONAL + u64::try_from(pending.commits.len()).unwrap_or(0);
        let overlaid = Overlaid {
            record: record.clone(),
            tree,
            pointers,
            lines: lines.iter().map(|r| (r.path.clone(), r.id)).collect(),
            seq,
        };
        pending.commits.insert(record.id, overlaid);
        Ok(())
    }

    /// `Store::line_overrides`, the commits of the push too.
    pub(super) async fn lines_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, Revision>> {
        let mut found = HashMap::new();
        let mut wanted: HashSet<&RepoPath> = paths.iter().collect();
        // One walk of the push's commits, each taking out the paths it has a row for.
        let mut at = *commit;
        while let Some(c) = pending.commits.get(&at) {
            for (path, id) in &c.lines {
                if wanted.remove(path)
                    && let Some(rev) = self.revision_in(pending, path, *id).await?
                {
                    found.insert(path.clone(), rev);
                }
            }
            for path in c.pointers.keys() {
                wanted.remove(path);
            }
            match c.record.parents.first().filter(|_| !wanted.is_empty()) {
                Some(parent) => at = *parent,
                None => return Ok(found),
            }
        }
        let paths: Vec<RepoPath> = wanted.into_iter().cloned().collect();
        for rev in self.meta.line_overrides(&self.repo, &at, &paths).await? {
            rev.verify()?;
            found.insert(rev.path.clone(), rev);
        }
        Ok(found)
    }

    /// The revision numbers line rows name for each of `paths`, the push's too.
    pub(super) async fn line_revisions_in(
        &self,
        pending: &Pending,
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, HashSet<RevisionId>>> {
        let mut found: HashMap<RepoPath, HashSet<RevisionId>> = HashMap::new();
        if paths.is_empty() {
            return Ok(found);
        }
        for (path, id) in self.meta.line_revisions(&self.repo, paths).await? {
            found.entry(path).or_default().insert(id);
        }
        for commit in pending.commits.values() {
            for path in paths {
                if let Some(id) = commit.lines.get(path) {
                    found.entry(path.clone()).or_default().insert(*id);
                }
            }
        }
        Ok(found)
    }

    pub(super) async fn commit_in(
        &self,
        pending: &Pending,
        id: &ObjectId,
    ) -> Result<Option<Commit>> {
        match pending.commits.get(id) {
            Some(c) => Ok(Some(c.record.clone())),
            None => self.meta.get_commit(&self.repo, id).await,
        }
    }

    /// `Store::commit_seq`.
    pub(super) async fn seq_in(&self, pending: &Pending, id: &ObjectId) -> Result<Option<u64>> {
        match pending.commits.get(id) {
            Some(c) => Ok(Some(c.seq)),
            None => self.meta.commit_seq(&self.repo, id).await,
        }
    }

    /// The file `commit`'s tree holds at `path`.
    pub(super) async fn entry_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Entry> {
        let (found, root) = pending.find(commit, path);
        match (found.entry, root) {
            (Some(entry), _) => Ok(entry),
            (None, Some(root)) => {
                let held = self
                    .tree_files_at(&root, std::slice::from_ref(path))
                    .await?;
                Ok(held.first().map(|f| (f.file_mode, f.content)))
            }
            (None, None) => Ok(None),
        }
    }

    /// `Store::revision_at`.
    pub(super) async fn pointer_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<Revision>> {
        let (found, root) = pending.find(commit, path);
        match (found.pointer, root) {
            (Some(id), _) if id == RevisionId::NONE => Ok(None),
            (Some(id), _) => self.revision_in(pending, path, id).await,
            (None, Some(root)) => self.meta.revision_at(&self.repo, &root, path).await,
            (None, None) => Ok(None),
        }
    }

    /// The removal of a path `commit` lacks, when a revision records it.
    pub(super) async fn removal_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileAt>> {
        let at = self.pointer_in(pending, commit, path).await?;
        Ok(at.map(FileAt::of).filter(|f| f.deleted))
    }

    /// `Store::file_at`: the file `commit` holds at `path` and the commit that made it.
    pub(super) async fn version_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<((FileMode, ObjectId), ObjectId)>> {
        let held = match pending.contains(commit) {
            true => match self.entry_in(pending, commit, path).await? {
                Some(held) => Some(held),
                None => return Ok(None),
            },
            false => None,
        };
        let mut at = *commit;
        'walk: while let (Some(held), Some(c)) = (held, pending.commits.get(&at)) {
            if let Some(id) = c.pointers.get(path)
                && *id != RevisionId::NONE
                && let Some(rev) = self.revision_in(pending, path, *id).await?
                && rev.mode == Some(Mode::Exclusive)
                && !rev.deleted
            {
                return Ok(Some((held, rev.commit)));
            }
            if let Some(first) = c.record.parents.first()
                && !c.tree.contains_key(path)
            {
                at = *first;
                continue;
            }
            for parent in &c.record.parents {
                if self.entry_in(pending, parent, path).await? == Some(held) {
                    at = *parent;
                    continue 'walk;
                }
            }
            return Ok(Some((held, at)));
        }
        let found = self.meta.file_at(&self.repo, &at, path).await?;
        Ok(found.map(|f| ((f.file_mode, f.content), f.commit)))
    }

    /// The commit that removed a `path` absent from `commit`, as `Store::removal_at` says. Walks history.
    pub(super) async fn remover_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<ObjectId>> {
        if self.entry_in(pending, commit, path).await?.is_some() {
            return Ok(None);
        }
        let mut tips = vec![*commit];
        let mut at = None;
        while let Some(tip) = tips.pop() {
            let found = match pending.removal(&tip, path) {
                Some(found) => Some(found),
                None => self.stored_removal(pending, &tip, path).await?,
            };
            let Some(found) = found else { continue };
            at = Some(found);
            tips.clear();
            let Some(c) = pending.commits.get(&found) else {
                break;
            };
            // A merge that took the removal from another parent did not make it.
            for parent in c.record.parents.iter().skip(1).rev() {
                if self.entry_in(pending, parent, path).await?.is_none() {
                    tips.push(*parent);
                }
            }
        }
        Ok(at)
    }

    async fn stored_removal(
        &self,
        pending: &Pending,
        tip: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<ObjectId>> {
        let mut newest: Option<(u64, ObjectId)> = None;
        for root in pending.stored_roots(tip) {
            if let Some(gone) = self.meta.removal_at(&self.repo, &root, path).await? {
                let seq = self.meta.commit_seq(&self.repo, &gone.commit).await?;
                let seq = seq.unwrap_or(0);
                if newest.is_none_or(|(n, _)| seq > n) {
                    newest = Some((seq, gone.commit));
                }
            }
        }
        Ok(newest.map(|n| n.1))
    }

    /// Those of `paths` that are files at `commit`, asking the store once for all the overlay does not know.
    pub(super) async fn files_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, FileAt>> {
        let (root, _) = pending.over(commit);
        let found: Vec<(&RepoPath, Found)> = paths
            .iter()
            .map(|p| (p, pending.find(commit, p).0))
            .collect();
        let (mut entries, mut pointers) = (HashMap::new(), HashMap::new());
        if let Some(root) = root {
            let ask: Vec<RepoPath> = found
                .iter()
                .filter(|(_, f)| f.entry.is_none())
                .map(|(p, _)| (*p).clone())
                .collect();
            if !ask.is_empty() {
                let held = self.tree_files_at(&root, &ask).await?;
                entries.extend(held.into_iter().map(|f| (f.path, (f.file_mode, f.content))));
            }
            // Only a file the commit holds has a pointer to ask for.
            let ask: Vec<RepoPath> = found
                .iter()
                .filter(|(p, f)| {
                    f.pointer.is_none()
                        && f.entry
                            .map_or_else(|| entries.contains_key(*p), |e| e.is_some())
                })
                .map(|(p, _)| (*p).clone())
                .collect();
            if !ask.is_empty() {
                for rev in self.meta.revisions_at(&self.repo, &root, &ask).await? {
                    rev.verify()?;
                    pointers.insert(rev.path.clone(), rev);
                }
            }
        }
        let mut files = HashMap::new();
        for (path, found) in found {
            let Some((file_mode, content)) =
                found.entry.unwrap_or_else(|| entries.get(path).copied())
            else {
                continue;
            };
            let revision = match found.pointer {
                Some(id) if id == RevisionId::NONE => None,
                Some(id) => self.revision_in(pending, path, id).await?,
                None => pointers.remove(path),
            };
            let revision =
                revision.filter(|r| !r.deleted && r.content == content && r.file_mode == file_mode);
            let file = FileAt {
                path: path.clone(),
                content,
                file_mode,
                deleted: false,
                made: revision.as_ref().map(|r| r.commit),
                revision,
                from: None,
            };
            files.insert(path.clone(), file);
        }
        Ok(files)
    }

    /// The path at `commit`: the file, or the revision of its removal.
    pub(super) async fn state_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileAt>> {
        let mut live = self
            .files_in(pending, commit, std::slice::from_ref(path))
            .await?;
        match live.remove(path) {
            Some(file) => Ok(Some(file)),
            None => self.removal_in(pending, commit, path).await,
        }
    }

    /// The stored commit under `commit`, whose files `snapshot_in` starts from.
    pub(super) fn snapshot_base(pending: &Pending, commit: &ObjectId) -> Option<ObjectId> {
        pending.over(commit).0
    }

    /// The files at `commit`, over `base`, those of its `snapshot_base`.
    pub(super) async fn snapshot_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        mut base: BTreeMap<RepoPath, FileAt>,
    ) -> Result<BTreeMap<RepoPath, FileAt>> {
        let paths: Vec<RepoPath> = pending.over(commit).1.into_iter().cloned().collect();
        for path in &paths {
            base.remove(path);
        }
        base.extend(self.files_in(pending, commit, &paths).await?);
        Ok(base)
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

    /// The revisions of `path`, those of the push too.
    pub(super) async fn history_in(
        &self,
        pending: &Pending,
        path: &RepoPath,
    ) -> Result<Vec<Revision>> {
        let mut all = self.meta.history(&self.repo, path, None).await?;
        let ours = pending.revisions.values().filter(|r| r.path == *path);
        all.extend(ours.cloned());
        Ok(all)
    }

    /// The `Store::merge_bases` of two commits.
    pub(super) async fn merge_bases_in(
        &self,
        pending: &Pending,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<Vec<ObjectId>> {
        if !pending.contains(a) && !pending.contains(b) {
            return self.meta.merge_bases(&self.repo, a, b).await;
        }
        let reached = |from: &ObjectId| {
            let (mut queue, mut seen) = (vec![*from], HashSet::new());
            while let Some(id) = queue.pop() {
                if let Some(c) = pending.commits.get(&id).filter(|_| seen.insert(id)) {
                    queue.extend(c.record.parents.iter().copied());
                }
            }
            seen
        };
        let mut common: HashSet<ObjectId> = &reached(a) & &reached(b);
        let theirs = pending.stored_roots(b);
        for ours in pending.stored_roots(a) {
            for other in &theirs {
                common.extend(self.meta.merge_bases(&self.repo, &ours, other).await?);
            }
        }
        // What the push's common commits build on is found in one walk, not asked for each pair.
        let parents_of = |id: &ObjectId| pending.commits.get(id).map(|c| &c.record.parents);
        let mut queue: Vec<ObjectId> = common
            .iter()
            .filter_map(parents_of)
            .flatten()
            .copied()
            .collect();
        let mut below = HashSet::new();
        while let Some(id) = queue.pop() {
            if below.insert(id) {
                queue.extend(parents_of(&id).into_iter().flatten().copied());
            }
        }
        let stored: Vec<ObjectId> = common
            .iter()
            .chain(&below)
            .filter(|c| !pending.contains(c))
            .copied()
            .collect();
        let mut bases = Vec::new();
        'common: for c in common.difference(&below) {
            if !pending.contains(c) {
                for other in stored.iter().filter(|o| *o != c) {
                    if self.meta.is_ancestor(&self.repo, c, other).await? {
                        continue 'common;
                    }
                }
            }
            bases.push(*c);
        }
        bases.sort_by_key(ObjectId::to_hex);
        Ok(bases)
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
                Some(c) => queue.extend(c.record.parents.iter().copied()),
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
                Some(c) => queue.extend(c.record.parents.iter().copied()),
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
