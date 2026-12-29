//! The commit record (decision #245): git-format trees built incrementally and the git commit id.
//!
//! Trees are plain git trees of every file with its blob id and file mode; an exclusive path's revision is not in them.
//! Stores persist the trees a commit adds and hand back raw bodies to `TreeEdit`.

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, TimeZone, Utc};
use pyn_object::{
    Algorithm, FileMode, Kind, ObjectId, Signature, TreeEntry, encode_tree, hash_object, parse_tree,
};

use crate::error::{PynError, Result};
use crate::types::{
    Commit, MAX_PUSH_FOLDERS, MAX_TREE_DEPTH, MAX_TREE_ENTRIES, NewRevision, Person, RepoPath,
};

fn object_error(e: pyn_object::Error) -> PynError {
    PynError::Storage(format!("git object: {e}"))
}

/// One file to set in a tree, or with `removed` to take out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub path: RepoPath,
    pub mode: FileMode,
    pub id: ObjectId,
    pub removed: bool,
}

/// The root of a built tree and the trees it added, as `(id, body)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeBuild {
    pub root: ObjectId,
    pub trees: Vec<(ObjectId, Vec<u8>)>,
}

/// Applies file changes to a stored root tree. The caller loops: `wanted` names a tree it must `supply`, until none is
/// left, then `finish` builds the new trees. Only the directories on the changed paths are ever loaded. The changes are
/// sorted once and each folder is built in one pass over its slice, so the cost follows the total length of the paths.
pub struct TreeEdit {
    root: Option<ObjectId>,
    changes: Vec<TreeChange>,
    pending: Vec<Frame>,
    loaded: HashMap<ObjectId, Vec<TreeEntry>>,
}

/// Paths looked for in a tree, with the offset of what is left of each.
type Sought = Vec<(RepoPath, usize)>;

/// Whether writing files at `paths` over the tree `root` would drop a submodule; the store supplies the trees asked for.
pub struct LinkGuard {
    pending: Vec<(ObjectId, Sought)>,
}

impl LinkGuard {
    pub fn new<'a>(root: ObjectId, paths: impl IntoIterator<Item = &'a RepoPath>) -> Self {
        let wanted = paths.into_iter().map(|p| (p.clone(), 0)).collect();
        Self {
            pending: vec![(root, wanted)],
        }
    }

    pub fn wanted(&self) -> Option<ObjectId> {
        self.pending.last().map(|(id, _)| *id)
    }

    /// Reads the tree `wanted` named; `InvalidRequest` when a path is a submodule.
    pub fn supply(&mut self, body: &[u8]) -> Result<()> {
        let Some((id, wanted)) = self.pending.pop() else {
            return Ok(());
        };
        let entries = parse_tree(id.algorithm(), body).map_err(object_error)?;
        let by_name: HashMap<&[u8], &TreeEntry> =
            entries.iter().map(|e| (e.name.as_slice(), e)).collect();
        let mut below: HashMap<ObjectId, Sought> = HashMap::new();
        for (path, at) in wanted {
            let rest = path.as_str().get(at..).unwrap_or_default();
            let (name, last) = match rest.split_once('/') {
                Some((name, _)) => (name, false),
                None => (rest, true),
            };
            let Some(entry) = by_name.get(name.as_bytes()) else {
                continue;
            };
            if last && entry.mode == FileMode::Gitlink {
                return Err(PynError::InvalidRequest(format!(
                    "{path} is a submodule, not a file"
                )));
            }
            if !last && entry.mode.is_tree() {
                let next = at + name.len() + 1;
                below.entry(entry.id).or_default().push((path, next));
            }
        }
        self.pending.extend(below);
        Ok(())
    }
}

/// A stored folder and the slice of changes under it; `off` is the byte length of its path plus the slash.
struct Frame {
    id: ObjectId,
    lo: usize,
    hi: usize,
    off: usize,
}

/// A folder being built: `next` is the subfolder to descend into next.
struct Open<'a> {
    dir: &'a str,
    off: usize,
    entries: HashMap<Vec<u8>, TreeEntry>,
    files: Vec<&'a TreeChange>,
    subs: Vec<(&'a str, usize, usize)>,
    next: usize,
}

/// The changes under one folder: file changes at its level and the subfolders as `(name, lo, hi)` runs.
type Level<'a> = (Vec<&'a TreeChange>, Vec<(&'a str, usize, usize)>);

/// Folder by folder, so that every folder's changes are one run.
fn cmp_paths(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

fn components_in_common(a: &str, b: &str) -> usize {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(x, y)| x == y)
        .count()
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

impl TreeEdit {
    /// Refuses a change set deeper than `MAX_TREE_DEPTH` or touching more than `MAX_PUSH_FOLDERS` folders.
    pub fn new(root: Option<ObjectId>, mut changes: Vec<TreeChange>) -> Result<Self> {
        // Stable, so the last change to a path wins.
        changes.sort_by(|a, b| cmp_paths(a.path.as_str(), b.path.as_str()));
        let mut folders = 0usize;
        let mut previous = "";
        for c in &changes {
            let path = c.path.as_str();
            let depth = path.matches('/').count();
            if depth >= MAX_TREE_DEPTH {
                return Err(PynError::InvalidRequest(format!(
                    "a path is more than {MAX_TREE_DEPTH} folders deep"
                )));
            }
            let shared = components_in_common(previous, path).min(depth);
            folders += depth - shared;
            if folders > MAX_PUSH_FOLDERS {
                return Err(PynError::InvalidRequest(format!(
                    "the changes touch more than {MAX_PUSH_FOLDERS} folders"
                )));
            }
            previous = path;
        }
        let pending = root
            .map(|id| Frame {
                id,
                lo: 0,
                hi: changes.len(),
                off: 0,
            })
            .into_iter()
            .collect();
        Ok(Self {
            root,
            changes,
            pending,
            loaded: HashMap::new(),
        })
    }

    fn level(&self, lo: usize, hi: usize, off: usize) -> Level<'_> {
        let mut files = Vec::new();
        let mut subs: Vec<(&str, usize, usize)> = Vec::new();
        for (i, c) in self.changes.iter().enumerate().take(hi).skip(lo) {
            let rest = c.path.as_str().get(off..).unwrap_or_default();
            match rest.split_once('/') {
                None => files.push(c),
                Some((first, _)) => match subs.last_mut() {
                    Some(last) if last.0 == first => last.2 = i + 1,
                    _ => subs.push((first, i, i + 1)),
                },
            }
        }
        (files, subs)
    }

    /// The next stored tree on a changed path that has not been supplied yet.
    pub fn wanted(&mut self) -> Option<ObjectId> {
        while let Some(frame) = self.pending.last() {
            let Some(entries) = self.loaded.get(&frame.id) else {
                return Some(frame.id);
            };
            let (lo, hi, off) = (frame.lo, frame.hi, frame.off);
            let trees: HashMap<&[u8], ObjectId> = entries
                .iter()
                .filter(|e| e.mode.is_tree())
                .map(|e| (e.name.as_slice(), e.id))
                .collect();
            let children: Vec<Frame> = self
                .level(lo, hi, off)
                .1
                .into_iter()
                .filter_map(|(name, lo, hi)| {
                    trees.get(name.as_bytes()).map(|&id| Frame {
                        id,
                        lo,
                        hi,
                        off: off + name.len() + 1,
                    })
                })
                .collect();
            self.pending.pop();
            self.pending.extend(children);
        }
        None
    }

    pub fn supply(&mut self, id: ObjectId, body: &[u8]) -> Result<()> {
        let entries = parse_tree(id.algorithm(), body).map_err(object_error)?;
        self.loaded.insert(id, entries);
        Ok(())
    }

    /// Builds the trees with an explicit stack: a path may be 2048 folders deep, more than recursion survives.
    pub fn finish(self) -> Result<TreeBuild> {
        let algorithm = self.algorithm();
        let mut out = Vec::new();
        let mut stack = vec![self.open(0, self.changes.len(), 0, self.root.as_ref())?];
        loop {
            let Some(top) = stack.last_mut() else {
                return Err(PynError::Storage("the root tree is never dropped".into()));
            };
            if let Some(&(name, lo, hi)) = top.subs.get(top.next) {
                let current = top.entries.get(name.as_bytes());
                if current.is_some_and(|e| !e.mode.is_tree()) {
                    return Err(PynError::InvalidRequest(format!(
                        "{} is a file in the repository",
                        join(top.dir, name)
                    )));
                }
                let existing = current.map(|e| e.id);
                let child = self.open(lo, hi, top.off + name.len() + 1, existing.as_ref())?;
                stack.push(child);
                continue;
            }
            let Some(done) = stack.pop() else {
                continue;
            };
            let id = Self::close(done, algorithm, &mut out)?;
            let Some(parent) = stack.last_mut() else {
                let root =
                    id.ok_or_else(|| PynError::Storage("the root tree is never dropped".into()))?;
                return Ok(TreeBuild { root, trees: out });
            };
            let Some(&(name, ..)) = parent.subs.get(parent.next) else {
                return Err(PynError::Storage("tree build lost its place".into()));
            };
            parent.next += 1;
            parent.entries.remove(name.as_bytes());
            if let Some(id) = id {
                parent.entries.insert(
                    name.as_bytes().to_vec(),
                    TreeEntry {
                        mode: FileMode::Tree,
                        name: name.as_bytes().to_vec(),
                        id,
                    },
                );
            }
        }
    }

    fn algorithm(&self) -> Algorithm {
        self.changes
            .first()
            .map(|c| c.id.algorithm())
            .or_else(|| self.root.as_ref().map(ObjectId::algorithm))
            .unwrap_or(Algorithm::Sha256)
    }

    /// Starts a folder: its stored entries, with the files the changes name taken out.
    fn open(
        &self,
        lo: usize,
        hi: usize,
        off: usize,
        existing: Option<&ObjectId>,
    ) -> Result<Open<'_>> {
        let mut entries: HashMap<Vec<u8>, TreeEntry> = match existing {
            Some(id) => self
                .loaded
                .get(id)
                .ok_or_else(|| PynError::Storage(format!("tree {id} was not loaded")))?
                .iter()
                .map(|e| (e.name.clone(), e.clone()))
                .collect(),
            None => HashMap::new(),
        };
        let dir = self
            .changes
            .get(lo)
            .and_then(|c| c.path.as_str().get(..off.saturating_sub(1)))
            .unwrap_or("");
        let (files, subs) = self.level(lo, hi, off);
        // Files leave before the subfolders are built and arrive after, so one change set can swap a file and a folder.
        for c in &files {
            let name = c.path.as_str().as_bytes().get(off..).unwrap_or_default();
            if entries.get(name).is_some_and(|e| !e.mode.is_tree()) {
                entries.remove(name);
            }
        }
        Ok(Open {
            dir,
            off,
            entries,
            files,
            subs,
            next: 0,
        })
    }

    /// The folder's tree with its files in, or `None` when it ends up empty (git has no empty folders).
    fn close(
        mut open: Open<'_>,
        algorithm: Algorithm,
        out: &mut Vec<(ObjectId, Vec<u8>)>,
    ) -> Result<Option<ObjectId>> {
        let (dir, off) = (open.dir, open.off);
        let entries = &mut open.entries;
        for c in open.files.into_iter().filter(|c| !c.removed) {
            let name = c.path.as_str().as_bytes().get(off..).unwrap_or_default();
            if entries.get(name).is_some_and(|e| e.mode.is_tree()) {
                return Err(PynError::InvalidRequest(format!(
                    "{} is a folder in the repository",
                    c.path
                )));
            }
            entries.insert(
                name.to_vec(),
                TreeEntry {
                    mode: c.mode,
                    name: name.to_vec(),
                    id: c.id,
                },
            );
        }
        if entries.is_empty() && off != 0 {
            return Ok(None);
        }
        if entries.len() > MAX_TREE_ENTRIES {
            return Err(PynError::InvalidRequest(format!(
                "{} would hold more than {MAX_TREE_ENTRIES} entries",
                if dir.is_empty() {
                    "the root folder"
                } else {
                    dir
                }
            )));
        }
        let entries: Vec<TreeEntry> = open.entries.into_values().collect();
        let body = encode_tree(algorithm, &entries).map_err(object_error)?;
        let id = hash_object(algorithm, Kind::Tree, &body).map_err(object_error)?;
        out.push((id, body));
        Ok(Some(id))
    }
}

/// The root tree of `files` built from nothing; for checking a stored tree against a snapshot.
pub fn tree_of(files: Vec<TreeChange>) -> Result<TreeBuild> {
    TreeEdit::new(None, files)?.finish()
}

/// Whole seconds, the resolution of a git commit time.
pub fn commit_time(at: DateTime<Utc>) -> DateTime<Utc> {
    Utc.timestamp_opt(at.timestamp(), 0).single().unwrap_or(at)
}

/// Display text of stored bytes: lossy UTF-8, with NUL replaced because stores cannot hold it.
fn display(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace('\0', "\u{fffd}")
}

fn signature(who: &Person, at: DateTime<Utc>) -> Signature {
    Signature {
        name: who.name.as_bytes().to_vec(),
        email: who.email.as_bytes().to_vec(),
        time: at.timestamp(),
        offset_minutes: who.offset_minutes,
    }
}

impl Commit {
    /// The git commit this record encodes.
    pub fn git_commit(&self) -> pyn_object::Commit {
        let message = if self.message.ends_with('\n') {
            self.message.clone()
        } else {
            format!("{}\n", self.message)
        };
        pyn_object::Commit {
            tree: self.tree,
            parents: self.parents.clone(),
            author: signature(&self.author, self.authored_at),
            committer: signature(&self.committer, self.created_at),
            extra_headers: self
                .signature
                .iter()
                .map(|s| (b"gpgsig".to_vec(), s.clone().into_bytes()))
                .collect(),
            message: message.into_bytes(),
        }
    }

    /// The id the record's fields give; what a server-created commit is stored under.
    pub fn expected_id(&self) -> Result<ObjectId> {
        self.git_commit()
            .id(self.tree.algorithm())
            .map_err(object_error)
    }

    /// The record the raw commit bytes describe, without revisions.
    pub fn from_raw(algorithm: Algorithm, raw: Vec<u8>, changeset: Option<String>) -> Result<Self> {
        let parsed = pyn_object::Commit::parse(algorithm, &raw).map_err(object_error)?;
        let id = hash_object(algorithm, Kind::Commit, &raw).map_err(object_error)?;
        let person = |s: &Signature| Person {
            name: display(&s.name).into(),
            email: display(&s.email).into(),
            offset_minutes: s.offset_minutes,
        };
        let time = |t: i64| {
            Utc.timestamp_opt(t, 0)
                .single()
                .ok_or_else(|| PynError::Storage("commit time out of range".into()))
        };
        Ok(Self {
            id,
            parents: parsed.parents.clone(),
            tree: parsed.tree,
            author: person(&parsed.author),
            committer: person(&parsed.committer),
            authored_at: time(parsed.author.time)?,
            created_at: time(parsed.committer.time)?,
            message: display(&parsed.message),
            signature: parsed.gpgsig().map(display),
            changeset,
            raw,
            revisions: Vec::new(),
        })
    }

    /// Checks that the raw bytes hash to `id` and that the record's fields are what they say.
    pub fn verify(&self) -> Result<()> {
        let bad = || PynError::HistoryCorrupt(format!("commit {} does not match its id", self.id));
        let derived =
            Self::from_raw(self.tree.algorithm(), self.raw.clone(), None).map_err(|_| bad())?;
        let message = if self.message.ends_with('\n') {
            self.message.clone()
        } else {
            format!("{}\n", self.message)
        };
        let same = derived.id == self.id
            && derived.tree == self.tree
            && derived.parents == self.parents
            && derived.author == self.author
            && derived.committer == self.committer
            && derived.authored_at == self.authored_at
            && derived.created_at == self.created_at
            && derived.message == message
            && derived.signature == self.signature;
        if same { Ok(()) } else { Err(bad()) }
    }
}

/// A commit about to be written: its record (without revisions) and the trees it adds.
pub struct CommitDraft {
    pub record: Commit,
    pub trees: Vec<(ObjectId, Vec<u8>)>,
}

/// The commit by `author` at `at` with `message` on top of `parents`, over the tree `build` made.
pub fn draft_commit(
    parents: Vec<ObjectId>,
    build: TreeBuild,
    author: &Person,
    message: &str,
    at: DateTime<Utc>,
    changeset: Option<String>,
) -> Result<CommitDraft> {
    let mut record = Commit {
        id: build.root,
        parents,
        tree: build.root,
        author: author.clone(),
        committer: author.clone(),
        authored_at: commit_time(at),
        created_at: commit_time(at),
        message: message.to_string(),
        signature: None,
        changeset,
        raw: Vec::new(),
        revisions: Vec::new(),
    };
    record.raw = record
        .git_commit()
        .encode(record.tree.algorithm())
        .map_err(object_error)?;
    record.id = record.expected_id()?;
    Ok(CommitDraft {
        record,
        trees: build.trees,
    })
}

impl NewRevision {
    pub fn tree_change(&self) -> TreeChange {
        TreeChange {
            path: self.path.clone(),
            mode: self.file_mode,
            id: self.content,
            removed: self.deleted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, byte: u8) -> TreeChange {
        TreeChange {
            path: RepoPath::from_stored(path).unwrap(),
            mode: FileMode::Regular,
            id: ObjectId::from_bytes(Algorithm::Sha1, &[byte; 20]).unwrap(),
            removed: false,
        }
    }

    #[test]
    fn deep_paths_are_refused_before_any_work() {
        let deep = format!("{}f", "a/".repeat(MAX_TREE_DEPTH));
        assert!(TreeEdit::new(None, vec![change(&deep, 1)]).is_err());
        let ok = format!("{}f", "a/".repeat(MAX_TREE_DEPTH - 1));
        assert!(TreeEdit::new(None, vec![change(&ok, 1)]).is_ok());
    }

    #[test]
    fn many_deep_paths_are_refused_by_the_folder_bound() {
        let changes = (0..10_000u32)
            .map(|i| change(&format!("d{i}/{}f", "a/".repeat(2000)), 1))
            .collect();
        let started = std::time::Instant::now();
        assert!(TreeEdit::new(None, changes).is_err());
        assert!(started.elapsed().as_secs() < 5);
    }

    #[test]
    fn a_wide_change_set_builds_in_one_pass() {
        let changes: Vec<_> = (0..10_000u32)
            .map(|i| change(&format!("d{}/e{}/f{i}", i % 100, i % 7), 1))
            .collect();
        let started = std::time::Instant::now();
        let built = tree_of(changes).unwrap();
        assert_eq!(built.trees.len(), 1 + 100 + 700);
        assert!(started.elapsed().as_secs() < 5);
    }

    #[test]
    fn a_deep_valid_path_builds_on_a_small_stack() {
        let path = format!("{}f", "a/".repeat(MAX_TREE_DEPTH - 1));
        let built = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || tree_of(vec![change(&path, 1)]).map(|b| b.trees.len()))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(built.unwrap(), MAX_TREE_DEPTH);
    }

    #[test]
    fn a_file_and_a_folder_swap_in_one_change_set() {
        let first = tree_of(vec![change("a", 1)]).unwrap();
        let mut edit = TreeEdit::new(
            Some(first.root),
            vec![
                TreeChange {
                    removed: true,
                    ..change("a", 1)
                },
                change("a/b", 2),
            ],
        )
        .unwrap();
        while let Some(id) = edit.wanted() {
            let body = &first.trees.iter().find(|t| t.0 == id).unwrap().1;
            edit.supply(id, body).unwrap();
        }
        assert_eq!(edit.finish().unwrap().trees.len(), 2);
    }
}
