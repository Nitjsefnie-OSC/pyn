//! The first push to a repository with no commits (decision #2274). Nothing is stored yet, so the whole history is judged
//! in memory, each commit as a push of its own on its first parent would be, with the locks it would have needed.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{Algorithm, FileMode, ObjectId, parse_tree};

use super::enforce::Admission;
use super::push::{
    Bounds, Pushed, changed_nothing, first_parent_line, invalid, not_on_line, restored,
    settle_restore, strays,
};
use super::tree_walk::{Found, Parsed, TreeWalk, Version};
use super::{RepoService, changeset_id, check_file_mode};
use crate::access::Principal;
use crate::enforce::WritePath;
use crate::error::{PynError, Result};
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
    pub commits: Vec<PushedCommit>,
    /// Each merge commit of the branch's own line, with its second parent.
    pub merges: Vec<(ObjectId, ObjectId)>,
    pub present: Vec<RepoPath>,
    pub removed: Vec<RepoPath>,
    pub exclusive: Vec<RepoPath>,
    /// The side revisions the branch ends up pointing at.
    pub taken: HashSet<(ObjectId, RepoPath)>,
    /// The revision of each path at the last commit, a deletion included.
    pub newest: HashMap<RepoPath, RevisionId>,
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

struct Seen {
    tree: ObjectId,
    place: Place,
    /// What the commit points its paths at, kept until the last commit that builds on it is judged.
    state: Option<PathMap>,
    waiting: usize,
}

struct Judge<'a> {
    algorithm: Algorithm,
    rules: &'a Rules,
    who: &'a Principal,
    bounds: Bounds,
    bodies: Trees,
    walk: TreeWalk,
    sent: HashSet<ObjectId>,
    numbers: HashMap<RepoPath, u32>,
    paths: Vec<(RepoPath, Mode)>,
    /// The revisions of each path, in the order of their numbers.
    lines: Vec<Vec<u32>>,
    made: Vec<Made>,
    index: HashMap<ObjectId, u32>,
    seen: Vec<Seen>,
    /// The commits in each first-parent run.
    runs: Vec<usize>,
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

    /// The commit's place, which starts a run of its own unless it is the first to continue its first parent's.
    fn place(&mut self, first: Option<&Place>, second: Option<&Place>) -> Place {
        let mut place = match first {
            Some(p) if self.runs.get(p.run) == Some(&(p.at + 1)) => Place {
                at: p.at + 1,
                ..p.clone()
            },
            _ => {
                let mut reach = first.map(|p| p.reach.to_vec()).unwrap_or_default();
                if let Some(p) = first {
                    reach_to(&mut reach, p.run, p.at + 1);
                }
                self.runs.push(0);
                Place {
                    run: self.runs.len() - 1,
                    at: 0,
                    reach: Arc::new(reach),
                }
            }
        };
        if let Some(run) = self.runs.get_mut(place.run) {
            *run = place.at + 1;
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

    /// The state of a parent, taken over by the last commit that needs it.
    fn release(&mut self, n: u32) -> PathMap {
        let Some(seen) = self.seen.get_mut(n as usize) else {
            return PathMap::default();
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
            let was = made
                .base
                .and_then(|b| usize::try_from(b).ok()?.checked_sub(1));
            let Some(&was) = was.and_then(|b| line.get(b)) else {
                continue;
            };
            if other.contains(&self.commit(self.made(was)?.commit)?.place) {
                return Ok(Some((r, made)));
            }
        }
        Ok(None)
    }

    /// The paths of a merge that get a new revision, and those it points at the second parent's. A path both sides
    /// changed is settled by the merged tree: the lock a push would ask for protects nobody here.
    fn merge(
        &self,
        (ours, theirs): (&PathMap, &PathMap),
        (first, second): (&Place, &Place),
        changes: Vec<Change>,
    ) -> Result<(Vec<Change>, Vec<Pointed>)> {
        let mut touched = ours.differing(theirs);
        let differing = touched.len();
        let diff: HashMap<u32, Change> = changes.into_iter().map(|c| (c.path, c)).collect();
        touched.extend(diff.keys());
        let (mut news, mut adopted) = (Vec::new(), Vec::new());
        for (i, path) in touched.into_iter().enumerate() {
            let change = diff.get(&path);
            if i < differing && change.is_some() {
                continue;
            }
            let side = |map: &PathMap| -> Result<Option<(u32, &Made)>> {
                map.get(path).map(|r| Ok((r, self.made(r)?))).transpose()
            };
            let (mut o, mut t) = (side(ours)?, side(theirs)?);
            if self.named(path)?.1 == Mode::Exclusive {
                let live = |s: &Option<(u32, &Made)>| s.is_some_and(|(_, m)| m.version.is_some());
                if o.is_none() && live(&t) {
                    o = self.removal(path, first, second)?;
                } else if t.is_none() && live(&o) {
                    t = self.removal(path, second, first)?;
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
            // The revision the server's own merge points the path at, `None` for a conflict (docs/concepts/merging.md).
            let points = match (o, t) {
                (Some((_, a)), Some((_, b))) => {
                    let newer = a.number < b.number;
                    let follows = |x: &Made, y: &Made| -> Result<bool> {
                        let (x, y) = (self.commit(x.commit)?, self.commit(y.commit)?);
                        Ok(x.place.contains(&y.place))
                    };
                    match self.named(path)?.1 {
                        Mode::Exclusive if was == other => Some(newer),
                        Mode::Exclusive if newer => follows(b, a)?.then_some(true),
                        Mode::Exclusive => follows(a, b)?.then_some(false),
                        Mode::Shared => Some(newer),
                    }
                }
                (None, Some(_)) => Some(true),
                _ => Some(false),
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
                news.push(Change {
                    path,
                    mode,
                    id,
                    removed: merged.is_none(),
                });
            } else if points == Some(true)
                && let Some((r, _)) = t
            {
                adopted.push((path, r));
            }
        }
        Ok((news, adopted))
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
            let source = usize::try_from(revision)
                .ok()
                .and_then(|n| n.checked_sub(1));
            let source = line.zip(source).and_then(|(line, n)| line.get(n));
            let source = source.map(|n| self.made(*n)).transpose()?;
            settle_restore(
                record,
                item,
                revision,
                source.and_then(|m| m.version).map(|v| v.0),
            )?;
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
        let mut waiting: HashMap<ObjectId, usize> = HashMap::new();
        for p in records.iter().flat_map(|r| &r.parents) {
            *waiting.entry(*p).or_default() += 1;
        }
        let listed: HashSet<ObjectId> = records.iter().map(|r| r.id).collect();
        let mut commits: Vec<PushedCommit> = Vec::with_capacity(records.len());
        let (mut merges, mut taken) = (Vec::new(), HashSet::new());
        // The trees each commit brings, moved out of the push once every commit is judged.
        let mut trees: Vec<Vec<ObjectId>> = Vec::with_capacity(records.len());
        let mut total = 0usize;
        // Per path: left present by some commit, removed by some commit.
        let mut touched: Vec<(bool, bool)> = Vec::new();
        let mut tip = PathMap::default();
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
            if changes.is_empty() && second.is_none() {
                return Err(changed_nothing(record.id));
            }
            let places = (
                first
                    .map(|n| Ok(self.commit(n)?.place.clone()))
                    .transpose()?,
                second
                    .map(|n| Ok(self.commit(n)?.place.clone()))
                    .transpose()?,
            );
            let mut state = first.map(|n| self.release(n)).unwrap_or_default();
            let mut pointed = Vec::new();
            if let Some(second) = second {
                let theirs = self.release(second);
                let (Some(a), Some(b)) = (&places.0, &places.1) else {
                    return Err(overflow());
                };
                (changes, pointed) = self.merge((&state, &theirs), (a, b), changes)?;
            }
            total += changes.len() + pointed.len();
            if total > self.bounds.changes {
                return Err(self.bounds.too_large());
            }
            touched.resize(self.paths.len(), (false, false));
            let mut adopted = Vec::with_capacity(pointed.len());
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
                    .get(path)
                    .map(|r| Ok(self.made(r)?.number))
                    .transpose()?;
                let revision = number(self.made.len())?;
                let line = self.lines.get_mut(path as usize).ok_or_else(overflow)?;
                line.push(revision);
                self.made.push(Made {
                    number: line.len() as u64,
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
            let place = self.place(places.0.as_ref(), places.1.as_ref());
            let waiting = waiting.get(&record.id).copied().unwrap_or(0);
            self.index.insert(record.id, n);
            if waiting == 0 {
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
            if let Some(r) = tip.get(*n) {
                newest.insert(path.clone(), RevisionId(self.made(r)?.number));
            }
        }
        let mut policy = None;
        for (path, n) in &self.numbers {
            if path.as_str() == crate::rules::POLICY_PATH
                && let Some(r) = tip.get(*n)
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
        Ok(Judged {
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
        };
        let applied = policy.clone().zip(judged.policy);
        let audit = self.push_audit(
            who,
            (branch, None),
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
        // The newest of each path: by number, or without one the last made.
        let mut seen = HashSet::new();
        revisions.reverse();
        revisions.retain(|r| match r.numbered() {
            true => judged.newest.get(&r.path) == Some(&r.id),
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
