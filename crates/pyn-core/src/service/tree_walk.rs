//! Compares the trees of pushed commits. A small push can name the same folder in so many places that the folders to visit
//! never end, so what one push visits, and what is kept to visit a folder again, is bounded.

use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use std::sync::Arc;

use pyn_object::{FileMode, ObjectId, TreeEntry, cmp_entries};

use super::push::unsupported;
use crate::error::{PynError, Result};
use crate::types::{
    MAX_IMPORT_CHANGES, MAX_IMPORT_FOLDERS, MAX_PATH_BYTES, MAX_PUSH_CHANGES, MAX_PUSH_FOLDERS,
    RepoPath,
};

/// Entries of parsed trees, and differences between trees, kept for the next visit.
const KEPT: usize = 250_000;
/// Entries read to compare two trees that count as one more folder visited.
const ENTRIES_PER_VISIT: usize = 64;

pub(super) type Version = Option<(ObjectId, FileMode)>;
pub(super) type Parsed = Arc<Vec<TreeEntry>>;
/// Two trees, `None` for no tree on that side.
pub(super) type Pair = (Option<ObjectId>, Option<ObjectId>);

/// A name whose entry differs between two trees; a file and a directory of one name are two of these.
pub(super) struct Delta {
    pub name: Vec<u8>,
    pub tree: bool,
    pub old: Version,
    pub new: Version,
}

/// Lists kept by key, all dropped once they hold more than `KEPT` items.
struct Kept<K, T> {
    lists: HashMap<K, Arc<Vec<T>>>,
    items: usize,
}

impl<K: Eq + Hash, T> Kept<K, T> {
    fn new() -> Self {
        Self {
            lists: HashMap::new(),
            items: 0,
        }
    }

    fn get(&self, key: &K) -> Option<Arc<Vec<T>>> {
        self.lists.get(key).map(Arc::clone)
    }

    fn keep(&mut self, key: K, list: Vec<T>) -> Arc<Vec<T>> {
        let list = Arc::new(list);
        self.items += list.len() + 1;
        if self.items > KEPT {
            self.lists.clear();
            self.items = list.len() + 1;
        }
        self.lists.insert(key, Arc::clone(&list));
        list
    }
}

/// What a walk comes to next, at `TreeWalk::path`.
pub(super) enum Found {
    /// A folder to `enter` with the differences of the two trees.
    Folder(Pair),
    File {
        id: ObjectId,
        mode: FileMode,
        removed: bool,
    },
}

/// An entered folder: the length of its path, its differences and the next of them.
struct Open {
    dir: usize,
    deltas: Arc<Vec<Delta>>,
    next: usize,
}

/// The walks of one push, one after the other.
pub(super) struct TreeWalk {
    limit: usize,
    visited: usize,
    trees: Kept<ObjectId, TreeEntry>,
    deltas: Kept<Pair, Delta>,
    root: Option<Pair>,
    path: String,
    open: Vec<Open>,
    /// The submodules changed by any walk, each with whether the new tree holds one.
    links: BTreeSet<(String, bool)>,
    max_links: usize,
}

impl TreeWalk {
    pub fn new(import: bool) -> Self {
        Self {
            limit: if import {
                MAX_IMPORT_FOLDERS
            } else {
                MAX_PUSH_FOLDERS
            },
            visited: 0,
            trees: Kept::new(),
            deltas: Kept::new(),
            root: None,
            path: String::new(),
            open: Vec::new(),
            links: BTreeSet::new(),
            max_links: if import {
                MAX_IMPORT_CHANGES
            } else {
                MAX_PUSH_CHANGES
            },
        }
    }

    /// Starts on what `new` changes against `old`.
    pub fn start(&mut self, old: Option<ObjectId>, new: ObjectId) {
        self.open.clear();
        self.path.clear();
        self.root = Some((old, Some(new)));
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// The next file that differs, or a folder that does and must be entered before the next call.
    pub fn next(&mut self) -> Result<Option<Found>> {
        if let Some(root) = self.root.take() {
            self.visit(1)?;
            return Ok(Some(Found::Folder(root)));
        }
        while let Some(at) = self.open.last_mut() {
            self.path.truncate(at.dir);
            let Some(d) = at.deltas.get(at.next) else {
                self.open.pop();
                continue;
            };
            at.next += 1;
            join(&mut self.path, &d.name)?;
            if d.tree {
                let pair = (d.old.map(|o| o.0), d.new.map(|n| n.0));
                self.visit(1)?;
                return Ok(Some(Found::Folder(pair)));
            }
            let link =
                |v: Version| v.and_then(|(id, mode)| (mode == FileMode::Gitlink).then_some(id));
            let (old, new) = (link(d.old), link(d.new));
            if old != new {
                self.links.insert((self.path.clone(), new.is_some()));
                if self.links.len() > self.max_links {
                    return Err(PynError::PushTooLarge(format!(
                        "a push changes at most {} submodules; this one changes more",
                        self.max_links
                    )));
                }
            }
            let file = |v: Version| v.filter(|(_, mode)| mode.is_file());
            if let Some((id, mode)) = file(d.new).or(file(d.old)) {
                let removed = file(d.new).is_none();
                return Ok(Some(Found::File { id, mode, removed }));
            }
        }
        Ok(None)
    }

    pub fn take_links(&mut self) -> Result<Vec<(RepoPath, bool)>> {
        std::mem::take(&mut self.links)
            .into_iter()
            .map(|(path, present)| {
                let path = match present {
                    true => RepoPath::new(path)?,
                    false => RepoPath::from_stored(path)?,
                };
                Ok((path, present))
            })
            .collect()
    }

    fn visit(&mut self, folders: usize) -> Result<()> {
        self.visited += folders;
        if self.visited > self.limit {
            return Err(PynError::PushTooLarge(format!(
                "the commits of a push change at most {} folders, counted in each commit; this push has more",
                self.limit
            )));
        }
        Ok(())
    }

    pub fn tree(&self, id: &ObjectId) -> Option<Parsed> {
        self.trees.get(id)
    }

    pub fn keep_tree(&mut self, id: ObjectId, entries: Vec<TreeEntry>) -> Parsed {
        self.trees.keep(id, entries)
    }

    /// Enters the folder if its two trees were compared before: a history may go back and forth between them.
    pub fn enter_known(&mut self, pair: &Pair) -> bool {
        let Some(found) = self.deltas.get(pair) else {
            return false;
        };
        self.enter(found);
        true
    }

    /// Enters the folder with its two trees, none for a side that has no such folder.
    pub fn enter_compared(
        &mut self,
        pair: Pair,
        old: Option<Parsed>,
        new: Option<Parsed>,
    ) -> Result<()> {
        let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
        self.visit((old.len() + new.len()) / ENTRIES_PER_VISIT)?;
        let found = self.deltas.keep(pair, compare(&old, &new));
        self.enter(found);
        Ok(())
    }

    fn enter(&mut self, deltas: Arc<Vec<Delta>>) {
        self.open.push(Open {
            dir: self.path.len(),
            deltas,
            next: 0,
        });
    }
}

/// Appends a name to the path of its folder.
fn join(path: &mut String, name: &[u8]) -> Result<()> {
    let name = std::str::from_utf8(name).map_err(|_| unsupported("a path is not UTF-8"))?;
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(name);
    if path.len() > MAX_PATH_BYTES {
        return Err(PynError::InvalidPath(path.clone()));
    }
    Ok(())
}

pub(super) fn compare(old: &[TreeEntry], new: &[TreeEntry]) -> Vec<Delta> {
    let mut out = Vec::new();
    let (mut old, mut new) = (old.iter().peekable(), new.iter().peekable());
    let version = |e: &TreeEntry| Some((e.id, e.mode));
    loop {
        let side = match (old.peek(), new.peek()) {
            (None, None) => return out,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(a), Some(b)) if a == b => {
                old.next();
                new.next();
                continue;
            }
            (Some(a), Some(b)) if a.name == b.name && a.mode.is_tree() == b.mode.is_tree() => {
                std::cmp::Ordering::Equal
            }
            (Some(a), Some(b)) => cmp_entries(a, b),
        };
        let before = side.is_le().then(|| old.next()).flatten();
        let after = side.is_ge().then(|| new.next()).flatten();
        if let Some(e) = before.or(after) {
            out.push(Delta {
                name: e.name.clone(),
                tree: e.mode.is_tree(),
                old: before.and_then(version),
                new: after.and_then(version),
            });
        }
    }
}
