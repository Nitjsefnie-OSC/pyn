//! The files a commit holds, read from its trees. Revision rows only add the numbers.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};

use pyn_object::{FileMode, Kind, ObjectId, TreeEntry, cmp_entries, hash_object, parse_tree};

use super::RepoService;
use super::tree_walk::{Delta, Version, compare};
use crate::error::{PynError, Result};
use crate::types::{HeadFile, LinkChange, RepoPath, Revision};

/// Most folders whose bodies one store call reads ahead.
const TREES_AHEAD: usize = 500;
/// Most bytes of folder bodies held read ahead, besides the one being opened.
const AHEAD_BYTES: usize = 8 * 1024 * 1024;

/// Folder bodies read before the walk reaches them; each is dropped once taken.
#[derive(Default)]
struct ReadAhead {
    bodies: HashMap<ObjectId, Vec<u8>>,
    bytes: usize,
}

impl ReadAhead {
    fn holds(&self, id: &ObjectId) -> bool {
        self.bodies.contains_key(id)
    }

    fn room(&self) -> usize {
        AHEAD_BYTES.saturating_sub(self.bytes)
    }

    fn keep(&mut self, found: Vec<(ObjectId, Vec<u8>)>) {
        for (id, body) in found {
            self.bytes += body.len();
            if let Some(old) = self.bodies.insert(id, body) {
                self.bytes -= old.len();
            }
        }
    }

    fn take(&mut self, id: &ObjectId) -> Option<Vec<u8>> {
        let body = self.bodies.remove(id)?;
        self.bytes -= body.len();
        Some(body)
    }
}

/// A file whose entry differs between two trees.
pub(super) struct TreeDiff {
    pub path: RepoPath,
    pub old: Version,
    pub new: Version,
}

fn utf8(name: &[u8]) -> Result<&str> {
    std::str::from_utf8(name)
        .map_err(|_| PynError::HistoryCorrupt("a stored path is not UTF-8".into()))
}

/// Whether the folder at `dir` (with its slash) can hold a path under `prefix` that sorts after `after`.
fn wanted(dir: &str, prefix: &str, after: &str) -> bool {
    (dir.starts_with(prefix) || prefix.starts_with(dir)) && (after < dir || after.starts_with(dir))
}

/// The revision `rows` points at, if it is what the tree holds.
fn matching(rows: Option<Revision>, content: ObjectId, mode: FileMode) -> Option<Revision> {
    rows.filter(|r| !r.deleted && r.content == content && r.file_mode == mode)
}

impl RepoService {
    fn parsed_tree(&self, id: &ObjectId, body: &[u8]) -> Result<Vec<TreeEntry>> {
        let corrupt = |why: String| PynError::HistoryCorrupt(format!("tree {id} {why}"));
        let hashed = hash_object(self.algorithm(), Kind::Tree, body)
            .map_err(|e| corrupt(format!("cannot be hashed: {e}")))?;
        if hashed != *id {
            return Err(corrupt("does not match its id".into()));
        }
        let mut entries = parse_tree(self.algorithm(), body)
            .map_err(|e| corrupt(format!("cannot be read: {e}")))?;
        entries.sort_by(cmp_entries);
        Ok(entries)
    }

    async fn entries_of(&self, id: &ObjectId) -> Result<Vec<TreeEntry>> {
        let body = self.tree_body(id).await?;
        self.parsed_tree(id, &body)
    }

    async fn root_of(&self, commit: &ObjectId) -> Result<Option<ObjectId>> {
        let found = self.meta.get_commit(&self.repo, commit).await?;
        Ok(found.map(|c| c.tree))
    }

    /// The files `commit` holds under `prefix` that sort after `after`, at most `limit`, in path order and without
    /// revision numbers.
    pub(super) async fn tree_files(
        &self,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<HeadFile>> {
        let prefix = prefix.unwrap_or_default();
        let after = after.map_or("", RepoPath::as_str);
        let mut out = Vec::new();
        let Some(root) = self.root_of(commit).await? else {
            return Ok(out);
        };
        let mut ahead = ReadAhead::default();
        let mut open = vec![(String::new(), VecDeque::from(self.entries_of(&root).await?))];
        while out.len() < limit {
            let Some((dir, entries)) = open.last_mut() else {
                break;
            };
            let Some(entry) = entries.pop_front() else {
                open.pop();
                continue;
            };
            let mut path = format!("{dir}{}", utf8(&entry.name)?);
            if entry.mode.is_tree() {
                path.push('/');
                if !wanted(&path, prefix, after) {
                    continue;
                }
                if !ahead.holds(&entry.id) {
                    // This folder and the ones after it that the page may still reach.
                    let mut ids = vec![entry.id];
                    let room = (limit - out.len()).min(TREES_AHEAD);
                    for next in entries.iter().filter(|e| e.mode.is_tree()) {
                        if ids.len() >= room {
                            break;
                        }
                        let next_dir = format!("{dir}{}/", utf8(&next.name)?);
                        if wanted(&next_dir, prefix, after) && !ahead.holds(&next.id) {
                            ids.push(next.id);
                        }
                    }
                    ahead.keep(self.meta.get_trees(&self.repo, &ids, ahead.room()).await?);
                }
                let body = ahead.take(&entry.id).ok_or_else(|| {
                    PynError::HistoryCorrupt(format!("tree {} is missing", entry.id))
                })?;
                let below = self.parsed_tree(&entry.id, &body)?;
                open.push((path, below.into()));
            } else if entry.mode.is_file() && path.starts_with(prefix) && path.as_str() > after {
                out.push(HeadFile {
                    path: RepoPath::from_stored(path)?,
                    content: entry.id,
                    file_mode: entry.mode,
                    revision: None,
                });
            }
        }
        Ok(out)
    }

    /// Gives each of `files`, read from `commit`, the revision the commit points at where that is what the file holds.
    async fn number(&self, commit: &ObjectId, files: &mut [HeadFile]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let paths: Vec<RepoPath> = files.iter().map(|f| f.path.clone()).collect();
        let found = self.meta.revisions_at(&self.repo, commit, &paths).await?;
        let mut found: HashMap<RepoPath, Revision> =
            found.into_iter().map(|r| (r.path.clone(), r)).collect();
        for file in files {
            file.revision = matching(found.remove(&file.path), file.content, file.file_mode);
            file.revision.iter().try_for_each(Revision::verify)?;
        }
        Ok(())
    }

    /// `tree_files` with the revision numbers.
    pub(super) async fn head_files(
        &self,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<HeadFile>> {
        let mut files = self.tree_files(commit, prefix, after, limit).await?;
        self.number(commit, &mut files).await?;
        Ok(files)
    }

    /// The files `commit` holds at those of `paths` that are files there, without numbers; each folder is read once.
    pub(super) async fn tree_files_at(
        &self,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<HeadFile>> {
        let mut out = Vec::new();
        let Some(root) = self.root_of(commit).await? else {
            return Ok(out);
        };
        // The folders of one depth, each with the paths still to be found in it.
        let mut level: HashMap<ObjectId, Vec<(&RepoPath, &str)>> = HashMap::new();
        level.insert(root, paths.iter().map(|p| (p, p.as_str())).collect());
        while !level.is_empty() {
            let mut below: HashMap<ObjectId, Vec<(&RepoPath, &str)>> = HashMap::new();
            for (id, wanted) in level {
                let entries = self.entries_of(&id).await?;
                let held: HashMap<&[u8], &TreeEntry> =
                    entries.iter().map(|e| (e.name.as_slice(), e)).collect();
                for (path, rest) in wanted {
                    let (name, rest) = match rest.split_once('/') {
                        Some((name, rest)) => (name, Some(rest)),
                        None => (rest, None),
                    };
                    match (held.get(name.as_bytes()), rest) {
                        (Some(e), Some(rest)) if e.mode.is_tree() => {
                            below.entry(e.id).or_default().push((path, rest));
                        }
                        (Some(e), None) if e.mode.is_file() => {
                            out.push(HeadFile {
                                path: path.clone(),
                                content: e.id,
                                file_mode: e.mode,
                                revision: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            level = below;
        }
        Ok(out)
    }

    /// `tree_files_at` with the revision numbers.
    pub(super) async fn head_files_at(
        &self,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<HeadFile>> {
        let mut files = self.tree_files_at(commit, paths).await?;
        self.number(commit, &mut files).await?;
        Ok(files)
    }

    /// The file `commit` holds at `path`; `None` for no entry or a folder.
    pub(super) async fn head_file(
        &self,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<HeadFile>> {
        let Some(mut at) = self.root_of(commit).await? else {
            return Ok(None);
        };
        let mut names = path.as_str().split('/').peekable();
        while let Some(name) = names.next() {
            let entries = self.entries_of(&at).await?;
            let Some(entry) = entries.into_iter().find(|e| e.name == name.as_bytes()) else {
                return Ok(None);
            };
            if names.peek().is_some() {
                if !entry.mode.is_tree() {
                    return Ok(None);
                }
                at = entry.id;
            } else if entry.mode.is_file() {
                let revision = self.meta.revision_at(&self.repo, commit, path).await?;
                let revision = matching(revision, entry.id, entry.mode);
                revision.iter().try_for_each(Revision::verify)?;
                return Ok(Some(HeadFile {
                    path: path.clone(),
                    content: entry.id,
                    file_mode: entry.mode,
                    revision,
                }));
            }
        }
        Ok(None)
    }

    /// The files that differ from the tree of `from` (none when `None`) to that of `to`, in path order, at most
    /// `limit`; the flag says there are more.
    pub(super) async fn tree_diff(
        &self,
        from: Option<&ObjectId>,
        to: &ObjectId,
        limit: usize,
    ) -> Result<(Vec<TreeDiff>, bool)> {
        let from = match from {
            Some(c) => self.root_of(c).await?,
            None => None,
        };
        let to = self.root_of(to).await?;
        let mut out = Vec::new();
        let mut open: Vec<(String, VecDeque<Delta>)> = Vec::new();
        if from != to {
            open.push((String::new(), self.level(from, to).await?));
        }
        while let Some((dir, deltas)) = open.last_mut() {
            let Some(d) = deltas.pop_front() else {
                open.pop();
                continue;
            };
            let path = format!("{dir}{}", utf8(&d.name)?);
            if d.tree {
                let below = self.level(d.old.map(|o| o.0), d.new.map(|n| n.0)).await?;
                open.push((format!("{path}/"), below));
                continue;
            }
            let file = |v: Version| v.filter(|(_, mode)| mode.is_file());
            let (old, new) = (file(d.old), file(d.new));
            if old.is_none() && new.is_none() {
                continue;
            }
            if out.len() >= limit {
                return Ok((out, true));
            }
            out.push(TreeDiff {
                path: RepoPath::from_stored(path)?,
                old,
                new,
            });
        }
        Ok((out, false))
    }

    /// The entry of any kind that `commit` holds at `path`, a folder or a submodule too.
    pub(super) async fn entry_at(&self, commit: &ObjectId, path: &str) -> Result<Version> {
        match self.root_of(commit).await? {
            Some(root) => self.entry_under(root, path, &mut HashMap::new()).await,
            None => Ok(None),
        }
    }

    /// The first of `paths` that `commit` holds a submodule at; each folder is read once.
    pub(super) async fn link_among(
        &self,
        commit: &ObjectId,
        paths: &[&RepoPath],
    ) -> Result<Option<RepoPath>> {
        let Some(root) = self.root_of(commit).await? else {
            return Ok(None);
        };
        let mut read = HashMap::new();
        for path in paths {
            let found = self.entry_under(root, path.as_str(), &mut read).await?;
            if matches!(found, Some((_, FileMode::Gitlink))) {
                return Ok(Some((*path).clone()));
            }
        }
        Ok(None)
    }

    async fn entry_under(
        &self,
        root: ObjectId,
        path: &str,
        read: &mut HashMap<ObjectId, Vec<TreeEntry>>,
    ) -> Result<Version> {
        let mut at = (root, FileMode::Tree);
        for name in path.split('/') {
            if !at.1.is_tree() {
                return Ok(None);
            }
            let entries = match read.entry(at.0) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(open) => open.insert(self.entries_of(&at.0).await?),
            };
            let Some(e) = entries.iter().find(|e| e.name == name.as_bytes()) else {
                return Ok(None);
            };
            at = (e.id, e.mode);
        }
        Ok(Some(at))
    }

    /// The submodules that differ from the tree of `from` (none when `None`) to that of `to`, in path order, at most
    /// `limit`; the flag says there are more.
    pub(super) async fn link_diff(
        &self,
        from: Option<&ObjectId>,
        to: &ObjectId,
        limit: usize,
    ) -> Result<(Vec<LinkChange>, bool)> {
        let from = match from {
            Some(c) => self.root_of(c).await?,
            None => None,
        };
        let to = self.root_of(to).await?;
        let mut out = Vec::new();
        let mut open: Vec<(String, VecDeque<Delta>)> = Vec::new();
        if from != to {
            open.push((String::new(), self.level(from, to).await?));
        }
        while let Some((dir, deltas)) = open.last_mut() {
            let Some(d) = deltas.pop_front() else {
                open.pop();
                continue;
            };
            let path = format!("{dir}{}", utf8(&d.name)?);
            if d.tree {
                let below = self.level(d.old.map(|o| o.0), d.new.map(|n| n.0)).await?;
                open.push((format!("{path}/"), below));
                continue;
            }
            let link =
                |v: Version| v.and_then(|(id, mode)| (mode == FileMode::Gitlink).then_some(id));
            let (old, new) = (link(d.old), link(d.new));
            if old == new {
                continue;
            }
            if out.len() >= limit {
                return Ok((out, true));
            }
            out.push(LinkChange {
                path: RepoPath::from_stored(path)?,
                old,
                new,
                conflict: false,
            });
        }
        Ok((out, false))
    }

    async fn level(&self, old: Option<ObjectId>, new: Option<ObjectId>) -> Result<VecDeque<Delta>> {
        let old = match old {
            Some(id) => self.entries_of(&id).await?,
            None => Vec::new(),
        };
        let new = match new {
            Some(id) => self.entries_of(&id).await?,
            None => Vec::new(),
        };
        Ok(compare(&old, &new).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_read_ahead_is_dropped_once_taken() {
        let id = |byte: u8| hash_object(crate::REPO_ALGORITHM, Kind::Tree, &[byte]).unwrap();
        let mut ahead = ReadAhead::default();
        ahead.keep(vec![(id(1), vec![0; 100]), (id(2), vec![0; 50])]);
        assert_eq!(ahead.room(), AHEAD_BYTES - 150);
        assert_eq!(ahead.take(&id(1)).map(|b| b.len()), Some(100));
        assert!(!ahead.holds(&id(1)));
        assert_eq!(ahead.room(), AHEAD_BYTES - 50);
    }
}
