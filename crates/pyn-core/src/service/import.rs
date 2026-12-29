//! The first push to a repository with no commits (decision #2274). Nothing is stored yet, so the whole history is judged
//! in memory, each commit as a push of its own on its first parent would be, with the locks it would have needed.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{Algorithm, FileMode, ObjectId, parse_tree};

use super::enforce::Admission;
use super::push::{
    Bounds, Pushed, first_parent_line, invalid, not_on_line, restored, settle_restore, strays,
};
use super::tree_walk::{Found, Parsed, TreeWalk, Version};
use super::{RepoService, changeset_id, check_file_mode};
use crate::access::Principal;
use crate::enforce::WritePath;
use crate::error::{PynError, Result};
use crate::merge::{
    self, BasePlan, BaseVersion, ExclusivePick, MAX_BASE_DEPTH, base_version, pick_exclusive,
};
use crate::path_map::PathMap;
use crate::rules::{Mode, Rules};
use crate::types::{
    Commit, MAX_IMPORT_PATH_BYTES, MAX_TREE_ENTRIES, NewRevision, PushedCommit, RepoPath, Revision,
    RevisionId,
};

/// Contents looked up in one query.
const SIZES_AT_ONCE: usize = 20_000;

type Trees = HashMap<ObjectId, Vec<u8>>;
/// A path and the revision it is pointed at.
type Pointed = (u32, u32);

/// What an import writes and what its admission checks.
pub(super) struct Judged {
    /// The submodules the commits change, each with whether one is left there.
    links: Vec<(RepoPath, bool)>,
    pub commits: Vec<PushedCommit>,
    /// Each merge commit of the branch's own line, with its second parent.
    pub merges: Vec<(ObjectId, ObjectId)>,
    pub present: Vec<RepoPath>,
    pub removed: Vec<RepoPath>,
    pub exclusive: Vec<RepoPath>,
    /// The side revisions the branch ends up pointing at.
    pub taken: HashSet<(ObjectId, RepoPath)>,
    /// The revision of each path at the last commit, a deletion included, counted from the path's first.
    pub newest: HashMap<RepoPath, u64>,
    /// The commit that made the policy file the last commit holds.
    pub policy: Option<ObjectId>,
}

struct Change {
    path: u32,
    mode: FileMode,
    id: ObjectId,
    removed: bool,
}

/// A revision the import makes: its number on the path's line, as the store will give it, and where its item is.
struct Made {
    number: u64,
    base: Option<u64>,
    commit: u32,
    item: u32,
    version: Version,
}

/// Where a commit is among the first-parent runs of the import, and how much of every other run it contains.
#[derive(Clone)]
struct Place {
    run: usize,
    at: usize,
    reach: Arc<Vec<usize>>,
}

impl Place {
    fn contains(&self, other: &Self) -> bool {
        match self.run == other.run {
            true => other.at <= self.at,
            false => self.reach.get(other.run).is_some_and(|n| other.at < *n),
        }
    }
}

/// What a commit points its paths at, and each path's line revision where that was ever another.
#[derive(Clone, Default)]
struct Pointers {
    shown: PathMap,
    line: PathMap,
}

impl Pointers {
    fn line_of(&self, path: u32) -> Option<u32> {
        self.line.get(path).or_else(|| self.shown.get(path))
    }

    /// Shows `revision` at `path`, which is its line revision too.
    fn set(&mut self, path: u32, revision: u32) -> Option<()> {
        self.shown.set(path, revision)?;
        if self.line.get(path).is_some() {
            self.line.set(path, revision)?;
        }
        Some(())
    }
}

struct Seen {
    tree: ObjectId,
    place: Place,
    /// Kept until the last commit that builds on it or merges from it is judged.
    state: Option<Pointers>,
    waiting: usize,
}

/// What a merge commit changes of its first parent's pointers.
#[derive(Default)]
struct Merged {
    news: Vec<Change>,
    adopted: Vec<Pointed>,
    /// Paths and the line revision recorded for each.
    lines: Vec<Pointed>,
}

/// Where each commit of the import is, and what each merge is made against, known before any is judged.
#[derive(Default)]
struct Layout {
    places: Vec<Place>,
    plans: HashMap<u32, BasePlan>,
    /// How many commits still read each commit's pointers.
    readers: Vec<usize>,
}

impl Place {
    /// How many commits of `run` this commit's history holds.
    fn held(&self, run: usize) -> usize {
        match run == self.run {
            true => self.at + 1,
            false => self.reach.get(run).copied().unwrap_or(0),
        }
    }
}

/// The commits of an import as laid out: their places, the commits of each run in order and their ids.
struct History<'a> {
    places: &'a [Place],
    runs: &'a [Vec<u32>],
    ids: &'a [ObjectId],
}

impl History<'_> {
    /// The common ancestors of `a` and `b` that are no ancestor of another, ordered by id.
    fn merge_bases(&self, a: u32, b: u32) -> Vec<u32> {
        let (Some(a), Some(b)) = (self.places.get(a as usize), self.places.get(b as usize)) else {
            return Vec::new();
        };
        let mut latest: Vec<u32> = (0..self.runs.len())
            .filter_map(|run| {
                let shared = a.held(run).min(b.held(run));
                self.runs.get(run)?.get(shared.checked_sub(1)?).copied()
            })
            .collect();
        // A descendant is listed after its ancestors, so it is met first here.
        latest.sort_unstable_by(|x, y| y.cmp(x));
        let mut covered: Vec<usize> = vec![0; self.runs.len()];
        let mut bases = Vec::new();
        for n in latest {
            let Some(place) = self.places.get(n as usize) else {
                continue;
            };
            if covered.get(place.run).is_some_and(|c| *c > place.at) {
                continue;
            }
            for (run, held) in covered.iter_mut().enumerate() {
                *held = (*held).max(place.held(run));
            }
            bases.push(n);
        }
        bases.sort_by_key(|n| self.ids.get(*n as usize).map(ObjectId::to_hex));
        bases
    }

    /// The base plan of a merge of `a` and `b`, as the server folds it.
    fn base_plan(&self, a: u32, b: u32, depth: u8, read: &mut Vec<u32>) -> BasePlan {
        let bases = self.merge_bases(a, b);
        let id = |n: u32| self.ids.get(n as usize).copied();
        let Some((&first, rest)) = bases.split_first() else {
            return BasePlan::Empty;
        };
        let Some(at) = id(first) else {
            return BasePlan::Empty;
        };
        read.push(first);
        let mut plan = BasePlan::Commit(at);
        for &next in rest {
            let inner = if depth < MAX_BASE_DEPTH {
                self.base_plan(first, next, depth + 1, read)
            } else {
                BasePlan::Empty
            };
            let Some(right) = id(next) else {
                continue;
            };
            read.push(next);
            plan = BasePlan::Virtual {
                left: Box::new(plan),
                right,
                inner: Box::new(inner),
            };
        }
        plan
    }
}

struct Judge<'a> {
    algorithm: Algorithm,
    rules: &'a Rules,
    who: &'a Principal,
    bounds: Bounds,
    bodies: Trees,
    walk: TreeWalk,
    sent: HashSet<ObjectId>,
    /// The store numbers new revisions above this.
    floor: u64,
    numbers: HashMap<RepoPath, u32>,
    paths: Vec<(RepoPath, Mode)>,
    /// The revisions of each path, in the order of their numbers.
    lines: Vec<Vec<u32>>,
    made: Vec<Made>,
    index: HashMap<ObjectId, u32>,
    seen: Vec<Seen>,
    /// The commits of each first-parent run, in order.
    runs: Vec<Vec<u32>>,
    /// The bytes of the paths of every change so far.
    text: usize,
}

fn overflow() -> PynError {
    PynError::Storage("an import is over what its judgement can number".into())
}

fn number(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| overflow())
}

fn within_text(bytes: usize) -> Result<()> {
    if bytes > MAX_IMPORT_PATH_BYTES {
        return Err(PynError::PushTooLarge(format!(
            "a first push changes files whose paths hold at most {MAX_IMPORT_PATH_BYTES} bytes, a path counted for \
             each change; this one holds more"
        )));
    }
    Ok(())
}

impl Judge<'_> {
    fn tree(&mut self, id: ObjectId) -> Result<Parsed> {
        if let Some(found) = self.walk.tree(&id) {
            return Ok(found);
        }
        let body = self.bodies.get(&id).ok_or_else(|| {
            invalid(format!(
                "tree {id} is neither in the push nor on the server"
            ))
        })?;
        let entries = parse_tree(self.algorithm, body)
            .map_err(|e| invalid(format!("tree {id} is not a git tree: {e}")))?;
        if entries.len() > MAX_TREE_ENTRIES {
            return Err(invalid(format!(
                "tree {id} holds more than {MAX_TREE_ENTRIES} entries"
            )));
        }
        Ok(self.walk.keep_tree(id, entries))
    }

    /// The number of the path the walk is at.
    fn path(&mut self) -> Result<u32> {
        let path = self.walk.path();
        if let Some(n) = self.numbers.get(path) {
            return Ok(*n);
        }
        let n = number(self.paths.len())?;
        let valid = RepoPath::new(path)?;
        let mode = self.rules.mode_for(&valid);
        self.numbers.insert(valid.clone(), n);
        self.paths.push((valid, mode));
        self.lines.push(Vec::new());
        Ok(n)
    }

    fn named(&self, path: u32) -> Result<&(RepoPath, Mode)> {
        self.paths.get(path as usize).ok_or_else(overflow)
    }

    fn made(&self, revision: u32) -> Result<&Made> {
        self.made.get(revision as usize).ok_or_else(overflow)
    }

    fn commit(&self, n: u32) -> Result<&Seen> {
        self.seen.get(n as usize).ok_or_else(overflow)
    }

    /// The files `new` adds, changes or removes against `parent`, and its trees no earlier commit brought.
    fn diff(
        &mut self,
        parent: Option<ObjectId>,
        new: ObjectId,
        total: usize,
    ) -> Result<(Vec<Change>, Vec<ObjectId>)> {
        let cap = self.bounds.cap(total);
        let (mut changes, mut trees) = (Vec::new(), Vec::new());
        let mut paths = self.text;
        self.walk.start(parent, new);
        while let Some(found) = self.walk.next()? {
            match found {
                Found::Folder(pair) => {
                    if let Some(id) = pair.1
                        && self.sent.insert(id)
                    {
                        trees.push(id);
                    }
                    if !self.walk.enter_known(&pair) {
                        let old = pair.0.map(|id| self.tree(id)).transpose()?;
                        let new = pair.1.map(|id| self.tree(id)).transpose()?;
                        self.walk.enter_compared(pair, old, new)?;
                    }
                }
                Found::File { id, mode, removed } => {
                    cap.admit(changes.len())?;
                    paths += self.walk.path().len();
                    within_text(paths)?;
                    changes.push(Change {
                        path: self.path()?,
                        mode,
                        id,
                        removed,
                    });
                }
            }
        }
        Ok((changes, trees))
    }

    /// Commit `n`'s place, which starts a run of its own unless it is the first to continue its first parent's.
    fn place(&mut self, n: u32, first: Option<&Place>, second: Option<&Place>) -> Place {
        let mut place = match first {
            Some(p) if self.runs.get(p.run).map(Vec::len) == Some(p.at + 1) => Place {
                at: p.at + 1,
                ..p.clone()
            },
            _ => {
                let mut reach = first.map(|p| p.reach.to_vec()).unwrap_or_default();
                if let Some(p) = first {
                    reach_to(&mut reach, p.run, p.at + 1);
                }
                self.runs.push(Vec::new());
                Place {
                    run: self.runs.len() - 1,
                    at: 0,
                    reach: Arc::new(reach),
                }
            }
        };
        if let Some(run) = self.runs.get_mut(place.run) {
            run.push(n);
        }
        if let Some(other) = second {
            let mut reach = place.reach.to_vec();
            for (run, n) in other.reach.iter().enumerate() {
                reach_to(&mut reach, run, *n);
            }
            reach_to(&mut reach, other.run, other.at + 1);
            place.reach = Arc::new(reach);
        }
        place
    }

    /// Places every commit and plans each merge's base, so that the pointers a base needs are kept. A commit whose
    /// parents do not come before it is laid out without them and refused when judged.
    fn lay_out(&mut self, records: &[Commit]) -> Result<Layout> {
        let mut layout = Layout {
            readers: vec![0; records.len()],
            ..Layout::default()
        };
        let mut index: HashMap<ObjectId, u32> = HashMap::new();
        let ids: Vec<ObjectId> = records.iter().map(|r| r.id).collect();
        for (n, record) in records.iter().enumerate() {
            let n = number(n)?;
            let parent = |at: usize| record.parents.get(at).and_then(|p| index.get(p)).copied();
            let (first, second) = (parent(0), parent(1));
            let place_of = |p: Option<u32>| p.and_then(|p| layout.places.get(p as usize).cloned());
            let place = self.place(n, place_of(first).as_ref(), place_of(second).as_ref());
            layout.places.push(place);
            index.insert(record.id, n);
            let mut read: Vec<u32> = first.into_iter().chain(second).collect();
            if let (Some(a), Some(b)) = (first, second) {
                let history = History {
                    places: &layout.places,
                    runs: &self.runs,
                    ids: &ids,
                };
                let mut bases = Vec::new();
                let plan = history.base_plan(a, b, 0, &mut bases);
                bases.sort_unstable();
                bases.dedup();
                read.extend(bases);
                layout.plans.insert(n, plan);
            }
            for n in read {
                if let Some(readers) = layout.readers.get_mut(n as usize) {
                    *readers += 1;
                }
            }
        }
        Ok(layout)
    }

    /// A commit's pointers, taken over by the last commit that reads them.
    fn release(&mut self, n: u32) -> Pointers {
        let Some(seen) = self.seen.get_mut(n as usize) else {
            return Pointers::default();
        };
        seen.waiting = seen.waiting.saturating_sub(1);
        match seen.waiting {
            0 => seen.state.take(),
            _ => seen.state.clone(),
        }
        .unwrap_or_default()
    }

    /// The newest removal of `path` in `side` and not in `other`, of a file `other` had too: a push finds the same.
    fn removal(&self, path: u32, side: &Place, other: &Place) -> Result<Option<(u32, &Made)>> {
        let line = self.lines.get(path as usize).ok_or_else(overflow)?;
        for &r in line.iter().rev() {
            let made = self.made(r)?;
            let at = &self.commit(made.commit)?.place;
            if made.version.is_some() || !side.contains(at) || other.contains(at) {
                continue;
            }
            let was = made.base.and_then(|b| b.checked_sub(self.floor));
            let was = was.and_then(|b| usize::try_from(b).ok()?.checked_sub(1));
            let Some(&was) = was.and_then(|b| line.get(b)) else {
                continue;
            };
            if other.contains(&self.commit(self.made(was)?.commit)?.place) {
                return Ok(Some((r, made)));
            }
        }
        Ok(None)
    }

    /// The version of `path` at the base `plan` gives.
    fn base_of(&self, path: u32, plan: &BasePlan) -> BaseVersion {
        let at = |id: &ObjectId| {
            let state = self.commit(*self.index.get(id)?).ok()?.state.as_ref()?;
            let made = self.made(state.shown.get(path)?).ok()?;
            made.version.map(version_of)
        };
        base_version(plan, &at)
    }

    /// What a merge changes of the first parent's pointers, as the server's own merge does (docs/concepts/merging.md).
    /// A path both sides changed is settled by the merged tree: the lock a push would ask for protects nobody here.
    fn merge(
        &self,
        (ours, theirs): (&Pointers, &Pointers),
        (first, second): (&Place, &Place),
        plan: &BasePlan,
        changes: Vec<Change>,
    ) -> Result<Merged> {
        let mut touched = ours.shown.differing(&theirs.shown);
        touched.extend(ours.line.differing(&theirs.line));
        touched.sort_unstable();
        touched.dedup();
        let diff: HashMap<u32, Change> = changes.into_iter().map(|c| (c.path, c)).collect();
        let extra: Vec<u32> = diff
            .keys()
            .copied()
            .filter(|p| touched.binary_search(p).is_err())
            .collect();
        touched.extend(extra);
        let mut out = Merged::default();
        for path in touched {
            let change = diff.get(&path);
            let side = |map: &Pointers| -> Result<Option<(u32, &Made)>> {
                let shown = map.shown.get(path);
                shown.map(|r| Ok((r, self.made(r)?))).transpose()
            };
            let (mut o, mut t) = (side(ours)?, side(theirs)?);
            let (mut from, mut to) = (ours.line_of(path), theirs.line_of(path));
            let exclusive = self.named(path)?.1 == Mode::Exclusive;
            if exclusive {
                let live = |s: &Option<(u32, &Made)>| s.is_some_and(|(_, m)| m.version.is_some());
                if o.is_none() && live(&t) {
                    o = self.removal(path, first, second)?;
                    from = o.map(|o| o.0);
                } else if t.is_none() && live(&o) {
                    t = self.removal(path, second, first)?;
                    to = t.map(|t| t.0);
                }
            }
            let version = |side: Option<(u32, &Made)>| side.and_then(|(_, m)| m.version);
            let (was, other) = (version(o), version(t));
            if change.is_none() && was.is_none() && other.is_none() {
                continue;
            }
            let merged = match change {
                Some(c) => (!c.removed).then_some((c.id, c.mode)),
                None => was,
            };
            // The side the result is taken from, `None` for a conflict, and the line revision it has.
            let (points, line) = match (o, t) {
                (Some((_, a)), Some((_, b))) if !exclusive => (Some(a.number < b.number), None),
                (Some(_), Some(_)) if was == other => {
                    let newer = |r: Option<u32>| r.map(|r| Ok(self.made(r)?.number)).transpose();
                    let higher: Result<bool> = Ok(newer(to)? > newer(from)?);
                    (Some(false), if higher? { to } else { from })
                }
                (Some(_), Some(_)) => {
                    let base = self.base_of(path, plan);
                    match pick_exclusive(base, was.map(version_of), other.map(version_of)) {
                        ExclusivePick::Equal | ExclusivePick::Ours => (Some(false), from),
                        ExclusivePick::Theirs => (Some(true), to),
                        ExclusivePick::Conflict => (None, None),
                    }
                }
                (None, Some(_)) => (Some(true), to),
                _ => (Some(false), from),
            };
            let expected = match points {
                Some(true) => Some(other),
                Some(false) => Some(was),
                None => None,
            };
            if expected != Some(merged) {
                let Some((id, mode)) = merged.or(was).or(other) else {
                    continue;
                };
                out.news.push(Change {
                    path,
                    mode,
                    id,
                    removed: merged.is_none(),
                });
                continue;
            }
            let mut written = None;
            if points == Some(true)
                && let Some((r, _)) = t
                && o.map(|o| o.0) != Some(r)
            {
                out.adopted.push((path, r));
                written = Some(r);
            }
            let inherited = written.or(from);
            if exclusive
                && let Some(line) = line
                && Some(line) != inherited
            {
                out.lines.push((path, line));
            }
        }
        Ok(out)
    }

    /// Counts the path of a revision; its message and author are its commit's, held once.
    fn weigh(&mut self, path: &RepoPath) -> Result<()> {
        self.text += path.as_str().len();
        within_text(self.text)
    }

    fn items(&mut self, record: &Commit, changes: Vec<Change>) -> Result<Vec<NewRevision>> {
        let message = record.message.strip_suffix('\n').unwrap_or(&record.message);
        // Before anything is copied, so a push over the bound costs no memory.
        for c in &changes {
            let path = self.named(c.path)?.0.clone();
            self.weigh(&path)?;
        }
        let message: Arc<str> = message.into();
        let mut items = Vec::with_capacity(changes.len());
        for c in changes {
            let (path, mode) = self.named(c.path)?.clone();
            if !c.removed {
                check_file_mode(&path, c.mode)?;
            }
            items.push(NewRevision {
                path,
                content: c.id,
                file_mode: c.mode,
                author: self.who.user.clone(),
                person: record.author.clone(),
                message: message.clone(),
                created_at: record.created_at,
                restored_from: None,
                mode,
                deleted: c.removed,
                size: 0,
                changeset: None,
                from_client: true,
                pieces: Vec::new(),
            });
        }
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(items)
    }

    /// Applies the commit's `pyn-restored-from` headers to its items, against the revisions made so far.
    fn mark_restores(&self, record: &Commit, items: &mut [NewRevision]) -> Result<()> {
        for (item, revision) in restored(self.algorithm, record, items, self.who)? {
            let Some(item) = items.get_mut(item) else {
                continue;
            };
            let line = self.numbers.get(item.path.as_str());
            let line = line.and_then(|n| self.lines.get(*n as usize));
            // A number at or below the floor was given before it, counted from the path's first.
            let nth = revision
                .checked_sub(self.floor)
                .filter(|n| *n > 0)
                .unwrap_or(revision);
            let source = usize::try_from(nth).ok().and_then(|n| n.checked_sub(1));
            let source = line.zip(source).and_then(|(line, n)| line.get(n));
            let source = source.map(|n| self.made(*n)).transpose()?;
            let mut source = source.and_then(|m| m.version).map(|v| v.0);
            // The number may be of the server the commit was made on, so content the path held stands for it.
            let content = item.content;
            let held = |n: &u32| {
                let made = self.made(*n).ok();
                made.and_then(|m| m.version).is_some_and(|v| v.0 == content)
            };
            if source != Some(content) && line.is_some_and(|l| l.iter().any(held)) {
                source = Some(content);
            }
            settle_restore(record, item, revision, source)?;
        }
        Ok(())
    }

    /// The stored form of an adopted revision, which the store replaces with the one it writes.
    fn revision(&mut self, revision: u32, commits: &[PushedCommit]) -> Result<Revision> {
        let made = self.made(revision)?;
        let (number, base) = (RevisionId(made.number), made.base.map(RevisionId));
        let commit = commits.get(made.commit as usize).ok_or_else(overflow)?;
        let item = commit.items.get(made.item as usize).ok_or_else(overflow)?;
        self.weigh(&item.path)?;
        Ok(item.clone().create(number, None, base, commit.record.id))
    }

    fn run(mut self, records: Vec<Commit>, line: &HashSet<ObjectId>) -> Result<Judged> {
        let mut layout = self.lay_out(&records)?;
        let parents: HashSet<ObjectId> = records.iter().flat_map(|r| &r.parents).copied().collect();
        let listed: HashSet<ObjectId> = records.iter().map(|r| r.id).collect();
        let mut commits: Vec<PushedCommit> = Vec::with_capacity(records.len());
        let (mut merges, mut taken) = (Vec::new(), HashSet::new());
        // The trees each commit brings, moved out of the push once every commit is judged.
        let mut trees: Vec<Vec<ObjectId>> = Vec::with_capacity(records.len());
        let mut total = 0usize;
        // Per path: left present by some commit, removed by some commit.
        let mut touched: Vec<(bool, bool)> = Vec::new();
        let mut tip = Pointers::default();
        let mut before: Option<ObjectId> = None;
        for mut record in records {
            let n = number(commits.len())?;
            let on_line = line.contains(&record.id);
            if on_line && before.is_some() && record.parents.first() != before.as_ref() {
                return Err(not_on_line(record.id));
            }
            let first = match record.parents.first() {
                None => None,
                Some(p) => match self.index.get(p) {
                    Some(at) => Some(*at),
                    None if !on_line => {
                        return Err(invalid(format!(
                            "commit {} comes before its parent {p}",
                            record.id
                        )));
                    }
                    None if listed.contains(p) => return Err(not_on_line(record.id)),
                    None => return Err(PynError::CommitNotFound(p.to_string())),
                },
            };
            let second = match record.parents.get(1) {
                None => None,
                Some(p) => Some(*self.index.get(p).ok_or_else(|| {
                    invalid(format!(
                        "commit {} merges {p}, which is not in the repository",
                        record.id
                    ))
                })?),
            };
            let parent_tree = first.map(|n| Ok(self.commit(n)?.tree)).transpose()?;
            let (mut changes, sent) = self.diff(parent_tree, record.tree, total)?;
            let (mut pointed, mut kept) = (Vec::new(), Vec::new());
            let mut state = match (first, second) {
                (Some(first), Some(second)) => {
                    let plan = layout.plans.remove(&n).unwrap_or(BasePlan::Empty);
                    let places = |n: u32| layout.places.get(n as usize).ok_or_else(overflow);
                    let ours = self.commit(first)?.state.clone().unwrap_or_default();
                    let theirs = self.commit(second)?.state.clone().unwrap_or_default();
                    let out = self.merge(
                        (&ours, &theirs),
                        (places(first)?, places(second)?),
                        &plan,
                        changes,
                    )?;
                    (changes, pointed, kept) = (out.news, out.adopted, out.lines);
                    // Released after the merge, which reads the bases' pointers.
                    let mut read = Vec::new();
                    for id in plan.commits() {
                        read.extend(self.index.get(&id).copied());
                    }
                    for n in read {
                        self.release(n);
                    }
                    self.release(second);
                    self.release(first)
                }
                _ => first.map(|n| self.release(n)).unwrap_or_default(),
            };
            total += changes.len() + pointed.len();
            if total > self.bounds.changes {
                return Err(self.bounds.too_large());
            }
            touched.resize(self.paths.len(), (false, false));
            let mut adopted = Vec::with_capacity(pointed.len());
            let mut lines = Vec::with_capacity(kept.len());
            for (path, r) in pointed {
                state.set(path, r).ok_or_else(overflow)?;
                let rev = self.revision(r, &commits)?;
                if let Some(t) = touched.get_mut(path as usize) {
                    *t = (t.0 | !rev.deleted, t.1 | rev.deleted);
                }
                if on_line && !line.contains(&rev.commit) {
                    taken.insert((rev.commit, rev.path.clone()));
                }
                adopted.push(rev);
            }
            adopted.sort_by(|a, b| a.path.cmp(&b.path));
            for (path, r) in kept {
                state.line.set(path, r).ok_or_else(overflow)?;
                lines.push(self.revision(r, &commits)?);
            }
            lines.sort_by(|a, b| a.path.cmp(&b.path));
            let mut items = self.items(&record, changes)?;
            self.mark_restores(&record, &mut items)?;
            if items.len() > 1 {
                record.changeset = Some(changeset_id()?);
            }
            for (i, item) in items.iter_mut().enumerate() {
                item.changeset.clone_from(&record.changeset);
                let path = *self.numbers.get(item.path.as_str()).ok_or_else(overflow)?;
                if let Some(t) = touched.get_mut(path as usize) {
                    *t = (t.0 | !item.deleted, t.1 | item.deleted);
                }
                let base = state
                    .shown
                    .get(path)
                    .map(|r| Ok(self.made(r)?.number))
                    .transpose()?;
                let revision = number(self.made.len())?;
                let line = self.lines.get_mut(path as usize).ok_or_else(overflow)?;
                line.push(revision);
                self.made.push(Made {
                    number: self.floor + line.len() as u64,
                    base,
                    commit: n,
                    item: number(i)?,
                    version: (!item.deleted).then_some((item.content, item.file_mode)),
                });
                state.set(path, revision).ok_or_else(overflow)?;
            }
            if on_line {
                before = Some(record.id);
                merges.extend(record.parents.get(1).map(|other| (record.id, *other)));
            }
            let place = layout
                .places
                .get(n as usize)
                .cloned()
                .ok_or_else(overflow)?;
            let waiting = layout.readers.get(n as usize).copied().unwrap_or(0);
            self.index.insert(record.id, n);
            if !parents.contains(&record.id) {
                tip = state.clone();
            }
            self.seen.push(Seen {
                tree: record.tree,
                place,
                state: (waiting > 0).then_some(state),
                waiting,
            });
            trees.push(sent);
            commits.push(PushedCommit {
                record,
                trees: Vec::new(),
                items,
                unlocked: Vec::new(),
                adopted,
                lines,
                taken: Vec::new(),
                known: false,
                side: !on_line,
            });
        }
        for (commit, ids) in commits.iter_mut().zip(trees) {
            let bodies = ids.into_iter();
            commit.trees = bodies
                .filter_map(|id| Some((id, self.bodies.remove(&id)?)))
                .collect();
        }
        let mut newest = HashMap::with_capacity(self.numbers.len());
        for (path, n) in &self.numbers {
            if let Some(r) = tip.shown.get(*n) {
                newest.insert(path.clone(), self.made(r)?.number - self.floor);
            }
        }
        let mut policy = None;
        for (path, n) in &self.numbers {
            if path.as_str() == crate::rules::POLICY_PATH
                && let Some(r) = tip.shown.get(*n)
            {
                let made = self.made(r)?.commit as usize;
                policy = commits.get(made).map(|c| c.record.id);
            }
        }
        let pick = |wanted: fn(&(bool, bool), Mode) -> bool| -> Vec<RepoPath> {
            let all = self.paths.iter().zip(&touched);
            all.filter(|((_, mode), t)| wanted(t, *mode))
                .map(|((path, _), _)| path.clone())
                .collect()
        };
        let links = self.walk.take_links()?;
        Ok(Judged {
            links,
            merges,
            present: pick(|t, _| t.0),
            removed: pick(|t, _| t.1),
            exclusive: pick(|t, mode| (t.0 || t.1) && mode == Mode::Exclusive),
            taken,
            newest,
            policy,
            commits,
        })
    }
}

fn version_of((content, file_mode): (ObjectId, FileMode)) -> merge::Version {
    merge::Version { content, file_mode }
}

fn reach_to(reach: &mut Vec<usize>, run: usize, n: usize) {
    if reach.len() <= run {
        reach.resize(run + 1, 0);
    }
    if let Some(r) = reach.get_mut(run) {
        *r = (*r).max(n);
    }
}

impl RepoService {
    /// Takes the whole history in `records` into the repository, which has no commits, or nothing of it.
    pub(super) async fn push_import(
        &self,
        who: &Principal,
        branch: &str,
        records: Vec<Commit>,
        trees: Trees,
    ) -> Result<Pushed> {
        let bounds = Bounds::of(true);
        let line = first_parent_line(&records);
        if let Some(stray) = strays(&records, &line) {
            return Err(not_on_line(stray));
        }
        let policy = match records.last() {
            Some(tip) => self.tip_policy(who, tip, &trees).await?.map(Arc::new),
            None => None,
        };
        let (current, stamp) = self.default_judgement(None).await?;
        let floor = self.meta.revision_floor().await?;
        let rules = policy.clone().unwrap_or(current);
        let (judge_as, on, algorithm) = (who.clone(), line.clone(), self.algorithm());
        let mut judged = tokio::task::spawn_blocking(move || {
            Judge {
                algorithm,
                rules: &rules,
                who: &judge_as,
                bounds,
                bodies: trees,
                walk: TreeWalk::new(true),
                sent: HashSet::new(),
                floor,
                numbers: HashMap::new(),
                paths: Vec::new(),
                lines: Vec::new(),
                made: Vec::new(),
                index: HashMap::new(),
                seen: Vec::new(),
                runs: Vec::new(),
                text: 0,
            }
            .run(records, &on)
        })
        .await
        .map_err(|e| PynError::Storage(e.to_string()))??;
        self.measure(&mut judged.commits).await?;
        let commits: Vec<ObjectId> = judged.commits.iter().map(|c| c.record.id).collect();
        let now = self.clock.now();
        let cap = self.storage_cap().await?;
        self.ensure_writable().await?;
        let admission = Admission {
            path: WritePath::Push,
            branch,
            stamp: Some(stamp),
            present: judged.present,
            removed: judged.removed,
            exclusive: judged.exclusive,
            pull: None,
        }
        .linking(judged.links);
        let applied = policy.clone().zip(judged.policy);
        let audit = self.push_audit(
            who,
            (branch, None, None),
            judged.merges,
            applied.as_ref().map(|(_, id)| *id),
            super::push::briefs_of(&judged.commits),
        );
        let guard = self
            .admit(who, admission)
            .await?
            .importing(policy, applied.as_ref().map(|(_, id)| *id));
        let reason = Some(super::SHARED_BY_POLICY.to_string());
        let events = self.lock_events(Some(who.into()), reason).await;
        let written = self
            .write_push(who, branch, judged.commits, now, cap, events, guard, audit)
            .await?;
        if let Some((rules, id)) = applied {
            self.apply(self.policy_commit(id).await?, rules);
        }
        let mut revisions = written.revisions;
        // A side revision the branch does not point at is no part of what the push did to it.
        let on_branch = |r: &Revision| {
            line.contains(&r.commit) || judged.taken.contains(&(r.commit, r.path.clone()))
        };
        let made = revisions.iter().filter(|r| on_branch(r)).count();
        // The newest of each path: by the store's number, or without one the last made.
        let mut nth: HashMap<&RepoPath, u64> = HashMap::new();
        let mut newest = HashMap::new();
        for r in revisions.iter().filter(|r| r.numbered()) {
            let n = nth.entry(&r.path).or_default();
            *n += 1;
            if judged.newest.get(&r.path) == Some(n) {
                newest.insert(r.path.clone(), r.id);
            }
        }
        let mut seen = HashSet::new();
        revisions.reverse();
        revisions.retain(|r| match r.numbered() {
            true => newest.get(&r.path) == Some(&r.id),
            false => judged.newest.contains_key(&r.path) && seen.insert(r.path.clone()),
        });
        revisions.reverse();
        revisions.shrink_to_fit();
        Ok(Pushed {
            created: false,
            commits: commits.len(),
            made,
            revisions,
            stranded: Vec::new(),
            released_locks: written.released,
        })
    }

    /// Fills in the size of each revision's content, which must have been uploaded.
    async fn measure(&self, commits: &mut [PushedCommit]) -> Result<()> {
        let items = commits.iter().flat_map(|c| &c.items);
        let ids: HashSet<ObjectId> = items.map(|i| i.content).collect();
        let ids: Vec<ObjectId> = ids.into_iter().collect();
        let mut sizes = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(SIZES_AT_ONCE) {
            sizes.extend(self.meta.uploaded_sizes(&self.repo, chunk).await?);
        }
        for item in commits.iter_mut().flat_map(|c| &mut c.items) {
            item.size = *sizes
                .get(&item.content)
                .ok_or_else(|| PynError::ObjectMissing(item.content.to_string()))?;
        }
        Ok(())
    }
}
