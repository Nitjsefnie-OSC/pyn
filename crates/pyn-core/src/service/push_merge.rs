//! Merge commits in a push: each path's pointer is judged as the server's own merge judges it (docs/concepts/merging.md),
//! with the merged content taken from the pushed tree.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{FileMode, ObjectId};

use super::RepoService;
use super::file_states::FileAt;
use super::merging::{Held, Settled, higher, line_row, settle_exclusive};
use super::pending::Pending;
use crate::access::Principal;
use crate::commit_record::TreeChange;
use crate::error::{PynError, Result};
use crate::merge::{BasePlan, BaseVersion, ExclusivePick, pick_exclusive};
use crate::rules::{Mode, Rules};
use crate::types::{Commit, RepoPath, Revision};

type Version = Option<(ObjectId, FileMode)>;

fn version_of(r: &FileAt) -> Version {
    (!r.deleted).then_some((r.content, r.file_mode))
}

fn version((content, file_mode): (ObjectId, FileMode)) -> crate::merge::Version {
    crate::merge::Version { content, file_mode }
}

/// What the merges of one push share: the default branch's head for a push to it, and the stored snapshots.
pub(super) struct Chain {
    /// The first parent of the push.
    start: Option<ObjectId>,
    default: Option<ObjectId>,
    /// The commits of the push's line the repository already holds.
    stored: HashSet<ObjectId>,
    snapshots: HashMap<ObjectId, Arc<Snapshot>>,
    /// The commits whose snapshots stay loaded: the ones every merge compares against.
    keep: Vec<ObjectId>,
}

/// Which versions the other side of a merge, or the default branch, already has.
struct Known {
    /// Commits of the first parent's versions in the merged commit's history.
    ours: HashSet<ObjectId>,
    /// Commits of the merged commit's versions in the first parent's history.
    theirs: HashSet<ObjectId>,
    /// Commits of either in the default branch's history.
    default: HashSet<ObjectId>,
}

type Snapshot = BTreeMap<RepoPath, FileAt>;

/// A merge commit's accounting: the paths that get a new revision, and the existing revisions it points at. Of the
/// versions no revision names, `minted` are exclusive ones that get one without the pusher writing them.
pub(super) struct MergeOutcome {
    pub news: Vec<TreeChange>,
    pub adopted: Vec<Revision>,
    pub minted: Vec<FileAt>,
    pub taken: Vec<TreeChange>,
    pub lines: Vec<Revision>,
}

/// A path the two sides of a merge commit have to settle.
struct Met<'a> {
    path: &'a RepoPath,
    change: Option<&'a TreeChange>,
    ours_version: Version,
    ours: Option<FileAt>,
    theirs: Option<FileAt>,
}

enum Verdict {
    Keep,
    Adopt,
    /// A new revision following both sides, with no conflict to settle.
    Revive,
    Conflict,
}

/// A verdict with the line revision the result has and whether it is a take that needs the pusher's lock.
struct Judged {
    verdict: Verdict,
    merged: Option<Revision>,
    unfollowed: bool,
}

impl Judged {
    fn of(verdict: Verdict, ours: &FileAt, theirs: &FileAt) -> Self {
        let merged = match verdict {
            Verdict::Keep => ours.line(),
            Verdict::Adopt => theirs.line(),
            Verdict::Revive | Verdict::Conflict => None,
        };
        Self {
            merged: merged.cloned(),
            verdict,
            unfollowed: false,
        }
    }
}

impl Chain {
    /// `start` is the first parent of the push, `head` the branch before it.
    pub(super) fn new(start: Option<ObjectId>, head: Option<ObjectId>, on_default: bool) -> Self {
        Self {
            start,
            default: head.filter(|_| on_default),
            stored: HashSet::new(),
            snapshots: HashMap::new(),
            keep: start.into_iter().chain(head).collect(),
        }
    }

    pub(super) fn holds_already(&mut self, commit: ObjectId) {
        self.stored.insert(commit);
    }
}

impl RepoService {
    /// A commit's snapshot; the stored ones under the start and head of the branch are loaded once per push.
    pub(super) async fn snapshot_of(
        &self,
        pending: &Pending,
        chain: &mut Chain,
        commit: &ObjectId,
    ) -> Result<Arc<Snapshot>> {
        let stored = match Self::snapshot_base(pending, commit) {
            Some(base) => match chain.snapshots.get(&base) {
                Some(s) => Some(Arc::clone(s)),
                None => {
                    let found = Arc::new(self.files_of(&base).await?);
                    if chain.keep.contains(&base) {
                        chain.snapshots.insert(base, Arc::clone(&found));
                    }
                    Some(found)
                }
            },
            None => None,
        };
        if let Some(stored) = &stored
            && !pending.contains(commit)
        {
            return Ok(Arc::clone(stored));
        }
        let base = stored.map(|s| (*s).clone()).unwrap_or_default();
        Ok(Arc::new(self.snapshot_in(pending, commit, base).await?))
    }

    async fn known_in_push(
        &self,
        pending: &Pending,
        chain: &Chain,
        (first, second): (&ObjectId, &ObjectId),
        met: &[(&FileAt, &FileAt)],
    ) -> Result<Known> {
        let ours = met.iter().filter_map(|(o, _)| o.made).collect();
        let theirs = met.iter().filter_map(|(_, t)| t.made).collect();
        let default = match chain.default {
            Some(head) => {
                let shared = met
                    .iter()
                    .flat_map(|(o, t)| [*o, *t])
                    .filter(|r| r.shared())
                    .filter_map(|r| r.made)
                    .collect();
                // The default branch holds what its head does, and what the pushed line does before this merge.
                self.ancestors_in(pending, &shared, &[head, *first]).await?
            }
            None => HashSet::new(),
        };
        Ok(Known {
            ours: self.ancestors_in(pending, &ours, &[*second]).await?,
            theirs: self.ancestors_in(pending, &theirs, &[*first]).await?,
            default,
        })
    }

    /// Whether the two sides of a merge shared a live file at `path` when they split. `bases` holds where they did, once
    /// a path has asked.
    async fn held_at_split(
        &self,
        pending: &Pending,
        (first, second): (&ObjectId, &ObjectId),
        bases: &mut Option<Vec<ObjectId>>,
        path: &RepoPath,
    ) -> Result<bool> {
        let bases = match bases {
            Some(found) => found,
            None => bases.insert(self.merge_bases_in(pending, first, second).await?),
        };
        for base in bases.iter() {
            if self.entry_in(pending, base, path).await?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the pusher holds a live lock on `path`.
    async fn holds_lock(&self, who: &Principal, path: &RepoPath) -> Result<bool> {
        let lock = self
            .meta
            .get_lock(&self.repo, path, self.clock.now())
            .await?;
        Ok(lock.is_some_and(|l| who.claimant().holds(&l)))
    }

    async fn follows(&self, pending: &Pending, ours: &FileAt, theirs: &FileAt) -> Result<bool> {
        match (ours.line(), theirs.line()) {
            (Some(o), Some(t)) => self.descends(pending, o, t).await,
            _ => Ok(false),
        }
    }

    /// Whether a commit of the push made `ours` where the push started with no file.
    async fn added(&self, pending: &Pending, chain: &Chain, ours: &FileAt) -> Result<bool> {
        let pushed = |c| pending.contains(&c) || chain.stored.contains(&c);
        if ours.deleted || !ours.made.is_some_and(pushed) {
            return Ok(false);
        }
        match &chain.start {
            Some(start) => Ok(self.entry_in(pending, start, &ours.path).await?.is_none()),
            None => Ok(true),
        }
    }

    async fn pushed_exclusive_verdict(
        &self,
        pending: &Pending,
        (known, bases): (&Known, &mut Option<Vec<ObjectId>>),
        (chain, sides): (&Chain, (&ObjectId, &ObjectId)),
        base: BaseVersion,
        ours: &FileAt,
        theirs: &FileAt,
    ) -> Result<Judged> {
        if version_of(ours) == version_of(theirs) {
            let adopts = ours.number().is_none() && theirs.number().is_some();
            return Ok(Judged {
                verdict: match adopts {
                    true => Verdict::Adopt,
                    false => Verdict::Keep,
                },
                merged: higher(ours.line(), theirs.line()).cloned(),
                unfollowed: false,
            });
        }
        let on_default = chain.default.is_some();
        let has = |set: &HashSet<ObjectId>, commit: Option<ObjectId>| {
            commit.is_some_and(|c| set.contains(&c))
        };
        let theirs_known = has(&known.theirs, theirs.made);
        let theirs_default = has(&known.default, theirs.made);
        let held_theirs = Held {
            shared: theirs.shared(),
            known: theirs_known,
            foreign: on_default && theirs.shared() && !theirs_known && !theirs_default,
        };
        let held_ours = Held {
            shared: ours.shared(),
            known: has(&known.ours, ours.made),
            foreign: on_default && ours.shared() && !has(&known.default, ours.made),
        };
        let ours_newer = if held_ours.shared || held_theirs.shared {
            self.newer(pending, ours, theirs).await?
        } else {
            ours.number() > theirs.number()
        };
        // A file the push added from nothing is still new over the other side's deletion (decision #2172).
        let revived = theirs.deleted
            && (!theirs.shared() || theirs_known || theirs_default)
            && self.added(pending, chain, ours).await?;
        let settled = settle_exclusive(held_ours, held_theirs, ours_newer);
        // Where both know both, a merge between them has already chosen, and the split tells who changed the path since.
        let unsure = matches!(settled, Settled::Conversion)
            || (held_ours.known && held_theirs.known && (held_ours.shared || held_theirs.shared));
        let gone_ours = ours.deleted;
        if unsure
            && !revived
            && (gone_ours || theirs.deleted)
            && !self
                .held_at_split(pending, sides, bases, &theirs.path)
                .await?
        {
            // A removal of what the other side never had, so its side holds nothing at the path.
            let verdict = if gone_ours {
                Verdict::Adopt
            } else {
                Verdict::Keep
            };
            return Ok(Judged::of(verdict, ours, theirs));
        }
        let mut unfollowed = false;
        let verdict = match settled {
            Settled::Ours => Verdict::Keep,
            Settled::Theirs => Verdict::Adopt,
            Settled::Conversion if revived => Verdict::Revive,
            Settled::Conversion => Verdict::Conflict,
            Settled::Line => {
                let pick = match (ours.line(), theirs.line()) {
                    (Some(_), Some(_)) => pick_exclusive(
                        base,
                        version_of(ours).map(version),
                        version_of(theirs).map(version),
                    ),
                    _ => ExclusivePick::Conflict,
                };
                match pick {
                    ExclusivePick::Equal | ExclusivePick::Ours => Verdict::Keep,
                    ExclusivePick::Theirs => {
                        unfollowed = !self.follows(pending, theirs, ours).await?;
                        Verdict::Adopt
                    }
                    ExclusivePick::Conflict if revived => Verdict::Revive,
                    ExclusivePick::Conflict => Verdict::Conflict,
                }
            }
        };
        let mut judged = Judged::of(verdict, ours, theirs);
        judged.unfollowed = unfollowed;
        Ok(judged)
    }

    /// Gives an exclusive path one side removed since the split its removal, where no revision is at hand for it.
    async fn note_removals(
        &self,
        pending: &Pending,
        (first, second): (&ObjectId, &ObjectId),
        rules: &Rules,
        met: &mut [Met<'_>],
    ) -> Result<()> {
        let mut bases = None;
        let (mut lost_ours, mut lost_theirs) = (Vec::new(), Vec::new());
        for m in met.iter() {
            if rules.mode_for(m.path) != Mode::Exclusive {
                continue;
            }
            let ours_gone = m.ours.is_none() && m.theirs.as_ref().is_some_and(|t| !t.deleted);
            let ours_live = matches!(&m.ours, Some(o) if !o.deleted);
            let theirs_gone = m.theirs.is_none() && ours_live;
            if (ours_gone || theirs_gone)
                && self
                    .held_at_split(pending, (first, second), &mut bases, m.path)
                    .await?
            {
                if ours_gone {
                    lost_ours.push(m.path.clone());
                } else {
                    lost_theirs.push(m.path.clone());
                }
            }
        }
        let bases = bases.unwrap_or_default();
        let mut ours = self
            .removals_since(pending, first, &bases, &lost_ours)
            .await?;
        let mut theirs = self
            .removals_since(pending, second, &bases, &lost_theirs)
            .await?;
        for m in met {
            for (side, found, tip) in [
                (&mut m.ours, ours.remove(m.path), first),
                (&mut m.theirs, theirs.remove(m.path), second),
            ] {
                if let Some(mut file) = found {
                    if file.made.is_none() {
                        file.made = self.remover_in(pending, tip, m.path).await?;
                    }
                    *side = Some(file);
                }
            }
        }
        Ok(())
    }

    /// Which paths of merge commit `record` get a new revision and which point at an existing one; a diverged
    /// exclusive path without a resolution is `MergeConflict`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn account_merge(
        &self,
        who: &Principal,
        pending: &Pending,
        chain: &mut Chain,
        record: &Commit,
        changes: &[TreeChange],
        rules: &Rules,
        // Already in the repository: the push only moves a branch over it.
        stored: bool,
    ) -> Result<MergeOutcome> {
        let Some(&second) = record.parents.get(1) else {
            return Err(PynError::PushInvalid(format!(
                "merge commit {} has no second parent",
                record.id
            )));
        };
        let Some(&first) = record.parents.first() else {
            return Err(PynError::PushInvalid(format!(
                "merge commit {} has no first parent",
                record.id
            )));
        };
        if self.commit_in(pending, &second).await?.is_none() {
            return Err(PynError::PushInvalid(format!(
                "commit {} merges {second}, which is not in the repository",
                record.id
            )));
        }
        let snap_ours = self.snapshot_of(pending, chain, &first).await?;
        let snap_theirs = self.snapshot_of(pending, chain, &second).await?;
        let diff: HashMap<&RepoPath, &TreeChange> = changes.iter().map(|c| (&c.path, c)).collect();
        let paths: BTreeSet<&RepoPath> = snap_ours
            .keys()
            .chain(snap_theirs.keys())
            .chain(diff.keys().copied())
            .collect();

        let mut sides = Vec::new();
        for path in paths {
            let ours = match snap_ours.get(path) {
                Some(r) => Some(r.clone()),
                None => self.removal_in(pending, &first, path).await?,
            };
            let theirs = match snap_theirs.get(path) {
                Some(r) => Some(r.clone()),
                None => self.removal_in(pending, &second, path).await?,
            };
            sides.push((path, ours, theirs));
        }
        let ours = sides.iter_mut().filter_map(|s| s.1.as_mut());
        self.fill_lines(pending, &first, ours).await?;
        let theirs = sides.iter_mut().filter_map(|s| s.2.as_mut());
        self.fill_lines(pending, &second, theirs).await?;
        let mut met = Vec::new();
        for (path, ours, theirs) in sides {
            let change = diff.get(path).copied();
            if change.is_none()
                && let (Some(o), Some(t)) = (&ours, &theirs)
                && o.number() == t.number()
                && o.line() == t.line()
                && o.same(t)
            {
                continue;
            }
            let ours_version = ours.as_ref().and_then(version_of);
            met.push(Met {
                path,
                change,
                ours_version,
                ours,
                theirs,
            });
        }
        self.note_removals(pending, (&first, &second), rules, &mut met)
            .await?;
        let mut judged = Vec::new();
        for m in &mut met {
            if rules.mode_for(m.path) != Mode::Exclusive {
                continue;
            }
            let Some(t) = &mut m.theirs else {
                continue;
            };
            if let Some(o) = &mut m.ours
                && !o.same(t)
                && (o.shared() || t.shared())
            {
                self.fill_made(pending, &first, o).await?;
                self.fill_made(pending, &second, t).await?;
                judged.push(o);
                judged.push(t);
            }
        }
        self.trace_arrivals(pending, judged).await?;
        let differing: Vec<(&FileAt, &FileAt)> = met
            .iter()
            .filter(|m| rules.mode_for(m.path) == Mode::Exclusive)
            .filter_map(|m| m.ours.as_ref().zip(m.theirs.as_ref()))
            .filter(|(o, t)| version_of(o) != version_of(t))
            .filter(|(o, t)| t.shared() || o.shared())
            .collect();
        let known = self
            .known_in_push(pending, chain, (&first, &second), &differing)
            .await?;

        // Only a path the two sides hold differently is judged by its base, whose search walks the history.
        let exclusive: Vec<RepoPath> = met
            .iter()
            .filter(|m| rules.mode_for(m.path) == Mode::Exclusive)
            .filter(|m| match (&m.ours, &m.theirs) {
                (Some(o), Some(t)) => version_of(o) != version_of(t),
                _ => false,
            })
            .map(|m| m.path.clone())
            .collect();
        let plan = match exclusive.is_empty() {
            true => BasePlan::Empty,
            false => self.base_plan(pending, first, second, 0).await?,
        };
        let mut at_base = self.exclusive_bases(pending, &plan, &exclusive).await?;
        let mut lines = Vec::new();
        let mut needs_lock = Vec::new();
        let mut bases = None;
        let mut news = Vec::new();
        let mut adopted = Vec::new();
        let mut minted = Vec::new();
        let mut taken = Vec::new();
        let mut conflicts = Vec::new();
        for m in met {
            let Met {
                path,
                change,
                ours_version,
                ours,
                theirs,
            } = m;
            let merged: Version = match change {
                Some(c) if c.removed => None,
                Some(c) => Some((c.id, c.mode)),
                None => ours_version,
            };
            let mode = rules.mode_for(path);
            let ours_line = ours.as_ref().and_then(FileAt::line).cloned();
            let mut merged_line = None;
            let mut unfollowed = false;
            let (verdict, expected) = match (&ours, &theirs) {
                (None, None) => (Verdict::Keep, None),
                (Some(o), None) => {
                    merged_line.clone_from(&ours_line);
                    (Verdict::Keep, version_of(o))
                }
                (None, Some(t)) => {
                    merged_line = t.line().cloned();
                    (Verdict::Adopt, version_of(t))
                }
                (Some(o), Some(t)) => match mode {
                    Mode::Exclusive => {
                        let base = at_base.remove(path).unwrap_or(BaseVersion::Is(None));
                        let judged = self
                            .pushed_exclusive_verdict(
                                pending,
                                (&known, &mut bases),
                                (chain, (&first, &second)),
                                base,
                                o,
                                t,
                            )
                            .await?;
                        merged_line = judged.merged;
                        unfollowed = judged.unfollowed;
                        let v = judged.verdict;
                        let expected = match v {
                            Verdict::Adopt => version_of(t),
                            _ => version_of(o),
                        };
                        (v, expected)
                    }
                    Mode::Shared
                        if match (o.number(), t.number()) {
                            (Some(a), Some(b)) => a < b,
                            _ => merged == version_of(t) && merged != ours_version,
                        } =>
                    {
                        (Verdict::Adopt, version_of(t))
                    }
                    Mode::Shared => (Verdict::Keep, version_of(o)),
                },
            };
            // An exclusive path keeps a number for a version that arrives without one.
            let mint = matches!(verdict, Verdict::Adopt)
                && mode == Mode::Exclusive
                && merged == expected
                && merged != ours_version
                && theirs.as_ref().is_some_and(|t| t.revision.is_none());
            let is_new = match verdict {
                Verdict::Conflict => {
                    let resolved =
                        stored || merged != ours_version || self.holds_lock(who, path).await?;
                    if !resolved {
                        conflicts.push(path.clone());
                        continue;
                    }
                    true
                }
                Verdict::Revive => true,
                _ => mint || merged != expected,
            };
            // A pointer the branch already has is not written again.
            let repoints = theirs.as_ref().is_some_and(|t| {
                t.number().is_none() || t.number() != ours.as_ref().and_then(FileAt::number)
            });
            let takes = !is_new && matches!(verdict, Verdict::Adopt);
            if takes && unfollowed && !stored {
                needs_lock.push(path.clone());
            }
            if mode == Mode::Exclusive && !is_new {
                let written = theirs
                    .as_ref()
                    .filter(|_| takes && repoints)
                    .and_then(|t| t.revision.as_ref());
                if !takes
                    || written.is_some()
                    || theirs.as_ref().is_some_and(|t| t.number().is_some())
                {
                    lines.extend(line_row(merged_line.as_ref(), written, ours_line.as_ref()));
                }
            }
            if is_new {
                let removed = merged.is_none();
                let (id, file_mode) = match merged {
                    Some(v) => v,
                    None => match ours_version.or_else(|| theirs.as_ref().and_then(version_of)) {
                        Some(v) => v,
                        None => continue,
                    },
                };
                news.push(TreeChange {
                    path: path.clone(),
                    mode: file_mode,
                    id,
                    removed,
                });
                if mint {
                    minted.extend(theirs.clone());
                }
            } else if takes
                && repoints
                && let Some(t) = theirs
            {
                match t.revision {
                    Some(rev) => adopted.push(rev),
                    None => taken.push(t.change()),
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(PynError::MergeConflict(conflicts));
        }
        for path in needs_lock {
            self.require_lock_on_any(who, &path, &[]).await?;
        }
        self.check_lines(pending, &lines, &[first, second]).await?;
        Ok(MergeOutcome {
            news,
            adopted,
            minted,
            taken,
            lines,
        })
    }
}
