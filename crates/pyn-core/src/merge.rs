//! Merging two commits (docs/concepts/merging.md): the data types and the per-path decisions, with no I/O.

use pyn_object::{Algorithm, FileMode, Kind, ObjectId, hash_object};

use crate::commit_record::TreeChange;
use crate::error::{PynError, Result};
use crate::rules::Mode;
use crate::stranded::{ConversionNote, StrandedVersion};
use crate::types::ChangesetItem;
use crate::types::{LinkChange, Person, RepoPath, Revision, RevisionId};

/// Files larger than this are never merged as text: changed on both sides, they are a whole-file conflict.
pub const MAX_TEXT_MERGE: u64 = 8 * 1024 * 1024;

/// A text merge whose `pyn_merge::merge_cost` is above this is a whole-file conflict instead of being computed.
pub const MAX_MERGE_COST: u64 = 1_000_000_000;

/// How many text merges run at once unless the server setting says otherwise.
pub fn default_concurrent_merges() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()) * 2
}

/// How far a virtual merge base may recurse into the bases of its own bases.
pub const MAX_BASE_DEPTH: u8 = 4;

/// Whether a merge may or must fast-forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FastForward {
    #[default]
    Allow,
    /// Always make a merge commit when the histories differ.
    Never,
    /// Refuse unless the target can fast-forward.
    Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOutcome {
    UpToDate,
    FastForward,
    Merge,
    /// A preview only: the merge cannot be written until the conflicts are resolved.
    Conflicted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both sides changed the same lines of a text file.
    Content,
    /// Both sides added the path with different content.
    BothAdded,
    /// Both sides changed a file that cannot be merged line by line.
    Binary,
    /// One side removed the path and the other changed it.
    DeleteModify,
    /// Both sides changed the git file mode differently.
    FileMode,
    /// A shared path changed on a branch that meets its conversion to exclusive (decision #195 item 4).
    ExclusiveConversion,
}

/// One version of a path as a merge sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    /// The path's revision holding this version; `None` for the virtual base of a criss-cross merge.
    pub revision: Option<RevisionId>,
    pub content: ObjectId,
    pub file_mode: FileMode,
}

/// The three versions a path's merge is made from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Inputs {
    pub base: Option<Side>,
    pub ours: Option<Side>,
    pub theirs: Option<Side>,
    /// The base's bytes when no revision holds it, so a client can still show or merge against it.
    pub base_inline: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: RepoPath,
    pub mode: Mode,
    pub kind: ConflictKind,
    pub inputs: Inputs,
    /// For an `ExclusiveConversion`: what happened to the path and when, when the history shows it.
    pub conversion: Option<ConversionNote>,
}

/// A path the merge changes in the target, with the content it ends up with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: RepoPath,
    pub mode: Mode,
    pub content: ObjectId,
    pub file_mode: FileMode,
    /// A revision that holds exactly this content and file mode, when one does.
    pub revision: Option<RevisionId>,
    /// The versions to merge, only when no revision holds the result (a text merge).
    pub inputs: Option<Inputs>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReport {
    pub target: String,
    pub target_head: Option<ObjectId>,
    pub source: ObjectId,
    pub bases: Vec<ObjectId>,
    /// True when the bases were merged into a virtual one (a criss-cross history).
    pub virtual_base: bool,
    pub outcome: MergeOutcome,
    pub changes: Vec<Change>,
    /// Paths the target has and the merged result does not.
    pub removed: Vec<RepoPath>,
    pub conflicts: Vec<Conflict>,
    /// The submodules the merge moves in the target, and those in conflict.
    pub submodules: Vec<LinkChange>,
    /// The commit the merge wrote: the merge commit, or the source's commit for a fast-forward.
    pub commit: Option<ObjectId>,
    /// Versions the policy a merge into the default branch brought stranded; empty otherwise.
    pub stranded: Vec<StrandedVersion>,
}

/// A person's chosen content for one path of a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub path: RepoPath,
    pub content: ObjectId,
    pub file_mode: FileMode,
}

#[derive(Debug, Clone)]
pub struct MergeRequest {
    /// A branch name, or a commit id or abbreviation.
    pub source: String,
    /// The branch that moves; the default branch if `None`.
    pub target: Option<String>,
    pub fast_forward: FastForward,
    pub message: Option<String>,
    /// The commit the caller saw as the target's head; a different head is `MergeStale`.
    pub expect_target: Option<ObjectId>,
    pub resolutions: Vec<Resolution>,
}

/// A merge commit about to be written on a branch.
#[derive(Debug, Clone)]
pub struct MergeWrite {
    /// The branch's head the merge was computed on; the commit's first parent.
    pub expected_head: ObjectId,
    /// The commit merged in; the second parent.
    pub other: ObjectId,
    /// Existing revisions the merge points paths at.
    pub adopted: Vec<Revision>,
    /// Paths whose line revision differs from what their pointer and first parent give.
    pub lines: Vec<Revision>,
    /// Versions no revision names that the merge takes into its tree.
    pub taken: Vec<TreeChange>,
    /// Submodules the merge takes into its tree; no revision, pointer or count follows them.
    pub links: Vec<TreeChange>,
    /// New revisions appended to paths' lines.
    pub items: Vec<ChangesetItem>,
    pub author: Person,
    pub message: String,
}

/// What `commit_merge_on` wrote.
#[derive(Debug, Clone)]
pub struct MergeWritten {
    pub commit: ObjectId,
    pub revisions: Vec<Revision>,
}

/// File content, either already stored or still only bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Blob(ObjectId),
    Bytes(Vec<u8>),
}

impl Content {
    /// The git blob id of the content.
    pub fn id(&self, algorithm: Algorithm) -> Result<ObjectId> {
        match self {
            Self::Blob(id) => Ok(*id),
            Self::Bytes(b) => hash_object(algorithm, Kind::Blob, b)
                .map_err(|e| PynError::Storage(format!("git object: {e}"))),
        }
    }
}

/// The version of a path in a snapshot or a virtual base.
#[derive(Debug, Clone)]
pub struct Entry {
    pub revision: Option<Revision>,
    pub content: Content,
    pub file_mode: FileMode,
}

impl Entry {
    pub fn of(revision: Revision) -> Self {
        Self {
            content: Content::Blob(revision.content),
            file_mode: revision.file_mode,
            revision: Some(revision),
        }
    }

    pub fn version(&self, algorithm: Algorithm) -> Result<Version> {
        Ok(Version {
            content: self.content.id(algorithm)?,
            file_mode: self.file_mode,
        })
    }
}

/// A path's content id and git file mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub content: ObjectId,
    pub file_mode: FileMode,
}

/// Which side a merged value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Ours,
    Theirs,
    /// Both sides changed it: the lines have to be merged.
    Merge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Take {
        content: Pick,
        mode: Pick,
    },
    /// One side removed the path and the other never changed it.
    Remove,
    Conflict(ConflictKind),
}

enum Chosen {
    Side(Pick),
    Both,
}

fn choose<T: PartialEq>(base: Option<&T>, ours: &T, theirs: &T) -> Chosen {
    if ours == theirs || base == Some(theirs) {
        Chosen::Side(Pick::Ours)
    } else if base == Some(ours) {
        Chosen::Side(Pick::Theirs)
    } else {
        Chosen::Both
    }
}

/// The three-way decision for one path from its base, ours and theirs versions (`None` for absent).
pub fn decide(
    base: Option<&Version>,
    ours: Option<&Version>,
    theirs: Option<&Version>,
) -> Decision {
    let (o, t) = match (ours, theirs) {
        (Some(o), Some(t)) => (o, t),
        (None, None) => {
            return Decision::Take {
                content: Pick::Ours,
                mode: Pick::Ours,
            };
        }
        (Some(kept), None) | (None, Some(kept)) if base == Some(kept) => {
            return Decision::Remove;
        }
        (Some(_), None) | (None, Some(_)) if base.is_some() => {
            return Decision::Conflict(ConflictKind::DeleteModify);
        }
        (Some(_), None) => {
            return Decision::Take {
                content: Pick::Ours,
                mode: Pick::Ours,
            };
        }
        (None, Some(_)) => {
            return Decision::Take {
                content: Pick::Theirs,
                mode: Pick::Theirs,
            };
        }
    };
    let Chosen::Side(mode) = choose(base.map(|b| &b.file_mode), &o.file_mode, &t.file_mode) else {
        return Decision::Conflict(ConflictKind::FileMode);
    };
    match choose(base.map(|b| &b.content), &o.content, &t.content) {
        Chosen::Side(content) => Decision::Take { content, mode },
        Chosen::Both if o.file_mode == FileMode::Symlink || t.file_mode == FileMode::Symlink => {
            Decision::Conflict(ConflictKind::Binary)
        }
        Chosen::Both => Decision::Take {
            content: Pick::Merge,
            mode,
        },
    }
}

/// How the base of an exclusive path's merge is read: from no commit, one, or two bases merged over their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BasePlan {
    Empty,
    Commit(ObjectId),
    Virtual {
        left: Box<BasePlan>,
        right: ObjectId,
        inner: Box<BasePlan>,
    },
}

impl BasePlan {
    /// Every commit the plan reads.
    pub fn commits(&self) -> Vec<ObjectId> {
        let (mut out, mut queue) = (Vec::new(), vec![self]);
        while let Some(plan) = queue.pop() {
            match plan {
                Self::Empty => {}
                Self::Commit(id) => out.push(*id),
                Self::Virtual { left, right, inner } => {
                    out.push(*right);
                    queue.extend([left.as_ref(), inner.as_ref()]);
                }
            }
        }
        out.sort_by_key(ObjectId::to_hex);
        out.dedup();
        out
    }
}

/// The version of an exclusive path at the base; `Disputed` where the bases changed it differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseVersion {
    Is(Option<Version>),
    Disputed,
}

/// The base of one exclusive path under `plan`; `at` gives its version at a commit, `None` for none or removed.
pub fn base_version(plan: &BasePlan, at: &dyn Fn(&ObjectId) -> Option<Version>) -> BaseVersion {
    match plan {
        BasePlan::Empty => BaseVersion::Is(None),
        BasePlan::Commit(id) => BaseVersion::Is(at(id)),
        BasePlan::Virtual { left, right, inner } => {
            let BaseVersion::Is(a) = base_version(left, at) else {
                return BaseVersion::Disputed;
            };
            let b = at(right);
            if a == b {
                return BaseVersion::Is(a);
            }
            match base_version(inner, at) {
                BaseVersion::Is(i) if i == a => BaseVersion::Is(b),
                BaseVersion::Is(i) if i == b => BaseVersion::Is(a),
                _ => BaseVersion::Disputed,
            }
        }
    }
}

/// What merging two versions of an exclusive path comes to (decision #2784).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusivePick {
    Equal,
    Ours,
    Theirs,
    Conflict,
}

/// `ours` and `theirs` are `None` for a removal.
pub fn pick_exclusive(
    base: BaseVersion,
    ours: Option<Version>,
    theirs: Option<Version>,
) -> ExclusivePick {
    if ours == theirs {
        ExclusivePick::Equal
    } else if base == BaseVersion::Is(theirs) {
        ExclusivePick::Ours
    } else if base == BaseVersion::Is(ours) {
        ExclusivePick::Theirs
    } else {
        ExclusivePick::Conflict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(s: &str) -> ObjectId {
        Content::Bytes(s.as_bytes().to_vec())
            .id(Algorithm::Sha256)
            .unwrap()
    }

    fn v(s: &str, mode: FileMode) -> Version {
        Version {
            content: blob(s),
            file_mode: mode,
        }
    }

    fn reg(s: &str) -> Version {
        v(s, FileMode::Regular)
    }

    fn take(content: Pick, mode: Pick) -> Decision {
        Decision::Take { content, mode }
    }

    #[test]
    fn a_side_that_did_not_change_yields_to_the_one_that_did() {
        let (b, a, c) = (reg("b"), reg("a"), reg("c"));
        assert_eq!(
            decide(Some(&b), Some(&a), Some(&b)),
            take(Pick::Ours, Pick::Ours)
        );
        assert_eq!(
            decide(Some(&b), Some(&b), Some(&c)),
            take(Pick::Theirs, Pick::Ours)
        );
        assert_eq!(
            decide(Some(&b), Some(&a), Some(&a)),
            take(Pick::Ours, Pick::Ours)
        );
    }

    #[test]
    fn both_sides_changing_content_differently_needs_a_line_merge() {
        let (b, a, c) = (reg("b"), reg("a"), reg("c"));
        assert_eq!(
            decide(Some(&b), Some(&a), Some(&c)),
            take(Pick::Merge, Pick::Ours)
        );
        assert_eq!(
            decide(None, Some(&a), Some(&c)),
            take(Pick::Merge, Pick::Ours)
        );
    }

    #[test]
    fn a_path_only_one_side_added_is_taken_and_a_removal_against_an_edit_conflicts() {
        let (b, a) = (reg("b"), reg("a"));
        assert_eq!(decide(None, Some(&a), None), take(Pick::Ours, Pick::Ours));
        assert_eq!(
            decide(None, None, Some(&a)),
            take(Pick::Theirs, Pick::Theirs)
        );
        assert_eq!(
            decide(Some(&b), Some(&a), None),
            Decision::Conflict(ConflictKind::DeleteModify)
        );
        assert_eq!(
            decide(Some(&b), None, Some(&a)),
            Decision::Conflict(ConflictKind::DeleteModify)
        );
        assert_eq!(decide(Some(&b), None, Some(&b)), Decision::Remove);
        assert_eq!(decide(Some(&b), Some(&b), None), Decision::Remove);
    }

    #[test]
    fn file_modes_merge_independently_of_content() {
        let base = v("x", FileMode::Regular);
        let exec = v("x", FileMode::Executable);
        let edited = v("y", FileMode::Regular);
        assert_eq!(
            decide(Some(&base), Some(&exec), Some(&edited)),
            take(Pick::Theirs, Pick::Ours)
        );
        let link = v("x", FileMode::Symlink);
        assert_eq!(
            decide(Some(&base), Some(&exec), Some(&link)),
            Decision::Conflict(ConflictKind::FileMode)
        );
    }

    #[test]
    fn a_symbolic_link_changed_on_both_sides_is_a_whole_file_conflict() {
        let (b, a, c) = (
            v("b", FileMode::Symlink),
            v("a", FileMode::Symlink),
            v("c", FileMode::Symlink),
        );
        assert_eq!(
            decide(Some(&b), Some(&a), Some(&c)),
            Decision::Conflict(ConflictKind::Binary)
        );
    }

    #[test]
    fn an_exclusive_path_takes_the_side_that_changed_it_from_the_base() {
        let v = |s| Some(reg(s));
        let pick = |base, o, t| pick_exclusive(BaseVersion::Is(base), v(o), v(t));
        assert_eq!(pick(v("b"), "a", "a"), ExclusivePick::Equal);
        assert_eq!(pick(v("b"), "a", "b"), ExclusivePick::Ours);
        assert_eq!(pick(v("b"), "b", "a"), ExclusivePick::Theirs);
        assert_eq!(pick(v("b"), "a", "c"), ExclusivePick::Conflict);
        assert_eq!(pick(None, "a", "c"), ExclusivePick::Conflict);
        assert_eq!(
            pick_exclusive(BaseVersion::Is(v("b")), None, v("b")),
            ExclusivePick::Ours
        );
        assert_eq!(
            pick_exclusive(BaseVersion::Disputed, v("a"), v("c")),
            ExclusivePick::Conflict
        );
    }

    #[test]
    fn two_bases_that_changed_a_path_differently_leave_no_base_to_judge_by() {
        let id = |s: &str| blob(s);
        let (l, r, i) = (id("left"), id("right"), id("inner"));
        let plan = BasePlan::Virtual {
            left: Box::new(BasePlan::Commit(l)),
            right: r,
            inner: Box::new(BasePlan::Commit(i)),
        };
        let held = |at: [&str; 3]| {
            base_version(&plan, &|c| {
                let n = [l, r, i].iter().position(|x| x == c)?;
                Some(reg(at[n]))
            })
        };
        assert_eq!(held(["a", "a", "o"]), BaseVersion::Is(Some(reg("a"))));
        assert_eq!(held(["o", "a", "o"]), BaseVersion::Is(Some(reg("a"))));
        assert_eq!(held(["a", "o", "o"]), BaseVersion::Is(Some(reg("a"))));
        assert_eq!(held(["a", "b", "o"]), BaseVersion::Disputed);
    }
}
