//! A store wrapper that counts the calls made through it, to show a request's cost does not grow with history.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::Utc;

use super::Store;
use crate::RevisionId;
use crate::{MetadataStore, ObjectId, RepoId, RepoPath, RepoRecord, RepoUpdate, UserId};

pub struct CountingStore {
    inner: Store,
    calls: AtomicUsize,
    scans: AtomicUsize,
    reads: AtomicUsize,
    policy_lookups: AtomicUsize,
}

impl CountingStore {
    pub fn new(inner: Store) -> Arc<Self> {
        Arc::new(Self {
            inner,
            calls: AtomicUsize::new(0),
            scans: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            policy_lookups: AtomicUsize::new(0),
        })
    }

    fn count(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    /// The unfiltered `list_repos` calls since the last reading.
    pub fn take_full_scans(&self) -> usize {
        self.scans.swap(0, Ordering::Relaxed)
    }

    /// The commit prefix lookups and `revisions_at` calls since the last reading.
    pub fn take_base_reads(&self) -> usize {
        self.reads.swap(0, Ordering::Relaxed)
    }

    /// The `revision_at` calls for the policy file since the last reading: each may search the history for it.
    pub fn take_policy_lookups(&self) -> usize {
        self.policy_lookups.swap(0, Ordering::Relaxed)
    }

    /// The calls since the last reading.
    pub fn take(&self) -> usize {
        self.calls.swap(0, Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl MetadataStore for CountingStore {
    fn pulls(&self) -> &dyn crate::pull::PullStore {
        self.inner.pulls()
    }

    fn issues(&self) -> &dyn crate::issue::IssueStore {
        self.inner.issues()
    }

    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<chrono::Duration>,
        base: Option<crate::LockBase<'_>>,
        take_over: bool,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LockGrant> {
        self.count();
        self.inner
            .acquire_lock_with_events(
                repo, path, who, now, expires_at, max_locks, max_hold, base, take_over, events,
                audit,
            )
            .await
    }

    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &crate::Claimant,
        paths: Option<&[RepoPath]>,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_hold: Option<chrono::Duration>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<crate::LeaseRenewal> {
        self.count();
        self.inner
            .renew_locks(repo, who, paths, now, expires_at, max_hold, audit)
            .await
    }

    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<()> {
        self.count();
        self.inner
            .release_lock_with_events(repo, path, who, now, events, audit)
            .await
    }

    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        acquired: Option<chrono::DateTime<Utc>>,
        events: Option<crate::LockEventBuilder<'_>>,
        audit: Option<&crate::LockAudit>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.count();
        self.inner
            .force_release_lock_with_events(repo, path, now, acquired, events, audit)
            .await
    }

    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner
            .commit_changeset_on_with_events(repo, branch, items, now, cap, events, guard)
            .await
    }

    async fn push_commits_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &crate::Claimant,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        events: Option<crate::LockEventBuilder<'_>>,
        guard: &crate::WriteGuard,
    ) -> crate::Result<crate::PushWritten> {
        self.count();
        self.inner
            .push_commits_on_with_events(repo, branch, commits, pusher, now, cap, events, guard)
            .await
    }

    async fn acquire_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
        expires_at: chrono::DateTime<Utc>,
        max_locks: u32,
    ) -> crate::Result<crate::Lock> {
        self.count();
        self.inner
            .acquire_lock(repo, path, owner, now, expires_at, max_locks)
            .await
    }

    async fn release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<()> {
        self.count();
        self.inner.release_lock(repo, path, owner, now).await
    }

    async fn force_release_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.count();
        self.inner.force_release_lock(repo, path, now).await
    }

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.count();
        self.inner.get_lock(repo, path, now).await
    }

    async fn list_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::Lock>> {
        self.count();
        self.inner.list_locks(repo, now).await
    }

    async fn lapsed_locks(
        &self,
        now: chrono::DateTime<Utc>,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.count();
        self.inner.lapsed_locks(now, limit, except).await
    }

    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<u64> {
        self.count();
        self.inner.remove_unregistered_lapsed_locks(repo, now).await
    }

    async fn expire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.count();
        self.inner
            .expire_lock_with_events(repo, path, now, events)
            .await
    }

    async fn expiring_locks(
        &self,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        limit: u32,
        except: &[RepoId],
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.count();
        self.inner.expiring_locks(now, lead, limit, except).await
    }

    async fn warn_expiring_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<Option<crate::Lock>> {
        self.count();
        self.inner
            .warn_expiring_lock_with_events(repo, path, now, lead, events)
            .await
    }

    async fn count_expiring_locks_of(
        &self,
        holder: &crate::Holder,
        repos: &[RepoId],
        now: chrono::DateTime<Utc>,
        lead: chrono::Duration,
    ) -> crate::Result<u64> {
        self.count();
        self.inner
            .count_expiring_locks_of(holder, repos, now, lead)
            .await
    }

    async fn list_locks_of(
        &self,
        holder: &crate::Holder,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.count();
        self.inner.list_locks_of(holder, now).await
    }

    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<(RepoId, crate::Lock)>> {
        self.count();
        self.inner.list_locks_in_namespace(namespace, now).await
    }

    async fn head_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        self.count();
        self.inner.head_revision(repo, path).await
    }

    async fn commit_changeset_on(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<crate::ChangesetItem>,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner
            .commit_changeset_on(repo, branch, items, now, cap)
            .await
    }

    async fn push_commits_on(
        &self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<crate::PushedCommit>,
        pusher: &UserId,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner
            .push_commits_on(repo, branch, commits, pusher, now, cap)
            .await
    }

    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: crate::merge::MergeWrite,
        now: chrono::DateTime<Utc>,
        cap: Option<crate::StorageCap>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::merge::MergeWritten> {
        self.count();
        self.inner
            .commit_merge_on(repo, branch, merge, now, cap, guard, events)
            .await
    }

    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: chrono::DateTime<Utc>,
        guard: &crate::WriteGuard,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.count();
        self.inner
            .fast_forward_branch(repo, branch, from, to, now, guard, events)
            .await
    }

    async fn queue_detached(&self, events: &[crate::EventDraft]) -> crate::Result<()> {
        self.inner.queue_detached(events).await
    }

    async fn merge_bases(
        &self,
        repo: &RepoId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> crate::Result<Vec<ObjectId>> {
        self.count();
        self.inner.merge_bases(repo, a, b).await
    }

    async fn list_branches(&self, repo: &RepoId) -> crate::Result<Vec<crate::Branch>> {
        self.count();
        self.inner.list_branches(repo).await
    }

    async fn default_branch(&self, repo: &RepoId) -> crate::Result<Option<crate::Branch>> {
        self.count();
        self.inner.default_branch(repo).await
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Branch>> {
        self.count();
        self.inner.get_branch(repo, name).await
    }

    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: chrono::DateTime<Utc>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.count();
        self.inner
            .create_branch(repo, name, at, by, now, events)
            .await
    }

    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<()> {
        self.count();
        self.inner.delete_branch(repo, name, expected, events).await
    }

    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<crate::LockEventBuilder<'_>>,
    ) -> crate::Result<crate::Branch> {
        self.count();
        self.inner.rename_branch(repo, from, to, events).await
    }

    async fn list_tags(&self, repo: &RepoId) -> crate::Result<Vec<crate::Tag>> {
        self.count();
        self.inner.list_tags(repo).await
    }

    async fn get_tag(&self, repo: &RepoId, name: &str) -> crate::Result<Option<crate::Tag>> {
        self.count();
        self.inner.get_tag(repo, name).await
    }

    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::Tag> {
        self.count();
        self.inner
            .create_tag(repo, name, at, message, by, now)
            .await
    }

    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<crate::Tag> {
        self.count();
        self.inner.move_tag(repo, name, at, message, by, now).await
    }

    async fn delete_tag(&self, repo: &RepoId, name: &str) -> crate::Result<()> {
        self.count();
        self.inner.delete_tag(repo, name).await
    }

    async fn get_commit(
        &self,
        repo: &RepoId,
        id: &ObjectId,
    ) -> crate::Result<Option<crate::Commit>> {
        self.count();
        self.inner.get_commit(repo, id).await
    }

    async fn commits_by_id(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::Commit>> {
        self.count();
        self.inner.commits_by_id(repo, ids).await
    }

    async fn commit_subjects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<crate::CommitSubject>> {
        self.count();
        self.inner.commit_subjects(repo, ids).await
    }

    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<(ObjectId, String)>> {
        self.count();
        self.inner.commit_messages(repo, ids).await
    }

    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> crate::Result<Vec<ObjectId>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.count();
        self.inner.commits_by_prefix(repo, prefix, limit).await
    }

    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.count();
        self.inner.commits(repo, tip, before, limit).await
    }

    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&crate::log_order::CommitCursor>,
        filter: &crate::CommitFilter,
        limit: usize,
    ) -> crate::Result<crate::CommitListing> {
        self.count();
        self.inner
            .commits_page(repo, tip, before, filter, limit)
            .await
    }

    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> crate::Result<Vec<crate::Commit>> {
        self.count();
        self.inner
            .missing_commits(repo, tips, haves, after, limit, max_examined)
            .await
    }

    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> crate::Result<bool> {
        self.count();
        self.inner.is_ancestor(repo, ancestor, descendant).await
    }

    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> crate::Result<std::collections::HashSet<ObjectId>> {
        self.count();
        self.inner.ancestors_among(repo, commits, descendant).await
    }

    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.file_at(repo, commit, path).await
    }

    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> crate::Result<std::collections::HashMap<(String, bool), ObjectId>> {
        self.inner.last_changes(repo, commit, dir).await
    }

    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::FileVersion>> {
        self.inner.removal_at(repo, commit, path).await
    }

    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.count();
        self.inner.revisions_at(repo, commit, paths).await
    }

    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> crate::Result<crate::enforce::PathHistory> {
        self.count();
        self.inner.path_history(repo, roots, paths).await
    }

    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<crate::Revision>> {
        if path.as_str() == crate::rules::POLICY_PATH {
            self.policy_lookups.fetch_add(1, Ordering::Relaxed);
        }
        self.count();
        self.inner.revision_at(repo, commit, path).await
    }

    async fn policy_pointer(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Option<ObjectId>> {
        self.count();
        self.inner.policy_pointer(repo, commit).await
    }

    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<crate::Revision>> {
        self.inner.line_overrides(repo, commit, paths).await
    }

    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> crate::Result<Vec<(RepoPath, RevisionId)>> {
        self.inner.line_revisions(repo, paths).await
    }

    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> crate::Result<Vec<RevisionId>> {
        self.inner.pointed_among(repo, path, commits).await
    }

    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<(RepoPath, RevisionId)>> {
        self.inner.commit_lines(repo, commit).await
    }

    async fn commit_pointers(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner.commit_pointers(repo, commit).await
    }

    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> crate::Result<bool> {
        self.count();
        self.inner.has_content(repo, content).await
    }

    async fn removed_policies(&self) -> crate::Result<crate::RemovedPolicies> {
        self.count();
        self.inner.removed_policies().await
    }

    async fn removed_policy_settled(&self, repo: &RepoId) -> crate::Result<()> {
        self.count();
        self.inner.removed_policy_settled(repo).await
    }

    async fn policy_claim(&self, repo: &RepoId) -> crate::Result<Box<dyn std::any::Any + Send>> {
        self.count();
        self.inner.policy_claim(repo).await
    }

    async fn commit_seq(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<Option<u64>> {
        self.count();
        self.inner.commit_seq(repo, commit).await
    }

    async fn applied_policy(&self, repo: &RepoId) -> crate::Result<Option<crate::ObjectId>> {
        self.count();
        self.inner.applied_policy(repo).await
    }

    async fn set_applied_policy(
        &self,
        repo: &RepoId,
        commit: &crate::ObjectId,
    ) -> crate::Result<()> {
        self.count();
        self.inner.set_applied_policy(repo, commit).await
    }

    async fn pending_policies(
        &self,
        limit: usize,
        except: &[RepoId],
    ) -> crate::Result<Vec<RepoId>> {
        self.count();
        self.inner.pending_policies(limit, except).await
    }

    async fn revision_floor(&self) -> crate::Result<u64> {
        self.count();
        self.inner.revision_floor().await
    }

    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.count();
        self.inner.uploaded_sizes(repo, ids).await
    }

    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.count();
        self.inner.content_sizes(repo, contents).await
    }

    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        self.count();
        self.inner
            .record_upload_pieces(repo, id, size, pieces, cap, reservation)
            .await
    }

    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> crate::Result<()> {
        self.count();
        self.inner
            .record_assembled(repo, id, size, chunks, cap)
            .await
    }

    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &crate::LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<crate::StorageCap>,
    ) -> crate::Result<bool> {
        self.count();
        self.inner
            .record_lfs_object_pieces(repo, object, pieces, cap)
            .await
    }

    async fn lfs_object(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::LfsObject>> {
        self.count();
        self.inner.lfs_object(repo, oid).await
    }

    async fn repo_storage(&self, repo: &RepoId) -> crate::Result<crate::RepoStorage> {
        self.count();
        self.inner.repo_storage(repo).await
    }

    async fn lfs_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.count();
        self.inner.lfs_bytes(repo).await
    }

    async fn tus_session(
        &self,
        repo: &RepoId,
        oid: &str,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.count();
        self.inner.tus_session(repo, oid).await
    }

    async fn tus_open(
        &self,
        session: &crate::TusSession,
        max_open: usize,
    ) -> crate::Result<crate::TusSession> {
        self.count();
        self.inner.tus_open(session, max_open).await
    }

    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: chrono::DateTime<Utc>,
        busy_until: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusClaim> {
        self.count();
        self.inner
            .tus_claim(repo, oid, owner, range, now, busy_until)
            .await
    }

    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: chrono::DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: chrono::DateTime<Utc>,
    ) -> crate::Result<Option<crate::TusSession>> {
        self.count();
        self.inner
            .tus_commit(repo, oid, busy_until, part, created, expires)
            .await
    }

    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<crate::TusCancel> {
        self.count();
        self.inner.tus_cancel(repo, oid, owner, now).await
    }

    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: chrono::DateTime<Utc>,
    ) -> crate::Result<Vec<crate::TusSession>> {
        self.count();
        self.inner.tus_take_expired(repo, now).await
    }

    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> crate::Result<()> {
        self.count();
        self.inner.record_failed_upload(repo, bytes).await
    }

    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> crate::Result<u64> {
        self.count();
        self.inner.reclaim_failed_uploads(repo, older_than).await
    }

    async fn tus_held_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.count();
        self.inner.tus_held_bytes(repo).await
    }

    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> crate::Result<u64> {
        self.count();
        self.inner.tus_held_bytes_by_owner(owner).await
    }

    async fn tus_removals_due(
        &self,
        repo: Option<&RepoId>,
    ) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.count();
        self.inner.tus_removals_due(repo).await
    }

    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
        hold: chrono::Duration,
    ) -> crate::Result<()> {
        self.count();
        self.inner.tus_removal_hold(repo, upload, hold).await
    }

    async fn tus_removal_pending(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
    ) -> crate::Result<bool> {
        self.count();
        self.inner.tus_removal_pending(repo, upload).await
    }

    async fn tus_removal_done(&self, repo: &RepoId, upload: &crate::UploadId) -> crate::Result<()> {
        self.count();
        self.inner.tus_removal_done(repo, upload).await
    }

    async fn tus_owned_uploads(&self) -> crate::Result<Vec<(RepoId, crate::UploadId)>> {
        self.count();
        self.inner.tus_owned_uploads().await
    }

    async fn object_is_recorded(
        &self,
        repo: &RepoId,
        area: crate::Area,
        id: &ObjectId,
    ) -> crate::Result<bool> {
        self.count();
        self.inner.object_is_recorded(repo, area, id).await
    }

    fn referenced_objects(
        &self,
        repo: Option<&RepoId>,
    ) -> futures_util::stream::BoxStream<'_, crate::Result<crate::Referenced>> {
        self.count();
        self.inner.referenced_objects(repo)
    }

    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, u64>> {
        self.count();
        self.inner.recorded_sizes(repo, ids).await
    }

    async fn unknown_objects(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> crate::Result<Vec<ObjectId>> {
        self.count();
        self.inner.unknown_objects(repo, ids).await
    }

    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: chrono::DateTime<chrono::Utc>,
        ttl_secs: i64,
    ) -> crate::Result<crate::UploadReservation> {
        self.count();
        self.inner
            .reserve_upload(repo, bytes, cap, now, ttl_secs)
            .await
    }

    async fn release_upload(
        &self,
        repo: &RepoId,
        reservation: crate::UploadReservation,
    ) -> crate::Result<()> {
        self.count();
        self.inner.release_upload(repo, reservation).await
    }

    async fn unreferenced_bytes(&self, repo: &RepoId) -> crate::Result<u64> {
        self.count();
        self.inner.unreferenced_bytes(repo).await
    }

    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> crate::Result<Option<Vec<u8>>> {
        self.count();
        self.inner.get_tree(repo, id).await
    }

    async fn get_trees(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        max_bytes: usize,
    ) -> crate::Result<Vec<(ObjectId, Vec<u8>)>> {
        self.count();
        self.inner.get_trees(repo, ids, max_bytes).await
    }

    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> crate::Result<Vec<crate::tree_index::PathEvent>> {
        self.count();
        self.inner.path_events(repo, path).await
    }

    async fn snapshot(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner.snapshot(repo, commit).await
    }

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> crate::Result<Option<crate::Revision>> {
        self.count();
        self.inner.get_revision(repo, path, id).await
    }

    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner
            .snapshot_page(repo, commit, prefix, after, limit)
            .await
    }

    async fn head_counts(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> crate::Result<crate::HeadCounts> {
        self.count();
        self.inner.head_counts(repo, commit).await
    }

    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner.list_head_revisions(repo, after, limit).await
    }

    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner.history(repo, path, within).await
    }

    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: crate::PathSeek,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner
            .history_page(repo, path, within, seek, limit)
            .await
    }

    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> crate::Result<Vec<crate::HistoryCommit>> {
        self.count();
        self.inner.history_commits(repo, ids, numbers, window).await
    }

    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> crate::Result<Vec<crate::Revision>> {
        self.count();
        self.inner.history_rows(repo, commit, below, limit).await
    }

    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> crate::Result<Vec<(u64, crate::Revision)>> {
        self.count();
        self.inner
            .history_path_rows(repo, path, within, below, limit)
            .await
    }

    async fn path_last_change(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> crate::Result<Option<ObjectId>> {
        self.count();
        self.inner.path_last_change(repo, commit, path).await
    }

    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> crate::Result<Option<ObjectId>> {
        self.count();
        self.inner.history_first_parent(repo, from, numbers).await
    }

    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> crate::Result<std::collections::HashMap<ObjectId, Vec<String>>> {
        self.count();
        self.inner.author_records(repo, commits).await
    }

    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> crate::Result<()> {
        self.count();
        self.inner
            .put_author_record(repo, branch, commit, authors)
            .await
    }

    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &crate::ForkCopy,
        limits: crate::ForkLimits,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.inner
            .fork_repo_with_events(fork, copy, limits, events)
            .await
    }

    async fn fork_contents(
        &self,
        repo: &RepoId,
        head: &ObjectId,
    ) -> crate::Result<Vec<(ObjectId, u64)>> {
        self.count();
        self.inner.fork_contents(repo, head).await
    }

    async fn list_forks(&self, source: &RepoId) -> crate::Result<Vec<RepoRecord>> {
        self.inner.list_forks(source).await
    }

    async fn count_forks(&self, source: &RepoId) -> crate::Result<u64> {
        self.inner.count_forks(source).await
    }

    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.count();
        self.inner
            .create_repo_capped_with_events(repo, default_branch, max_repos, events)
            .await
    }

    async fn find_repo(&self, owner: &UserId, name: &str) -> crate::Result<Option<RepoRecord>> {
        self.count();
        self.inner.find_repo(owner, name).await
    }

    async fn find_repo_redirect(
        &self,
        owner: &UserId,
        name: &str,
    ) -> crate::Result<Option<RepoRecord>> {
        self.count();
        self.inner.find_repo_redirect(owner, name).await
    }

    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.count();
        self.inner.rename_owner(old, new, now).await
    }

    async fn get_repo(&self, id: &RepoId) -> crate::Result<Option<RepoRecord>> {
        self.count();
        self.inner.get_repo(id).await
    }

    async fn repos_by_id(&self, ids: &[RepoId]) -> crate::Result<Vec<RepoRecord>> {
        self.count();
        self.inner.repos_by_id(ids).await
    }

    async fn list_repos(&self, owner: Option<&UserId>) -> crate::Result<Vec<RepoRecord>> {
        self.count();
        if owner.is_none() {
            self.scans.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.list_repos(owner).await
    }

    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> crate::Result<Vec<RepoRecord>> {
        self.count();
        self.inner.list_public_repos(after, limit).await
    }

    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[crate::EventDraft],
    ) -> crate::Result<RepoRecord> {
        self.count();
        self.inner.update_repo_with_events(id, update, events).await
    }

    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[crate::EventDraft],
        audit: Option<&crate::NewAuditEvent>,
    ) -> crate::Result<bool> {
        self.count();
        self.inner.delete_repo_with_events(id, events, audit).await
    }

    async fn owner_usage(&self, owner: &UserId) -> crate::Result<crate::Usage> {
        self.count();
        self.inner.owner_usage(owner).await
    }

    async fn repo_usage(&self, repo: &RepoId) -> crate::Result<crate::RepoUsage> {
        self.count();
        self.inner.repo_usage(repo).await
    }

    async fn repo_breakdown(&self, repo: &RepoId) -> crate::Result<crate::RepoBreakdown> {
        self.count();
        self.inner.repo_breakdown(repo).await
    }

    async fn author_appears(&self, author: &UserId) -> crate::Result<bool> {
        self.count();
        self.inner.author_appears(author).await
    }
}
