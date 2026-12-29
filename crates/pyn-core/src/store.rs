use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};

use crate::audit::{LockAudit, NewAuditEvent};
use crate::branch::Branch;
#[cfg(any(feature = "test-support", feature = "contract"))]
use crate::branch::DEFAULT_BRANCH;
use crate::enforce::PathHistory;
use crate::enforce::WriteGuard;
use crate::error::Result;
use crate::history::{HistoryCommit, PathSeek};
use crate::holder::{Claimant, Holder};
use crate::limit_events::LockEventBuilder;
use crate::limits::{RepoBreakdown, RepoUsage, StorageCap, Usage};
use crate::log_order::CommitCursor;
use crate::merge::{MergeWrite, MergeWritten};
use crate::object_space::{Area, UploadId};
use crate::repo::{ForkCopy, ForkLimits, RepoRecord, RepoUpdate};
use crate::service::CommitListing;
use crate::tag::Tag;
use crate::tree::HeadCounts;
use crate::webhook::EventDraft;
use futures_util::stream::BoxStream;
use pyn_object::ObjectId;

use crate::types::{
    ChangesetItem, Commit, CommitFilter, CommitSubject, FileVersion, LfsObject, Lock, PushedCommit,
    RepoId, RepoPath, RepoStorage, Revision, RevisionId, TusCancel, TusClaim, TusSession, UserId,
};

/// The revision a lock is granted on: the path's pointer at the head of `branch`, a deletion included; `None` for no
/// revision there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockBase<'a> {
    pub branch: &'a str,
    pub head: Option<RevisionId>,
}

/// What a lease renewal did: the locks it extended and, when no paths were named, the ones already at the policy cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseRenewal {
    pub renewed: Vec<Lock>,
    pub at_limit: Vec<Lock>,
}

/// The latest a lease taken at `acquired_at` may end: the policy's longest hold, or `until`, the end of the holder's
/// credential, if that is earlier.
pub fn lease_end(
    acquired_at: DateTime<Utc>,
    max_hold: Option<Duration>,
    until: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let held = max_hold.map(|m| acquired_at + m);
    held.into_iter().chain(until).min()
}

/// The latest end of `lock`'s lease, when the lease already reaches it; the end of the credential that holds it caps it,
/// whoever asks.
pub fn hold_reached(lock: &Lock, max_hold: Option<Duration>) -> Option<DateTime<Utc>> {
    lease_end(lock.acquired_at, max_hold, lock.holder.until()).filter(|end| lock.expires_at >= *end)
}

/// The expiry a holder's renewal moves `lock` to: `requested`, capped at `lease_end`, never earlier than it was.
pub fn renewed_expiry(
    lock: &Lock,
    requested: DateTime<Utc>,
    max_hold: Option<Duration>,
) -> DateTime<Utc> {
    let capped = lease_end(lock.acquired_at, max_hold, lock.holder.until())
        .map_or(requested, |e| requested.min(e));
    capped.max(lock.expires_at)
}

/// What taking a lock did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockGrant {
    pub lock: Lock,
    /// The agent's lock a take-over replaced.
    pub taken_over: Option<Lock>,
}

/// A hold on part of a repository's unreferenced-upload budget while an upload streams in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadReservation(pub i64);

/// An object repository metadata names, with where it is kept.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Referenced {
    pub repo: RepoId,
    pub owner: UserId,
    pub area: Area,
    pub id: ObjectId,
}

/// A repository owed the change of policy, and the commit that removed its policy file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedPolicy {
    pub repo: RepoId,
    pub commit: ObjectId,
}

/// The repositories an upgrade still owes a change of policy, held against other copies of the server while this lives.
pub struct RemovedPolicies {
    pub repos: Vec<RemovedPolicy>,
    pub held: Box<dyn std::any::Any + Send>,
}

/// What a push wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushWritten {
    /// The revisions in the order they were made.
    pub revisions: Vec<Revision>,
    /// The locks an import released because its policy makes their paths shared.
    pub released: Vec<Lock>,
}

/// Persistence for the repository registry, locks and revisions. Each method is one atomic check-and-write; policy lives in
/// `RepoService`. A lock with `expires_at <= now` counts as absent.
#[async_trait]
pub trait MetadataStore: Send + Sync {
    /// Take or renew the lock; `LockHeld` if someone else holds a live one. Taking a new lock while `owner` already holds
    /// `max_locks` live ones in the repository is `LockLimitReached`; renewing never is.
    async fn acquire_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_locks: u32,
    ) -> Result<Lock> {
        let who = Claimant::from(owner);
        let grant = self
            .acquire_lock_with_events(
                repo, path, &who, now, expires_at, max_locks, None, None, false, None, None,
            )
            .await?;
        Ok(grant.lock)
    }

    /// Like `acquire_lock`, queueing in the same transaction `Expired` for a lapsed lease it replaces and `Acquired`
    /// for a new one; a renewal and a refusal queue nothing. With a `base`, the path's pointer on its branch must
    /// still be `base.head` in the same step (`StaleBase`), so no commit can move it between a check and the grant.
    /// The lease ends no later than `lease_end`, and a renewal never shortens it. `max_locks` counts the account with all
    /// its agents, and an agent token that has ended is `Unauthenticated`, checked in the same step. With `take_over` a
    /// live lock on the path that `who` commands is replaced, queueing `Released` for it before `Acquired`.
    #[allow(clippy::too_many_arguments)]
    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<Duration>,
        base: Option<LockBase<'_>>,
        take_over: bool,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<LockGrant>;

    /// Moves the leases `who` holds on `paths` (every live one in the repository when `None`) to `expires_at`,
    /// capped at `lease_end` and never earlier than now, in one step; takes no slot and queues nothing.
    /// A named path without a live lock of `who` is `NotLockHolder` and one already at its cap `LeaseLimitReached`,
    /// both renewing nothing; unnamed locks at their cap come back in `at_limit`.
    #[allow(clippy::too_many_arguments)]
    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &Claimant,
        paths: Option<&[RepoPath]>,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_hold: Option<Duration>,
        audit: Option<&LockAudit>,
    ) -> Result<LeaseRenewal>;

    /// `NotLockHolder` if there is no live lock or `owner` may not release it.
    async fn release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.release_lock_with_events(repo, path, &owner.into(), now, None, None)
            .await
    }

    /// Like `release_lock` for any caller, queueing `Released` in the same transaction; see `Claimant::may_release`.
    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<()>;

    /// Removes a live lock whatever its owner and returns it; `None` if the path is not locked.
    async fn force_release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
    ) -> Result<Option<Lock>> {
        self.force_release_lock_with_events(repo, path, now, None, None, None)
            .await
    }

    /// Like `force_release_lock`, queueing `Forced` in the same transaction when a lock was removed. With `acquired`
    /// only a lock taken at that instant is removed, so a newer lock on the path stays.
    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        acquired: Option<DateTime<Utc>>,
        events: Option<LockEventBuilder<'_>>,
        audit: Option<&LockAudit>,
    ) -> Result<Option<Lock>>;

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
    ) -> Result<Option<Lock>>;

    /// Up to `limit` leases that ran out and are still stored, oldest expiry first, leaving out the repositories in
    /// `except`. Empty for a store that does not sweep.
    async fn lapsed_locks(
        &self,
        _now: DateTime<Utc>,
        _limit: u32,
        _except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        Ok(Vec::new())
    }

    /// Removes the leases that ran out under a repository id that is not registered, checked in the same step, and
    /// queues nothing; returns how many. A registered repository keeps its locks.
    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: DateTime<Utc>,
    ) -> Result<u64>;

    /// Removes the path's lease if it has run out, queueing `Expired` in the same transaction, and returns it. `None` when
    /// the path has no lapsed lease (already swept, or taken again): exactly one caller sees each lapse.
    async fn expire_lock_with_events(
        &self,
        _repo: &RepoId,
        _path: &RepoPath,
        _now: DateTime<Utc>,
        _events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        Ok(None)
    }

    /// Up to `limit` live leases ending within `lead` of `now` that no caller has claimed a warning for, soonest first,
    /// leaving out the repositories in `except`.
    async fn expiring_locks(
        &self,
        _now: DateTime<Utc>,
        _lead: Duration,
        _limit: u32,
        _except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        Ok(Vec::new())
    }

    /// How many of the live leases `holder` lists (`Holder::lists`) in `repos` end within `lead` of `now`: the condition of `expiring_locks`, whether
    /// or not the warning was claimed.
    async fn count_expiring_locks_of(
        &self,
        holder: &Holder,
        repos: &[RepoId],
        now: DateTime<Utc>,
        lead: Duration,
    ) -> Result<u64>;

    /// Claims the warning for the path's live lease if it ends within `lead` of `now` and is unclaimed, queueing
    /// `Expiring` in the same transaction. A renewal that moves the lease, or a new lock, makes it claimable again;
    /// exactly one caller sees each lease.
    async fn warn_expiring_lock_with_events(
        &self,
        _repo: &RepoId,
        _path: &RepoPath,
        _now: DateTime<Utc>,
        _lead: Duration,
        _events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        Ok(None)
    }

    async fn list_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<Vec<Lock>>;

    /// At most `limit` live locks ordered by path (bytewise), strictly after `after` when given. A store may override
    /// this with a query.
    async fn list_locks_page(
        &self,
        repo: &RepoId,
        now: DateTime<Utc>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Lock>> {
        let mut all = self.list_locks(repo, now).await?;
        all.retain(|l| after.is_none_or(|a| &l.path > a));
        all.sort_by(|a, b| a.path.cmp(&b.path));
        all.truncate(limit);
        Ok(all)
    }

    /// How many live locks the repository has. A store may override this with a query.
    async fn count_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<u64> {
        Ok(self.list_locks(repo, now).await?.len() as u64)
    }

    /// The repository's leases that ran out and are still stored (not yet swept), ordered by path (bytewise). A store may
    /// override this with a query.
    async fn list_lapsed_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<Vec<Lock>> {
        let mut out: Vec<Lock> = self
            .lapsed_locks(now, u32::MAX, &[])
            .await?
            .into_iter()
            .filter(|(r, _)| r == repo)
            .map(|(_, l)| l)
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// The live locks `holder` lists (`Holder::lists`) in every repository, ordered by repository id then path.
    async fn list_locks_of(
        &self,
        holder: &Holder,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>>;

    /// The live locks in every repository `namespace` (a user or organization) owns, ordered by repository id then path.
    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>>;

    /// The path's newest revision on any branch.
    async fn head_revision(&self, repo: &RepoId, path: &RepoPath) -> Result<Option<Revision>>;

    /// Append a revision on the default branch; see `commit_changeset_on`.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    async fn commit_revision(
        &self,
        repo: &RepoId,
        revision: crate::types::NewRevision,
        expected_head: Option<RevisionId>,
        lock_holder: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<Revision> {
        self.commit_revision_capped(repo, revision, expected_head, lock_holder, now, None)
            .await
    }

    /// Like `commit_revision`, but content new to the repository that would take the owner's stored bytes past
    /// `cap` is `StorageLimitReached`; the check and the append are one atomic step.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    async fn commit_revision_capped(
        &self,
        repo: &RepoId,
        revision: crate::types::NewRevision,
        expected_head: Option<RevisionId>,
        lock_holder: Option<&UserId>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
    ) -> Result<Revision> {
        let item = ChangesetItem {
            revision,
            expected_head: expected_head.into(),
            lock_holder: lock_holder.map(Claimant::from),
        };
        let mut revs = self
            .commit_changeset_on(repo, DEFAULT_BRANCH, vec![item], now, cap)
            .await?;
        Ok(revs.remove(0))
    }

    /// Appends every item's revision as one commit on the default branch, or none.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    async fn commit_changeset_capped(
        &self,
        repo: &RepoId,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
    ) -> Result<Vec<Revision>> {
        self.commit_changeset_on(repo, DEFAULT_BRANCH, items, now, cap)
            .await
    }

    /// `commit_changeset_on_with_events` with an unchecked guard, for tests that drive a store directly.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    async fn commit_changeset_on(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
    ) -> Result<Vec<Revision>> {
        let writer = items
            .first()
            .map_or_else(|| UserId::new(""), |i| i.revision.author.clone());
        let guard = WriteGuard::unchecked(&writer);
        self.commit_changeset_on_with_events(repo, branch, items, now, cap, None, &guard)
            .await
    }

    /// Appends every item's revision as one commit on `branch` and moves the branch to it, or writes nothing: the
    /// guard (`WriteGuard`) holds first, then the first item that fails its stale-base, lock or storage check is the
    /// error. Paths are distinct; each exclusive item's lock is released with its append. An item's base is its path's
    /// revision at the branch head. `BranchNotFound` for an unknown branch. Queues `CheckedIn` in the same transaction for each lock
    /// the commit consumes.
    #[allow(clippy::too_many_arguments)]
    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<LockEventBuilder<'_>>,
        guard: &WriteGuard,
    ) -> Result<Vec<Revision>>;

    /// `push_commits_on_with_events` with an unchecked guard, for tests that drive a store directly.
    #[cfg(any(feature = "test-support", feature = "contract"))]
    async fn push_commits_on(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<PushedCommit>,
        pusher: &UserId,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
    ) -> Result<Vec<Revision>> {
        let guard = WriteGuard::unchecked(pusher);
        let pusher = pusher.into();
        Ok(self
            .push_commits_on_with_events(repo, branch, commits, &pusher, now, cap, None, &guard)
            .await?
            .revisions)
    }

    /// Appends the commits, oldest first, to `branch` and moves it to the last, or writes nothing. The guard holds
    /// first. The first commit's parent must be the branch head or an ancestor of it, each next one's the one before,
    /// and the last commit must contain the head (`NotFastForward`); a second parent must exist (`PushInvalid`). No
    /// commit may already be in the repository (`PushInvalid`), except a leading run of `known` ones from another
    /// branch: they only move the branch and must not be in its history (`NotFastForward`). `pusher` must hold a live
    /// lock on each exclusive path (`LockRequired`, `LockHeld`), consumed with the path's last revision. A commit's
    /// `unlocked` paths need no lock; its `adopted` revisions become the paths' pointers. Each revision's base is the
    /// pointer at the commit's first parent, as the commits before it leave it (decision #299). An import's commits need
    /// no lock, and it releases the locks its guard frees. Queues `CheckedIn` in the same transaction for each lock the
    /// push consumes and `Forced` for each it frees.
    #[allow(clippy::too_many_arguments)]
    async fn push_commits_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<PushedCommit>,
        pusher: &Claimant,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<LockEventBuilder<'_>>,
        guard: &WriteGuard,
    ) -> Result<PushWritten>;

    /// Writes a merge commit on `branch` or nothing: the guard holds first, then its parents are the head, which must be
    /// `expected_head` (`MergeStale` otherwise), and `other`. Adopted and new revisions go in its tree and become the
    /// paths' pointers. Queues `BranchMoved` in the same transaction.
    #[allow(clippy::too_many_arguments)]
    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: MergeWrite,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<MergeWritten>;

    /// Moves `branch` from `from` to `to`, a descendant of it: no new commit. The guard holds first; `MergeStale` if
    /// the branch is no longer at `from`. Queues `BranchMoved` in the same transaction.
    #[allow(clippy::too_many_arguments)]
    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: DateTime<Utc>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()>;

    /// The lowest common ancestors of `a` and `b` through every parent: their common ancestors (each commit counts
    /// as its own ancestor) that no other common ancestor descends from, ordered by id.
    async fn merge_bases(&self, repo: &RepoId, a: &ObjectId, b: &ObjectId)
    -> Result<Vec<ObjectId>>;

    /// The branches of the repository, the default one first, then by name.
    async fn list_branches(&self, repo: &RepoId) -> Result<Vec<Branch>>;

    /// At most `limit` branches in `list_branches` order (names bytewise); with `after`, only the branches other than
    /// the default one named strictly after it. A store may override this with a query.
    async fn list_branches_page(
        &self,
        repo: &RepoId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Branch>> {
        let mut all = self.list_branches(repo).await?;
        if let Some(a) = after {
            all.retain(|b| !b.default && b.name.as_str() > a);
        }
        all.truncate(limit);
        Ok(all)
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> Result<Option<Branch>>;

    /// The repository's default branch; `None` only for a repository that was never registered or written to.
    async fn default_branch(&self, repo: &RepoId) -> Result<Option<Branch>>;

    /// A branch at commit `at`; `BranchExists` if the name is taken, `CommitNotFound` if `at` is not a commit. The three
    /// branch methods queue the event `events` builds in the same transaction.
    #[allow(clippy::too_many_arguments)]
    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch>;

    /// Removes the name only. `BranchNotFound`, or `InvalidRequest` for the default branch or when `expected` is given
    /// and the branch has moved off it.
    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()>;

    /// `BranchNotFound`, `BranchExists`, or `InvalidRequest` for the default branch.
    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch>;

    /// The repository's tags by name.
    async fn list_tags(&self, repo: &RepoId) -> Result<Vec<Tag>>;

    async fn get_tag(&self, repo: &RepoId, name: &str) -> Result<Option<Tag>>;

    /// A tag at commit `at`; `TagExists` if the name is taken, `CommitNotFound` if `at` is not a commit. Never moves
    /// or overwrites a tag.
    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag>;

    /// Points the tag `name` at commit `at` in one step and returns what it was; `TagNotFound`, `CommitNotFound`.
    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag>;

    /// Removes the name only. `TagNotFound` if there is none.
    async fn delete_tag(&self, repo: &RepoId, name: &str) -> Result<()>;

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> Result<Option<Revision>>;

    async fn get_commit(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Commit>>;

    /// The commits among `ids` that exist, without their revisions, in any order.
    async fn commits_by_id(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<Commit>>;

    /// What a listing shows of each commit among `ids` that exists, in any order: never more than
    /// `MAX_SUBJECT_BYTES` of its message.
    async fn commit_subjects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<CommitSubject>>;

    /// The stored message of each commit among `ids` that exists, in any order.
    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<Vec<(ObjectId, String)>>;

    /// Ids of at most `limit` commits whose hex starts with `prefix` (lowercase).
    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<ObjectId>>;

    /// At most `limit` commits, newest first, strictly older than commit `before` when given: those reachable from
    /// `tip` (itself included), or every commit of the repository when `tip` is `None`.
    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> Result<Vec<Commit>>;

    /// Like `commits`, keeping only those `filter` matches; `limit` counts matches, so a page is full while more exist.
    async fn commits_matching(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<Vec<Commit>> {
        let before = before.copied().map(CommitCursor::After);
        let page = self
            .commits_page(repo, tip, before.as_ref(), filter, limit)
            .await?;
        Ok(page.commits)
    }

    /// `commits_matching` from a cursor, with the cursor of the next page while more match.
    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&CommitCursor>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<CommitListing>;

    /// Commits reachable from `tips` and not from `haves` (unknown ids are ignored), parents before children in the
    /// order stored, only those stored after commit `after`, at most `limit`. `InvalidRequest` when either walk would
    /// pass `max_examined` commits.
    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> Result<Vec<Commit>>;

    /// Whether `ancestor` is `descendant` or one of its ancestors.
    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Result<bool>;

    /// Those of `commits` that are `descendant` or one of its ancestors, in one walk.
    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> Result<HashSet<ObjectId>>;

    /// What the history of `roots`, stored commits, did with each of `paths` under any spelling (decision #2666).
    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> Result<PathHistory>;

    /// The path's revision at `commit`: its highest-numbered revision made in the commit or an ancestor. A deletion
    /// revision counts: it is the pointer a later write is based on.
    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<Revision>>;

    /// The file `commit`'s tree holds at `path`, or `None`. Exclusive: the current revision. Shared: the last commit that
    /// changed the entry, as git says. Walks history only while the commit is unindexed.
    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileVersion>>;

    /// The commit that last changed each entry of the folder `dir` (the root when `None`) in `commit`'s tree, keyed by
    /// name and whether it is a folder. Never walks history in a store that keeps an index: empty while unindexed.
    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> Result<HashMap<(String, bool), ObjectId>>;

    /// The newest removal of a `path` absent from `commit`: the removing commit and the file it removed. Walks history,
    /// at a cost that grows with the commits since the removal, so no read may use it.
    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileVersion>>;

    /// `revision_at` for each of `paths` that has one, in any order, walking the history once.
    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>>;

    /// The commit that made the policy file `commit` holds, a deletion included. A store may keep it per commit so the
    /// read does not walk the history.
    async fn policy_pointer(&self, repo: &RepoId, commit: &ObjectId) -> Result<Option<ObjectId>> {
        let policy = RepoPath::from_stored(crate::rules::POLICY_PATH)?;
        let found = self.revision_at(repo, commit, &policy).await?;
        Ok(found.map(|r| r.commit))
    }

    /// Where `commit` comes in the order the repository's commits were stored; `None` if it has none such.
    async fn commit_seq(&self, repo: &RepoId, commit: &ObjectId) -> Result<Option<u64>>;

    /// The repositories whose default branch had removed the policy file when the store was upgraded to a server that no
    /// longer enforces the removed file. Waits for another copy of the server that holds them.
    async fn removed_policies(&self) -> Result<RemovedPolicies>;

    /// Takes `repo` off `removed_policies`, its change of policy applied.
    async fn removed_policy_settled(&self, repo: &RepoId) -> Result<()>;

    /// Holds the claim to apply `repo`'s change of policy against every other copy of the server until dropped.
    async fn policy_claim(&self, repo: &RepoId) -> Result<Box<dyn std::any::Any + Send>>;

    /// The commit of the policy file whose change of policy was last applied to `repo`.
    async fn applied_policy(&self, repo: &RepoId) -> Result<Option<ObjectId>>;

    /// Records the policy made by `commit` as applied; one stored earlier never replaces it.
    async fn set_applied_policy(&self, repo: &RepoId, commit: &ObjectId) -> Result<()>;

    /// Up to `limit` repositories, none of `except`, whose default branch holds a policy file newer than the applied one.
    async fn pending_policies(&self, limit: usize, except: &[RepoId]) -> Result<Vec<RepoId>>;

    /// The revisions the commit's pointer cache records, ordered by path: the paths whose revision differs from its
    /// first parent's, including those a merge adopted from the other parent.
    async fn commit_pointers(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>>;

    /// Of `paths`, the line revision of each whose nearest first-parent record at `commit` is a line row, not a
    /// pointer; any other path's line revision is the one it shows.
    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>>;

    /// The line rows `commit` itself recorded, as `(path, revision)`, ordered by path.
    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> Result<Vec<(RepoPath, RevisionId)>>;

    /// Every revision number a line row names for any of `paths`, on any branch.
    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> Result<Vec<(RepoPath, RevisionId)>>;

    /// The revision numbers the commits among `commits` point `path` at.
    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> Result<Vec<RevisionId>>;

    /// Whether a commit of the repository, on any branch, names `content`; a piece of a file is not named.
    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> Result<bool>;

    /// The recorded length of each of `contents` a commit of the repository names; others, or with none recorded, are left out.
    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>>;

    /// The number new revisions are above: 0 unless the store has had to skip numbers.
    async fn revision_floor(&self) -> Result<u64>;

    /// The length of each of `ids` uploaded to the repository; others are left out.
    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>>;

    /// Records that `repo` may reference the uploaded object `id` of `size` bytes. A new record that takes the
    /// repository's unreferenced uploads past `cap` bytes is `StorageLimitReached` and is not kept. On success the
    /// upload's `reservation` is consumed and its bytes stop counting as held; any newly counted unreferenced bytes
    /// are added in the same step. On failure the reservation survives and stays releasable.
    async fn record_upload(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        cap: u64,
        reservation: UploadReservation,
    ) -> Result<()> {
        self.record_upload_pieces(repo, id, size, &[], cap, reservation)
            .await
    }

    /// `record_upload` for an object the server cut into `pieces` (in order, with their lengths; empty when stored
    /// whole): the object's record keeps the list and each piece gets a record of its own, in the same step.
    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: UploadReservation,
    ) -> Result<()>;

    /// Records an LFS object for `repo`; `false` (and nothing changes) if the repository already has that oid. Under
    /// `cap`, a new object that takes the owner's or the repository's revision and LFS bytes past it is refused and
    /// not kept, atomically with the record and with a check-in. LFS objects never count as unreferenced uploads.
    async fn record_lfs_object(
        &self,
        repo: &RepoId,
        object: &LfsObject,
        cap: Option<StorageCap>,
    ) -> Result<bool> {
        self.record_lfs_object_pieces(repo, object, &[], cap).await
    }

    /// `record_lfs_object` for an object the server cut into `pieces`; each counts once for the repository.
    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<StorageCap>,
    ) -> Result<bool>;

    /// What the repository's object record adds up to; all zero for one that holds nothing recorded.
    async fn repo_storage(&self, repo: &RepoId) -> Result<RepoStorage>;

    async fn lfs_object(&self, repo: &RepoId, oid: &str) -> Result<Option<LfsObject>>;

    /// Bytes of the repository's LFS objects.
    async fn lfs_bytes(&self, repo: &RepoId) -> Result<u64>;

    /// The open resumable upload of `oid` in `repo`, expired or not.
    async fn tus_session(&self, repo: &RepoId, oid: &str) -> Result<Option<TusSession>>;

    /// Opens `session`, or returns the one already open for that oid. A new session for an owner already holding
    /// `max_open` sessions is `UploadsBusy`.
    async fn tus_open(&self, session: &TusSession, max_open: usize) -> Result<TusSession>;

    /// Claims the session for an append of the bytes in `range` until `busy_until`, unless it is missing, not
    /// `owner`'s, expired at `now`, held, at another offset or too short for the range.
    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: DateTime<Utc>,
        busy_until: DateTime<Utc>,
    ) -> Result<TusClaim>;

    /// Ends the append claimed with `busy_until`: adds `part` and `created`, sets the expiry and frees the session.
    /// A session that reaches its size is removed. `None` when the claim is gone (swept, or lapsed and retaken).
    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: DateTime<Utc>,
    ) -> Result<Option<TusSession>>;

    /// Removes `owner`'s session unless an append holds it at `now`; its stored bytes become failed-upload bytes.
    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: DateTime<Utc>,
    ) -> Result<TusCancel>;

    /// Removes and returns every session that expired at `now` and that no append holds, only `repo`'s when given;
    /// their stored bytes become failed-upload bytes.
    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<TusSession>>;

    /// Upload folders of sessions that ended (finished, cancelled or lapsed) and are not yet removed, whose time to be
    /// taken has come, earliest first and at most 500; only `repo`'s when given. The time is the database's.
    /// A finished upload's folder is held back while its join runs; the rest are due at once.
    async fn tus_removals_due(&self, repo: Option<&RepoId>) -> Result<Vec<(RepoId, UploadId)>>;

    /// Moves the time a pending removal may be taken to `hold` from now (the database's time); nothing if it is gone.
    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &UploadId,
        hold: chrono::Duration,
    ) -> Result<()>;

    /// Whether a removal of the folder is pending, so someone else owns taking it away.
    async fn tus_removal_pending(&self, repo: &RepoId, upload: &UploadId) -> Result<bool>;

    /// Forgets the pending removal of an upload folder once it is removed.
    async fn tus_removal_done(&self, repo: &RepoId, upload: &UploadId) -> Result<()>;

    /// Every upload folder a session or a pending removal still owns, in any repository.
    async fn tus_owned_uploads(&self) -> Result<Vec<(RepoId, UploadId)>>;

    /// Records `bytes` that a failed upload into `repo` stored and left for cleanup. They count against the owner's,
    /// the resource owner's and the repository's storage until reclaimed. The time is the database's.
    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> Result<()>;

    /// Forgets the failed-upload bytes of `repo` (every repository when `None`) recorded at least `older_than` ago,
    /// once cleanup removed them; returns the bytes released.
    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> Result<u64>;

    /// Bytes stored by the open uploads of `repo`, and by the folders of cancelled or lapsed ones not yet removed.
    async fn tus_held_bytes(&self, repo: &RepoId) -> Result<u64>;

    /// `tus_held_bytes` for every repository `owner` owns.
    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> Result<u64>;

    /// Whether `repo` has recorded the object `id` in `area`: an upload for content, an LFS object for LFS.
    async fn object_is_recorded(&self, repo: &RepoId, area: Area, id: &ObjectId) -> Result<bool>;

    /// Every object repository metadata names (revision content, recorded uploads, LFS objects, repository
    /// icons) with its repository, owner and area, each once and in no promised order; only `repo`'s when given.
    fn referenced_objects(&self, repo: Option<&RepoId>) -> BoxStream<'_, Result<Referenced>>;

    /// Like `record_upload` for the object assembled from `chunks`, which must all be known to `repo` (else
    /// `ObjectMissing`); the chunks stop counting as unreferenced uploads.
    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> Result<()>;

    /// Holds `bytes` against `repo`'s unreferenced-upload budget, counting the uploads still in flight, until released
    /// or `ttl_secs` after `now`. Over `cap` is `StorageLimitReached`; the check and the hold are one atomic step.
    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: DateTime<Utc>,
        ttl_secs: i64,
    ) -> Result<UploadReservation>;

    /// Drops a hold; releasing one that is gone is not an error.
    async fn release_upload(&self, repo: &RepoId, reservation: UploadReservation) -> Result<()>;

    /// The ids among `ids` that `repo` may not reference: neither uploaded through it nor named by one of its
    /// revisions. Says nothing about what the object store holds.
    async fn unknown_objects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<ObjectId>>;

    /// The recorded lengths of `ids` in `repo`; one with no record or a length of 0 is left out.
    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>>;

    /// Bytes `repo` holds in uploads that no revision of it names yet, assembled chunks excluded.
    async fn unreferenced_bytes(&self, repo: &RepoId) -> Result<u64>;

    /// The body of a stored git tree, as `commit.tree` and the entries inside it name them.
    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Vec<u8>>>;

    /// `get_tree` for each stored one of `ids`, in order, ending before their bodies pass `max_bytes`; the first stored
    /// one is returned whatever its size.
    async fn get_trees(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        max_bytes: usize,
    ) -> Result<Vec<(ObjectId, Vec<u8>)>> {
        let (mut found, mut bytes) = (Vec::new(), 0);
        for id in ids {
            let Some(body) = self.get_tree(repo, id).await? else {
                continue;
            };
            bytes += body.len();
            if bytes > max_bytes && !found.is_empty() {
                break;
            }
            found.push((*id, body));
        }
        Ok(found)
    }

    /// The commits of every branch at which `path` or a folder above it appeared, vanished or changed between file and
    /// folder against the commit's first parent, under the topmost name only: outermost name first, then oldest. Derived
    /// data, complete once the start-up fill of the commit index has run.
    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> Result<Vec<crate::tree_index::PathEvent>>;

    /// The repository's state as of `commit`: for every path it holds, its highest-numbered revision made in `commit`
    /// or an ancestor, ordered by path. A path whose revision deletes it is left out. `commit` must exist.
    async fn snapshot(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>>;

    /// `snapshot` limited to paths that start with `prefix` and sort after `after`, at most `limit` of them.
    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>>;

    /// The counts of `commit`'s snapshot; the cost does not grow with the repository. `CommitNotFound` for an unknown commit.
    async fn head_counts(&self, repo: &RepoId, commit: &ObjectId) -> Result<HeadCounts>;

    /// The newest revision of each path that has one, on any branch, ordered by path, for paths after `after`; at most `limit`.
    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>>;

    /// One path's revisions, oldest first; with `within`, only those made in that commit or an ancestor.
    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> Result<Vec<Revision>>;

    /// At most `limit` of one path's revisions, in the order and from the revision `seek` says; with `within`, only
    /// those made in that commit or an ancestor.
    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: PathSeek,
        limit: usize,
    ) -> Result<Vec<Revision>>;

    /// The commits named by id or number, those that exist, with up to `window` more numbered just below the lowest.
    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> Result<Vec<HistoryCommit>>;

    /// The revisions `commit` made that are not recorded as shared, by path bytewise descending; with `below`, only
    /// paths sorting before it.
    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>>;

    /// `path`'s revisions that are not recorded as shared and were made in `within` or an ancestor, each with its
    /// commit's number, highest first; with `below`, only lower numbers.
    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, Revision)>>;

    /// The commit that last changed the file at `path` as of `commit`, from the path index; `None` when it cannot tell.
    async fn path_last_change(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<ObjectId>>;

    /// The first of `from` and the first parents below it whose number is among `numbers`.
    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> Result<Option<ObjectId>>;

    /// The recorded authors of the history of each of `commits` that has a record.
    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Vec<String>>>;

    /// Records who pushed `commit`, `branch`'s head, and its ancestors, in place of the branch's last record.
    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> Result<()>;

    /// Registers the repository; `RepoExists` if the owner already has one with that name.
    async fn create_repo(&self, repo: RepoRecord) -> Result<RepoRecord> {
        self.create_repo_capped(repo, None).await
    }

    /// Like `create_repo`, but an owner that already has `max_repos` repositories gets `RepoLimitReached`; the
    /// count and the insert are one atomic step.
    async fn create_repo_capped(
        &self,
        repo: RepoRecord,
        max_repos: Option<u64>,
    ) -> Result<RepoRecord> {
        self.create_repo_capped_with_events(repo, crate::branch::DEFAULT_BRANCH, max_repos, &[])
            .await
    }

    /// Like `create_repo_capped` with `default_branch` as the empty default branch, queueing `events` in the same
    /// transaction; a refused create queues nothing.
    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[EventDraft],
    ) -> Result<RepoRecord>;

    /// Registers `fork` (whose `fork_of` names the source) with the copy of the source's branches, tags, commits, trees,
    /// revisions, recorded uploads and LFS objects that `copy` picks, never its locks, upload sessions or pull requests.
    /// `limits` are checked in the same step: `RepoExists`, `RepoLimitReached`, `ForkLimitReached` or
    /// `ForkStorageLimitReached` (over the bytes copied), and a refused fork leaves nothing behind and queues nothing.
    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &ForkCopy,
        limits: ForkLimits,
        events: &[EventDraft],
    ) -> Result<RepoRecord>;

    /// The contents, with their lengths, of the trees and revisions a `ForkCopy::DefaultBranch` fork of `repo` at `head`
    /// keeps.
    async fn fork_contents(&self, repo: &RepoId, head: &ObjectId) -> Result<Vec<(ObjectId, u64)>>;

    /// The repositories forked from `source`, ordered by owner, then name.
    async fn list_forks(&self, source: &RepoId) -> Result<Vec<RepoRecord>>;

    /// At most `limit` forks of `source` ordered by owner, then name (bytewise), strictly after `after` when given. A
    /// store may override this with a query.
    async fn list_forks_page(
        &self,
        source: &RepoId,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let mut all = self.list_forks(source).await?;
        all.retain(|r| {
            after.is_none_or(|(o, n)| (r.owner.as_str(), r.name.as_str()) > (o.as_str(), n))
        });
        all.sort_by(|a, b| (a.owner.as_str(), &a.name).cmp(&(b.owner.as_str(), &b.name)));
        all.truncate(limit);
        Ok(all)
    }

    async fn count_forks(&self, source: &RepoId) -> Result<u64>;

    async fn find_repo(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>>;

    /// The repository an old `owner/name` address was moved from by a rename of `owner`, for a lookup that found no
    /// live repository there.
    async fn find_repo_redirect(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>>;

    /// Moves every repository of `old` to `new` and leaves a redirect from each old address, and hands the locks,
    /// branches and pull request records naming `old` to `new`. Returns the moved repositories as they now stand.
    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<RepoRecord>>;

    async fn get_repo(&self, id: &RepoId) -> Result<Option<RepoRecord>>;

    /// The repositories among `ids` that exist, in any order. A store may override this with one query.
    async fn repos_by_id(&self, ids: &[RepoId]) -> Result<Vec<RepoRecord>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.extend(self.get_repo(id).await?);
        }
        Ok(out)
    }

    /// Ordered by owner, then name.
    async fn list_repos(&self, owner: Option<&UserId>) -> Result<Vec<RepoRecord>>;

    /// At most `limit` public repositories ordered by owner, then name, strictly after `after` (owner, name) when given.
    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>>;

    /// At most `limit` repositories of any visibility ordered by owner, then name (bytewise), strictly after `after`
    /// when given, whose `owner/name` contains `query` (lowercase). A store may override this with a query.
    async fn list_repos_page(
        &self,
        query: Option<&str>,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let mut all = self.list_repos(None).await?;
        all.retain(|r| {
            after.is_none_or(|(o, n)| (r.owner.as_str(), r.name.as_str()) > (o.as_str(), n))
                && query.is_none_or(|q| r.address().to_lowercase().contains(q))
        });
        all.sort_by(|a, b| (a.owner.as_str(), &a.name).cmp(&(b.owner.as_str(), &b.name)));
        all.truncate(limit);
        Ok(all)
    }

    /// `RepoNotFound` for an unknown id, `RepoExists` if the new name is taken; a rejected update changes nothing.
    /// `default_branch` names a branch whose policy file revision equals the default's (`DefaultBranchPolicy`), else
    /// `BranchNotFound`; a repository with no commits takes any name, and a replaced empty default is removed. A branch
    /// head outside `default_heads` is `PolicyChanged`.
    async fn update_repo(&self, id: &RepoId, update: RepoUpdate) -> Result<RepoRecord> {
        self.update_repo_with_events(id, update, &[]).await
    }

    /// Like `update_repo`, queueing `events` in the same transaction; a rejected update queues nothing.
    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[EventDraft],
    ) -> Result<RepoRecord>;

    /// Removes the repository with its locks and revisions; false if it is not registered.
    async fn delete_repo(&self, id: &RepoId) -> Result<bool> {
        self.delete_repo_with_events(id, &[], None).await
    }

    /// Like `delete_repo`, queueing `events` in the same transaction when a repository was removed. A store that keeps the
    /// audit log appends `audit` to the repository's in it too; another ignores it. `ServerBusy`, with nothing changed, when
    /// a write to the repository or an account's rename holds the deletion up for long.
    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[EventDraft],
        audit: Option<&NewAuditEvent>,
    ) -> Result<bool>;

    /// Queues events of a change that is already committed, such as an applied policy or a membership change. They
    /// are not in that change's transaction: a crash between the two loses them.
    async fn queue_detached(&self, events: &[EventDraft]) -> Result<()>;

    /// Pull request storage; the repository's data goes with it when the repository is deleted.
    fn pulls(&self) -> &dyn crate::pull::PullStore;

    /// Issue storage; it goes with the repository too.
    fn issues(&self) -> &dyn crate::issue::IssueStore;

    /// Repositories and bytes of everything the owner owns; `members` is left unset. Each piece of content counts
    /// once per repository.
    async fn owner_usage(&self, owner: &UserId) -> Result<Usage>;

    async fn repo_usage(&self, repo: &RepoId) -> Result<RepoUsage>;

    /// `repo_usage` of each repository.
    async fn repo_usages(&self, repos: &[RepoId]) -> Result<HashMap<RepoId, RepoUsage>> {
        let mut out = HashMap::new();
        for repo in repos {
            out.insert(repo.clone(), self.repo_usage(repo).await?);
        }
        Ok(out)
    }

    /// `count_forks` of each repository.
    async fn fork_counts(&self, sources: &[RepoId]) -> Result<HashMap<RepoId, u64>> {
        let mut out = HashMap::new();
        for source in sources {
            out.insert(source.clone(), self.count_forks(source).await?);
        }
        Ok(out)
    }

    /// Counted bytes by top-level folder and the largest paths, by the path that first kept them.
    async fn repo_breakdown(&self, repo: &RepoId) -> Result<RepoBreakdown>;

    /// Whether any revision in any repository was written by `author`; the comparison ignores case.
    async fn author_appears(&self, author: &UserId) -> Result<bool>;
}
