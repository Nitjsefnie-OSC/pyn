//! The one enforcement point every branch write passes (docs/concepts/enforcement.md): the ways a branch moves, the
//! path rule every write applies, and what a store checks again inside the write's own transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{ObjectId, Presence, fold_key};

use crate::error::{PynError, Result};
use crate::holder::Claimant;
use crate::review::{Review, ReviewRule};
use crate::rules::{Mode, Rules};
use crate::types::{PushedCommit, RepoPath};

/// Every way a branch moves. `ALL` lists each; the rule matrix (`contract::enforcement`) drives every one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WritePath {
    /// `/checkin`: one revision.
    Checkin,
    /// `/changesets`: several paths, removals included, as one commit.
    Changeset,
    /// `/restore`: an older revision's content as a new revision.
    Restore,
    /// `/push` and `/push/packed`: client-built commits, merge commits and moves onto known commits.
    Push,
    /// `/merge`: a merge commit or a fast-forward.
    Merge,
    /// A pull request's merge: exactly the reviewed head, as a merge commit or a fast-forward.
    PullMerge,
    /// The conversion revisions an admitted policy commit makes on the default branch.
    Conversion,
}

impl WritePath {
    pub const ALL: [WritePath; 7] = [
        WritePath::Checkin,
        WritePath::Changeset,
        WritePath::Restore,
        WritePath::Push,
        WritePath::Merge,
        WritePath::PullMerge,
        WritePath::Conversion,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checkin => "checkin",
            Self::Changeset => "changeset",
            Self::Restore => "restore",
            Self::Push => "push",
            Self::Merge => "merge",
            Self::PullMerge => "pull_merge",
            Self::Conversion => "conversion",
        }
    }
}

/// The commits that made the policy files a write was judged under: at the default branch head and the target's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyStamp {
    pub default: Option<ObjectId>,
    pub branch: Option<ObjectId>,
    /// Whether the written branch is the default one, which decides the policy and review rules it was held to.
    pub on_default: bool,
}

/// The review state a write was judged under: the repository's rule and, for a pull request's merge, its reviews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewStamp {
    pub rule: ReviewRule,
    pub pull: Option<PullReviews>,
}

/// How many reviews a pull request has and how many of them are dismissed: any new review or dismissal changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullReviews {
    pub number: u64,
    pub reviews: u64,
    pub dismissed: u64,
}

impl PullReviews {
    /// The counts of pull request `number`'s reviews, which `reviews` holds among others.
    pub fn of(number: u64, reviews: &[Review]) -> Self {
        let mine = || reviews.iter().filter(|r| r.number == number);
        Self {
            number,
            reviews: mine().count() as u64,
            dismissed: mine().filter(|r| r.dismissed.is_some()).count() as u64,
        }
    }
}

/// What a store checks again inside a branch write's transaction, once its own preconditions hold and before it writes
/// anything: the policy file's pointers are still `stamp` and the review state still `review` (`PolicyChanged`), and
/// no live lock `writer` does not hold blocks a written path (`blocked_by`, `LockHeld`). Only the enforcement point
/// makes one outside tests.
#[derive(Debug, Clone)]
pub struct WriteGuard {
    writer: Claimant,
    stamp: Option<PolicyStamp>,
    review: Option<ReviewStamp>,
    lock_checked: Vec<RepoPath>,
    /// Every written path by fold key.
    written: HashMap<String, Vec<RepoPath>>,
    /// The policies under which a lock on another spelling of a written path is enforced.
    rules: Vec<Arc<Rules>>,
    import: Option<Import>,
    audit: Option<crate::audit::PushAudit>,
}

/// The first push to a repository with no commits, with the policy it brings.
#[derive(Debug, Clone)]
struct Import {
    policy: Option<Arc<Rules>>,
    applied: Option<ObjectId>,
}

impl WriteGuard {
    pub(crate) fn new(
        writer: Claimant,
        stamp: Option<PolicyStamp>,
        review: Option<ReviewStamp>,
        lock_checked: Vec<RepoPath>,
    ) -> Self {
        let mut lock_checked = lock_checked;
        lock_checked.sort();
        lock_checked.dedup();
        let mut guard = Self {
            writer,
            stamp,
            review,
            lock_checked: Vec::new(),
            written: HashMap::new(),
            rules: Vec::new(),
            import: None,
            audit: None,
        };
        for path in &lock_checked {
            guard.note_written(path.clone());
        }
        guard.lock_checked = lock_checked;
        guard
    }

    /// Adds the paths the write changes or removes, and the policies that say which locks are enforced.
    pub(crate) fn with_written(
        mut self,
        written: impl IntoIterator<Item = RepoPath>,
        rules: Vec<Arc<Rules>>,
    ) -> Self {
        for path in written {
            self.note_written(path);
        }
        self.rules = rules;
        self
    }

    /// Marks a push judged as the import into a repository with no commits, which applies `policy`, the policy file's
    /// file made by commit `applied`; the store checks that there still are none.
    pub(crate) fn importing(
        mut self,
        policy: Option<Arc<Rules>>,
        applied: Option<ObjectId>,
    ) -> Self {
        self.import = Some(Import { policy, applied });
        self
    }

    /// Has a store that keeps the audit log with the repository write the push's entries in its transaction.
    pub(crate) fn auditing(mut self, audit: crate::audit::PushAudit) -> Self {
        self.audit = Some(audit);
        self
    }

    pub fn audit(&self) -> Option<&crate::audit::PushAudit> {
        self.audit.as_ref()
    }

    /// Whether the write is an import, which needs no lock for a path it edits: a repository with no commits holds none.
    pub fn import(&self) -> bool {
        self.import.is_some()
    }

    /// The commit of the policy an import applies, which the store marks as applied with the push.
    pub fn applies(&self) -> Option<ObjectId> {
        self.import.as_ref().and_then(|i| i.applied)
    }

    /// Whether the policy an import applies makes `path` shared, so the store releases a lock on it.
    pub fn frees(&self, path: &RepoPath) -> bool {
        let policy = self.import.as_ref().and_then(|i| i.policy.as_ref());
        policy.is_some_and(|rules| rules.mode_for(path) == Mode::Shared)
    }

    fn note_written(&mut self, path: RepoPath) {
        let spellings = self.written.entry(fold_key(path.as_str())).or_default();
        if !spellings.contains(&path) {
            spellings.push(path);
        }
    }

    /// The fold keys of every path the write touches; only locks with one of these can block it.
    pub fn fold_keys(&self) -> impl Iterator<Item = &str> {
        self.written.keys().map(String::as_str)
    }

    /// Whether another writer's live lock on `locked` stops the write. A lock covers every spelling of its path: it
    /// blocks them when it is enforced, and any lock blocks an exclusive write.
    pub fn blocked_by(&self, locked: &RepoPath) -> bool {
        if self.lock_checked.binary_search(locked).is_ok() {
            return true;
        }
        let key = fold_key(locked.as_str());
        let Some(spellings) = self.written.get(&key) else {
            return false;
        };
        spellings.iter().any(|p| p != locked)
            && (spellings
                .iter()
                .any(|p| self.lock_checked.binary_search(p).is_ok())
                || self
                    .rules
                    .iter()
                    .any(|r| r.mode_for(locked) == Mode::Exclusive))
    }

    /// A guard that checks nothing, for tests that drive a store directly.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    pub fn unchecked(writer: &crate::types::UserId) -> Self {
        Self::new(writer.into(), None, None, Vec::new())
    }

    pub fn writer(&self) -> &Claimant {
        &self.writer
    }

    pub fn stamp(&self) -> Option<PolicyStamp> {
        self.stamp
    }

    pub fn review(&self) -> Option<ReviewStamp> {
        self.review
    }

    /// The exclusive paths the write moves, sorted.
    pub fn lock_checked(&self) -> &[RepoPath] {
        &self.lock_checked
    }

    /// `PolicyChanged` unless the pointers a store read inside the write are the stamped ones.
    pub fn check_stamp(&self, actual: PolicyStamp) -> Result<()> {
        match self.stamp {
            Some(expected) if expected != actual => Err(PynError::PolicyChanged),
            _ => Ok(()),
        }
    }

    /// `PolicyChanged` unless the review state a store read inside the write is the stamped one.
    pub fn check_review(&self, actual: ReviewStamp) -> Result<()> {
        match self.review {
            Some(expected) if expected != actual => Err(PynError::PolicyChanged),
            _ => Ok(()),
        }
    }
}

/// By fold key, the paths a commit's history holds: `true` for a live file, `false` for one it only held before.
pub type PathKeys = HashMap<String, bool>;

/// What the history of some commits, through every parent, did with a path under any spelling (decision #2666).
#[derive(Debug, Default, Clone)]
pub struct PathPast {
    /// Every spelling the repository has for the path.
    pub spellings: Vec<RepoPath>,
    /// The commits that added or removed it against every parent.
    pub changes: Vec<ObjectId>,
}

/// Whether `commit` added or removed what `holds` reads, against every parent: a merge that takes one side's
/// presence changes nothing.
pub fn changes_presence(
    commit: &ObjectId,
    parents: &[ObjectId],
    holds: impl Fn(&ObjectId) -> bool,
) -> bool {
    let here = holds(commit);
    match parents.is_empty() {
        true => here,
        false => parents.iter().all(|p| holds(p) != here),
    }
}

/// `MetadataStore::path_history`: by fold key, only for paths the repository has a spelling of.
#[derive(Debug, Default, Clone)]
pub struct PathHistory {
    pub paths: HashMap<String, PathPast>,
    /// The commits walked, with their parents.
    pub parents: HashMap<ObjectId, Vec<ObjectId>>,
    /// The roots whose history is not indexed yet: they are taken to have held every path asked about.
    pub unindexed: HashSet<ObjectId>,
}

impl PathHistory {
    /// The fold keys of the paths `root` or a commit before it held.
    pub fn held_by(&self, root: &ObjectId) -> HashSet<String> {
        if self.unindexed.contains(root) {
            return self.paths.keys().cloned().collect();
        }
        let mut seen = HashSet::new();
        let mut stack = vec![*root];
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend(self.parents.get(&id).into_iter().flatten());
            }
        }
        let held = self
            .paths
            .iter()
            .filter(|(_, past)| past.changes.iter().any(|c| seen.contains(c)));
        held.map(|(key, _)| key.clone()).collect()
    }
}

/// The stored commits whose paths `changed_by_push` reads: the branch `head`, the parent the pushed line starts
/// from, each merged one and each one a new commit builds on. A stored commit of the push is read like any other.
pub fn push_bases(commits: &[PushedCommit], head: Option<ObjectId>) -> HashSet<ObjectId> {
    let new = || commits.iter().filter(|c| !c.known);
    let made: HashSet<ObjectId> = new().map(|c| c.record.id).collect();
    let start = commits
        .iter()
        .find(|c| !c.side)
        .and_then(|c| c.record.parents.first());
    let merged = commits.iter().filter_map(|c| c.record.parents.get(1));
    let parents = new().filter_map(|c| c.record.parents.first());
    head.iter()
        .chain(start)
        .chain(merged)
        .chain(parents)
        .copied()
        .filter(|c| !made.contains(c))
        .collect()
}

/// The pushed paths that change a file or bring a deleted one back, each needing the pusher's lock if exclusive.
/// `bases` holds the paths at each of `push_bases`, at least those asked about. Side commits are judged as a push of
/// their own branch would be.
pub fn changed_by_push(
    commits: &[PushedCommit],
    head: Option<ObjectId>,
    bases: &HashMap<ObjectId, PathKeys>,
) -> HashSet<RepoPath> {
    let none = PathKeys::new();
    let start = commits
        .iter()
        .find(|c| !c.side)
        .and_then(|c| c.record.parents.first());
    let stored = |c: Option<&ObjectId>| c.and_then(|c| bases.get(c)).unwrap_or(&none);
    let held = stored(head.as_ref()).keys().chain(stored(start).keys());
    let mut line = Presence::new(held.cloned());
    // The paths at each new commit, and for the side commits what their own chain has made.
    let mut files: HashMap<ObjectId, PathKeys> = HashMap::new();
    let mut sides: HashMap<ObjectId, Presence> = HashMap::new();
    // Each set is moved to its last child and cloned only where the history forks, so memory stays linear.
    let mut children: HashMap<ObjectId, usize> = HashMap::new();
    for parent in commits.iter().flat_map(|c| &c.record.parents) {
        *children.entry(*parent).or_default() += 1;
    }
    let mut changed = HashSet::new();
    for c in commits {
        let writes: Vec<_> = c
            .items
            .iter()
            .map(|i| (i.path.as_str(), i.deleted))
            .collect();
        let parent = c.record.parents.first();
        let last = parent.is_some_and(|p| children.get(p) == Some(&1));
        let at = |c: Option<&ObjectId>| c.and_then(|c| files.get(c)).unwrap_or(stored(c));
        let second = at(c.record.parents.get(1));
        let held: Vec<String> = second.keys().cloned().collect();
        let merged: HashSet<String> = second
            .iter()
            .filter(|(_, live)| **live)
            .map(|(key, _)| key.clone())
            .collect();
        let verdicts = if c.side {
            let mut side = parent
                .and_then(|p| match last {
                    true => sides.remove(p),
                    false => sides.get(p).cloned(),
                })
                .unwrap_or_else(|| Presence::new(at(parent).keys().cloned()));
            let verdicts = side.commit(&writes, &merged, true);
            side.hold(held.iter().cloned());
            sides.insert(c.record.id, side);
            verdicts
        } else {
            let verdicts = line.commit(&writes, &merged, !c.known);
            line.hold(held.iter().cloned());
            verdicts
        };
        // A stored commit's items are not all it holds, so its paths are the stored ones.
        if !c.known {
            let mut after = parent
                .and_then(|p| match last {
                    true => files.remove(p),
                    false => files.get(p).cloned(),
                })
                .unwrap_or_else(|| stored(parent).clone());
            let adopted = c.adopted.iter().map(|r| (r.path.as_str(), r.deleted));
            let all: Vec<_> = writes.iter().copied().chain(adopted).collect();
            // Removals first: a case rename leaves its key live.
            for removes in [true, false] {
                for (path, _) in all.iter().filter(|(_, r)| *r == removes) {
                    after.insert(fold_key(path), !removes);
                }
            }
            for key in held {
                after.entry(key).or_default();
            }
            files.insert(c.record.id, after);
        }
        for p in &c.record.parents {
            if let Some(left) = children.get_mut(p) {
                *left -= 1;
                if *left == 0 {
                    files.remove(p);
                    sides.remove(p);
                }
            }
        }
        let judged = c.items.iter().zip(verdicts).filter(|(_, changes)| *changes);
        changed.extend(judged.map(|(i, _)| i.path.clone()));
    }
    changed
}

/// A path a write may bring to a branch: one every client can materialize, on every platform (pyn#1752).
pub fn check_writable_path(path: &RepoPath) -> Result<()> {
    pyn_object::safepath::check_path_as(path.as_str().as_bytes(), true).map_err(|e| {
        PynError::UnwritablePath {
            path: path.to_string(),
            reason: e.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::UserId;

    fn p(s: &str) -> RepoPath {
        RepoPath::from_stored(s).unwrap()
    }

    #[test]
    fn paths_no_client_can_write_are_refused() {
        for bad in [
            ".pyn",
            ".pyn/local_only/config.toml",
            ".pyn/Local_Only/x",
            "sub/.pyn/local_only/config.toml",
            "a/b/.PYN/Local_Only./x",
            "sub/PYN~1/LOCAL_~1",
            ".pyn/pyn.toml/x",
            ".PYN/x",
            ".pyn/PYN.toml",
            ".Pyn/pyn.toml",
            "pyn~1/x",
            "aux.txt",
            "Content/CON.uasset",
            "a:b",
            "name.",
            "name ",
            "C:x",
        ] {
            let err = check_writable_path(&p(bad)).unwrap_err();
            assert_eq!(err.code(), "invalid_path", "{bad}");
        }
        for ok in [
            ".pyn/pyn.toml",
            ".pyn/ignore",
            ".pyn/hooks/pre-commit",
            ".pyn/CODEOWNERS",
            "Content/a.uasset",
            "src/main.rs",
            ".pynrc",
            "sub/.pyn/ignore",
            "sub/.pyn/hooks/x",
        ] {
            check_writable_path(&p(ok)).unwrap();
        }
    }

    #[test]
    fn a_stamp_only_refuses_a_different_policy() {
        let at = PolicyStamp {
            default: Some(ObjectId::sha256([3; 32])),
            branch: None,
            on_default: true,
        };
        let g = WriteGuard::new((&UserId::new("a")).into(), Some(at), None, Vec::new());
        g.check_stamp(at).unwrap();
        let moved = PolicyStamp {
            default: Some(ObjectId::sha256([4; 32])),
            ..at
        };
        assert!(matches!(g.check_stamp(moved), Err(PynError::PolicyChanged)));
        let none = WriteGuard::new((&UserId::new("a")).into(), None, None, Vec::new());
        none.check_stamp(moved).unwrap();
    }
}
