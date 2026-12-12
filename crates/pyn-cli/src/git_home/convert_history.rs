//! A git history as `pyn convert --home pyn` plans and judges it: commits by number, parents first, and paths by number.

use std::collections::HashMap;

use pyn_object::{FileMode, ObjectId, fold_key, path_key};

/// What a push spends on each object beside its content: the id and the JSON around it.
const OBJECT_BYTES: usize = 96;

/// A file's mode and content; a deleted or absent file has none.
pub(super) type Version = Option<(FileMode, ObjectId)>;

#[derive(Debug, Clone, Copy)]
pub(super) struct Change {
    pub path: usize,
    pub old: Version,
    pub new: Version,
}

#[derive(Debug)]
pub(super) struct Node {
    pub id: ObjectId,
    pub parents: Vec<usize>,
    /// Against the first parent, ordered by path.
    pub changes: Vec<Change>,
    /// The folders that differ from the ones at the same place in the first parent.
    pub trees: Vec<ObjectId>,
    /// The size of the commit as it is sent.
    pub bytes: usize,
    /// The revisions the commit says it restores, by path.
    pub restores: Vec<(usize, u64)>,
    /// The interval of the commits whose first-parent line holds this one.
    enter: usize,
    leave: usize,
}

struct Name {
    text: String,
    fold: usize,
    spelling: usize,
}

#[derive(Default)]
pub(super) struct History {
    nodes: Vec<Node>,
    numbers: HashMap<ObjectId, usize>,
    names: Vec<Name>,
    paths: HashMap<String, usize>,
    /// Paths that share a fold key, and those that share a path key.
    folds: Vec<Vec<usize>>,
    fold_keys: HashMap<String, usize>,
    spellings: Vec<Vec<usize>>,
    path_keys: HashMap<String, usize>,
    tree_bytes: HashMap<ObjectId, usize>,
}

fn group(
    keys: &mut HashMap<String, usize>,
    of: &mut Vec<Vec<usize>>,
    key: String,
    path: usize,
) -> usize {
    let at = *keys.entry(key).or_insert(of.len());
    match of.get_mut(at) {
        Some(found) => found.push(path),
        None => of.push(vec![path]),
    }
    at
}

impl History {
    pub fn path(&mut self, text: &str) -> usize {
        if let Some(known) = self.paths.get(text) {
            return *known;
        }
        let at = self.names.len();
        self.paths.insert(text.to_string(), at);
        let fold = group(&mut self.fold_keys, &mut self.folds, fold_key(text), at);
        let spelling = group(&mut self.path_keys, &mut self.spellings, path_key(text), at);
        self.names.push(Name {
            text: text.to_string(),
            fold,
            spelling,
        });
        at
    }

    /// Adds a commit whose parents are all here; the ones that are not are left out.
    pub fn add(
        &mut self,
        id: ObjectId,
        parents: &[ObjectId],
        changes: Vec<Change>,
        trees: Vec<(ObjectId, usize)>,
        bytes: usize,
        restores: Vec<(usize, u64)>,
    ) {
        let parents: Vec<usize> = parents.iter().filter_map(|p| self.number(p)).collect();
        self.numbers.insert(id, self.nodes.len());
        self.nodes.push(Node {
            id,
            parents,
            changes,
            trees: trees.iter().map(|(id, _)| *id).collect(),
            bytes: bytes + OBJECT_BYTES,
            restores,
            enter: 0,
            leave: 0,
        });
        let spent = trees
            .into_iter()
            .map(|(id, size)| (id, size + OBJECT_BYTES));
        self.tree_bytes.extend(spent);
    }

    /// Numbers the first-parent lines; called once every commit is added.
    pub fn finish(&mut self) {
        let mut sizes = vec![1usize; self.nodes.len()];
        let firsts: Vec<Option<usize>> = self
            .nodes
            .iter()
            .map(|n| n.parents.first().copied())
            .collect();
        for (at, first) in firsts.iter().enumerate().rev() {
            let own = sizes.get(at).copied().unwrap_or(1);
            if let Some(size) = first.and_then(|p| sizes.get_mut(p)) {
                *size += own;
            }
        }
        let mut free = vec![0usize; self.nodes.len()];
        let mut roots = 0;
        for (at, first) in firsts.iter().enumerate() {
            let size = sizes.get(at).copied().unwrap_or(1);
            let next = first.and_then(|p| free.get_mut(p)).unwrap_or(&mut roots);
            let enter = *next;
            *next += size;
            if let Some(slot) = free.get_mut(at) {
                *slot = enter + 1;
            }
            if let Some(node) = self.nodes.get_mut(at) {
                (node.enter, node.leave) = (enter, enter + size);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn number(&self, id: &ObjectId) -> Option<usize> {
        self.numbers.get(id).copied()
    }

    pub fn node(&self, commit: usize) -> Option<&Node> {
        self.nodes.get(commit)
    }

    pub fn parents(&self, commit: usize) -> &[usize] {
        self.nodes.get(commit).map_or(&[], |n| &n.parents)
    }

    pub fn first(&self, commit: usize) -> Option<usize> {
        self.parents(commit).first().copied()
    }

    /// The merged-in parent of a merge.
    pub fn second(&self, commit: usize) -> Option<usize> {
        self.parents(commit).get(1).copied()
    }

    pub fn changes(&self, commit: usize) -> &[Change] {
        self.nodes.get(commit).map_or(&[], |n| &n.changes)
    }

    pub fn tree_bytes(&self, tree: &ObjectId) -> usize {
        self.tree_bytes.get(tree).copied().unwrap_or(0)
    }

    pub fn text(&self, path: usize) -> &str {
        self.names.get(path).map_or("", |n| &n.text)
    }

    pub fn find(&self, text: &str) -> Option<usize> {
        self.paths.get(text).copied()
    }

    pub fn path_count(&self) -> usize {
        self.names.len()
    }

    /// Every path of the history that is one file with `path` on a disk that ignores case.
    pub fn same_file(&self, path: usize) -> &[usize] {
        let at = self.names.get(path).map(|n| n.fold);
        at.and_then(|f| self.folds.get(f))
            .map_or(&[], Vec::as_slice)
    }

    /// Every path of the history the server takes as another spelling of `path`, itself included.
    pub fn same_path(&self, path: usize) -> &[usize] {
        let at = self.names.get(path).map(|n| n.spelling);
        at.and_then(|s| self.spellings.get(s))
            .map_or(&[], Vec::as_slice)
    }

    /// Whether `on` is `tip` or on its first-parent line.
    pub fn on_line(&self, on: usize, tip: usize) -> bool {
        match (self.nodes.get(on), self.nodes.get(tip)) {
            (Some(a), Some(b)) => a.enter <= b.enter && b.enter < a.leave,
            _ => false,
        }
    }

    /// The first-parent line ending at `tip`, newest first.
    pub fn line(&self, tip: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(Some(tip), |c| self.first(*c))
    }

    /// The newest commit on the first-parent lines of both.
    pub fn fork(&self, a: usize, b: usize) -> Option<usize> {
        self.line(a).find(|c| self.on_line(*c, b))
    }

    /// Whether `ancestor` is `of` or one of the commits it comes from.
    pub fn is_ancestor(&self, ancestor: usize, of: usize) -> bool {
        if ancestor >= of || self.on_line(ancestor, of) {
            return ancestor == of || self.on_line(ancestor, of);
        }
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![of];
        while let Some(at) = stack.pop() {
            if self.on_line(ancestor, at) {
                return true;
            }
            // parents have lower numbers, so nothing below `ancestor` leads to it
            if at > ancestor && seen.insert(at) {
                stack.extend(self.parents(at));
            }
        }
        false
    }

    /// `tip` and everything it comes from.
    pub fn ancestors(&self, tip: usize) -> std::collections::HashSet<usize> {
        let (mut seen, mut stack) = (std::collections::HashSet::new(), vec![tip]);
        while let Some(at) = stack.pop() {
            if seen.insert(at) {
                stack.extend(self.parents(at));
            }
        }
        seen
    }
}

#[cfg(test)]
mod tests {
    use pyn_object::Algorithm;

    use super::*;

    #[test]
    fn lines_and_ancestry_follow_the_parents() {
        // 0-1-2-5(merges 4)-6, 3 and 4 on a branch from 1, 7 on one from 3 that merges 6
        let parents: [&[usize]; 8] = [&[], &[0], &[1], &[1], &[3], &[2, 4], &[5], &[3, 6]];
        let id = |n: usize| ObjectId::from_hex(Algorithm::Sha256, &format!("{n:064x}")).unwrap();
        let mut h = History::default();
        for (at, of) in parents.iter().enumerate() {
            let of: Vec<ObjectId> = of.iter().map(|p| id(*p)).collect();
            h.add(id(at), &of, Vec::new(), Vec::new(), 0, Vec::new());
        }
        h.finish();
        for tip in 0..h.len() {
            let line: Vec<usize> = h.line(tip).collect();
            let all = h.ancestors(tip);
            for c in 0..h.len() {
                assert_eq!(h.on_line(c, tip), line.contains(&c), "{c} on {tip}");
                assert_eq!(h.is_ancestor(c, tip), all.contains(&c), "{c} of {tip}");
            }
        }
        assert_eq!((h.fork(6, 4), h.fork(7, 4)), (Some(1), Some(3)));
    }
}
