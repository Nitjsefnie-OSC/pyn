//! Merging branches: the plan for a merge, its preview and the write (docs/concepts/merging.md).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::ops::Bound;
use std::pin::Pin;
use std::sync::Arc;

use pyn_merge::{Outcome, merge_text, render_markers};
use pyn_object::{FileMode, ObjectId};

use super::enforce::{Admission, PullReview};
use super::file_states::FileAt;
use super::pending::Pending;
use super::{RepoService, is_conversion};
use crate::access::{Permission, Principal};
use crate::audit::{AuditAction, brief};
use crate::branch::Branch;
use crate::commit_record::TreeChange;
use crate::enforce::{PolicyStamp, WritePath};
use crate::error::{PynError, Result};
use crate::holder::Claimant;
use crate::merge::{
    BasePlan, BaseVersion, Change, Conflict, ConflictKind, Content, Decision, Entry, ExclusivePick,
    FastForward, Inputs, MAX_BASE_DEPTH, MAX_MERGE_COST, MAX_TEXT_MERGE, MergeOutcome, MergeReport,
    MergeRequest, MergeWrite, Pick, Resolution, Side, base_version, decide, pick_exclusive,
};
use crate::rules::{Mode, POLICY_PATH, Rules};
use crate::stranded::{ConversionNote, StrandedVersion};
use crate::types::{ChangesetItem, LinkChange, NewRevision, RepoPath, Revision, RevisionId};

/// What the merge does to one path.
enum Verdict {
    /// The target's revision stands.
    Keep,
    /// The path takes another side's version.
    Point(Box<FileAt>),
    /// A new revision of the path's line.
    Write(Content, FileMode),
    Conflict(ConflictKind),
}

/// One side's version of an exclusive path in a merge.
#[derive(Clone, Copy)]
pub(super) struct Held {
    /// It was made while the path was shared.
    pub shared: bool,
    /// The other side's history contains it, so the other side is the one that changed the path since.
    pub known: bool,
    /// A shared version the default branch, which the merge writes, has never had.
    pub foreign: bool,
}

/// What two different versions of an exclusive path come to; every merge is judged by this, pushed or the server's.
pub(super) enum Settled {
    Ours,
    Theirs,
    /// A shared version met a line it is not part of: a person decides (decision #38).
    Conversion,
    /// Their place in the path's own line decides.
    Line,
}

/// `ours_newer`, which of the two has the higher number, counts where each side knows both. Two exclusive versions are left to the line they are part of.
pub(super) fn settle_exclusive(ours: Held, theirs: Held, ours_newer: bool) -> Settled {
    if !ours.shared && !theirs.shared {
        Settled::Line
    } else if theirs.known && !ours.foreign && (ours_newer || !ours.known) {
        Settled::Ours
    } else if ours.known && !theirs.foreign && (!ours_newer || !theirs.known) {
        Settled::Theirs
    } else if ours.foreign
        || theirs.foreign
        || (ours.shared && !ours.known)
        || (theirs.shared && !theirs.known)
    {
        Settled::Conversion
    } else {
        Settled::Line
    }
}

/// The commits of both sides' versions that the other side's history contains.
#[derive(Default)]
struct Known {
    ours: HashSet<ObjectId>,
    theirs: HashSet<ObjectId>,
}

/// How a merge reaches the enforcement point: the stamp it was planned under, and a pull request's review.
#[derive(Clone, Copy)]
pub(super) struct Via<'a> {
    stamp: PolicyStamp,
    pull: Option<PullReview<'a>>,
}

impl<'a> Via<'a> {
    fn admission(
        self,
        branch: &'a str,
        present: Vec<RepoPath>,
        removed: Vec<RepoPath>,
        exclusive: Vec<RepoPath>,
    ) -> Admission<'a> {
        Admission {
            path: if self.pull.is_some() {
                WritePath::PullMerge
            } else {
                WritePath::Merge
            },
            branch,
            stamp: Some(self.stamp),
            present,
            removed,
            exclusive,
            pull: self.pull,
        }
    }
}

type Moves = Vec<(Option<FileAt>, Option<FileAt>)>;
type FastForwardPaths = (Vec<RepoPath>, Vec<RepoPath>, Moves);

struct PathPlan {
    path: RepoPath,
    mode: Mode,
    base: Option<Entry>,
    ours: Option<FileAt>,
    theirs: Option<FileAt>,
    verdict: Verdict,
    line: Line,
}

/// What a merge does to an exclusive path's line revision.
#[derive(Default)]
struct Line {
    /// The target's, and the merged result's.
    ours: Option<Revision>,
    merged: Option<Revision>,
    /// The result is a take the target's line revision does not lead to, which needs the merger's lock.
    unfollowed: bool,
}

struct Plan {
    target: Branch,
    source: ObjectId,
    bases: Vec<ObjectId>,
    virtual_base: bool,
    outcome: MergeOutcome,
    /// The policy the merge is decided under: the later of the two sides' effective policies.
    rules: Arc<Rules>,
    paths: Vec<PathPlan>,
    /// The submodules the merge moves in the target or cannot.
    links: Vec<LinkChange>,
}

/// The tree change that takes the source's side of a submodule; a file it holds there is the file merge's.
fn link_change(link: &LinkChange) -> Option<TreeChange> {
    let (id, removed) = match (link.new, link.old) {
        (Some(new), _) => (new, false),
        (None, Some(old)) => (old, true),
        (None, None) => return None,
    };
    Some(TreeChange {
        path: link.path.clone(),
        mode: FileMode::Gitlink,
        id,
        removed,
    })
}

fn refuse_link_conflicts(links: &[LinkChange]) -> Result<()> {
    let conflicted = links.iter().filter(|l| l.conflict);
    let paths: Vec<RepoPath> = conflicted.map(|l| l.path.clone()).collect();
    match paths.is_empty() {
        true => Ok(()),
        false => Err(PynError::SubmoduleConflict(paths)),
    }
}

/// Refuses a merged result with a file or another submodule at, above or below one of the submodules it holds.
fn check_link_room(links: &[RepoPath], files: &BTreeSet<&str>) -> Result<()> {
    let held: BTreeSet<&str> = links.iter().map(RepoPath::as_str).collect();
    let below = |names: &BTreeSet<&str>, path: &str| {
        let folder = format!("{path}/");
        let from = (Bound::Included(folder.as_str()), Bound::Unbounded);
        let mut after = names.range::<str, _>(from);
        after.next().is_some_and(|p| p.starts_with(&folder))
    };
    for path in &held {
        let mut above = path.match_indices('/').filter_map(|(at, _)| path.get(..at));
        if files.contains(path)
            || below(files, path)
            || below(&held, path)
            || above.any(|a| files.contains(a))
        {
            return Err(PynError::InvalidRequest(format!(
                "{path} is a submodule on one side and a file or a folder on the other; \
                 such branches cannot be merged"
            )));
        }
    }
    Ok(())
}

/// Three-way merges the bytes; over the cost bound the result is a whole-file conflict.
fn merge_bytes(base: &[u8], ours: &[u8], theirs: &[u8], has_base: bool) -> Merged {
    if pyn_merge::merge_cost(base, ours, theirs) > MAX_MERGE_COST {
        return Merged::Conflict {
            kind: ConflictKind::Binary,
            markers: None,
        };
    }
    match merge_text(base, ours, theirs) {
        Outcome::Clean(bytes) => Merged::Clean(bytes),
        Outcome::Conflicted(chunks) => Merged::Conflict {
            kind: if has_base {
                ConflictKind::Content
            } else {
                ConflictKind::BothAdded
            },
            markers: Some(render_markers(&chunks, "ours", "base", "theirs")),
        },
        Outcome::BinaryConflict => Merged::Conflict {
            kind: ConflictKind::Binary,
            markers: None,
        },
    }
}

/// The merged text of a path, or why it could not be merged.
enum Merged {
    Clean(Vec<u8>),
    /// `markers` is the text with conflict markers; `None` for a whole-file conflict.
    Conflict {
        kind: ConflictKind,
        markers: Option<Vec<u8>>,
    },
}

type Tree = BTreeMap<RepoPath, Entry>;

/// Commits a fast-forward's moved paths are read from one by one before it compares whole snapshots instead.
const FAST_FORWARD_WALK: usize = 1_000;
/// Paths a fast-forward looks up one by one before it compares whole snapshots instead.
const FAST_FORWARD_PATHS: usize = 2_000;

struct BaseTree {
    tree: Tree,
    bases: Vec<ObjectId>,
    virtual_base: bool,
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Of two line revisions, the one with the higher number; an unnumbered side gives way.
pub(super) fn higher<'a>(a: Option<&'a Revision>, b: Option<&'a Revision>) -> Option<&'a Revision> {
    if b.map(|r| r.id) > a.map(|r| r.id) {
        b
    } else {
        a
    }
}

/// The line row a merge commit records: its result's line revision, where the pointer it writes, or else the first
/// parent's line revision, is another.
pub(super) fn line_row(
    merged: Option<&Revision>,
    written: Option<&Revision>,
    ours: Option<&Revision>,
) -> Option<Revision> {
    let inherited = written.or(ours).map(|r| r.id);
    merged.filter(|m| Some(m.id) != inherited).cloned()
}

fn side_of(file: &FileAt) -> Side {
    Side {
        revision: file.number(),
        content: file.content,
        file_mode: file.file_mode,
    }
}

fn entry_of(file: &FileAt) -> Entry {
    Entry {
        revision: file.revision.clone(),
        content: Content::Blob(file.content),
        file_mode: file.file_mode,
    }
}

/// Where the path ends up when `content` is its merged content: on a side that already holds it, or a new one. Of two
/// numbered sides only the newer counts.
fn settle(
    algorithm: pyn_object::Algorithm,
    ours: Option<&FileAt>,
    theirs: Option<&FileAt>,
    content: Content,
    file_mode: FileMode,
) -> Result<Verdict> {
    let id = content.id(algorithm)?;
    let holds = |f: &FileAt| f.content == id && f.file_mode == file_mode;
    let (ours, theirs) = match (ours, theirs) {
        (None, None) => return Ok(Verdict::Keep),
        (Some(o), Some(t)) => match (o.number(), t.number()) {
            (Some(a), Some(b)) if a >= b => (Some(o), None),
            (Some(_), Some(_)) => (None, Some(t)),
            (None, Some(_)) if holds(t) => (None, Some(t)),
            _ => (Some(o), Some(t)),
        },
        sides => sides,
    };
    Ok(if ours.is_some_and(holds) {
        Verdict::Keep
    } else if let Some(t) = theirs.filter(|t| holds(t)) {
        Verdict::Point(Box::new(t.clone()))
    } else {
        Verdict::Write(content, file_mode)
    })
}

impl RepoService {
    /// What merging `source` into `target` would do, with nothing written. A submodule conflict is an error: it takes
    /// no resolution, and a report with no file conflicts reads as a clean merge to an older client.
    pub async fn merge_preview(&self, request: &MergeRequest) -> Result<MergeReport> {
        let report = self.merge_outlook(request).await?;
        refuse_link_conflicts(&report.submodules)?;
        Ok(report)
    }

    /// `merge_preview` that reports submodule conflicts.
    pub(super) async fn merge_outlook(&self, request: &MergeRequest) -> Result<MergeReport> {
        let (target, source, _) = self.merge_ends(request).await?;
        let plan = self
            .plan_merge(&target, source, request.fast_forward)
            .await?;
        self.report(&plan, None).await
    }

    /// Merges the source into the target: a fast-forward, or a merge commit with the target's head first. Conflicts
    /// need a resolution each, or nothing is written and the answer is `MergeConflict`.
    pub async fn merge(&self, who: &Principal, request: MergeRequest) -> Result<MergeReport> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        let (target, source, label) = self.merge_ends(&request).await?;
        self.merge_into(who, target, source, &label, request, None)
            .await
    }

    /// Merges the commit `source` into `target`; a pull request's merge passes its review at exactly that commit.
    pub(super) async fn merge_into(
        &self,
        who: &Principal,
        target: Branch,
        source: ObjectId,
        label: &str,
        request: MergeRequest,
        pull: Option<PullReview<'_>>,
    ) -> Result<MergeReport> {
        if let Some(expected) = request.expect_target
            && target.head != Some(expected)
        {
            return Err(PynError::MergeStale(target.name));
        }
        let stamp = self.stamp_of(&target).await?;
        let mut plan = self
            .plan_merge(&target, source, request.fast_forward)
            .await?;
        let via = Via { stamp, pull };
        match plan.outcome {
            MergeOutcome::UpToDate | MergeOutcome::FastForward
                if !request.resolutions.is_empty() =>
            {
                Err(PynError::InvalidRequest(
                    "there is nothing to resolve: the merge has no conflicts".into(),
                ))
            }
            MergeOutcome::UpToDate => self.report(&plan, None).await,
            MergeOutcome::FastForward => self.write_fast_forward(who, &plan, label, via).await,
            MergeOutcome::Merge | MergeOutcome::Conflicted => {
                refuse_link_conflicts(&plan.links)?;
                self.resolve(&mut plan, &request.resolutions).await?;
                let unresolved: Vec<RepoPath> = plan
                    .paths
                    .iter()
                    .filter(|p| matches!(p.verdict, Verdict::Conflict(_)))
                    .map(|p| p.path.clone())
                    .collect();
                if !unresolved.is_empty() {
                    return Err(PynError::MergeConflict(unresolved));
                }
                plan.outcome = MergeOutcome::Merge;
                let message = request
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("Merge branch '{label}' into {}", plan.target.name));
                self.write_merge(who, &plan, label, message, via).await
            }
        }
    }

    /// The target branch, the source commit, and the name the source goes by in messages.
    async fn merge_ends(&self, request: &MergeRequest) -> Result<(Branch, ObjectId, String)> {
        let target = match &request.target {
            Some(name) => self.branch(name).await?,
            None => self.default_branch().await?,
        };
        let (source, label) = self.resolve_ref(&request.source).await?;
        Ok((target, source, label))
    }

    /// A branch's head or a commit id or abbreviation, and the name it goes by in messages.
    pub(super) async fn resolve_ref(&self, spec: &str) -> Result<(ObjectId, String)> {
        let spec = spec.trim();
        Ok(match self.meta.get_branch(&self.repo, spec).await? {
            Some(b) => (
                b.head.ok_or_else(|| {
                    PynError::InvalidRequest(format!("the branch {spec} has no commits yet"))
                })?,
                spec.to_string(),
            ),
            None => {
                let id = self.resolve_commit(spec).await?;
                let hex = id.to_hex();
                (id, format!("commit {}", hex.get(..10).unwrap_or(&hex)))
            }
        })
    }

    async fn plan_merge(
        &self,
        target: &Branch,
        source: ObjectId,
        fast_forward: FastForward,
    ) -> Result<Plan> {
        let mut plan = Plan {
            target: target.clone(),
            source,
            bases: Vec::new(),
            virtual_base: false,
            outcome: MergeOutcome::Merge,
            rules: self.merge_rules(target, &source).await?,
            paths: Vec::new(),
            links: Vec::new(),
        };
        let Some(head) = target.head else {
            plan.outcome = MergeOutcome::FastForward;
            return Ok(plan);
        };
        if head == source || self.meta.is_ancestor(&self.repo, &source, &head).await? {
            plan.outcome = MergeOutcome::UpToDate;
            plan.bases = vec![source];
            return Ok(plan);
        }
        if self.meta.is_ancestor(&self.repo, &head, &source).await? {
            plan.bases = vec![head];
            if fast_forward != FastForward::Never {
                plan.outcome = MergeOutcome::FastForward;
                return Ok(plan);
            }
        } else if fast_forward == FastForward::Only {
            return Err(PynError::NotFastForward(target.name.clone()));
        }
        let mut ours = self.files_of(&head).await?;
        let mut theirs = self.files_of(&source).await?;
        let none = Pending::default();
        self.fill_lines(&none, &head, ours.values_mut()).await?;
        self.fill_lines(&none, &source, theirs.values_mut()).await?;
        let base_plan = if plan.bases.is_empty() {
            self.base_plan(&none, head, source, 0).await?
        } else {
            BasePlan::Commit(head)
        };
        let base = if plan.bases.is_empty() {
            self.base_tree(head, source, 0).await?
        } else {
            BaseTree {
                tree: ours
                    .values()
                    .map(|f| (f.path.clone(), entry_of(f)))
                    .collect(),
                bases: plan.bases.clone(),
                virtual_base: false,
            }
        };
        plan.bases = base.bases;
        plan.virtual_base = base.virtual_base;
        let held_links;
        (plan.links, held_links) = self.plan_links(&plan.bases, &head, &source).await?;
        let rules = plan.rules.clone();
        let paths: BTreeSet<RepoPath> = ours.keys().chain(theirs.keys()).cloned().collect();
        let names: BTreeSet<&str> = paths.iter().map(|p| p.as_str()).collect();
        for path in &names {
            let folder = format!("{path}/");
            if names
                .range::<str, _>((Bound::Included(folder.as_str()), Bound::Unbounded))
                .next()
                .is_some_and(|p| p.starts_with(&folder))
            {
                return Err(PynError::InvalidRequest(format!(
                    "{path} is a file on one side and a folder on the other; \
                     such branches cannot be merged"
                )));
            }
        }
        // The exclusive paths a side removed since the split.
        let (mut lost_ours, mut lost_theirs) = (Vec::new(), Vec::new());
        for path in &paths {
            if rules.mode_for(path) != Mode::Exclusive || !base.tree.contains_key(path) {
                continue;
            }
            if !ours.contains_key(path) {
                lost_ours.push(path.clone());
            }
            if !theirs.contains_key(path) {
                lost_theirs.push(path.clone());
            }
        }
        let mut gone_ours = self
            .removals_since(&Pending::default(), &head, &plan.bases, &lost_ours)
            .await?;
        let mut gone_theirs = self
            .removals_since(&Pending::default(), &source, &plan.bases, &lost_theirs)
            .await?;
        for (commit, gone) in [(&head, &mut gone_ours), (&source, &mut gone_theirs)] {
            self.fill_lines(&none, commit, gone.values_mut()).await?;
        }
        // Only a path the two sides hold differently is judged by its base, whose search walks the history.
        let exclusive: Vec<RepoPath> = paths
            .iter()
            .filter(|p| rules.mode_for(p) == Mode::Exclusive)
            .filter(|p| {
                let o = ours.get(*p).or_else(|| gone_ours.get(*p));
                let t = theirs.get(*p).or_else(|| gone_theirs.get(*p));
                o.zip(t).is_some_and(|(o, t)| !o.same(t))
            })
            .cloned()
            .collect();
        let mut at_base = self.exclusive_bases(&none, &base_plan, &exclusive).await?;
        let mut met = Vec::new();
        let mut known = Known::default();
        for path in paths.iter().cloned() {
            let (mut o, mut t) = (ours.remove(&path), theirs.remove(&path));
            if let (Some(o), Some(t)) = (&o, &t)
                && o.same(t)
                && o.number() == t.number()
                && o.line() == t.line()
            {
                continue;
            }
            let (gone_o, mut gone_t) = (gone_ours.remove(&path), gone_theirs.remove(&path));
            if rules.mode_for(&path) == Mode::Exclusive {
                if let (Some(a), Some(b)) = (
                    o.as_ref().or(gone_o.as_ref()),
                    t.as_ref().or(gone_t.as_ref()),
                ) && (a.shared() || b.shared())
                {
                    for (commit, file) in [(&head, &mut o), (&source, &mut t)] {
                        if let Some(file) = file {
                            self.fill_made(&Pending::default(), commit, file).await?;
                        }
                    }
                }
            } else if base.tree.contains_key(&path)
                && t.is_none()
                && let Some(o) = &o
            {
                // A shared path takes a removal whether or not a revision records it.
                let rev = self.meta.revision_at(&self.repo, &source, &path).await?;
                rev.iter().try_for_each(Revision::verify)?;
                gone_t = Some(rev.filter(|r| r.deleted).map_or_else(
                    || FileAt::removal(path.clone(), (o.content, o.file_mode), None),
                    FileAt::of,
                ));
            }
            met.push((path, o, t, gone_o, gone_t));
        }
        let mut judged = Vec::new();
        for (path, o, t, gone_o, gone_t) in &mut met {
            let (a, b) = (
                o.as_ref().or(gone_o.as_ref()),
                t.as_ref().or(gone_t.as_ref()),
            );
            if rules.mode_for(path) == Mode::Exclusive
                && a.zip(b).is_some_and(|(a, b)| a.shared() || b.shared())
            {
                judged.push((
                    o.as_mut().or(gone_o.as_mut()),
                    t.as_mut().or(gone_t.as_mut()),
                ));
            }
        }
        let files = judged
            .iter_mut()
            .flat_map(|(o, t)| [o.as_deref_mut(), t.as_deref_mut()]);
        self.trace_arrivals(&Pending::default(), files.flatten().collect())
            .await?;
        for (o, t) in judged {
            known.ours.extend(o.and_then(|f| f.made));
            known.theirs.extend(t.and_then(|f| f.made));
        }
        let known = Known {
            ours: self.ancestors_in(&none, &known.ours, &[source]).await?,
            theirs: self.ancestors_in(&none, &known.theirs, &[head]).await?,
        };
        for (path, o, t, gone_o, gone_t) in met {
            let mode = rules.mode_for(&path);
            let b = base.tree.get(&path);
            let (verdict, line) = match mode {
                Mode::Shared => {
                    let verdict = self
                        .shared_verdict(b, o.as_ref(), t.as_ref(), gone_t.as_ref())
                        .await?;
                    (verdict, Line::default())
                }
                Mode::Exclusive => {
                    let base = at_base.remove(&path).unwrap_or(BaseVersion::Is(None));
                    self.exclusive_verdict(
                        o.as_ref().or(gone_o.as_ref()),
                        t.as_ref().or(gone_t.as_ref()),
                        base,
                        &known,
                        target.default,
                    )
                    .await?
                }
            };
            plan.paths.push(PathPlan {
                path,
                mode,
                base: b.cloned(),
                ours: o,
                theirs: t,
                verdict,
                line,
            });
        }
        if !held_links.is_empty() {
            let mut files: BTreeSet<&str> = names.clone();
            for p in &plan.paths {
                let kept = match &p.verdict {
                    Verdict::Keep => p.ours.as_ref().is_some_and(|f| !f.deleted),
                    Verdict::Point(r) => !r.deleted,
                    Verdict::Write(..) => true,
                    Verdict::Conflict(_) => false,
                };
                if !kept {
                    files.remove(p.path.as_str());
                }
            }
            check_link_room(&held_links, &files)?;
        }
        let conflicted = plan
            .paths
            .iter()
            .any(|p| matches!(p.verdict, Verdict::Conflict(_)));
        plan.outcome = if conflicted || plan.links.iter().any(|l| l.conflict) {
            MergeOutcome::Conflicted
        } else {
            MergeOutcome::Merge
        };
        Ok(plan)
    }

    /// Three-way merges the submodules either side changed since `bases`, and lists those of them the result holds. A
    /// change on both sides is a conflict, as is one where the bases disagree: the server cannot order the commits.
    async fn plan_links(
        &self,
        bases: &[ObjectId],
        head: &ObjectId,
        source: &ObjectId,
    ) -> Result<(Vec<LinkChange>, Vec<RepoPath>)> {
        let froms: Vec<Option<&ObjectId>> = match bases.is_empty() {
            true => vec![None],
            false => bases.iter().map(Some).collect(),
        };
        let mut paths = BTreeSet::new();
        for from in &froms {
            for to in [head, source] {
                let (found, _) = self.link_diff(*from, to, usize::MAX).await?;
                paths.extend(found.into_iter().map(|c| c.path));
            }
        }
        let link = |v: Option<(ObjectId, FileMode)>| {
            v.and_then(|(id, mode)| (mode == FileMode::Gitlink).then_some(id))
        };
        let (mut out, mut held) = (Vec::new(), Vec::new());
        for path in paths {
            let ours = self.entry_at(head, path.as_str()).await?;
            let theirs = self.entry_at(source, path.as_str()).await?;
            if ours == theirs || (link(ours).is_none() && link(theirs).is_none()) {
                held.extend(link(ours).map(|_| path));
                continue;
            }
            let mut split = Vec::new();
            for from in &froms {
                split.push(match from {
                    Some(c) => self.entry_at(c, path.as_str()).await?,
                    None => None,
                });
            }
            let agreed = split.windows(2).all(|w| w.first() == w.last());
            let base = split.first().copied().flatten();
            if agreed && theirs == base {
                held.extend(link(ours).map(|_| path));
                continue;
            }
            let conflict = !(agreed && ours == base);
            if !conflict && link(theirs).is_some() {
                held.push(path.clone());
            }
            out.push(LinkChange {
                path,
                old: link(ours),
                new: link(theirs),
                conflict,
            });
        }
        Ok((out, held))
    }

    /// The policy a merge into `target` is decided under: the default branch's current one, or for another branch the
    /// later of the target's and the source's effective policies.
    pub(super) async fn merge_rules(
        &self,
        target: &Branch,
        source: &ObjectId,
    ) -> Result<Arc<Rules>> {
        if target.default {
            return Ok(self.current_policy().await?.0);
        }
        let ours = match &target.head {
            Some(head) => self.policy_revision_at(head).await?,
            None => None,
        };
        let theirs = self.policy_revision_at(source).await?;
        let mut newest: Option<(super::PolicyCommit, Revision)> = None;
        for rev in ours.into_iter().chain(theirs) {
            let made = self.policy_commit(rev.commit).await?;
            if newest.as_ref().is_none_or(|(n, _)| made > *n) {
                newest = Some((made, rev));
            }
        }
        match newest.map(|(_, rev)| rev) {
            Some(rev) => self.rules_of(&rev).await,
            None => self.unfiled_rules().await,
        }
    }

    /// The tree the merge of `a` and `b` is made against: their merge base, or a virtual one when they have several.
    fn base_tree<'a>(&'a self, a: ObjectId, b: ObjectId, depth: u8) -> Boxed<'a, BaseTree> {
        Box::pin(async move {
            let bases = self.meta.merge_bases(&self.repo, &a, &b).await?;
            let Some((first, rest)) = bases.split_first() else {
                return Ok(BaseTree {
                    tree: Tree::new(),
                    bases,
                    virtual_base: false,
                });
            };
            let mut tree = self.entry_tree(first).await?;
            for next in rest {
                let inner = if depth < MAX_BASE_DEPTH {
                    self.base_tree(*first, *next, depth + 1).await?.tree
                } else {
                    Tree::new()
                };
                let other = self.entry_tree(next).await?;
                tree = self.merge_virtual(&inner, tree, other).await?;
            }
            let virtual_base = !rest.is_empty();
            Ok(BaseTree {
                tree,
                bases,
                virtual_base,
            })
        })
    }

    async fn entry_tree(&self, commit: &ObjectId) -> Result<Tree> {
        let files = self.files_of(commit).await?;
        Ok(files
            .into_iter()
            .map(|(path, f)| (path, entry_of(&f)))
            .collect())
    }

    /// Merges two base trees into one that is never committed; what cannot merge keeps the conflict markers.
    async fn merge_virtual(&self, base: &Tree, ours: Tree, theirs: Tree) -> Result<Tree> {
        let paths: BTreeSet<RepoPath> = ours.keys().chain(theirs.keys()).cloned().collect();
        let mut out = Tree::new();
        for path in paths {
            let (b, o, t) = (base.get(&path), ours.get(&path), theirs.get(&path));
            let (bv, ov, tv) = (
                b.map(|e| e.version(self.algorithm())).transpose()?,
                o.map(|e| e.version(self.algorithm())).transpose()?,
                t.map(|e| e.version(self.algorithm())).transpose()?,
            );
            let entry = match decide(bv.as_ref(), ov.as_ref(), tv.as_ref()) {
                Decision::Conflict(_) => o.or(t).cloned(),
                Decision::Remove => None,
                Decision::Take { content, mode } => {
                    let side = |p: Pick| if p == Pick::Theirs { t.or(o) } else { o.or(t) };
                    let file_mode = side(mode).map(|e| e.file_mode);
                    match (content, o, t, file_mode) {
                        (Pick::Merge, Some(o), Some(t), Some(file_mode)) => {
                            let merged = match self.merge_contents(b, o, t).await? {
                                Merged::Clean(bytes)
                                | Merged::Conflict {
                                    markers: Some(bytes),
                                    ..
                                } => Content::Bytes(bytes),
                                Merged::Conflict { markers: None, .. } => o.content.clone(),
                            };
                            Some(Entry {
                                revision: None,
                                content: merged,
                                file_mode,
                            })
                        }
                        (_, _, _, file_mode) => side(content).cloned().map(|mut e| {
                            if file_mode.is_some_and(|m| m != e.file_mode) {
                                e.revision = None;
                                e.file_mode = file_mode.unwrap_or(e.file_mode);
                            }
                            e
                        }),
                    }
                }
            };
            if let Some(entry) = entry {
                out.insert(path, entry);
            }
        }
        Ok(out)
    }

    async fn content_size(&self, content: &Content) -> Result<u64> {
        match content {
            Content::Bytes(b) => Ok(b.len() as u64),
            Content::Blob(id) => self
                .objects
                .size(id)
                .await?
                .ok_or_else(|| PynError::ObjectMissing(id.to_string())),
        }
    }

    async fn load(&self, content: &Content) -> Result<Vec<u8>> {
        match content {
            Content::Bytes(b) => Ok(b.clone()),
            Content::Blob(id) => self
                .objects
                .get_limited(id, MAX_TEXT_MERGE)
                .await?
                .ok_or_else(|| PynError::ObjectMissing(id.to_string())),
        }
    }

    /// Merges two versions of a file line by line against their base; a file that is too large or binary is a conflict.
    async fn merge_contents(
        &self,
        base: Option<&Entry>,
        ours: &Entry,
        theirs: &Entry,
    ) -> Result<Merged> {
        let sizes = [
            Some(self.content_size(&ours.content).await?),
            Some(self.content_size(&theirs.content).await?),
            match base {
                Some(b) => Some(self.content_size(&b.content).await?),
                None => None,
            },
        ];
        if sizes.iter().flatten().any(|s| *s > MAX_TEXT_MERGE) {
            return Ok(Merged::Conflict {
                kind: ConflictKind::Binary,
                markers: None,
            });
        }
        let base_bytes = match base {
            Some(b) => self.load(&b.content).await?,
            None => Vec::new(),
        };
        let (our_bytes, their_bytes) = (
            self.load(&ours.content).await?,
            self.load(&theirs.content).await?,
        );
        let permit = self
            .merge_slots
            .acquire()
            .await
            .map_err(|e| PynError::Storage(e.to_string()))?;
        let has_base = base.is_some();
        let merged = tokio::task::spawn_blocking(move || {
            merge_bytes(&base_bytes, &our_bytes, &their_bytes, has_base)
        })
        .await
        .map_err(|e| PynError::Storage(e.to_string()));
        drop(permit);
        merged
    }

    async fn shared_verdict(
        &self,
        base: Option<&Entry>,
        ours: Option<&FileAt>,
        theirs: Option<&FileAt>,
        removed_by_theirs: Option<&FileAt>,
    ) -> Result<Verdict> {
        let bv = base.map(|e| e.version(self.algorithm())).transpose()?;
        let (ov, tv) = (ours.map(FileAt::version), theirs.map(FileAt::version));
        let (content, mode) = match decide(bv.as_ref(), ov.as_ref(), tv.as_ref()) {
            Decision::Conflict(kind) => return Ok(Verdict::Conflict(kind)),
            Decision::Remove => {
                return Ok(match (ours, removed_by_theirs) {
                    (None, _) => Verdict::Keep,
                    (Some(_), Some(r)) => Verdict::Point(Box::new(r.clone())),
                    (Some(_), None) => Verdict::Conflict(ConflictKind::DeleteModify),
                });
            }
            Decision::Take { content, mode } => (content, mode),
        };
        let file_mode = match (mode, ours, theirs) {
            (Pick::Theirs, _, Some(t)) => t.file_mode,
            (_, Some(o), _) => o.file_mode,
            (_, None, Some(t)) => t.file_mode,
            (_, None, None) => FileMode::Regular,
        };
        let merged = match (content, ours, theirs) {
            (Pick::Merge, Some(o), Some(t)) => {
                match self
                    .merge_contents(base, &entry_of(o), &entry_of(t))
                    .await?
                {
                    Merged::Clean(bytes) => Content::Bytes(bytes),
                    Merged::Conflict { kind, .. } => return Ok(Verdict::Conflict(kind)),
                }
            }
            (Pick::Theirs, _, Some(t)) => Content::Blob(t.content),
            (_, Some(o), _) => Content::Blob(o.content),
            (_, None, Some(t)) => Content::Blob(t.content),
            (_, None, None) => return Ok(Verdict::Keep),
        };
        settle(self.algorithm(), ours, theirs, merged, file_mode)
    }

    /// The bases of a merge of `a` and `b`, as `base_tree` folds them.
    pub(super) fn base_plan<'a>(
        &'a self,
        pending: &'a Pending,
        a: ObjectId,
        b: ObjectId,
        depth: u8,
    ) -> Boxed<'a, BasePlan> {
        Box::pin(async move {
            let mut bases = self.merge_bases_in(pending, &a, &b).await?;
            bases.sort_by_key(ObjectId::to_hex);
            let Some((first, rest)) = bases.split_first() else {
                return Ok(BasePlan::Empty);
            };
            let mut plan = BasePlan::Commit(*first);
            for next in rest {
                let inner = if depth < MAX_BASE_DEPTH {
                    self.base_plan(pending, *first, *next, depth + 1).await?
                } else {
                    BasePlan::Empty
                };
                plan = BasePlan::Virtual {
                    left: Box::new(plan),
                    right: *next,
                    inner: Box::new(inner),
                };
            }
            Ok(plan)
        })
    }

    /// The version of each of the exclusive `paths` at the base `plan` gives.
    pub(super) async fn exclusive_bases(
        &self,
        pending: &Pending,
        plan: &BasePlan,
        paths: &[RepoPath],
    ) -> Result<HashMap<RepoPath, BaseVersion>> {
        let mut held = HashMap::new();
        if !paths.is_empty() {
            for commit in plan.commits() {
                held.insert(commit, self.files_in(pending, &commit, paths).await?);
            }
        }
        Ok(paths
            .iter()
            .map(|path| {
                let at = |c: &ObjectId| held.get(c)?.get(path).map(FileAt::version);
                (path.clone(), base_version(plan, &at))
            })
            .collect())
    }

    /// An exclusive path takes the side that changed it from the base; `settle_exclusive` names the conversions.
    async fn exclusive_verdict(
        &self,
        ours: Option<&FileAt>,
        theirs: Option<&FileAt>,
        base: BaseVersion,
        known: &Known,
        on_default: bool,
    ) -> Result<(Verdict, Line)> {
        let mut line = Line {
            ours: ours.and_then(FileAt::line).cloned(),
            ..Line::default()
        };
        let (o, t) = match (ours, theirs) {
            (_, None) => {
                line.merged.clone_from(&line.ours);
                return Ok((Verdict::Keep, line));
            }
            (None, Some(t)) => {
                line.merged = t.line().cloned();
                return Ok((Verdict::Point(Box::new(t.clone())), line));
            }
            (Some(o), Some(t)) => (o, t),
        };
        if o.same(t) {
            line.merged = higher(o.line(), t.line()).cloned();
            let adopts = o.number().is_none() && t.number().is_some();
            return Ok(match adopts {
                true => (Verdict::Point(Box::new(t.clone())), line),
                false => (Verdict::Keep, line),
            });
        }
        let has = |set: &HashSet<ObjectId>, f: &FileAt| f.made.is_some_and(|c| set.contains(&c));
        let theirs_known = has(&known.theirs, t);
        let held_ours = Held {
            shared: o.shared(),
            known: has(&known.ours, o),
            foreign: false,
        };
        let held_theirs = Held {
            shared: t.shared(),
            known: theirs_known,
            foreign: on_default && t.shared() && !theirs_known,
        };
        // Which is newer only decides between versions each side knows.
        let ours_newer = (held_ours.shared || held_theirs.shared)
            && held_ours.known
            && held_theirs.known
            && self.newer(&Pending::default(), o, t).await?;
        let conflict = if o.deleted != t.deleted {
            ConflictKind::DeleteModify
        } else {
            ConflictKind::Binary
        };
        let verdict = match settle_exclusive(held_ours, held_theirs, ours_newer) {
            Settled::Ours => Verdict::Keep,
            Settled::Theirs => Verdict::Point(Box::new(t.clone())),
            Settled::Conversion => Verdict::Conflict(ConflictKind::ExclusiveConversion),
            Settled::Line => match (o.line(), t.line()) {
                (Some(from), Some(to)) => {
                    let version = |f: &FileAt| (!f.deleted).then(|| f.version());
                    match pick_exclusive(base, version(o), version(t)) {
                        ExclusivePick::Equal | ExclusivePick::Ours => Verdict::Keep,
                        ExclusivePick::Theirs => {
                            line.unfollowed = !self.descends(&Pending::default(), to, from).await?;
                            Verdict::Point(Box::new(t.clone()))
                        }
                        ExclusivePick::Conflict => Verdict::Conflict(conflict),
                    }
                }
                _ => Verdict::Conflict(conflict),
            },
        };
        line.merged = match &verdict {
            Verdict::Keep => line.ours.clone(),
            Verdict::Point(f) => f.line().cloned(),
            _ => None,
        };
        Ok((verdict, line))
    }

    /// Whether `rev` is `ancestor` or follows it: through the recorded bases, or because the commit that made `rev`
    /// has the one that made `ancestor` in its history (a merge's revision follows both sides).
    pub(super) async fn descends(
        &self,
        pending: &Pending,
        rev: &Revision,
        ancestor: &Revision,
    ) -> Result<bool> {
        let mut at = rev.clone();
        while let Some(base) = at.base {
            if base == ancestor.id {
                return Ok(true);
            }
            if base < ancestor.id {
                break;
            }
            match self.revision_in(pending, &at.path, base).await? {
                Some(next) => at = next,
                None => break,
            }
        }
        Ok(rev.id > ancestor.id
            && self
                .is_ancestor_in(pending, &ancestor.commit, &rev.commit)
                .await?)
    }

    /// Whether `file` is a shared version the history ending at `other` does not contain.
    async fn is_diverged(&self, file: &FileAt, other: &ObjectId) -> Result<bool> {
        Ok(match file.made {
            Some(made) if file.shared() => !self.meta.is_ancestor(&self.repo, &made, other).await?,
            _ => false,
        })
    }

    /// The newest revision of `line` that converted the path: exclusive after a shared one, or made by a conversion.
    async fn conversion_in(&self, line: &[Revision]) -> Result<Option<Revision>> {
        for (n, rev) in line.iter().enumerate().rev() {
            if rev.mode != Some(Mode::Exclusive) {
                continue;
            }
            let after_shared = n
                .checked_sub(1)
                .and_then(|p| line.get(p))
                .is_some_and(|p| p.mode == Some(Mode::Shared));
            let commit = self.meta.get_commit(&self.repo, &rev.commit).await?;
            if after_shared || commit.is_some_and(|c| is_conversion(&c.message)) {
                return Ok(Some(rev.clone()));
            }
        }
        Ok(None)
    }

    /// What a conversion conflict met: the conversion revision on the side that holds it, and the diverged version.
    async fn conversion_note(&self, plan: &Plan, p: &PathPlan) -> Result<Option<ConversionNote>> {
        let (Some(o), Some(t), Some(head)) = (&p.ours, &p.theirs, plan.target.head) else {
            return Ok(None);
        };
        let (diverged, other_head) = if self.is_diverged(o, &plan.source).await? {
            (o, plan.source)
        } else {
            (t, head)
        };
        let line = self
            .meta
            .history(&self.repo, &p.path, Some(&other_head))
            .await?;
        let Some(conv) = self.conversion_in(&line).await? else {
            return Ok(None);
        };
        let policy = RepoPath::new(POLICY_PATH)?;
        let policy = self
            .meta
            .revision_at(&self.repo, &conv.commit, &policy)
            .await?
            .map(|r| r.id);
        let Some(diverged_commit) = diverged.made else {
            return Ok(None);
        };
        let (diverged_by, diverged_at) = self.made_by(diverged).await?;
        Ok(Some(ConversionNote {
            revision: conv.id,
            policy,
            by: conv.author,
            at: conv.created_at,
            diverged: diverged.number(),
            diverged_commit,
            diverged_by,
            diverged_at,
        }))
    }

    /// Applies the person's resolutions to the plan, each to a path the merge touches.
    async fn resolve(&self, plan: &mut Plan, resolutions: &[Resolution]) -> Result<()> {
        let mut by_path: BTreeMap<&RepoPath, &Resolution> = BTreeMap::new();
        for r in resolutions {
            if by_path.insert(&r.path, r).is_some() {
                return Err(PynError::InvalidRequest(format!(
                    "{} is resolved twice",
                    r.path
                )));
            }
            if !plan.paths.iter().any(|p| p.path == r.path) {
                return Err(PynError::InvalidRequest(format!(
                    "{} is not part of this merge",
                    r.path
                )));
            }
        }
        for p in &mut plan.paths {
            let Some(r) = by_path.get(&p.path) else {
                continue;
            };
            super::check_file_mode(&r.path, r.file_mode)?;
            self.referenced_size(&r.content).await?;
            // Choosing what the target keeps leaves its revision.
            if p.mode == Mode::Exclusive
                && matches!(p.verdict, Verdict::Keep)
                && p.ours.as_ref().is_some_and(|o| {
                    !o.deleted && o.content == r.content && o.file_mode == r.file_mode
                })
            {
                continue;
            }
            let content = Content::Blob(r.content);
            let settled = settle(
                self.algorithm(),
                p.ours.as_ref(),
                p.theirs.as_ref(),
                content.clone(),
                r.file_mode,
            )?;
            let kept = match &settled {
                Verdict::Keep => p.ours.as_ref(),
                Verdict::Point(f) => Some(&**f),
                _ => None,
            };
            // Keeping or pointing at a version without a number would leave the conflict to return.
            let write = match p.verdict {
                Verdict::Conflict(ConflictKind::Binary | ConflictKind::DeleteModify) => true,
                Verdict::Conflict(_) => kept.is_some_and(|f| f.number().is_none()),
                _ => false,
            };
            let kept_by_merge = matches!(p.verdict, Verdict::Keep);
            p.verdict = if p.mode == Mode::Exclusive && write {
                Verdict::Write(content, r.file_mode)
            } else {
                settled
            };
            // Replacing what the merge would have kept is a take, which the target's line may not lead to.
            if p.mode == Mode::Exclusive
                && kept_by_merge
                && let Verdict::Point(f) = &p.verdict
            {
                p.line.unfollowed = match (p.line.ours.as_ref(), f.line()) {
                    (Some(from), Some(to)) => !self.descends(&Pending::default(), to, from).await?,
                    _ => true,
                };
            }
            p.line.merged = match &p.verdict {
                Verdict::Keep => p.line.ours.clone(),
                Verdict::Point(f) => f.line().cloned(),
                _ => None,
            };
        }
        Ok(())
    }

    async fn inputs(&self, p: &PathPlan) -> Result<Inputs> {
        let mut inputs = Inputs {
            base: None,
            ours: p.ours.as_ref().map(side_of),
            theirs: p.theirs.as_ref().map(side_of),
            base_inline: None,
        };
        if let Some(b) = &p.base {
            inputs.base = Some(Side {
                revision: b.revision.as_ref().map(|r| r.id),
                content: b.content.id(self.algorithm())?,
                file_mode: b.file_mode,
            });
            if matches!(b.content, Content::Bytes(_))
                && self.content_size(&b.content).await? <= MAX_TEXT_MERGE
            {
                inputs.base_inline = Some(self.load(&b.content).await?);
            }
        }
        Ok(inputs)
    }

    /// The report of a plan: what changes in the target and what conflicts. `commit` is what was written, if anything.
    async fn report(&self, plan: &Plan, commit: Option<ObjectId>) -> Result<MergeReport> {
        let mut changes = Vec::new();
        let mut removed = Vec::new();
        let mut conflicts = Vec::new();
        let mut submodules: Vec<LinkChange> = plan.links.clone();
        if plan.outcome == MergeOutcome::FastForward {
            (submodules, _) = self
                .link_diff(plan.target.head.as_ref(), &plan.source, usize::MAX)
                .await?;
            let mut ours = match &plan.target.head {
                Some(head) => self.files_of(head).await?,
                None => BTreeMap::new(),
            };
            for (path, t) in self.files_of(&plan.source).await? {
                if ours.remove(&path).is_some_and(|o| o.same(&t)) {
                    continue;
                }
                changes.push(Change {
                    mode: plan.rules.mode_for(&path),
                    path,
                    content: t.content,
                    file_mode: t.file_mode,
                    revision: t.number(),
                    inputs: None,
                });
            }
            removed.extend(ours.into_keys());
        }
        for p in &plan.paths {
            let (content, file_mode, holder) = match &p.verdict {
                Verdict::Keep => continue,
                Verdict::Conflict(kind) => {
                    let conversion = if *kind == ConflictKind::ExclusiveConversion {
                        self.conversion_note(plan, p).await?
                    } else {
                        None
                    };
                    conflicts.push(Conflict {
                        path: p.path.clone(),
                        mode: p.mode,
                        kind: *kind,
                        inputs: self.inputs(p).await?,
                        conversion,
                    });
                    continue;
                }
                Verdict::Point(r) if r.deleted => {
                    if p.ours.is_some() {
                        removed.push(p.path.clone());
                    }
                    continue;
                }
                Verdict::Point(r) => (r.content, r.file_mode, r.number()),
                Verdict::Write(c, fm) => (c.id(self.algorithm())?, *fm, None),
            };
            let same_as_ours = p
                .ours
                .as_ref()
                .is_some_and(|o| o.content == content && o.file_mode == file_mode);
            if same_as_ours {
                continue;
            }
            let taken = [p.theirs.as_ref(), p.ours.as_ref()]
                .into_iter()
                .flatten()
                .find(|r| r.content == content && r.file_mode == file_mode);
            let revision = holder.or_else(|| taken.and_then(FileAt::number));
            // A side's version taken whole has nothing to merge, with a number or without.
            let inputs = if revision.is_none() && taken.is_none() {
                Some(self.inputs(p).await?)
            } else {
                None
            };
            changes.push(Change {
                path: p.path.clone(),
                mode: p.mode,
                content,
                file_mode,
                revision,
                inputs,
            });
        }
        Ok(MergeReport {
            target: plan.target.name.clone(),
            target_head: plan.target.head,
            source: plan.source,
            bases: plan.bases.clone(),
            virtual_base: plan.virtual_base,
            outcome: plan.outcome,
            changes,
            removed,
            conflicts,
            submodules,
            commit,
            stranded: Vec::new(),
        })
    }

    /// Checks a policy file arriving on the default branch: the merger may edit policy and the file must parse.
    async fn check_arriving_policy(
        &self,
        who: &Principal,
        target: &Branch,
        content: &ObjectId,
    ) -> Result<()> {
        if target.default {
            self.check_new_policy(who, content).await?;
        }
        Ok(())
    }

    /// Refuses a merge that takes the policy file off the default branch.
    fn check_policy_kept(target: &Branch, label: &str, removed: bool) -> Result<()> {
        if target.default && removed {
            return Err(PynError::InvalidRequest(format!(
                "merging {label} removes {POLICY_PATH}; the policy file cannot be deleted"
            )));
        }
        Ok(())
    }

    /// Applies the policy at `commit` if it is newer than the one in force, converting paths as a policy commit does.
    async fn apply_arrived_policy(
        &self,
        who: &Principal,
        commit: &ObjectId,
    ) -> Result<Vec<StrandedVersion>> {
        if self.policy_file_at(commit).await?.is_none() {
            return Ok(Vec::new());
        }
        Ok(self.apply_pending_policy(who).await?.0)
    }

    /// The paths a fast-forward of the plan's target leaves present, those it removes, and each exclusive one it moves
    /// as `(replaced, arriving)`.
    async fn fast_forward_paths(&self, plan: &Plan) -> Result<FastForwardPaths> {
        let head = plan.target.head;
        let mut moved = Vec::new();
        match self.fast_forward_candidates(plan).await? {
            Some(mut candidates) => {
                let (changed, _) = self
                    .tree_diff(head.as_ref(), &plan.source, usize::MAX)
                    .await?;
                candidates.extend(changed.into_iter().map(|d| d.path));
                let paths: Vec<RepoPath> = candidates.into_iter().collect();
                let mut ours = match &head {
                    Some(h) => self.file_states(h, &paths).await?,
                    None => HashMap::new(),
                };
                let mut theirs = self.file_states(&plan.source, &paths).await?;
                for path in paths {
                    let (o, t) = (ours.remove(&path), theirs.remove(&path));
                    moved.push((path, o, t));
                }
            }
            None => {
                let mut ours = match &head {
                    Some(head) => self.files_of(head).await?,
                    None => BTreeMap::new(),
                };
                let mut theirs = self.files_of(&plan.source).await?;
                let paths: BTreeSet<RepoPath> = ours.keys().chain(theirs.keys()).cloned().collect();
                for path in paths {
                    let (o, mut t) = (ours.remove(&path), theirs.remove(&path));
                    if o.is_some() && t.is_none() && plan.rules.mode_for(&path) == Mode::Exclusive {
                        t = self.file_state(&plan.source, &path).await?;
                    }
                    moved.push((path, o, t));
                }
            }
        }
        let (mut present, mut removed, mut exclusive) = (Vec::new(), Vec::new(), Vec::new());
        for (path, o, mut t) in moved {
            // Equal exclusive versions under two numbers are not moved, so no lock is asked for one.
            let numbers_alone =
                plan.rules.mode_for(&path) == Mode::Exclusive && path.as_str() != POLICY_PATH;
            let same = match (&o, &t) {
                (None, None) => true,
                (Some(o), Some(t)) => {
                    let (a, b) = (o.number(), t.number());
                    o.same(t) && (a == b || numbers_alone && a.is_some() && b.is_some())
                }
                _ => false,
            };
            if same {
                continue;
            }
            // A removal no revision records was made while the path was shared.
            if t.is_none()
                && let Some(o) = o.as_ref().filter(|o| !o.deleted)
            {
                t = Some(FileAt::removal(
                    path.clone(),
                    (o.content, o.file_mode),
                    None,
                ));
            }
            if t.as_ref().is_some_and(|r| !r.deleted) {
                present.push(path.clone());
            } else {
                removed.push(path.clone());
            }
            if plan.rules.mode_for(&path) == Mode::Exclusive {
                exclusive.push((o, t));
            }
        }
        Ok((present, removed, exclusive))
    }

    /// The paths the commits from the target's head to the source point anew, walking the source's first parents; `None`
    /// when the head is not on that walk within `FAST_FORWARD_WALK` commits or they touch too many paths to look up.
    async fn fast_forward_candidates(&self, plan: &Plan) -> Result<Option<BTreeSet<RepoPath>>> {
        let Some(head) = plan.target.head else {
            return Ok(None);
        };
        let mut candidates = BTreeSet::new();
        let mut at = plan.source;
        for _ in 0..FAST_FORWARD_WALK {
            if at == head {
                return Ok(Some(candidates));
            }
            for rev in self.meta.commit_pointers(&self.repo, &at).await? {
                candidates.insert(rev.path);
            }
            if candidates.len() > FAST_FORWARD_PATHS {
                return Ok(None);
            }
            match self.meta.get_commit(&self.repo, &at).await? {
                Some(c) => match c.parents.first() {
                    Some(parent) => at = *parent,
                    None => return Ok(None),
                },
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    async fn write_fast_forward(
        &self,
        who: &Principal,
        plan: &Plan,
        label: &str,
        via: Via<'_>,
    ) -> Result<MergeReport> {
        let target = &plan.target;
        if target.default {
            let policy = RepoPath::new(POLICY_PATH)?;
            let arriving = self
                .meta
                .revision_at(&self.repo, &plan.source, &policy)
                .await?;
            let current = match &target.head {
                Some(h) => self.policy_file_at(h).await?,
                None => None,
            };
            match arriving {
                Some(rev) if rev.deleted => {
                    Self::check_policy_kept(target, label, current.is_some())?;
                }
                Some(rev) if current.is_none_or(|c| c.id != rev.id) => {
                    self.check_arriving_policy(who, target, &rev.content)
                        .await?;
                }
                _ => {}
            }
        }
        let (present, removed, mut moves) = self.fast_forward_paths(plan).await?;
        let (links, _) = self
            .link_diff(target.head.as_ref(), &plan.source, usize::MAX)
            .await?;
        let exclusive = moves
            .iter()
            .filter_map(|(o, t)| t.as_ref().or(o.as_ref()).map(|r| r.path.clone()))
            .collect();
        if let Some(head) = &target.head {
            let none = Pending::default();
            let numbered = |f: &&mut FileAt| f.revision.is_some();
            let replaced = moves
                .iter_mut()
                .filter_map(|m| m.0.as_mut())
                .filter(numbered);
            self.fill_lines(&none, head, replaced).await?;
            let arriving = moves
                .iter_mut()
                .filter_map(|m| m.1.as_mut())
                .filter(numbered);
            self.fill_lines(&none, &plan.source, arriving).await?;
            let tip = (head, std::slice::from_ref(head));
            self.require_readd_locks(who, &none, tip, &moves).await?;
            if target.default {
                self.require_replacement_locks(who, &none, head, &moves)
                    .await?;
            }
        }
        let guard = self
            .admit(
                who,
                via.admission(&target.name, present, removed, exclusive)
                    .linking(links.iter().map(|l| (l.path.clone(), l.new.is_some()))),
            )
            .await?;
        let events = self.lock_events(Some(who.into()), None).await;
        self.meta
            .fast_forward_branch(
                &self.repo,
                &target.name,
                target.head.as_ref(),
                &plan.source,
                self.clock.now(),
                &guard,
                events.as_deref(),
            )
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::BranchMerged,
            format!(
                "{label} into {} (fast-forward to {})",
                target.name, plan.source
            ),
        )
        .await?;
        let stranded = if target.default {
            self.apply_arrived_policy(who, &plan.source).await?
        } else {
            Vec::new()
        };
        let mut report = self.report(plan, Some(plan.source)).await?;
        report.stranded = stranded;
        Ok(report)
    }

    /// Refuses line rows naming a revision the merge's history does not hold.
    pub(super) async fn check_lines(
        &self,
        pending: &Pending,
        lines: &[Revision],
        parents: &[ObjectId],
    ) -> Result<()> {
        let made: HashSet<ObjectId> = lines.iter().map(|r| r.commit).collect();
        if made.is_empty() {
            return Ok(());
        }
        let found = self.ancestors_in(pending, &made, parents).await?;
        match lines.iter().find(|r| !found.contains(&r.commit)) {
            None => Ok(()),
            Some(r) => Err(PynError::HistoryCorrupt(format!(
                "{}@r{} is not in the history of the merge",
                r.path, r.id
            ))),
        }
    }

    /// The new revision a merge writes for a path, on top of the pointer the branch has.
    async fn merge_item(
        &self,
        who: &Principal,
        p: &PathPlan,
        (content, file_mode, deleted): (ObjectId, FileMode, bool),
        (message, now): (&Arc<str>, chrono::DateTime<chrono::Utc>),
        (head, lock_holder): (Option<RevisionId>, Option<Claimant>),
    ) -> Result<ChangesetItem> {
        let size = self
            .objects
            .size(&content)
            .await?
            .ok_or_else(|| PynError::ObjectMissing(content.to_string()))?;
        Ok(ChangesetItem {
            revision: NewRevision {
                path: p.path.clone(),
                content,
                file_mode,
                author: who.user.clone(),
                person: who.person(),
                message: message.clone(),
                created_at: now,
                restored_from: None,
                mode: p.mode,
                deleted,
                size,
                changeset: None,
                from_client: false,
                pieces: self.objects.pieces_of(&content).await?,
            },
            expected_head: head.into(),
            lock_holder,
        })
    }

    async fn write_merge(
        &self,
        who: &Principal,
        plan: &Plan,
        label: &str,
        message: String,
        via: Via<'_>,
    ) -> Result<MergeReport> {
        let target = &plan.target;
        let head = target
            .head
            .ok_or_else(|| PynError::InvalidRequest("the target has no commits".into()))?;
        let now = self.clock.now();
        let detail = brief(&message);
        let shared: Arc<str> = message.as_str().into();
        let paths: Vec<RepoPath> = plan.paths.iter().map(|p| p.path.clone()).collect();
        // The branch's pointers, which a new revision replaces; a file a shared write left may not match its own.
        let pointers: HashMap<RepoPath, _> = self
            .meta
            .revisions_at(&self.repo, &head, &paths)
            .await?
            .into_iter()
            .map(|r| (r.path.clone(), r.id))
            .collect();
        let mut adopted = Vec::new();
        let mut taken = Vec::new();
        let mut items = Vec::new();
        let mut lines = Vec::new();
        let mut policy_content = None;
        for p in &plan.paths {
            let is_policy = p.path.as_str() == POLICY_PATH;
            let (mut written, made) = (None, items.len() + taken.len());
            match &p.verdict {
                Verdict::Keep | Verdict::Conflict(_) => {}
                Verdict::Point(r) => {
                    if is_policy && r.deleted {
                        Self::check_policy_kept(target, label, p.ours.is_some())?;
                    } else if is_policy {
                        policy_content = Some(r.content);
                    }
                    // Nothing to take from a removal of what the target does not have.
                    if r.deleted && r.revision.is_none() && p.ours.is_none() {
                        continue;
                    }
                    match &r.revision {
                        // A pointer the branch already has is not written again.
                        Some(rev) if pointers.get(&p.path) == Some(&rev.id) => {}
                        Some(rev) => {
                            written = Some(rev);
                            adopted.push(rev.clone());
                        }
                        // An exclusive path keeps a number for what arrives; the lock rules judge it as adopted.
                        None if p.mode == Mode::Exclusive
                            && !p.ours.as_ref().is_some_and(|o| o.same(r)) =>
                        {
                            items.push(
                                self.merge_item(
                                    who,
                                    p,
                                    (r.content, r.file_mode, r.deleted),
                                    (&shared, now),
                                    (pointers.get(&p.path).copied(), None),
                                )
                                .await?,
                            );
                        }
                        None => taken.push(r.change()),
                    }
                }
                Verdict::Write(content, file_mode) => {
                    let blob = match content {
                        Content::Blob(id) => *id,
                        Content::Bytes(bytes) => self.objects.put(bytes.clone()).await?,
                    };
                    if is_policy {
                        policy_content = Some(blob);
                    }
                    let lock_holder = (p.mode == Mode::Exclusive).then(|| who.claimant());
                    items.push(
                        self.merge_item(
                            who,
                            p,
                            (blob, *file_mode, false),
                            (&shared, now),
                            (pointers.get(&p.path).copied(), lock_holder),
                        )
                        .await?,
                    );
                }
            }
            if p.mode == Mode::Exclusive && made == items.len() + taken.len() {
                let merged = p.line.merged.as_ref();
                lines.extend(line_row(merged, written, p.line.ours.as_ref()));
            }
        }
        self.check_lines(&Pending::default(), &lines, &[head, plan.source])
            .await?;
        for p in &plan.paths {
            if p.line.unfollowed && matches!(p.verdict, Verdict::Point(_)) {
                self.require_lock_on_any(who, &p.path, &[]).await?;
            }
        }
        if let Some(content) = &policy_content {
            self.check_arriving_policy(who, target, content).await?;
        }
        let moves: Vec<_> = plan
            .paths
            .iter()
            .filter(|p| p.mode == Mode::Exclusive)
            .filter_map(|p| match &p.verdict {
                Verdict::Point(r) => Some((p.ours.clone(), Some((**r).clone()))),
                _ => None,
            })
            .collect();
        let tip = (&head, std::slice::from_ref(&head));
        self.require_readd_locks(who, &Pending::default(), tip, &moves)
            .await?;
        if target.default {
            self.require_replacement_locks(who, &Pending::default(), &head, &moves)
                .await?;
        }
        let moved = plan
            .paths
            .iter()
            .filter(|p| matches!(p.verdict, Verdict::Point(_) | Verdict::Write(..)));
        let gone = |p: &&PathPlan| matches!(&p.verdict, Verdict::Point(r) if r.deleted);
        let present = moved
            .clone()
            .filter(|p| !gone(p))
            .map(|p| p.path.clone())
            .collect();
        let removed = moved.clone().filter(gone).map(|p| p.path.clone()).collect();
        let exclusive = moved
            .filter(|p| p.mode == Mode::Exclusive)
            .map(|p| p.path.clone())
            .collect();
        let links: Vec<TreeChange> = plan.links.iter().filter_map(link_change).collect();
        let admission = via.admission(&target.name, present, removed, exclusive);
        let linked = links.iter().map(|c| (c.path.clone(), !c.removed));
        let guard = self.admit(who, admission.linking(linked)).await?;
        let cap = self.storage_cap().await?;
        let events = self.lock_events(Some(who.into()), None).await;
        let written = self
            .limit_result(
                self.meta
                    .commit_merge_on(
                        &self.repo,
                        &target.name,
                        MergeWrite {
                            expected_head: head,
                            other: plan.source,
                            adopted,
                            lines,
                            taken,
                            links,
                            items,
                            author: who.person(),
                            message,
                        },
                        now,
                        cap,
                        &guard,
                        events.as_deref(),
                    )
                    .await,
            )
            .await?;
        self.record_repo(
            who.into(),
            AuditAction::BranchMerged,
            format!("{label} into {} at {}", target.name, written.commit),
        )
        .await?;
        for rev in &written.revisions {
            self.record(
                who.into(),
                AuditAction::Checkin,
                &rev.path,
                rev.labelled(format!("{detail} (merge {})", written.commit)),
            )
            .await?;
        }
        let stranded = if target.default {
            self.apply_arrived_policy(who, &written.commit).await?
        } else {
            Vec::new()
        };
        let mut report = self.report(plan, Some(written.commit)).await?;
        report.stranded = stranded;
        Ok(report)
    }
}
