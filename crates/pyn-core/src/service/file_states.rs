//! A path as a commit holds it, for merges and policy changes: the tree says what, a revision names it where one does.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use pyn_object::{FileMode, ObjectId};

use super::RepoService;
use super::pending::Pending;
use crate::commit_record::TreeChange;
use crate::error::{PynError, Result};
use crate::merge::Version;
use crate::rules::Mode;
use crate::types::{HeadFile, RepoPath, Revision, RevisionId, UserId};

#[derive(Debug, Clone)]
pub(super) struct FileAt {
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
    pub deleted: bool,
    /// `None` for a version no revision names, which only a shared write leaves.
    pub revision: Option<Revision>,
    /// The commit that made it; read on demand for an unnumbered file.
    pub made: Option<ObjectId>,
    /// The revision its version came from, where that is not the one it shows (`fill_lines`).
    pub from: Option<Revision>,
}

impl FileAt {
    pub(super) fn of(revision: Revision) -> Self {
        Self {
            path: revision.path.clone(),
            content: revision.content,
            file_mode: revision.file_mode,
            deleted: revision.deleted,
            made: Some(revision.commit),
            revision: Some(revision),
            from: None,
        }
    }

    /// The revision of the path's line this version came from.
    pub(super) fn line(&self) -> Option<&Revision> {
        self.from.as_ref().or(self.revision.as_ref())
    }

    /// The file as its line revision shows it.
    pub(super) fn at_line(&self) -> Self {
        match &self.from {
            Some(from) => Self::of(from.clone()),
            None => self.clone(),
        }
    }

    /// A file a tree holds.
    fn live(file: HeadFile) -> Self {
        Self {
            made: file.revision.as_ref().map(|r| r.commit),
            path: file.path,
            content: file.content,
            file_mode: file.file_mode,
            deleted: false,
            revision: file.revision,
            from: None,
        }
    }

    /// A removal no revision records; `content` is what it removed.
    pub(super) fn removal(
        path: RepoPath,
        (content, file_mode): (ObjectId, FileMode),
        made: Option<ObjectId>,
    ) -> Self {
        Self {
            path,
            content,
            file_mode,
            deleted: true,
            revision: None,
            made,
            from: None,
        }
    }

    pub(super) fn number(&self) -> Option<RevisionId> {
        self.revision.as_ref().map(|r| r.id)
    }

    /// Whether it was written while the path was shared.
    pub(super) fn shared(&self) -> bool {
        self.revision
            .as_ref()
            .is_none_or(|r| r.mode == Some(Mode::Shared))
    }

    pub(super) fn version(&self) -> Version {
        Version {
            content: self.content,
            file_mode: self.file_mode,
        }
    }

    /// Both removed, or both holding one file.
    pub(super) fn same(&self, other: &Self) -> bool {
        self.deleted == other.deleted && (self.deleted || self.version() == other.version())
    }

    pub(super) fn change(&self) -> TreeChange {
        TreeChange {
            path: self.path.clone(),
            mode: self.file_mode,
            id: self.content,
            removed: self.deleted,
        }
    }
}

impl RepoService {
    /// The files of `commit`, each with the revision it points at where that is what the tree holds.
    pub(super) async fn files_of(&self, commit: &ObjectId) -> Result<BTreeMap<RepoPath, FileAt>> {
        let found = self.head_files(commit, None, None, usize::MAX).await?;
        Ok(found
            .into_iter()
            .map(|f| (f.path.clone(), FileAt::live(f)))
            .collect())
    }

    /// Each of `paths` in `commit`: the file, or the revision of its removal. A path with neither is left out.
    pub(super) async fn file_states(
        &self,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, FileAt>> {
        let live = self.head_files_at(commit, paths).await?;
        let mut found: HashMap<RepoPath, FileAt> = live
            .into_iter()
            .map(|f| (f.path.clone(), FileAt::live(f)))
            .collect();
        let gone: Vec<RepoPath> = paths
            .iter()
            .filter(|p| !found.contains_key(*p))
            .cloned()
            .collect();
        if !gone.is_empty() {
            for rev in self.meta.revisions_at(&self.repo, commit, &gone).await? {
                rev.verify()?;
                if rev.deleted {
                    found.insert(rev.path.clone(), FileAt::of(rev));
                }
            }
        }
        Ok(found)
    }

    /// `file_states` of one path.
    pub(super) async fn file_state(
        &self,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileAt>> {
        let mut found = self.file_states(commit, std::slice::from_ref(path)).await?;
        Ok(found.remove(path))
    }

    /// Gives each of `files`, held by `commit`, the line revision recorded for it, refusing one whose version is
    /// another's.
    pub(super) async fn fill_lines<'a>(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        files: impl Iterator<Item = &'a mut FileAt> + Send,
    ) -> Result<()> {
        let files: Vec<&mut FileAt> = files.collect();
        let paths: Vec<RepoPath> = files.iter().map(|f| f.path.clone()).collect();
        let mut lines = self.lines_in(pending, commit, &paths).await?;
        for file in files {
            let Some(line) = lines.remove(&file.path) else {
                continue;
            };
            if file.revision.is_none() || !file.same(&FileAt::of(line.clone())) {
                return Err(PynError::HistoryCorrupt(format!(
                    "{}@r{} is recorded for another version than {commit} holds",
                    line.path, line.id
                )));
            }
            file.from = Some(line);
        }
        Ok(())
    }

    /// Fills in the commit that made `file`, a live file of the commit `at`.
    pub(super) async fn fill_made(
        &self,
        pending: &Pending,
        at: &ObjectId,
        file: &mut FileAt,
    ) -> Result<()> {
        if file.made.is_none() && !file.deleted {
            let found = self.version_in(pending, at, &file.path).await?;
            file.made = Some(found.map_or(*at, |f| f.1));
        }
        Ok(())
    }

    /// A number a merge gave what arrived is on the merge commit: points `made` at the commit that brought the file.
    pub(super) async fn trace_arrivals(
        &self,
        pending: &Pending,
        files: Vec<&mut FileAt>,
    ) -> Result<()> {
        let numbered = |f: &&mut FileAt| !f.deleted && f.revision.is_some();
        let files: Vec<_> = files.into_iter().filter(numbered).collect();
        let ids: Vec<_> = files.iter().filter_map(|f| f.made).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let found = self.meta.commits_by_id(&self.repo, &ids).await?;
        let mut parents: HashMap<_, _> = found.into_iter().map(|c| (c.id, c.parents)).collect();
        for file in files {
            while let Some(made) = file.made {
                let of_made = match parents.entry(made) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(open) => {
                        let commit = self.commit_in(pending, &made).await?;
                        open.insert(commit.map(|c| c.parents).unwrap_or_default())
                    }
                };
                if of_made.len() < 2 {
                    break;
                }
                let mut from = None;
                for (n, parent) in of_made.iter().enumerate() {
                    let found = self.version_in(pending, parent, &file.path).await?;
                    if let Some((_, maker)) =
                        found.filter(|f| f.0 == (file.file_mode, file.content))
                    {
                        // What the first parent already held, the merge did not bring.
                        from = (n > 0).then_some(maker);
                        break;
                    }
                }
                let Some(from) = from else { break };
                file.made = Some(from);
            }
        }
        Ok(())
    }

    /// The user who pushed the commit that made `file` and when it was made.
    pub(super) async fn made_by(
        &self,
        file: &FileAt,
    ) -> Result<(UserId, chrono::DateTime<chrono::Utc>)> {
        if let Some(r) = &file.revision {
            return Ok((r.author.clone(), r.created_at));
        }
        let made = file
            .made
            .ok_or_else(|| PynError::Storage(format!("no commit for {}", file.path)))?;
        let found = self.meta.file_at(&self.repo, &made, &file.path).await?;
        let commit = self.meta.get_commit(&self.repo, &made).await?;
        let at = commit
            .ok_or_else(|| PynError::CommitNotFound(made.to_hex()))?
            .created_at;
        let by = found.and_then(|f| f.pushed_by);
        Ok((by.unwrap_or_else(|| UserId::new("unknown")), at))
    }

    /// Whether `a` was stored after `b`: by number when both have one, else by the order of their commits.
    pub(super) async fn newer(&self, pending: &Pending, a: &FileAt, b: &FileAt) -> Result<bool> {
        if let (Some(x), Some(y)) = (a.number(), b.number()) {
            return Ok(x > y);
        }
        let mut seqs = [u64::MAX; 2];
        for (seq, file) in seqs.iter_mut().zip([a, b]) {
            if let Some(made) = &file.made {
                *seq = self.seq_in(pending, made).await?.unwrap_or(u64::MAX);
            }
        }
        Ok(seqs[0] > seqs[1])
    }

    /// The removal of each of `paths` that `bases` hold and `tip` lacks: a recorded one made since the bases, else a
    /// shared one, whose commit is not looked for.
    pub(super) async fn removals_since(
        &self,
        pending: &Pending,
        tip: &ObjectId,
        bases: &[ObjectId],
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, FileAt>> {
        let mut found = HashMap::new();
        if paths.is_empty() {
            return Ok(found);
        }
        let held = self.files_in(pending, tip, paths).await?;
        let held: HashSet<RepoPath> = held.into_keys().collect();
        let lost: Vec<&RepoPath> = paths.iter().filter(|p| !held.contains(*p)).collect();
        let mut recorded = Vec::new();
        for path in &lost {
            let at = self.pointer_in(pending, tip, path).await?;
            let mut removals = self.history_in(pending, path).await?;
            removals.retain(|r| r.deleted);
            // The pointer of `tip` is preferred, then the newest.
            removals.sort_by_key(|r| (at.as_ref().is_some_and(|a| a.id == r.id), r.id));
            recorded.push(removals);
        }
        let commits: HashSet<ObjectId> = recorded.iter().flatten().map(|r| r.commit).collect();
        let since = self.made_since(pending, commits, tip, bases).await?;
        let mut shared = Vec::new();
        for (path, removals) in lost.into_iter().zip(recorded) {
            match removals
                .into_iter()
                .rev()
                .find(|r| since.contains(&r.commit))
            {
                Some(r) => {
                    if !pending.made(&r) {
                        r.verify()?;
                    }
                    found.insert(path.clone(), FileAt::of(r));
                }
                None => shared.push(path.clone()),
            }
        }
        for base in bases {
            if shared.is_empty() {
                break;
            }
            for file in self.files_in(pending, base, &shared).await?.into_values() {
                shared.retain(|p| *p != file.path);
                let was = (file.content, file.file_mode);
                let gone = FileAt::removal(file.path.clone(), was, None);
                found.insert(file.path, gone);
            }
        }
        Ok(found)
    }

    /// Those of `commits` in the history of `tip` and not in that of every one of `bases`.
    async fn made_since(
        &self,
        pending: &Pending,
        commits: HashSet<ObjectId>,
        tip: &ObjectId,
        bases: &[ObjectId],
    ) -> Result<HashSet<ObjectId>> {
        if commits.is_empty() {
            return Ok(commits);
        }
        let mut since = self.ancestors_in(pending, &commits, &[*tip]).await?;
        let mut old: HashSet<ObjectId> = match bases.is_empty() {
            true => HashSet::new(),
            false => since.clone(),
        };
        for base in bases {
            if old.is_empty() {
                break;
            }
            let found = self.ancestors_in(pending, &old, &[*base]).await?;
            old.retain(|c| found.contains(c));
        }
        for commit in old {
            since.remove(&commit);
        }
        Ok(since)
    }
}
