//! Merge commits in a push: each path's pointer is judged as the server's own merge judges it (docs/concepts/merging.md),
//! with the merged content taken from the pushed tree.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{FileMode, ObjectId};

use super::RepoService;
use super::file_states::FileAt;
use super::merging::{Held, Settled, settle_exclusive};
use super::pending::Pending;
use crate::access::Principal;
use crate::commit_record::TreeChange;
use crate::error::{PynError, Result};
use crate::rules::{Mode, Rules};
use crate::types::{Commit, NewRevision, RepoPath, Revision};

type Version = Option<(ObjectId, FileMode)>;

/// The branch's pointer for a path as the pushed commits before the merge leave it.
#[derive(Clone)]
enum Pointer {
    Existing(Box<FileAt>),
    /// A revision this push creates in `commit`; `roots` are the existing versions it follows.
    New {
        commit: ObjectId,
        version: Version,
        roots: Vec<FileAt>,
    },
}

impl Pointer {
    fn version(&self) -> Version {
        match self {
            Self::Existing(r) => version_of(r),
            Self::New { version, .. } => *version,
        }
    }

    /// The commit that made it, when known.
    fn commit(&self) -> Option<ObjectId> {
        match self {
            Self::Existing(r) => r.made,
            Self::New { commit, .. } => Some(*commit),
        }
    }

    /// Whether it is new on this side: the start of the push had no live file at the path.
    fn added(&self) -> bool {
        matches!(self, Self::New { roots, .. } if roots.iter().all(|r| r.deleted))
    }
}

fn version_of(r: &FileAt) -> Version {
    (!r.deleted).then_some((r.content, r.file_mode))
}

/// What the pushed commits so far leave of the branch's pointers, and the commits their history contains.
pub(super) struct Chain {
    start: Option<ObjectId>,
    /// The stored and side commits the pushed line leads to.
    tips: Vec<ObjectId>,
    /// The pushed commits of the line itself.
    line: HashSet<ObjectId>,
    /// The default branch's head, for a push to it.
    default: Option<ObjectId>,
    ours: HashMap<RepoPath, Pointer>,
    snapshots: HashMap<ObjectId, Arc<Snapshot>>,
    /// The commits whose snapshots stay loaded: the ones every merge compares against.
    keep: Vec<ObjectId>,
}

/// Which versions the other side of a merge, or the default branch, already has.
struct Known {
    /// Commits of the pushed line's versions in the merged commit's history.
    ours: HashSet<ObjectId>,
    /// Commits of the merged commit's versions in the pushed line's history.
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
}

/// A recorded removal is kept over one only the trees show.
fn add_removals(all: &mut HashMap<RepoPath, FileAt>, more: HashMap<RepoPath, FileAt>) {
    for (path, file) in more {
        if file.revision.is_some() || !all.contains_key(&path) {
            all.insert(path, file);
        }
    }
}

/// A path the two sides of a merge commit have to settle.
struct Met<'a> {
    path: &'a RepoPath,
    change: Option<&'a TreeChange>,
    ours_version: Version,
    ours: Option<Pointer>,
    theirs: Option<FileAt>,
}

enum Verdict {
    Keep,
    Adopt,
    /// A new revision following both sides, with no conflict to settle.
    Revive,
    Conflict,
}

impl Chain {
    /// `head` is the branch before the push; its history predates the push's policy commits.
    pub(super) fn new(start: Option<ObjectId>, head: Option<ObjectId>, on_default: bool) -> Self {
        let mut keep: Vec<ObjectId> = start.into_iter().collect();
        keep.extend(head.filter(|h| Some(*h) != start));
        Self {
            start,
            tips: start.into_iter().collect(),
            line: HashSet::new(),
            default: head.filter(|_| on_default),
            keep,
            ours: HashMap::new(),
            snapshots: HashMap::new(),
        }
    }
}

impl RepoService {
    async fn pointer_at_start(
        &self,
        pending: &Pending,
        chain: &Chain,
        path: &RepoPath,
    ) -> Result<Option<Pointer>> {
        if let Some(p) = chain.ours.get(path) {
            return Ok(Some(p.clone()));
        }
        let Some(start) = &chain.start else {
            return Ok(None);
        };
        // The tree is read only where no live pointer says the file was there.
        let file = match self.pointer_in(pending, start, path).await? {
            Some(rev) if !rev.deleted => Some(FileAt::of(rev)),
            _ => self.state_in(pending, start, path).await?,
        };
        Ok(file.map(|f| Pointer::Existing(Box::new(f))))
    }

    async fn roots_of(
        &self,
        pending: &Pending,
        chain: &Chain,
        path: &RepoPath,
    ) -> Result<Vec<FileAt>> {
        Ok(match self.pointer_at_start(pending, chain, path).await? {
            Some(Pointer::Existing(r)) => vec![*r],
            Some(Pointer::New { roots, .. }) => roots,
            None => Vec::new(),
        })
    }

    /// Records the revisions an ordinary pushed commit makes.
    pub(super) async fn note_pushed(
        &self,
        pending: &Pending,
        chain: &mut Chain,
        commit: ObjectId,
        items: &[NewRevision],
    ) -> Result<()> {
        chain.line.insert(commit);
        for item in items {
            let roots = self.roots_of(pending, chain, &item.path).await?;
            let version = (!item.deleted).then_some((item.content, item.file_mode));
            chain.ours.insert(
                item.path.clone(),
                Pointer::New {
                    commit,
                    version,
                    roots,
                },
            );
        }
        Ok(())
    }

    /// A commit's snapshot; the start and head of the branch are loaded once per push, a merged commit's per merge.
    pub(super) async fn snapshot_of(
        &self,
        pending: &Pending,
        chain: &mut Chain,
        commit: &ObjectId,
    ) -> Result<Arc<Snapshot>> {
        if let Some(s) = chain.snapshots.get(commit) {
            return Ok(Arc::clone(s));
        }
        let snap = Arc::new(self.snapshot_in(pending, commit).await?);
        if chain.keep.contains(commit) {
            chain.snapshots.insert(*commit, Arc::clone(&snap));
        }
        Ok(snap)
    }

    async fn known_in_push(
        &self,
        pending: &Pending,
        chain: &Chain,
        second: &ObjectId,
        met: &[(&Pointer, &FileAt)],
    ) -> Result<Known> {
        let ours = met.iter().filter_map(|(o, _)| o.commit()).collect();
        let theirs = met.iter().filter_map(|(_, t)| t.made).collect();
        let mut in_line = self.ancestors_in(pending, &theirs, &chain.tips).await?;
        in_line.extend(theirs.intersection(&chain.line));
        let default = match chain.default {
            Some(head) => {
                let shared = met
                    .iter()
                    .flat_map(|(o, t)| {
                        let existing = match o {
                            Pointer::Existing(o) => Some(&**o),
                            Pointer::New { .. } => None,
                        };
                        existing.into_iter().chain([*t])
                    })
                    .filter(|r| r.shared())
                    .filter_map(|r| r.made)
                    .collect();
                self.ancestors_in(pending, &shared, &[head]).await?
            }
            None => HashSet::new(),
        };
        Ok(Known {
            ours: self.ancestors_in(pending, &ours, &[*second]).await?,
            theirs: in_line,
            default,
        })
    }

    /// Whether the two sides of a merge shared a live file at `path` when they split. `bases` holds where they did, once
    /// a path has asked.
    async fn held_at_split(
        &self,
        pending: &Pending,
        tips: &[ObjectId],
        second: &ObjectId,
        bases: &mut Option<Vec<ObjectId>>,
        path: &RepoPath,
    ) -> Result<bool> {
        let bases = match bases {
            Some(found) => found,
            None => {
                let mut found = HashSet::new();
                let theirs = pending.stored_roots(second);
                for ours in tips.iter().flat_map(|t| pending.stored_roots(t)) {
                    for other in &theirs {
                        found.extend(self.meta.merge_bases(&self.repo, &ours, other).await?);
                    }
                }
                bases.insert(found.into_iter().collect())
            }
        };
        for base in bases.iter() {
            if self.head_file(base, path).await?.is_some() {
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

    async fn follows(&self, pending: &Pending, ours: &Pointer, theirs: &FileAt) -> Result<bool> {
        let Some(theirs) = &theirs.revision else {
            return Ok(false);
        };
        match ours {
            Pointer::Existing(o) => match &o.revision {
                Some(o) => self.descends(pending, o, theirs).await,
                None => Ok(false),
            },
            Pointer::New { roots, .. } => {
                for r in roots.iter().filter_map(|r| r.revision.as_ref()) {
                    if r.id == theirs.id || self.descends(pending, r, theirs).await? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    async fn pushed_exclusive_verdict(
        &self,
        pending: &Pending,
        (known, bases): (&Known, &mut Option<Vec<ObjectId>>),
        (chain, second): (&Chain, &ObjectId),
        ours: &Pointer,
        theirs: &FileAt,
    ) -> Result<Verdict> {
        if ours.version() == version_of(theirs) {
            return Ok(match ours {
                Pointer::Existing(o)
                    if theirs.number().is_some() && o.number() <= theirs.number() =>
                {
                    Verdict::Adopt
                }
                _ => Verdict::Keep,
            });
        }
        let (on_default, tips) = (chain.default.is_some(), chain.tips.as_slice());
        let has = |set: &HashSet<ObjectId>, commit: Option<ObjectId>| {
            commit.is_some_and(|c| set.contains(&c))
        };
        let theirs_known = has(&known.theirs, theirs.made);
        // The default branch made a removal whose commit is unknown where its tree lacks the path.
        let unplaced = |f: &FileAt| f.deleted && f.made.is_none();
        let default_lacks = match chain.default {
            Some(head) => self.head_file(&head, &theirs.path).await?.is_none(),
            None => false,
        };
        let theirs_default =
            has(&known.default, theirs.made) || (unplaced(theirs) && default_lacks);
        let held_theirs = Held {
            shared: theirs.shared(),
            known: theirs_known,
            foreign: on_default && theirs.shared() && !theirs_known && !theirs_default,
        };
        let held_ours = Held {
            shared: matches!(ours, Pointer::Existing(o) if o.shared()),
            known: has(&known.ours, ours.commit()),
            foreign: on_default
                && matches!(ours, Pointer::Existing(o)
                    if o.shared()
                        && !has(&known.default, o.made)
                        && !(unplaced(o) && default_lacks)),
        };
        let ours_newer = match ours {
            Pointer::Existing(o) if held_ours.shared || held_theirs.shared => {
                self.newer(o, theirs).await?
            }
            Pointer::Existing(o) => o.number() > theirs.number(),
            Pointer::New { .. } => true,
        };
        // A file the push added from nothing is still new over the other side's deletion (decision #2172).
        let revived =
            theirs.deleted && ours.added() && (!theirs.shared() || theirs_known || theirs_default);
        let settled = settle_exclusive(held_ours, held_theirs, ours_newer);
        // Where both know both, a merge between them has already chosen, and the split tells who changed the path since.
        let unsure = matches!(settled, Settled::Conversion)
            || (held_ours.known && held_theirs.known && (held_ours.shared || held_theirs.shared));
        let gone_ours = ours.version().is_none();
        if unsure
            && !revived
            && matches!(ours, Pointer::Existing(_))
            && (gone_ours || theirs.deleted)
            && !self
                .held_at_split(pending, tips, second, bases, &theirs.path)
                .await?
        {
            // A removal of what the other side never had, so its side holds nothing at the path.
            return Ok(if gone_ours {
                Verdict::Adopt
            } else {
                Verdict::Keep
            });
        }
        Ok(match settled {
            Settled::Ours => Verdict::Keep,
            Settled::Theirs => Verdict::Adopt,
            Settled::Conversion if revived => Verdict::Revive,
            Settled::Conversion => Verdict::Conflict,
            Settled::Line => {
                if self.follows(pending, ours, theirs).await? {
                    Verdict::Keep
                } else if let Pointer::Existing(o) = ours
                    && let (Some(o), Some(t)) = (&o.revision, &theirs.revision)
                    && self.descends(pending, t, o).await?
                {
                    Verdict::Adopt
                } else if revived {
                    Verdict::Revive
                } else {
                    Verdict::Conflict
                }
            }
        })
    }

    /// Gives an exclusive path one side removed since the split its removal, where no revision is at hand for it.
    async fn note_removals(
        &self,
        pending: &Pending,
        (chain, second): (&Chain, &ObjectId),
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
            let ours_live = matches!(&m.ours, Some(o) if o.version().is_some());
            let theirs_gone = m.theirs.is_none() && ours_live;
            if (ours_gone || theirs_gone)
                && self
                    .held_at_split(pending, &chain.tips, second, &mut bases, m.path)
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
        let mut ours = HashMap::new();
        for tip in chain.tips.iter().flat_map(|t| pending.stored_roots(t)) {
            add_removals(
                &mut ours,
                self.removals_since(&tip, &bases, &lost_ours).await?,
            );
        }
        let mut theirs = HashMap::new();
        for tip in pending.stored_roots(second) {
            let found = self.removals_since(&tip, &bases, &lost_theirs).await?;
            add_removals(&mut theirs, found);
        }
        for m in met {
            if let Some(f) = ours.remove(m.path) {
                m.ours = Some(Pointer::Existing(Box::new(f)));
            }
            if let Some(f) = theirs.remove(m.path) {
                m.theirs = Some(f);
            }
        }
        Ok(())
    }

    /// Which paths of merge commit `record` get a new revision and which point at an existing one; a diverged
    /// exclusive path without a resolution is `MergeConflict`.
    pub(super) async fn account_merge(
        &self,
        who: &Principal,
        pending: &Pending,
        chain: &mut Chain,
        record: &Commit,
        changes: &[TreeChange],
        rules: &Rules,
    ) -> Result<MergeOutcome> {
        let Some(&second) = record.parents.get(1) else {
            return Err(PynError::PushInvalid(format!(
                "merge commit {} has no second parent",
                record.id
            )));
        };
        let Some(start) = chain.start else {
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
        let snap_ours = self.snapshot_of(pending, chain, &start).await?;
        let snap_theirs = self.snapshot_of(pending, chain, &second).await?;
        let diff: HashMap<&RepoPath, &TreeChange> = changes.iter().map(|c| (&c.path, c)).collect();
        let paths: BTreeSet<&RepoPath> = snap_ours
            .keys()
            .chain(snap_theirs.keys())
            .chain(chain.ours.keys())
            .chain(diff.keys().copied())
            .collect();

        let mut met = Vec::new();
        for path in paths {
            let ours = match chain.ours.get(path) {
                Some(p) => Some(p.clone()),
                None => match snap_ours.get(path) {
                    Some(r) => Some(Pointer::Existing(Box::new(r.clone()))),
                    None => self
                        .removal_in(pending, &start, path)
                        .await?
                        .map(|r| Pointer::Existing(Box::new(r))),
                },
            };
            let theirs = match snap_theirs.get(path) {
                Some(r) => Some(r.clone()),
                None => self.removal_in(pending, &second, path).await?,
            };
            let change = diff.get(path).copied();
            if change.is_none()
                && let (Some(Pointer::Existing(o)), Some(t)) = (&ours, &theirs)
                && o.number() == t.number()
                && o.same(t)
            {
                continue;
            }
            let ours_version = ours.as_ref().and_then(Pointer::version);
            met.push(Met {
                path,
                change,
                ours_version,
                ours,
                theirs,
            });
        }
        self.note_removals(pending, (chain, &second), rules, &mut met)
            .await?;
        for m in &mut met {
            if rules.mode_for(m.path) != Mode::Exclusive {
                continue;
            }
            let (Some(Pointer::Existing(o)), Some(t)) = (&mut m.ours, &mut m.theirs) else {
                continue;
            };
            if o.version() != t.version() && (o.shared() || t.shared()) {
                self.fill_made(&pending.stored(&start), o).await?;
                self.fill_made(&pending.stored(&second), t).await?;
            }
        }
        let differing: Vec<(&Pointer, &FileAt)> = met
            .iter()
            .filter(|m| rules.mode_for(m.path) == Mode::Exclusive)
            .filter_map(|m| m.ours.as_ref().zip(m.theirs.as_ref()))
            .filter(|(o, t)| o.version() != version_of(t))
            .filter(|(o, t)| t.shared() || matches!(o, Pointer::Existing(o) if o.shared()))
            .collect();
        let known = self
            .known_in_push(pending, chain, &second, &differing)
            .await?;

        let mut bases = None;
        let mut news = Vec::new();
        let mut adopted = Vec::new();
        let mut minted = Vec::new();
        let mut taken = Vec::new();
        let mut conflicts = Vec::new();
        let mut update = Vec::new();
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
            let (verdict, expected) = match (&ours, &theirs) {
                (None, None) => (Verdict::Keep, None),
                (Some(o), None) => (Verdict::Keep, o.version()),
                (None, Some(t)) => (Verdict::Adopt, version_of(t)),
                (Some(o), Some(t)) => match (mode, o) {
                    (Mode::Exclusive, o) => {
                        let v = self
                            .pushed_exclusive_verdict(
                                pending,
                                (&known, &mut bases),
                                (chain, &second),
                                o,
                                t,
                            )
                            .await?;
                        let expected = match v {
                            Verdict::Adopt => version_of(t),
                            _ => o.version(),
                        };
                        (v, expected)
                    }
                    (Mode::Shared, Pointer::Existing(o))
                        if match (o.number(), t.number()) {
                            (Some(a), Some(b)) => a < b,
                            _ => merged == version_of(t) && merged != ours_version,
                        } =>
                    {
                        (Verdict::Adopt, version_of(t))
                    }
                    (Mode::Shared, o) => (Verdict::Keep, o.version()),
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
                    let resolved = merged != ours_version || self.holds_lock(who, path).await?;
                    if !resolved {
                        conflicts.push(path.clone());
                        continue;
                    }
                    true
                }
                Verdict::Revive => true,
                _ => mint || merged != expected,
            };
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
                let mut roots = self.roots_of(pending, chain, path).await?;
                roots.extend(theirs.clone());
                update.push((
                    path.clone(),
                    Pointer::New {
                        commit: record.id,
                        version: merged,
                        roots,
                    },
                ));
            } else if matches!(verdict, Verdict::Adopt)
                && let Some(t) = theirs
            {
                update.push((path.clone(), Pointer::Existing(Box::new(t.clone()))));
                match t.revision {
                    Some(rev) => adopted.push(rev),
                    None => taken.push(t.change()),
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(PynError::MergeConflict(conflicts));
        }
        chain.ours.extend(update);
        chain.tips.push(second);
        chain.line.insert(record.id);
        Ok(MergeOutcome {
            news,
            adopted,
            minted,
            taken,
        })
    }
}
