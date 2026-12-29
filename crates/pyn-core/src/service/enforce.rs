//! The enforcement point every branch write passes (docs/concepts/enforcement.md): the review rule, the path rule and
//! the lock rule, and the policy stamp the store checks again inside the write's transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pyn_object::{ObjectId, fold_key};

use super::RepoService;
use super::file_states::FileAt;
use super::pending::Pending;
use super::reviews::ReviewStatus;
use crate::access::{Permission, Principal};
use crate::branch::Branch;
use crate::enforce::{PolicyStamp, ReviewStamp, WriteGuard, WritePath, check_writable_path};
use crate::error::{PynError, Result};
use crate::rules::{Mode, POLICY_PATH, Rules};
use crate::types::{RepoPath, RevisionId};

/// What settles a write's review: a pull request's status at exactly the head it merges.
#[derive(Clone, Copy)]
pub(super) struct PullReview<'a> {
    pub number: u64,
    pub status: &'a ReviewStatus,
}

/// One branch write as the enforcement point sees it.
pub(super) struct Admission<'a> {
    pub path: WritePath,
    pub branch: &'a str,
    /// The policy the write was judged under; `None` only for a conversion, which follows its policy commit.
    pub stamp: Option<PolicyStamp>,
    /// Paths the write leaves present on the branch: new, changed or adopted.
    pub present: Vec<RepoPath>,
    /// Paths the write removes from the branch.
    pub removed: Vec<RepoPath>,
    /// Exclusive paths whose pointer the write moves, and the submodules it changes: another's live lock stops it.
    pub exclusive: Vec<RepoPath>,
    /// Only for `WritePath::PullMerge`.
    pub pull: Option<PullReview<'a>>,
}

impl Admission<'_> {
    /// Adds the submodules the write changes, each with whether it leaves one there.
    pub(super) fn linking(mut self, links: impl IntoIterator<Item = (RepoPath, bool)>) -> Self {
        for (path, present) in links {
            match present {
                true => self.present.push(path.clone()),
                false => self.removed.push(path.clone()),
            }
            self.exclusive.push(path);
        }
        self
    }
}

/// Revisions followed back looking for one written over a file no revision names.
const UNNUMBERED_BASES: usize = 64;

#[cfg(any(feature = "test-support", feature = "contract"))]
type Step = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

#[cfg(any(feature = "test-support", feature = "contract"))]
pub(super) type Interleave = std::sync::Mutex<Option<(WritePath, Step)>>;

impl RepoService {
    /// The one check every branch write passes before its store write, which re-checks the returned guard inside its
    /// transaction. Refuses an unmet review rule and a path no client can write; locks are the store's to check, and
    /// no permission overrides them.
    pub(super) async fn admit(&self, who: &Principal, a: Admission<'_>) -> Result<WriteGuard> {
        let review = match (a.path, a.pull) {
            (WritePath::PullMerge, Some(pull)) => {
                if let Some(block) = &pull.status.blocked {
                    return Err(block.error(pull.number));
                }
                Some(pull.status.stamp)
            }
            (WritePath::PullMerge, None) | (_, Some(_)) => {
                return Err(PynError::Storage(format!(
                    "a {} write was admitted without its review",
                    a.path.as_str()
                )));
            }
            (WritePath::Conversion, None) => None,
            (_, None) => self.require_direct_review(who, a.branch).await?,
        };
        if a.path != WritePath::Conversion {
            if a.stamp.is_none() {
                return Err(PynError::Storage(format!(
                    "a {} write was admitted without its policy",
                    a.path.as_str()
                )));
            }
            a.present.iter().try_for_each(check_writable_path)?;
            if let Some(stamp) = a.stamp.filter(|s| s.on_default)
                && a.present.iter().any(|p| p.as_str() == POLICY_PATH)
            {
                self.settle_owed_policy(stamp.default).await?;
            }
        }
        let (exclusive, written) = if a.path == WritePath::Conversion {
            (Vec::new(), Vec::new())
        } else {
            let written: Vec<_> = a.present.into_iter().chain(a.removed).collect();
            (a.exclusive, written)
        };
        let rules = if written.is_empty() {
            Vec::new()
        } else {
            self.enforcing_rules(a.branch).await?
        };
        self.run_interleave(a.path).await;
        Ok(
            WriteGuard::new(who.claimant(), a.stamp, review, exclusive)
                .with_written(written, rules),
        )
    }

    /// A file arriving where the target's history had its path needs the writer's lock, unless it was written as
    /// exclusive on top of every change there (decision #2666). `roots` are the stored commits of that history.
    pub(super) async fn require_readd_locks(
        &self,
        who: &Principal,
        pending: &Pending,
        (tip, roots): (&ObjectId, &[ObjectId]),
        moves: &[(Option<FileAt>, Option<FileAt>)],
    ) -> Result<()> {
        let now = self.clock.now();
        let claimant = who.claimant();
        let mut arriving = Vec::new();
        for (replaced, new) in moves {
            let Some(new) = new.as_ref().filter(|r| !r.deleted) else {
                continue;
            };
            let held = self.meta.get_lock(&self.repo, &new.path, now).await?;
            if replaced.as_ref().is_none_or(|r| r.deleted)
                && !held.is_some_and(|l| claimant.holds(&l))
            {
                arriving.push(new.at_line());
            }
        }
        if arriving.is_empty() {
            return Ok(());
        }
        let paths: Vec<RepoPath> = arriving.iter().map(|r| r.path.clone()).collect();
        let history = self.meta.path_history(&self.repo, roots, &paths).await?;
        let unindexed = !history.unindexed.is_empty();
        for new in &arriving {
            let Some(past) = history.paths.get(&fold_key(new.path.as_str())) else {
                continue;
            };
            if past.changes.is_empty() && !unindexed {
                continue;
            }
            // A live spelling is replaced, not added back.
            let mut live = false;
            for path in &past.spellings {
                let at = self.state_in(pending, tip, path).await?;
                live |= at.is_some_and(|r| !r.deleted);
            }
            if live || (!unindexed && self.added_over(pending, new, &past.changes).await?) {
                continue;
            }
            self.require_lock_on_any(who, &new.path, &past.spellings)
                .await?;
        }
        Ok(())
    }

    /// Whether `new` was written as exclusive on a commit that already holds every one of `changes`.
    async fn added_over(
        &self,
        pending: &Pending,
        new: &FileAt,
        changes: &[ObjectId],
    ) -> Result<bool> {
        let Some(new) = new
            .revision
            .as_ref()
            .filter(|r| r.mode == Some(Mode::Exclusive))
        else {
            return Ok(false);
        };
        let commit = self.commit_in(pending, &new.commit).await?;
        let Some(first) = commit.and_then(|c| c.parents.first().copied()) else {
            return Ok(false);
        };
        let wanted: HashSet<ObjectId> = changes.iter().copied().collect();
        let found = self.ancestors_in(pending, &wanted, &[first]).await?;
        Ok(found.len() == wanted.len())
    }

    /// The writer's live lock on `path` or on one of its other `spellings`.
    pub(super) async fn require_lock_on_any(
        &self,
        who: &Principal,
        path: &RepoPath,
        spellings: &[RepoPath],
    ) -> Result<()> {
        let now = self.clock.now();
        for at in std::iter::once(path).chain(spellings) {
            if let Some(lock) = self.meta.get_lock(&self.repo, at, now).await? {
                let claimant = who.claimant();
                return match claimant.holds(&lock) {
                    true => Ok(()),
                    false => Err(claimant.refusal(&lock)),
                };
            }
        }
        Err(PynError::LockRequired(path.clone()))
    }

    /// For a write to the default branch moving exclusive paths, as `(replaced, arriving)`: content not edited from the
    /// file it replaces may have been written without a lock, so it replaces it only under the writer's (pyn#2189). So
    /// does a shared version, and a removal made while the path was shared. The replaced files are those of `replaced_at`.
    pub(super) async fn require_replacement_locks(
        &self,
        who: &Principal,
        pending: &Pending,
        replaced_at: &ObjectId,
        moves: &[(Option<FileAt>, Option<FileAt>)],
    ) -> Result<()> {
        // Both sides are judged by the revision their version came from.
        let moves: Vec<(Option<FileAt>, Option<FileAt>)> = moves
            .iter()
            .map(|(o, t)| {
                let line = |f: &Option<FileAt>| f.as_ref().map(FileAt::at_line);
                (line(o), line(t))
            })
            .collect();
        fn live(f: &Option<FileAt>) -> Option<&FileAt> {
            f.as_ref().filter(|f| !f.deleted)
        }
        // The files the write removes, which one arriving under another spelling replaces.
        let mut removed: HashMap<String, Vec<&FileAt>> = HashMap::new();
        for (replaced, arriving) in &moves {
            if let (Some(old), None) = (live(replaced), live(arriving)) {
                removed
                    .entry(fold_key(old.path.as_str()))
                    .or_default()
                    .push(old);
            }
        }
        // The line rows of the paths judged by their bases, read once.
        let judged: Vec<RepoPath> = moves
            .iter()
            .filter_map(|(o, t)| Some((live(o)?, live(t)?)))
            .filter(|(o, t)| o.number().is_some() && o.version() != t.version() && !t.shared())
            .map(|(_, t)| t.path.clone())
            .collect();
        let lines = self.line_revisions_in(pending, &judged).await?;
        let none = HashSet::new();
        for (replaced, arriving) in &moves {
            let Some(new) = live(arriving) else {
                if let (Some(old), Some(_)) =
                    (live(replaced), arriving.as_ref().filter(|f| f.shared()))
                {
                    self.require_own_lock(who, &old.path, &old.path).await?;
                }
                continue;
            };
            if let Some(old) = live(replaced) {
                if old.version() != new.version()
                    && (new.shared()
                        || !self
                            .edited_from(
                                pending,
                                replaced_at,
                                (new, old),
                                lines.get(&new.path).unwrap_or(&none),
                            )
                            .await?)
                {
                    self.require_own_lock(who, &new.path, &new.path).await?;
                }
            } else if !removed.is_empty() {
                for old in removed
                    .get(&fold_key(new.path.as_str()))
                    .into_iter()
                    .flatten()
                {
                    if old.version() != new.version() {
                        self.require_own_lock(who, &new.path, &old.path).await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether `new` reaches `old` through its bases with no deletion on the way; ids fall along the chain. An `old`
    /// no revision names is reached by a revision written over it by someone whose history had it.
    async fn edited_from(
        &self,
        pending: &Pending,
        replaced_at: &ObjectId,
        (new, old): (&FileAt, &FileAt),
        lines: &HashSet<RevisionId>,
    ) -> Result<bool> {
        let Some(mut at) = new.revision.clone() else {
            return Ok(false);
        };
        let Some(old_id) = old.number() else {
            let mut old = old.clone();
            self.fill_made(pending, replaced_at, &mut old).await?;
            let Some(made) = old.made else {
                return Ok(false);
            };
            for _ in 0..UNNUMBERED_BASES {
                if at.deleted {
                    break;
                }
                let commit = self.commit_in(pending, &at.commit).await?;
                if let Some(first) = commit.and_then(|c| c.parents.first().copied()) {
                    let under = self.state_in(pending, &first, &old.path).await?;
                    if under.is_some_and(|f| !f.deleted && f.version() == old.version())
                        && self.is_ancestor_in(pending, &made, &at.commit).await?
                    {
                        return Ok(true);
                    }
                }
                let Some(base) = at.base else { break };
                match self.revision_in(pending, &at.path, base).await? {
                    Some(next) => at = next,
                    None => break,
                }
            }
            return Ok(false);
        };
        while at.id > old_id && !at.deleted {
            let Some(base) = at.base else { break };
            // A version a merge took from another line goes back along that line.
            let commit = match lines.iter().any(|l| *l < at.id && *l != base) {
                true => self.commit_in(pending, &at.commit).await?,
                false => None,
            };
            let from = match commit.and_then(|c| c.parents.first().copied()) {
                Some(first) => self
                    .lines_in(pending, &first, std::slice::from_ref(&at.path))
                    .await?
                    .remove(&at.path),
                None => None,
            };
            let next = match from.filter(|f| f.id < at.id) {
                Some(from) => Some(from),
                None => self.revision_in(pending, &at.path, base).await?,
            };
            match next {
                Some(next) => at = next,
                None => break,
            }
        }
        Ok(at.id == old_id)
    }

    /// The writer's live lock on `path` or on `other`, another spelling of it.
    async fn require_own_lock(
        &self,
        who: &Principal,
        path: &RepoPath,
        other: &RepoPath,
    ) -> Result<()> {
        self.require_lock_on_any(who, path, std::slice::from_ref(other))
            .await
    }

    /// The policies under which a lock is enforced on a write to `branch`: the default branch's and the branch's own.
    async fn enforcing_rules(&self, branch: &str) -> Result<Vec<Arc<Rules>>> {
        let mut rules = vec![self.current_policy().await?.0];
        // A branch the write creates has no head yet.
        if let Ok(found) = self.branch(branch).await
            && !found.default
            && let Some(head) = found.head
        {
            rules.push(self.rules_at(Some(&head)).await?);
        }
        Ok(rules)
    }

    /// The default branch takes direct writes only from a repository administrator once the review rule requires
    /// approvals; everyone else goes through a pull request. Returns the rule the write was let through under.
    async fn require_direct_review(
        &self,
        who: &Principal,
        branch: &str,
    ) -> Result<Option<ReviewStamp>> {
        if who.has(Permission::ManageRoles) || self.default_branch_name().await? != branch {
            return Ok(None);
        }
        let rule = self.review_rule().await?;
        if rule.required_approvals > 0 {
            return Err(PynError::ReviewRequired {
                branch: branch.to_string(),
                required: rule.required_approvals,
            });
        }
        Ok(Some(ReviewStamp { rule, pull: None }))
    }

    /// The commit that made the policy file at `commit`; `None` without a commit or the file.
    async fn policy_pointer_at(&self, commit: Option<&ObjectId>) -> Result<Option<ObjectId>> {
        match commit {
            Some(commit) => self.meta.policy_pointer(&self.repo, commit).await,
            None => Ok(None),
        }
    }

    /// The default branch's policy as stored now, whatever this process has applied, with the pointer it came from.
    pub(super) async fn current_policy(&self) -> Result<(Arc<Rules>, Option<ObjectId>)> {
        let tip = self.default_head().await?;
        self.policy_of_default(tip.as_ref()).await
    }

    async fn policy_of_default(
        &self,
        tip: Option<&ObjectId>,
    ) -> Result<(Arc<Rules>, Option<ObjectId>)> {
        let Some(at) = self.policy_pointer_at(tip).await? else {
            return Ok((self.rules(), None));
        };
        if self.applied_commit() == Some(at) {
            return Ok((self.rules(), Some(at)));
        }
        let policy = RepoPath::new(POLICY_PATH)?;
        let rev = self
            .meta
            .revision_at(&self.repo, &at, &policy)
            .await?
            .ok_or_else(|| PynError::Storage(format!("the policy file at {at} is missing")))?;
        Ok((self.rules_of(&rev).await?, Some(at)))
    }

    /// The stamp of a write on a branch the caller found not to be the default, whose head was `default`. The store
    /// refuses it if that has changed, so whether a branch is the default is never read twice.
    async fn stamp_beside(
        &self,
        default: Option<&ObjectId>,
        head: Option<&ObjectId>,
    ) -> Result<PolicyStamp> {
        Ok(PolicyStamp {
            default: self.policy_pointer_at(default).await?,
            branch: self.policy_pointer_at(head).await?,
            on_default: false,
        })
    }

    /// The rules a write on `branch` is judged under and their stamp, which also says whether it is the default.
    pub(super) async fn judge(&self, branch: &str) -> Result<(Arc<Rules>, PolicyStamp)> {
        let default = self.default_branch().await?;
        if default.name == branch {
            return self.default_judgement(default.head.as_ref()).await;
        }
        self.judge_beside(default.head.as_ref(), self.head_of(branch).await?.as_ref())
            .await
    }

    /// `judge` for a branch at `head` already found not to be the default.
    pub(super) async fn judge_beside(
        &self,
        default: Option<&ObjectId>,
        head: Option<&ObjectId>,
    ) -> Result<(Arc<Rules>, PolicyStamp)> {
        let stamp = self.stamp_beside(default, head).await?;
        Ok((self.rules_at(head).await?, stamp))
    }

    /// The default branch's rules at `tip` and the stamp of a write on it.
    pub(super) async fn default_judgement(
        &self,
        tip: Option<&ObjectId>,
    ) -> Result<(Arc<Rules>, PolicyStamp)> {
        let (rules, at) = self.policy_of_default(tip).await?;
        let stamp = PolicyStamp {
            default: at,
            branch: at,
            on_default: true,
        };
        Ok((rules, stamp))
    }

    /// The stamp of a merge into `target`, as the default or not as `target` was read.
    pub(super) async fn stamp_of(&self, target: &Branch) -> Result<PolicyStamp> {
        if !target.default {
            let default = self.default_head().await?;
            return self
                .stamp_beside(default.as_ref(), target.head.as_ref())
                .await;
        }
        let at = self.policy_pointer_at(target.head.as_ref()).await?;
        Ok(PolicyStamp {
            default: at,
            branch: at,
            on_default: true,
        })
    }

    /// Runs the step a test set with `before_next_write` for `path`, once: another writer moving between check and write.
    #[cfg_attr(
        not(any(feature = "test-support", feature = "contract")),
        allow(clippy::unused_async)
    )]
    async fn run_interleave(&self, path: WritePath) {
        #[cfg(any(feature = "test-support", feature = "contract"))]
        {
            let step = {
                let mut slot = self
                    .interleave
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match slot.take() {
                    Some((at, step)) if at == path => Some(step),
                    other => {
                        *slot = other;
                        None
                    }
                }
            };
            if let Some(step) = step {
                step.await;
            }
        }
        #[cfg(not(any(feature = "test-support", feature = "contract")))]
        let _ = path;
    }

    /// Runs `step` once, after the next `path` write is admitted and before the store writes it.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    pub fn before_next_write(
        &self,
        path: WritePath,
        step: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        *self
            .interleave
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path, Box::pin(step)));
    }
}
