//! In-memory stores for tests and the dev server; one `Mutex` makes each primitive atomic.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pyn_object::{FileMode, ObjectId};

use crate::access::{
    AccessMode, AccountKind, AccountRecord, AccountStatus, InvitationAccept, InvitationCreate,
    InvitationGrant, InviteId, InviteRecord, MaybeKnown, NewAccount, OrgInvitation, OrgRole,
    Permission, RegistrationMode, Role, RoleDefinitions, ServerInvitation, ServerSettings,
    ServiceCredentialRecord, SessionRecord, SignupStage, SshKeyRecord, TeamRecord, TokenId,
    TokenRecord, VerificationRecord, agent_name_key, last_use_is_stale,
};
use crate::access_service::{
    AccessStore, AccountDisable, AdminRevoke, CredentialInsert, MembershipEvent, OrgDeleteMark,
    OrgMemberChange, RevokeAll, Revoked, RoleReplace,
};
use crate::access_session::{
    AccessSessionEnd, AccessSessionReach, AccessSessionRecord, OVERFLOW_ROUTE, ReachNote,
};
use crate::account_self::{
    AccountEmail, CommitEmailChange, CommitEmailChoice, EmailAdd, EmailRemove, PrimaryChange,
    RenameOutcome,
};
use crate::announcement::{Announcement, AnnouncementEdit, NewAnnouncement};
use crate::audit::{
    AuditEvent, AuditQuery, AuditScope, AuditStore, LockAudit, NewAuditEvent, brief,
};
use crate::branch::{Branch, DEFAULT_BRANCH, conflicts};
use crate::collision;
use crate::commit_record::{CommitDraft, LinkGuard, TreeChange, TreeEdit, draft_commit};
use crate::deletion::{AccountDeletion, AccountPurge, DeletionSchedule, NameReservation};
use crate::deletion::{QueuedRemoval, Removal};
use crate::enforce::{
    PathHistory, PathKeys, PolicyStamp, WriteGuard, changed_by_push, changes_presence, push_bases,
};
use crate::error::{PynError, Result};
use crate::history::{HistoryCommit, PathSeek};
use crate::holder::{Claimant, Holder};
use crate::limit_events::{
    AgentRelease, AgentReleaseBuilder, BranchAction, BranchEvent, BranchMove, LimitsEvent,
    LockChange, LockEventBuilder, PolicyMove, RevisionKind,
};
use crate::limits::{
    FolderUsage, Limits, LimitsChange, PathUsage, RepoBreakdown, RepoUsage, StorageCap, Usage,
    top_folder,
};
use crate::log_order::{CommitCursor, LogNode, LogQueue, Queued, after_cursor, corrected_times};
use crate::merge::{MergeWrite, MergeWritten};
use crate::oidc::{
    ExternalCreate, ExternalIdentity, IdentityLink, IdentityUnlink, NewExternalAccount, OidcFlow,
};
use crate::org_settings::{OrgSettings, OrgSettingsChange};
use crate::preferences::{Preferences, PreferencesUpdate};
use crate::profile::{
    Avatar, OrgProfile, OrgProfileFields, OwnerProfile, Profile, ProfileFields, ProfileVisibility,
};
use crate::range_walk::{RangeGraph, RangeWalk, judge};
use crate::ratelimit::{RateLimitStore, RateState};
use crate::repo::{
    ForkCopy, ForkLimits, RepoRecord, RepoUpdate, Visibility, blob_ids, subtree_ids,
};
use crate::repo_policy::{
    CreationEffect, CreationRule, CreationScope, CreationSubject, MemberCreation, RepoPolicy,
};
use crate::resource_owner::{ResourceOwner, ResourceOwnerDelete, ResourceOwnerMove};
use crate::rules::{Mode, POLICY_PATH};
use crate::service::CommitListing;
use crate::store::{
    LeaseRenewal, LockBase, LockGrant, MetadataStore, PushWritten, RemovedPolicies, RemovedPolicy,
    UploadReservation,
};
use crate::sync::Locked;
use crate::tag::Tag;
use crate::tree::HeadCounts;
use crate::two_factor::{
    ChallengeRecord, FactorRecord, FactorRemoval, NoticeRecord, PasskeyRecord, TwoFactorPolicy,
};
use crate::types::FileVersion;
use crate::types::{
    AccountId, ChangesetItem, Commit, CommitFilter, CommitSubject, LfsObject, Lock, Person,
    PushedCommit, RepoId, RepoPath, Revision, RevisionId, TusCancel, TusClaim, TusSession, UserId,
};
use crate::watch::{Notification, WatchLevel};
use crate::webhook::{
    Counted, Delivery, DeliveryQuery, DeliveryStatus, DueDelivery, EventDraft, Jitter,
    MAX_ACTIVE_SECRETS, NewSecret, NewSubscription, OutboxEvent, Subscription, SubscriptionCap,
    SubscriptionUpdate, WebhookScope, WebhookSecret, WebhookStore, is_repository_event,
    retry_delay,
};
use pyn_object::{fold_key, path_key};

mod issues;
mod object_record;
mod objects;
pub use objects::{MemoryObjectStore, MemorySpaceStore};
mod pulls;
mod reviews;
mod self_service;
#[cfg(test)]
mod tests;
mod two_factor;
mod watches;
use watches::WatchRegistry;

type Key = (RepoId, RepoPath);

#[derive(Default, Clone)]
struct State {
    locks: HashMap<Key, Lock>,
    /// Agent tokens that no longer work: revoked, or their account disabled or gone.
    stopped_agents: HashSet<TokenId>,
    /// Owners that do not allow agent tokens.
    blocked_owners: HashSet<UserId>,
    /// The expiry each path's `lock.expiring` was raised for.
    expiry_warned: HashMap<Key, DateTime<Utc>>,
    revisions: HashMap<Key, Vec<Revision>>,
    /// Versions written per path, which `repo_usage` counts.
    versions: HashMap<Key, u64>,
    repos: HashMap<RepoId, RepoRecord>,
    /// What `removed_policies` lists.
    removed_policies: BTreeMap<RepoId, ObjectId>,
    /// The commit of the policy each repository has had applied.
    applied_policies: BTreeMap<RepoId, ObjectId>,
    /// Every commit of each repository in the order written; the records carry no revisions.
    commits: HashMap<RepoId, Vec<Commit>>,
    trees: HashMap<(RepoId, ObjectId), Vec<u8>>,
    /// Set by tests: tree reads fail as a store that timed out.
    trees_unreadable: bool,
    /// Set by tests: new revisions are numbered above it, as in a restored database.
    revision_floor: u64,
    /// Who pushed each commit.
    pushed_by: HashMap<(RepoId, ObjectId), UserId>,
    /// Who pushed a commit and its ancestors, for those asked about.
    author_records: HashMap<(RepoId, String), (ObjectId, Vec<String>)>,
    branches: HashMap<RepoId, Vec<Branch>>,
    tags: HashMap<RepoId, Vec<Tag>>,
    /// Per commit, the paths whose revision differs from its first parent's: the revisions the commit made.
    pointers: HashMap<(RepoId, ObjectId), Vec<(RepoPath, RevisionId)>>,
    lines: HashMap<(RepoId, ObjectId), Vec<(RepoPath, RevisionId)>>,
    /// The object record: every stored piece of content of each repository.
    objects: HashMap<(RepoId, ObjectId), object_record::ObjectRow>,
    /// The pieces of the LFS objects stored in pieces: each piece counts once for its repository.
    lfs_lists: HashMap<(RepoId, String), Vec<(ObjectId, u64)>>,
    lfs: HashMap<(RepoId, String), LfsObject>,
    tus: HashMap<(RepoId, String), TusSession>,
    tus_removals: Vec<TusRemoval>,
    /// Bytes failed uploads left for cleanup: repository, bytes, when.
    failed: Vec<(RepoId, u64, DateTime<Utc>)>,
    /// Holds on the unreferenced-upload budget of in-flight uploads: repository, bytes, expiry.
    reservations: HashMap<i64, (RepoId, u64, DateTime<Utc>)>,
    next_reservation: i64,
    /// Old `owner/name` addresses left by a rename of the owner, by lowercase name, to the repository's id.
    redirects: HashMap<(UserId, String), RepoId>,
    pulls: HashMap<RepoId, pulls::PullData>,
    issues: HashMap<RepoId, issues::IssueData>,
    /// The last comment, event or label id given to any repository.
    issue_ids: u64,
    /// Ids of deleted repositories: nothing new is recorded for them.
    deleted: HashSet<RepoId>,
}

/// See `State::branch_pick`; `contents` are those of the revisions kept.
struct BranchPick {
    commits: HashSet<ObjectId>,
    trees: HashSet<ObjectId>,
    last: HashMap<RepoPath, RevisionId>,
    contents: HashSet<ObjectId>,
    /// `commits` and the commits the kept revisions name, with their ancestors: a fork keeps their records, as git
    /// keeps every object a kept one refers to.
    records: HashSet<ObjectId>,
}

/// The folder of an ended upload session, not yet removed.
#[derive(Clone)]
struct TusRemoval {
    repo: RepoId,
    upload: crate::UploadId,
    not_before: DateTime<Utc>,
    size: u64,
    finished: bool,
}

impl State {
    fn ensure_not_deleted(&self, repo: &RepoId) -> Result<()> {
        match self.deleted.contains(repo) {
            true => Err(PynError::RepoNotFound(repo.to_string())),
            false => Ok(()),
        }
    }

    fn fail(&mut self, repo: &RepoId, bytes: u64) {
        if bytes > 0 && self.repos.contains_key(repo) {
            self.failed.push((repo.clone(), bytes, Utc::now()));
        }
    }

    /// What an ended session leaves: its folder to remove, or for one without a folder, its bytes as failed.
    fn end_session(&mut self, s: &TusSession) {
        match s.upload {
            Some(id) => self.queue_removal(s, id, false),
            None => self.fail(&s.repo, s.offset),
        }
    }

    fn queue_removal(&mut self, s: &TusSession, upload: crate::UploadId, finished: bool) {
        let hold = if finished {
            chrono::Duration::seconds(crate::TUS_REMOVAL_HOLD_SECS)
        } else {
            chrono::Duration::zero()
        };
        self.tus_removals.push(TusRemoval {
            repo: s.repo.clone(),
            upload,
            not_before: Utc::now() + hold,
            size: s.offset,
            finished,
        });
    }

    /// What a storage limit counts of `repo`: content a commit names and LFS objects, each piece once.
    fn counted(&self, repo: &RepoId) -> u64 {
        let totals = self.storage_of(repo);
        totals.named + totals.lfs
    }

    fn counted_by(&self, owner: &UserId) -> u64 {
        self.repos
            .values()
            .filter(|r| &r.owner == owner)
            .map(|r| self.counted(&r.id))
            .sum()
    }

    fn counted_by_all(&self, owners: &[UserId]) -> u64 {
        owners.iter().map(|o| self.counted_by(o)).sum()
    }

    /// Refuses a write that added `added` counted bytes and left a total over a cap; `self` is after the write.
    fn check_caps(&self, repo: &RepoId, cap: &StorageCap, added: u64) -> Result<()> {
        if added == 0 {
            return Ok(());
        }
        if let Some(max) = cap.max_bytes {
            let total = self.counted_by(&cap.owner);
            if total > max {
                return Err(PynError::StorageLimitReached {
                    owner: cap.owner.to_string(),
                    limit: max,
                    used: total.saturating_sub(added),
                });
            }
        }
        if let Some(group) = &cap.group {
            let total = self.counted_by_all(&group.owners);
            if total > group.max_bytes {
                return Err(group.refusal(total.saturating_sub(added)));
            }
        }
        if let Some(max) = cap.repo_max_bytes {
            let total = self.counted(repo);
            if total > max {
                return Err(PynError::RepoStorageLimitReached {
                    repository: cap.repository.clone(),
                    limit: max,
                    used: total.saturating_sub(added),
                });
            }
        }
        Ok(())
    }

    /// What open resumable uploads of `repo` have sent, with the ended ones whose folders are not removed yet.
    fn held_bytes(&self, repo: &RepoId) -> u64 {
        let open: u64 = self
            .tus
            .values()
            .filter(|s| &s.repo == repo)
            .map(|s| s.offset)
            .sum();
        let waiting: u64 = self
            .tus_removals
            .iter()
            .filter(|r| &r.repo == repo && !r.finished)
            .map(|r| r.size)
            .sum();
        open + waiting
    }

    fn row(&self, repo: &RepoId, id: &ObjectId) -> Option<&object_record::ObjectRow> {
        self.objects.get(&(repo.clone(), *id))
    }

    fn knows(&self, repo: &RepoId, id: &ObjectId) -> bool {
        self.row(repo, id).is_some()
    }

    /// The bytes of uploads no commit names yet; blobs an LFS object names are left out.
    fn unreferenced(&self, repo: &RepoId) -> u64 {
        let lfs: HashSet<ObjectId> = self
            .lfs
            .iter()
            .filter(|((r, _), _)| r == repo)
            .map(|(_, o)| o.object)
            .collect();
        self.objects
            .iter()
            .filter(|((r, id), row)| r == repo && row.is_unnamed_upload() && !lfs.contains(id))
            .map(|(_, row)| row.size)
            .sum()
    }

    /// Records an upload and its pieces, refused when it takes the unreferenced uploads past `cap`.
    fn record(
        &mut self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
    ) -> Result<()> {
        let fresh: Vec<ObjectId> = std::iter::once(*id)
            .chain(pieces.iter().map(|(p, _)| *p))
            .filter(|i| self.row(repo, i).is_none())
            .collect();
        let new = fresh.first() == Some(id);
        self.note_object(repo, id, size, pieces);
        if !new {
            return Ok(());
        }
        let used = self.unreferenced(repo);
        if used > cap {
            for i in fresh {
                self.objects.remove(&(repo.clone(), i));
            }
            return Err(PynError::StorageLimitReached {
                owner: repo.to_string(),
                limit: cap,
                used: used.saturating_sub(size),
            });
        }
        Ok(())
    }

    /// The commit that made the policy file at `head`.
    fn policy_at(&self, repo: &RepoId, head: &ObjectId, policy: &RepoPath) -> Option<ObjectId> {
        let id = *self.pointers_at(repo, head).get(policy)?;
        Some(self.revision(repo, policy, id)?.commit)
    }

    fn commit_seq(&self, repo: &RepoId, id: &ObjectId) -> Option<u64> {
        let found = self.commits.get(repo)?.iter().position(|c| &c.id == id)?;
        u64::try_from(found).ok()
    }

    fn commit_record(&self, repo: &RepoId, id: &ObjectId) -> Option<&Commit> {
        self.commits.get(repo)?.iter().find(|c| &c.id == id)
    }

    /// Every commit of the repository, newest stored first, at its corrected time.
    fn log_nodes(&self, repo: &RepoId) -> Vec<LogNode> {
        let mut nodes: Vec<LogNode> = self
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .rev()
            .map(|c| (c.id, c.created_at.timestamp(), c.parents.clone()))
            .collect();
        let times = corrected_times(&nodes);
        for node in &mut nodes {
            node.1 = times.get(&node.0).copied().unwrap_or(node.1);
        }
        nodes
    }

    fn log_order(&self, repo: &RepoId, tip: Option<&ObjectId>) -> Vec<ObjectId> {
        crate::log_order::log_order(&self.log_nodes(repo), tip)
    }

    /// The page of a listing from `tip` that reads only the commits still waiting.
    fn walk_page(
        &self,
        repo: &RepoId,
        tip: &ObjectId,
        before: Option<&CommitCursor>,
        keeps: impl Fn(&ObjectId) -> bool,
        limit: usize,
    ) -> Result<(Vec<ObjectId>, Option<CommitCursor>)> {
        // `log_nodes` is newest first, and a commit's number is its place from the oldest.
        let found = self.log_nodes(repo);
        let count = found.len();
        let nodes: HashMap<ObjectId, Queued> = found
            .into_iter()
            .enumerate()
            .map(|(at, (id, time, parents))| {
                let number = u64::try_from(count - 1 - at).unwrap_or(u64::MAX);
                (
                    id,
                    Queued {
                        number,
                        time,
                        parents,
                    },
                )
            })
            .collect();
        let mut queue = LogQueue::default();
        if let Some(CommitCursor::Waiting(numbers)) = before {
            for number in numbers {
                let stored = self
                    .commits
                    .get(repo)
                    .and_then(|all| all.get(usize::try_from(*number).ok()?).map(|c| c.id));
                let found = stored.and_then(|id| Some((id, nodes.get(&id)?)));
                let (id, node) = found.ok_or_else(|| {
                    PynError::InvalidRequest("invalid commit cursor: unknown commit".into())
                })?;
                queue.push(id, node.number, node.time);
            }
        } else if let Some(node) = nodes.get(tip) {
            queue.push(*tip, node.number, node.time);
        }
        if let Some(CommitCursor::After(last)) = before {
            while queue.advance(&nodes).is_some_and(|id| id != *last) {}
        }
        let mut out = Vec::new();
        while let Some(id) = queue.peek() {
            if keeps(&id) {
                if out.len() == limit {
                    let next = CommitCursor::resume(queue.waiting(), out.last().copied());
                    return Ok((out, Some(next)));
                }
                out.push(id);
            }
            queue.advance(&nodes);
        }
        Ok((out, None))
    }

    /// The mode and id `tree` holds at `path`; `None` when nothing is there or a folder above is a file.
    fn held(
        &self,
        repo: &RepoId,
        tree: &ObjectId,
        path: &str,
    ) -> Option<(pyn_object::FileMode, ObjectId)> {
        let mut at = (pyn_object::FileMode::Tree, *tree);
        for name in path.split('/') {
            if !at.0.is_tree() {
                return None;
            }
            let body = self.trees.get(&(repo.clone(), at.1))?;
            let entry = pyn_object::parse_tree(at.1.algorithm(), body)
                .ok()?
                .into_iter()
                .find(|e| e.name == name.as_bytes())?;
            at = (entry.mode, entry.id);
        }
        Some(at)
    }

    /// `InvalidRequest` when writing files at `paths` over `tree` would drop a submodule.
    fn keeps_links(&self, repo: &RepoId, tree: ObjectId, paths: &[RepoPath]) -> Result<()> {
        let mut guard = LinkGuard::new(tree, paths);
        while let Some(id) = guard.wanted() {
            let body = self.trees.get(&(repo.clone(), id));
            guard
                .supply(body.ok_or_else(|| PynError::Storage(format!("tree {id} is missing")))?)?;
        }
        Ok(())
    }

    /// How many files `tree` holds, folders entered.
    fn file_count(&self, repo: &RepoId, tree: &ObjectId) -> u64 {
        let body = self.trees.get(&(repo.clone(), *tree));
        let entries = body.and_then(|b| pyn_object::parse_tree(tree.algorithm(), b).ok());
        entries.into_iter().flatten().fold(0, |n, e| match e.mode {
            FileMode::Tree => n + self.file_count(repo, &e.id),
            FileMode::Gitlink => n,
            _ => n + 1,
        })
    }

    /// The file `commit`'s tree holds at `path`.
    fn entry(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Option<(FileMode, ObjectId)> {
        let tree = self.commit_record(repo, commit)?.tree;
        let held = self.held(repo, &tree, path.as_str());
        held.filter(|(mode, _)| mode.is_file())
    }

    fn file_at(&self, repo: &RepoId, commit: &ObjectId, path: &RepoPath) -> Option<FileVersion> {
        let held = self.entry(repo, commit, path)?;
        let mut at = self.commit_record(repo, commit)?;
        let maker = loop {
            if let Some(made) = self.restamped(repo, &at.id, path) {
                break made;
            }
            let same = at
                .parents
                .iter()
                .find(|p| self.entry(repo, p, path) == Some(held));
            match same {
                Some(same) => at = self.commit_record(repo, same)?,
                None => break at.id,
            }
        };
        Some(self.version(repo, maker, path, held))
    }

    fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> HashMap<(String, bool), ObjectId> {
        let held = |at: &Commit, path: &str| self.held(repo, &at.tree, path);
        let Some(tip) = self.commit_record(repo, commit) else {
            return HashMap::new();
        };
        let tree = match dir {
            Some(dir) => held(tip, dir.as_str()).filter(|(mode, _)| mode.is_tree()),
            None => Some((pyn_object::FileMode::Tree, tip.tree)),
        };
        let entries = tree.and_then(|(_, id)| {
            let body = self.trees.get(&(repo.clone(), id))?;
            pyn_object::parse_tree(id.algorithm(), body).ok()
        });
        let mut found = HashMap::new();
        for entry in entries.into_iter().flatten() {
            let Ok(name) = String::from_utf8(entry.name) else {
                continue;
            };
            let path = dir.map_or_else(|| name.clone(), |d| format!("{d}/{name}"));
            let mine = Some((entry.mode, entry.id));
            let mut at = tip;
            while let Some(same) = at
                .parents
                .iter()
                .filter_map(|p| self.commit_record(repo, p))
                .find(|p| held(p, &path) == mine)
            {
                at = same;
            }
            found.insert((name, entry.mode.is_tree()), at.id);
        }
        found
    }

    /// The commit that made the exclusive revision of `path` that `commit` points at anew.
    fn restamped(&self, repo: &RepoId, commit: &ObjectId, path: &RepoPath) -> Option<ObjectId> {
        let pointers = self.pointers.get(&(repo.clone(), *commit))?;
        let (_, id) = pointers.iter().find(|(p, _)| p == path)?;
        let revision = self.revision(repo, path, *id)?;
        (revision.mode == Some(Mode::Exclusive) && !revision.deleted).then_some(revision.commit)
    }

    fn removal_at(&self, repo: &RepoId, commit: &ObjectId, path: &RepoPath) -> Option<FileVersion> {
        let entry = |id: &ObjectId| self.entry(repo, id, path);
        if entry(commit).is_some() {
            return None;
        }
        let newest = |tip: &ObjectId| {
            let reachable = self.ancestors(repo, tip);
            let all = self.commits.get(repo)?.iter().rev();
            all.filter(|c| reachable.contains(&c.id) && entry(&c.id).is_none())
                .find_map(|c| Some((c, entry(c.parents.first()?)?)))
        };
        let (mut at, mut was) = newest(commit)?;
        // A merge that took the removal from another parent did not make it.
        while let Some(older) = at
            .parents
            .iter()
            .skip(1)
            .filter(|p| entry(p).is_none())
            .find_map(newest)
        {
            (at, was) = older;
        }
        Some(self.version(repo, at.id, path, was))
    }

    fn version(
        &self,
        repo: &RepoId,
        maker: ObjectId,
        path: &RepoPath,
        (file_mode, content): (FileMode, ObjectId),
    ) -> FileVersion {
        let made = self.revisions.get(&(repo.clone(), path.clone()));
        let revision = made.and_then(|all| all.iter().rev().find(|r| r.commit == maker));
        FileVersion {
            number: revision.map(|r| r.id),
            path: path.clone(),
            content,
            file_mode,
            commit: maker,
            mode: revision.and_then(|r| r.mode),
            pushed_by: self.pushed_by.get(&(repo.clone(), maker)).cloned(),
        }
    }

    /// The commits `git log -- path` shows from `tip`; with `to`, those of `git log to..from -- path`.
    fn path_log(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        path: &str,
        to: Option<&ObjectId>,
    ) -> HashSet<ObjectId> {
        let all = self.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let by_id: HashMap<&ObjectId, &Commit> = all.iter().map(|c| (&c.id, c)).collect();
        let tips: Vec<ObjectId> = match tip {
            Some(t) => vec![*t],
            None => {
                let parents: HashSet<&ObjectId> = all.iter().flat_map(|c| &c.parents).collect();
                all.iter()
                    .filter(|c| !parents.contains(&c.id))
                    .map(|c| c.id)
                    .collect()
            }
        };
        if let Some(to) = to {
            return self.range_log(repo, path, to, &tips);
        }
        let mut stack = tips;
        let (mut seen, mut shown) = (HashSet::new(), HashSet::new());
        while let Some(id) = stack.pop() {
            let Some(c) = by_id.get(&id).filter(|_| seen.insert(id)) else {
                continue;
            };
            let mine = self.held(repo, &c.tree, path);
            let above: Vec<_> = c
                .parents
                .iter()
                .map(|p| {
                    let held = by_id.get(p).and_then(|p| self.held(repo, &p.tree, path));
                    (*p, held)
                })
                .collect();
            if c.parents.is_empty() {
                if mine.is_some() {
                    shown.insert(id);
                }
            } else if let Some((equal, _)) = above.iter().find(|(_, a)| *a == mine) {
                stack.push(*equal);
            } else {
                shown.insert(id);
                stack.extend(c.parents.iter().copied());
            }
        }
        shown
    }

    fn range_log(
        &self,
        repo: &RepoId,
        path: &str,
        to: &ObjectId,
        tips: &[ObjectId],
    ) -> HashSet<ObjectId> {
        let all = self.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let place: HashMap<ObjectId, usize> =
            all.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let graph = RangeGraph {
            time: all.iter().map(|c| c.created_at.timestamp()).collect(),
            up: all
                .iter()
                .map(|c| {
                    c.parents
                        .iter()
                        .filter_map(|p| place.get(p).copied())
                        .collect()
                })
                .collect(),
        };
        let from: Vec<usize> = tips.iter().filter_map(|t| place.get(t).copied()).collect();
        let mut walk = RangeWalk::new(graph, place.get(to).copied(), &from);
        let held = |i: usize| all.get(i).and_then(|c| self.held(repo, &c.tree, path));
        let mut judged = Vec::new();
        while let Some(c) = walk.pop() {
            let parents: Vec<_> = walk
                .parents(c)
                .into_iter()
                .map(|(p, relevant)| (p, relevant, held(p)))
                .collect();
            let verdict = judge(&held(c), &parents);
            walk.follow(c, &verdict);
            if verdict.shown {
                judged.push(c);
            }
        }
        judged
            .into_iter()
            .filter(|c| !walk.is_out(*c))
            .filter_map(|c| all.get(c).map(|c| c.id))
            .collect()
    }

    /// `tip` and everything reachable from it through any parent.
    fn ancestors(&self, repo: &RepoId, tip: &ObjectId) -> HashSet<ObjectId> {
        let mut seen = HashSet::new();
        let mut stack = vec![*tip];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if let Some(c) = self.commit_record(repo, &id) {
                stack.extend(c.parents.iter().copied());
            }
        }
        seen
    }

    /// What a default-branch fork of `repo` at `head` keeps: the commits and trees it reaches, and per path the newest
    /// revision one of those commits made or points at.
    fn branch_pick(&self, repo: &RepoId, head: Option<&ObjectId>) -> Result<BranchPick> {
        let commits = head.map(|h| self.ancestors(repo, h)).unwrap_or_default();
        let mut trees = HashSet::new();
        let mut tree_blobs = HashSet::new();
        let mut stack: Vec<ObjectId> = commits
            .iter()
            .filter_map(|c| self.commit_record(repo, c).map(|c| c.tree))
            .collect();
        while let Some(id) = stack.pop() {
            if !trees.insert(id) {
                continue;
            }
            if let Some(body) = self.trees.get(&(repo.clone(), id)) {
                stack.extend(subtree_ids(&id, body)?);
                tree_blobs.extend(blob_ids(&id, body)?);
            }
        }
        let mut last: HashMap<RepoPath, RevisionId> = HashMap::new();
        let mut raise = |path: &RepoPath, id: RevisionId| {
            let at = last.entry(path.clone()).or_insert(id);
            *at = (*at).max(id);
        };
        for ((r, path), revs) in &self.revisions {
            for v in revs
                .iter()
                .filter(|v| r == repo && commits.contains(&v.commit))
            {
                raise(path, v.id);
            }
        }
        for c in &commits {
            let key = (repo.clone(), *c);
            let pointed = self.pointers.get(&key).into_iter().flatten();
            for (path, id) in pointed.chain(self.lines.get(&key).into_iter().flatten()) {
                raise(path, *id);
            }
        }
        let (contents, named): (HashSet<ObjectId>, HashSet<ObjectId>) = self
            .revisions
            .iter()
            .filter(|((r, _), _)| r == repo)
            .filter_map(|((_, path), revs)| last.get(path).map(|&top| (top, revs)))
            .flat_map(|(top, revs)| revs.iter().filter(move |v| v.id <= top))
            .map(|v| (v.content, v.commit))
            .unzip();
        let mut records = commits.clone();
        for c in named.difference(&commits) {
            records.extend(self.ancestors(repo, c));
        }
        let mut contents: HashSet<ObjectId> = contents;
        contents.extend(tree_blobs);
        Ok(BranchPick {
            commits,
            trees,
            last,
            contents,
            records,
        })
    }

    /// Counts the fork `to` of one branch from the trees of its `commits` in `repo`, raised to its revisions.
    fn count_branch_fork(
        &mut self,
        repo: &RepoId,
        to: &RepoId,
        commits: &HashSet<ObjectId>,
    ) -> Result<()> {
        let all = self.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let by_id: HashMap<&ObjectId, &Commit> = all.iter().map(|c| (&c.id, c)).collect();
        let mut trees = |id: &ObjectId| {
            let body = self.trees.get(&(repo.clone(), *id))?;
            pyn_object::parse_tree(id.algorithm(), body).ok()
        };
        let mut counts: HashMap<RepoPath, u64> = HashMap::new();
        for commit in commits.iter().filter_map(|id| by_id.get(id)) {
            let parents: Vec<ObjectId> = commit
                .parents
                .iter()
                .filter_map(|p| by_id.get(p).map(|c| c.tree))
                .collect();
            let changed = crate::tree_index::changed_files(commit.tree, &parents, &mut trees)
                .ok_or_else(|| {
                    PynError::Storage(format!("a tree of commit {} cannot be read", commit.id))
                })?;
            for path in changed {
                *counts.entry(RepoPath::from_stored(&path)?).or_default() += 1;
            }
        }
        for ((_, path), revs) in self.revisions.iter().filter(|((r, _), _)| r == to) {
            let n = counts.entry(path.clone()).or_default();
            *n = (*n).max(revs.len() as u64);
        }
        self.versions
            .extend(counts.into_iter().map(|(p, n)| ((to.clone(), p), n)));
        Ok(())
    }

    /// Every path's revision number at `commit`: the nearest pointer along the first-parent chain.
    fn pointers_at(&self, repo: &RepoId, commit: &ObjectId) -> BTreeMap<RepoPath, RevisionId> {
        let mut out = BTreeMap::new();
        let mut next = Some(*commit);
        while let Some(id) = next {
            for (path, rev) in self.pointers.get(&(repo.clone(), id)).into_iter().flatten() {
                out.entry(path.clone()).or_insert(*rev);
            }
            next = self
                .commit_record(repo, &id)
                .and_then(|c| c.parents.first().copied());
        }
        out.retain(|_, id| *id != RevisionId::NONE);
        out
    }

    /// `Store::line_overrides`.
    fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Vec<Revision> {
        if !self.lines.keys().any(|(r, _)| r == repo) {
            return Vec::new();
        }
        let mut wanted: HashSet<&RepoPath> = paths.iter().collect();
        let mut out = Vec::new();
        let mut next = Some(*commit);
        while let Some(id) = next.filter(|_| !wanted.is_empty()) {
            let key = (repo.clone(), id);
            for (path, rev) in self.lines.get(&key).into_iter().flatten() {
                if wanted.remove(path) {
                    out.extend(self.revision(repo, path, *rev));
                }
            }
            for (path, _) in self.pointers.get(&key).into_iter().flatten() {
                wanted.remove(path);
            }
            next = self
                .commit_record(repo, &id)
                .and_then(|c| c.parents.first().copied());
        }
        out
    }

    /// The path's pointer at the head of `branch`; a default branch nothing has written yet has none.
    fn pointer_on(
        &self,
        repo: &RepoId,
        branch: &str,
        path: &RepoPath,
    ) -> Result<Option<RevisionId>> {
        let head = match self.branch(repo, branch) {
            Ok(b) => b.head,
            Err(_) if self.default_name(repo) == branch => None,
            Err(e) => return Err(e),
        };
        Ok(head.and_then(|h| self.pointers_at(repo, &h).get(path).copied()))
    }

    fn revision(&self, repo: &RepoId, path: &RepoPath, id: RevisionId) -> Option<Revision> {
        let revs = self.revisions.get(&(repo.clone(), path.clone()))?;
        revs.iter().find(|r| r.id == id).cloned()
    }

    fn default_of(&self, repo: &RepoId) -> Option<&Branch> {
        self.branches.get(repo)?.iter().find(|b| b.default)
    }

    fn default_name(&self, repo: &RepoId) -> &str {
        self.default_of(repo)
            .map_or(DEFAULT_BRANCH, |b| b.name.as_str())
    }

    /// Refuses a default branch change `set_default` may not make.
    fn check_default(&self, repo: &RepoId, to: &str, checked: &[ObjectId]) -> Result<()> {
        let current = self.default_name(repo);
        if current == to {
            return Ok(());
        }
        let mut heads = self.branches.get(repo).into_iter().flatten();
        if heads.any(|b| b.head.is_some_and(|h| !checked.contains(&h))) {
            return Err(PynError::PolicyChanged);
        }
        let head = self.default_of(repo).and_then(|b| b.head);
        let Ok(target) = self.branch(repo, to) else {
            return match head.is_none() && self.branches.get(repo).is_none_or(|v| v.len() <= 1) {
                true => Ok(()),
                false => Err(PynError::BranchNotFound(to.to_string())),
            };
        };
        let policy = RepoPath::from_stored(POLICY_PATH)?;
        let at = |head: Option<ObjectId>| head.and_then(|h| self.policy_at(repo, &h, &policy));
        if at(head) != at(target.head) {
            return Err(PynError::DefaultBranchPolicy {
                target: to.to_string(),
                current: current.to_string(),
                stale: None,
            });
        }
        Ok(())
    }

    fn set_default(&mut self, repo: &RepoId, to: &str) {
        let all = self.branches.entry(repo.clone()).or_default();
        if all.iter().any(|b| b.default && b.name == to) {
            return;
        }
        if !all.iter().any(|b| b.name == to) {
            if let Some(old) = all.iter_mut().find(|b| b.default) {
                old.name = to.to_string();
            }
            return;
        }
        for empty in all.iter().filter(|b| b.default && b.head.is_none()) {
            self.author_records
                .remove(&(repo.clone(), empty.name.clone()));
        }
        all.retain(|b| !b.default || b.head.is_some());
        for branch in all {
            branch.default = branch.name == to;
        }
    }

    /// A repository written to without being registered still has its default branch.
    fn ensure_default_branch(&mut self, repo: &RepoId, by: &UserId, now: DateTime<Utc>) {
        let all = self.branches.entry(repo.clone()).or_default();
        if !all.iter().any(|b| b.default) {
            all.push(Branch {
                name: DEFAULT_BRANCH.to_string(),
                head: None,
                default: true,
                created_at: now,
                created_by: by.clone(),
            });
        }
    }

    fn branch(&self, repo: &RepoId, name: &str) -> Result<&Branch> {
        self.branches
            .get(repo)
            .and_then(|v| v.iter().find(|b| b.name == name))
            .ok_or_else(|| PynError::BranchNotFound(name.to_string()))
    }

    /// The commit that appending `items` after `parent` would make, with the trees it adds.
    fn draft(
        &self,
        repo: &RepoId,
        parent: Option<&Commit>,
        items: &[ChangesetItem],
    ) -> Result<CommitDraft> {
        let changes = items.iter().map(|i| i.revision.tree_change()).collect();
        let first = &items
            .first()
            .ok_or_else(|| PynError::InvalidRequest("empty changeset".into()))?
            .revision;
        self.draft_with(
            repo,
            parent,
            parent.map(|c| c.id).into_iter().collect(),
            changes,
            (&first.person, &first.message, first.created_at),
            first.changeset.clone(),
        )
    }

    /// The commit with `parents` over `parent`'s tree with `changes` put in.
    fn draft_with(
        &self,
        repo: &RepoId,
        parent: Option<&Commit>,
        parents: Vec<ObjectId>,
        changes: Vec<TreeChange>,
        (author, message, at): (&Person, &str, DateTime<Utc>),
        changeset: Option<String>,
    ) -> Result<CommitDraft> {
        let mut edit = TreeEdit::new(parent.map(|c| c.tree), changes)?;
        while let Some(id) = edit.wanted() {
            let body = self
                .trees
                .get(&(repo.clone(), id))
                .ok_or_else(|| PynError::Storage(format!("tree {id} is missing")))?;
            edit.supply(id, body)?;
        }
        draft_commit(parents, edit.finish()?, author, message, at, changeset)
    }

    fn full_commit(&self, repo: &RepoId, id: &ObjectId) -> Option<Commit> {
        let mut commit = self
            .commits
            .get(repo)?
            .iter()
            .find(|c| &c.id == id)?
            .clone();
        commit.revisions = self
            .revisions
            .iter()
            .filter(|((r, _), _)| r == repo)
            .flat_map(|(_, revs)| revs)
            .filter(|r| &r.commit == id)
            .cloned()
            .collect();
        commit.revisions.sort_by(|a, b| a.path.cmp(&b.path));
        Some(commit)
    }

    /// Stores the commit with its trees and pointers, and moves `branch` to it if one is given.
    fn append_commit(
        &mut self,
        repo: &RepoId,
        pusher: &UserId,
        branch: Option<&str>,
        draft: CommitDraft,
        (revs, lines): (&[Revision], &[Revision]),
        ended: Vec<RepoPath>,
    ) {
        let id = draft.record.id;
        if !lines.is_empty() {
            let rows = lines.iter().map(|r| (r.path.clone(), r.id)).collect();
            self.lines.insert((repo.clone(), id), rows);
        }
        for (tree, body) in draft.trees {
            self.trees.insert((repo.clone(), tree), body);
        }
        let pointed = revs.iter().filter(|r| r.numbered());
        let ended = ended.into_iter().map(|p| (p, RevisionId::NONE));
        self.pointers.insert(
            (repo.clone(), id),
            pointed
                .map(|r| (r.path.clone(), r.id))
                .chain(ended)
                .collect(),
        );
        self.pushed_by.insert((repo.clone(), id), pusher.clone());
        self.commits
            .entry(repo.clone())
            .or_default()
            .push(draft.record);
        if let Some(branch) = branch {
            self.set_head(repo, branch, id);
        }
    }

    /// `PolicyChanged` or `LockHeld` when the guard no longer holds; checked once a write's own preconditions hold and
    /// before it changes anything.
    fn guard_holds(
        &self,
        repo: &RepoId,
        branch: &str,
        guard: &WriteGuard,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.agent_works(repo, guard.writer(), now)?;
        if guard.stamp().is_some() {
            let policy = RepoPath::from_stored(POLICY_PATH)?;
            let at = |name: &str| {
                let head = self
                    .branches
                    .get(repo)
                    .and_then(|v| v.iter().find(|b| b.name == name))
                    .and_then(|b| b.head)?;
                self.policy_at(repo, &head, &policy)
            };
            let name = self.default_name(repo);
            let on_default = name == branch;
            let default = at(name);
            let branch = if on_default { default } else { at(branch) };
            guard.check_stamp(PolicyStamp {
                default,
                branch,
                on_default,
            })?;
        }
        if let Some(expected) = guard.review() {
            let number = expected.pull.map(|p| p.number);
            let actual = self.pulls.get(repo).map_or_else(
                || crate::enforce::ReviewStamp {
                    rule: crate::review::ReviewRule::default(),
                    pull: number.map(|n| crate::enforce::PullReviews::of(n, &[])),
                },
                |d| d.reviews.stamp(number),
            );
            guard.check_review(actual)?;
        }
        let blocking = self
            .locks
            .iter()
            .filter(|((r, _), l)| r == repo && live(l, now) && !guard.writer().holds(l))
            .filter(|((_, p), _)| guard.blocked_by(p))
            .min_by(|(a, _), (b, _)| a.1.cmp(&b.1));
        if let Some((_, l)) = blocking {
            return Err(guard.writer().refusal(l));
        }
        Ok(())
    }

    /// `Unauthenticated` for an agent token that has ended, so nothing it started lands after its locks are released;
    /// `AgentTokensBlocked` when the repository's owner has turned agent tokens off.
    fn agent_works(&self, repo: &RepoId, who: &Claimant, now: DateTime<Utc>) -> Result<()> {
        let owner = self.repos.get(repo).map(|r| &r.owner);
        if let (Some(owner), true) = (owner, who.agent_id().is_some())
            && self.blocked_owners.contains(owner)
        {
            return Err(PynError::AgentTokensBlocked(owner.clone()));
        }
        let ended = who
            .agent_id()
            .is_some_and(|id| self.stopped_agents.contains(id))
            || who.until().is_some_and(|end| end <= now);
        match ended {
            true => Err(crate::holder::agent_ended()),
            false => Ok(()),
        }
    }

    /// The files of `commit`'s tree spelled like one of `paths` under `key`, which folds one path component.
    fn spelled<'a>(
        &self,
        repo: &RepoId,
        commit: Option<&ObjectId>,
        paths: impl IntoIterator<Item = &'a str>,
        key: fn(&str, bool) -> String,
    ) -> collision::Contents {
        let mut out = collision::Contents::new();
        if let Some(record) = commit.and_then(|c| self.commit_record(repo, c)) {
            let wanted = paths.into_iter().map(|p| p.split('/').collect()).collect();
            self.spelled_under(repo, &record.tree, ("", wanted), key, &mut out);
        }
        out
    }

    /// One walk for all of `wanted`, each the components still to be matched below `dir`.
    fn spelled_under(
        &self,
        repo: &RepoId,
        tree: &ObjectId,
        (dir, wanted): (&str, Vec<Vec<&str>>),
        key: fn(&str, bool) -> String,
        out: &mut collision::Contents,
    ) {
        let mut files = HashSet::new();
        let mut folders: HashMap<String, Vec<Vec<&str>>> = HashMap::new();
        for path in wanted {
            match path.split_first() {
                Some((name, [])) => {
                    files.insert(key(name, true));
                }
                Some((name, rest)) => {
                    let below = folders.entry(key(name, false)).or_default();
                    below.push(rest.to_vec());
                }
                None => {}
            }
        }
        let body = self.trees.get(&(repo.clone(), *tree));
        let entries = body.and_then(|b| pyn_object::parse_tree(tree.algorithm(), b).ok());
        for e in entries.into_iter().flatten() {
            let Ok(name) = std::str::from_utf8(&e.name) else {
                continue;
            };
            let path = format!("{dir}{name}");
            if e.mode == FileMode::Tree {
                if let Some(below) = folders.get(&key(name, false)) {
                    let path = format!("{path}/");
                    self.spelled_under(repo, &e.id, (&path, below.clone()), key, out);
                }
            } else if e.mode != FileMode::Gitlink && files.contains(&key(name, true)) {
                out.extend(RepoPath::from_stored(path).map(|p| (p, e.id)));
            }
        }
    }

    /// Those of the `wanted` fold keys that `commit`'s history holds, `true` where it still has the file.
    fn keys_of(
        &self,
        repo: &RepoId,
        commit: Option<&ObjectId>,
        history: &PathHistory,
        wanted: &HashSet<String>,
    ) -> PathKeys {
        let held = commit.map(|c| history.held_by(c)).unwrap_or_default();
        let mut out: PathKeys = held.into_iter().map(|key| (key, false)).collect();
        let sought = wanted.iter().map(String::as_str);
        for path in self
            .spelled(repo, commit, sought, |name, _| fold_key(name))
            .keys()
        {
            out.insert(fold_key(path.as_str()), true);
        }
        out
    }

    /// `MetadataStore::path_history`, read from every commit's tree.
    fn path_history(&self, repo: &RepoId, roots: &[ObjectId], paths: &[RepoPath]) -> PathHistory {
        let wanted: HashSet<String> = paths.iter().map(|p| fold_key(p.as_str())).collect();
        let mut out = PathHistory::default();
        // `versions` also names the paths only shared writes made.
        let written: HashSet<_> = self.revisions.keys().chain(self.versions.keys()).collect();
        for (r, path) in written {
            let key = fold_key(path.as_str());
            if r == repo && wanted.contains(&key) {
                out.paths
                    .entry(key)
                    .or_default()
                    .spellings
                    .push(path.clone());
            }
        }
        if out.paths.is_empty() {
            return out;
        }
        let records: HashMap<ObjectId, &Commit> = self
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .map(|c| (c.id, c))
            .collect();
        let mut stack = roots.to_vec();
        while let Some(id) = stack.pop() {
            if let Some(c) = records.get(&id)
                && !out.parents.contains_key(&id)
            {
                out.parents.insert(id, c.parents.clone());
                stack.extend(c.parents.iter().copied());
            }
        }
        for past in out.paths.values_mut() {
            let holds = |id: &ObjectId| {
                let tree = records.get(id).map(|c| c.tree);
                tree.is_some_and(|t| past.spellings.iter().any(|p| self.holds_file(repo, t, p)))
            };
            let has: HashMap<ObjectId, bool> =
                out.parents.keys().map(|id| (*id, holds(id))).collect();
            let at = |id: &ObjectId| has.get(id).copied().unwrap_or(false);
            let changes = out
                .parents
                .iter()
                .filter(|(id, parents)| changes_presence(id, parents, at));
            past.changes = changes.map(|(id, _)| *id).collect();
        }
        out
    }

    fn holds_file(&self, repo: &RepoId, tree: ObjectId, path: &RepoPath) -> bool {
        let mut at = tree;
        let mut names = path.as_str().split('/').peekable();
        while let Some(name) = names.next() {
            let body = self.trees.get(&(repo.clone(), at));
            let entries = body.and_then(|b| pyn_object::parse_tree(at.algorithm(), b).ok());
            let entry = entries
                .into_iter()
                .flatten()
                .find(|e| e.name.as_slice() == name.as_bytes());
            match entry {
                Some(e) if names.peek().is_some() && e.mode.is_tree() => at = e.id,
                Some(e) => return names.peek().is_none() && e.mode.is_file(),
                None => return false,
            }
        }
        false
    }

    /// The fold keys of those of `paths` that `writer` holds a live lock on under any spelling.
    fn spellings_locked<'a>(
        &self,
        repo: &RepoId,
        writer: &Claimant,
        paths: impl IntoIterator<Item = &'a RepoPath>,
        now: DateTime<Utc>,
    ) -> HashSet<String> {
        let wanted: HashSet<String> = paths.into_iter().map(|p| fold_key(p.as_str())).collect();
        self.locks
            .iter()
            .filter(|((r, _), l)| r == repo && writer.holds(l) && live(l, now))
            .map(|((_, path), _)| fold_key(path.as_str()))
            .filter(|key| wanted.contains(key))
            .collect()
    }

    /// Releases the writer's locks on any spelling with one of `keys`.
    fn release_spellings(
        &mut self,
        repo: &RepoId,
        writer: &Claimant,
        keys: &HashSet<String>,
        now: DateTime<Utc>,
    ) {
        self.locks.retain(|(r, path), l| {
            !(r == repo
                && writer.holds(l)
                && live(l, now)
                && keys.contains(&fold_key(path.as_str())))
        });
    }

    /// The paths of `items` that may land without a lock on their own spelling: files neither the branch at
    /// `head` nor a `merged_in` commit has or had, and those `covered` by the writer's lock on another spelling.
    fn may_land_unlocked(
        &self,
        repo: &RepoId,
        items: &[ChangesetItem],
        now: DateTime<Utc>,
        head: Option<&ObjectId>,
        merged_in: Option<&ObjectId>,
    ) -> (HashSet<RepoPath>, HashSet<String>) {
        let unlocked: Vec<&RepoPath> = items
            .iter()
            .filter(|i| {
                i.lock_holder.as_ref().is_some_and(|user| {
                    let held = self.locks.get(&(repo.clone(), i.revision.path.clone()));
                    !held.is_some_and(|l| live(l, now) && user.holds(l))
                })
            })
            .map(|i| &i.revision.path)
            .collect();
        let Some(writer) = items.iter().find_map(|i| i.lock_holder.as_ref()) else {
            return Default::default();
        };
        if unlocked.is_empty() {
            return Default::default();
        }
        let covered = self.spellings_locked(repo, writer, unlocked.iter().copied(), now);
        let wanted = unlocked.iter().map(|p| fold_key(p.as_str())).collect();
        let roots: Vec<ObjectId> = head.into_iter().chain(merged_in).copied().collect();
        let named: Vec<RepoPath> = unlocked.iter().map(|p| (*p).clone()).collect();
        let history = self.path_history(repo, &roots, &named);
        let mut taken = self.keys_of(repo, head, &history, &wanted);
        if merged_in.is_some() {
            taken.extend(self.keys_of(repo, merged_in, &history, &wanted));
        }
        let paths = unlocked
            .into_iter()
            .filter(|p| {
                let key = fold_key(p.as_str());
                covered.contains(&key) || !taken.contains_key(&key)
            })
            .cloned()
            .collect();
        (paths, covered)
    }

    /// `collision::check` for a commit over `parent`, merging `other`.
    fn check_spellings<'a>(
        &self,
        repo: &RepoId,
        parent: Option<&ObjectId>,
        other: Option<&ObjectId>,
        changes: impl IntoIterator<Item = (&'a RepoPath, bool, ObjectId)>,
    ) -> Result<()> {
        let changes: BTreeMap<RepoPath, Option<ObjectId>> = changes
            .into_iter()
            .map(|(path, deleted, content)| (path.clone(), (!deleted).then_some(content)))
            .collect();
        // As `path_key` folds them: a folder's name by NFC, a file's also by its extension's case.
        let at = |commit| {
            let named = changes.keys().map(RepoPath::as_str);
            self.spelled(repo, commit, named, |name, file| match file {
                true => path_key(name),
                false => path_key(&format!("{name}/")),
            })
        };
        let other = other.map(|c| at(Some(c)));
        collision::check(&changes, &at(parent), other.as_ref())
    }

    fn repo_locks(&self, repo: &RepoId) -> Vec<(Key, Lock)> {
        let mut held: Vec<_> = self
            .locks
            .iter()
            .filter(|((r, _), _)| r == repo)
            .map(|(k, l)| (k.clone(), l.clone()))
            .collect();
        held.sort_by(|a, b| a.0.1.cmp(&b.0.1));
        held
    }

    /// Events for the locks in `held` that a write has since removed.
    fn consumed_drafts(
        &self,
        held: Vec<(Key, Lock)>,
        build: LockEventBuilder<'_>,
    ) -> Result<Vec<EventDraft>> {
        held.iter()
            .filter(|(k, _)| !self.locks.contains_key(k))
            .map(|(_, l)| build(LockChange::CheckedIn(l)))
            .collect()
    }

    /// The events for `branch` having moved off `previous`: the move, and the policy when the default branch now has
    /// another policy revision. Empty when it did not move.
    fn moved_drafts(
        &self,
        repo: &RepoId,
        branch: &str,
        kind: RevisionKind,
        previous: Option<ObjectId>,
        build: LockEventBuilder<'_>,
    ) -> Result<Vec<EventDraft>> {
        let b = self.branch(repo, branch)?;
        let Some(head) = b.head else {
            return Ok(Vec::new());
        };
        if previous == Some(head) {
            return Ok(Vec::new());
        }
        let moved = BranchMove {
            branch,
            kind,
            previous: previous.as_ref(),
            head: &head,
        };
        let mut out = vec![build(LockChange::BranchMoved(moved))?];
        if b.default {
            let policy = RepoPath::from_stored(POLICY_PATH)?;
            let at = |c: Option<ObjectId>| {
                c.and_then(|c| self.pointers_at(repo, &c).get(&policy).copied())
            };
            // An import may bring a history that removed the file again, which changes no policy.
            if let Some(now) = at(Some(head))
                && at(previous) != Some(now)
                && self
                    .revision(repo, &policy, now)
                    .is_some_and(|r| !r.deleted)
            {
                let moved = PolicyMove {
                    revision: now.0,
                    head: &head,
                };
                out.push(build(LockChange::PolicyMoved(moved))?);
            }
        }
        Ok(out)
    }

    fn set_head(&mut self, repo: &RepoId, branch: &str, id: ObjectId) {
        if let Some(b) = self
            .branches
            .get_mut(repo)
            .and_then(|v| v.iter_mut().find(|b| b.name == branch))
        {
            b.head = Some(id);
        }
    }

    /// Those of `paths` with a revision, whose numbers end at a commit that writes them without one.
    fn versioned<'a>(
        &self,
        repo: &RepoId,
        paths: impl Iterator<Item = &'a RepoPath>,
    ) -> Vec<RepoPath> {
        let held: BTreeSet<&RepoPath> = paths
            .filter(|p| self.revisions.contains_key(&(repo.clone(), (*p).clone())))
            .collect();
        held.into_iter().cloned().collect()
    }

    /// Appends every item's revision as revision of `commit`; the caller discards `self` when one fails.
    fn apply_items(
        &mut self,
        repo: &RepoId,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        commit: &ObjectId,
        (head, at_branch, merged_in): (
            Option<&ObjectId>,
            &BTreeMap<RepoPath, RevisionId>,
            Option<&ObjectId>,
        ),
    ) -> Result<Vec<Revision>> {
        let (fresh, covered) = self.may_land_unlocked(repo, &items, now, head, merged_in);
        let writer = items.iter().find_map(|i| i.lock_holder.clone());
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(self.commit(repo, item, now, commit, (head, at_branch, &fresh))?);
        }
        if let Some(writer) = writer {
            self.release_spellings(repo, &writer, &covered, now);
        }
        Ok(out)
    }

    /// The whole push on `self`; the caller discards `self` when this fails.
    fn push(
        &mut self,
        repo: &RepoId,
        branch: &str,
        commits: Vec<PushedCommit>,
        pusher: &Claimant,
        now: DateTime<Utc>,
        import: bool,
    ) -> Result<Vec<Revision>> {
        if import && self.commits.get(repo).is_some_and(|c| !c.is_empty()) {
            return Err(PynError::NotFastForward(branch.to_string()));
        }
        self.ensure_default_branch(repo, pusher.account(), now);
        let created = self.branch(repo, branch).is_err();
        if created {
            self.branches.entry(repo.clone()).or_default().push(Branch {
                name: branch.to_string(),
                head: None,
                default: false,
                created_at: now,
                created_by: pusher.account().clone(),
            });
        }
        let head = self.branch(repo, branch)?.head;
        let mut tip = head;
        let mut pushed = HashSet::new();
        let mut line = 0;
        for c in &commits {
            let first = c.record.parents.first().copied();
            if c.side {
                let reachable = (import || !c.record.parents.is_empty())
                    && c.record
                        .parents
                        .iter()
                        .all(|p| pushed.contains(p) || self.commit_record(repo, p).is_some());
                if !reachable || self.commit_record(repo, &c.record.id).is_some() {
                    return Err(PynError::PushInvalid(format!(
                        "side commit {} does not build on the repository",
                        c.record.id
                    )));
                }
                pushed.insert(c.record.id);
                continue;
            }
            let linked = match (line, head) {
                (0, Some(h)) => {
                    first.is_some_and(|p| p == h || self.ancestors(repo, &h).contains(&p))
                }
                (0, None) if created => match first {
                    Some(p) => self.commit_record(repo, &p).is_some(),
                    None => self.commits.get(repo).is_none_or(Vec::is_empty),
                },
                (0, None) => first.is_none(),
                _ => first == tip,
            };
            if !linked {
                return Err(if created {
                    PynError::PushInvalid(
                        "the first commit of a new branch must be a child of a commit the repository has, \
                         or the repository must be empty"
                            .into(),
                    )
                } else {
                    PynError::NotFastForward(branch.to_string())
                });
            }
            for other in c.record.parents.iter().skip(1) {
                if !pushed.contains(other) && self.commit_record(repo, other).is_none() {
                    return Err(PynError::PushInvalid(format!(
                        "commit {} merges {other}, which is not in the repository",
                        c.record.id
                    )));
                }
            }
            if c.known {
                if head.is_some_and(|h| self.ancestors(repo, &h).contains(&c.record.id)) {
                    return Err(PynError::NotFastForward(branch.to_string()));
                }
            } else if self.commit_record(repo, &c.record.id).is_some() {
                return Err(PynError::PushInvalid(format!(
                    "commit {} is already in the repository",
                    c.record.id
                )));
            }
            tip = Some(c.record.id);
            pushed.insert(c.record.id);
            line += 1;
        }

        let mut last_use = BTreeMap::new();
        for (i, c) in commits.iter().enumerate() {
            for item in c
                .items
                .iter()
                .filter(|i| i.mode == Mode::Exclusive && !c.unlocked.contains(&i.path))
            {
                last_use.insert(item.path.clone(), i);
            }
        }
        let held: BTreeSet<RepoPath> = last_use
            .keys()
            .filter(|path| {
                let lock = self.locks.get(&(repo.clone(), (*path).clone()));
                lock.is_some_and(|l| live(l, now) && pusher.holds(l))
            })
            .cloned()
            .collect();
        let wanted: HashSet<String> = last_use
            .keys()
            .filter(|path| !held.contains(*path))
            .map(|path| fold_key(path.as_str()))
            .collect();
        let changed = if wanted.is_empty() {
            HashSet::new()
        } else {
            let roots: Vec<ObjectId> = push_bases(&commits, head).into_iter().collect();
            let named: Vec<RepoPath> = last_use
                .keys()
                .filter(|path| wanted.contains(&fold_key(path.as_str())))
                .cloned()
                .collect();
            let history = self.path_history(repo, &roots, &named);
            let bases: HashMap<_, _> = roots
                .into_iter()
                .map(|c| (c, self.keys_of(repo, Some(&c), &history, &wanted)))
                .collect();
            changed_by_push(&commits, head, &bases)
        };
        let unheld = last_use.keys().filter(|path| !held.contains(*path));
        let covered = self.spellings_locked(repo, pusher, unheld, now);
        for path in last_use.keys() {
            match self.locks.get(&(repo.clone(), path.clone())) {
                Some(l) if live(l, now) && pusher.holds(l) => {}
                Some(l) if live(l, now) => return Err(pusher.refusal(l)),
                _ if !import
                    && changed.contains(path)
                    && !covered.contains(&fold_key(path.as_str())) =>
                {
                    return Err(PynError::LockRequired(path.clone()));
                }
                _ => {}
            }
        }

        let on_line = commits.iter().filter(|c| !c.side);
        let first_parent = on_line
            .clone()
            .next()
            .and_then(|c| c.record.parents.first().copied());
        let last_known = on_line.take_while(|c| c.known).last().map(|c| c.record.id);
        let start = last_known.or(first_parent);
        let mut pointers = start.map_or_else(BTreeMap::new, |p| self.pointers_at(repo, &p));
        let mut out = Vec::new();
        // The revisions this push has made, by the commit that made them.
        let mut made: HashMap<(ObjectId, RepoPath), Revision> = HashMap::new();
        if let Some(id) = last_known {
            self.set_head(repo, branch, id);
        }
        for (i, c) in commits.into_iter().enumerate() {
            if c.known {
                continue;
            }
            let parents = &c.record.parents;
            let adopted: Vec<Revision> = c
                .adopted
                .into_iter()
                .map(|r| made.get(&(r.commit, r.path.clone())).cloned().unwrap_or(r))
                .collect();
            self.check_spellings(
                repo,
                parents.first(),
                parents.get(1),
                c.items
                    .iter()
                    .map(|r| (&r.path, r.deleted, r.content))
                    .chain(adopted.iter().map(|r| (&r.path, r.deleted, r.content)))
                    .chain(c.taken.iter().map(|t| (&t.path, t.removed, t.id))),
            )?;
            let mut beside = match (c.side, parents.first()) {
                (true, Some(p)) => Some(self.pointers_at(repo, p)),
                (true, None) => Some(BTreeMap::new()),
                _ => None,
            };
            let at = beside.as_mut().unwrap_or(&mut pointers);
            let items = c
                .items
                .into_iter()
                .map(|revision| ChangesetItem {
                    expected_head: at.get(&revision.path).copied().into(),
                    revision,
                    lock_holder: None,
                })
                .collect();
            let revs = self.apply_items(
                repo,
                items,
                now,
                &c.record.id,
                (parents.first(), &*at, None),
            )?;
            let unnumbered = revs.iter().chain(&adopted).filter(|r| !r.numbered());
            let unnumbered = unnumbered.map(|r| &r.path);
            let ended = self.versioned(repo, unnumbered.chain(c.taken.iter().map(|t| &t.path)));
            for path in &ended {
                at.remove(path);
            }
            for r in &revs {
                made.insert((c.record.id, r.path.clone()), r.clone());
                if held.contains(&r.path) && last_use.get(&r.path) == Some(&i) {
                    self.locks.remove(&(repo.clone(), r.path.clone()));
                }
            }
            let pointed: Vec<Revision> = adopted.iter().chain(&revs).cloned().collect();
            for r in pointed.iter().filter(|r| r.numbered()) {
                at.insert(r.path.clone(), r.id);
            }
            let draft = CommitDraft {
                record: c.record,
                trees: c.trees,
            };
            let on = (!c.side).then_some(branch);
            let lines: Vec<Revision> = c
                .lines
                .into_iter()
                .map(|r| made.get(&(r.commit, r.path.clone())).cloned().unwrap_or(r))
                .collect();
            self.append_commit(repo, pusher.account(), on, draft, (&pointed, &lines), ended);
            out.extend(revs);
        }
        self.release_spellings(repo, pusher, &covered, now);
        if let Some(h) = head
            && !tip.is_some_and(|t| self.ancestors(repo, &t).contains(&h))
        {
            return Err(PynError::NotFastForward(branch.to_string()));
        }
        Ok(out)
    }

    fn commit(
        &mut self,
        repo: &RepoId,
        item: ChangesetItem,
        now: DateTime<Utc>,
        commit: &ObjectId,
        (branch_head, at_branch, fresh): (
            Option<&ObjectId>,
            &BTreeMap<RepoPath, RevisionId>,
            &HashSet<RepoPath>,
        ),
    ) -> Result<Revision> {
        let ChangesetItem {
            revision,
            expected_head,
            lock_holder,
        } = item;
        let lock_holder = lock_holder.as_ref();
        let st = self;
        let key = (repo.clone(), revision.path.clone());

        let mut consumed = false;
        if let Some(user) = lock_holder {
            match st.locks.get(&key) {
                Some(l) if live(l, now) && user.holds(l) => consumed = true,
                Some(l) if live(l, now) => return Err(user.refusal(l)),
                _ if !fresh.contains(&revision.path) => {
                    return Err(PynError::LockRequired(revision.path));
                }
                _ => {}
            }
        }

        let head = st.revisions.get(&key).and_then(|v| v.last()).map(|r| r.id);
        let base = at_branch.get(&revision.path).copied();
        let file = branch_head
            .filter(|_| !matches!(expected_head, crate::types::ExpectedHead::Revision(_)))
            .and_then(|head| st.entry(repo, head, &revision.path))
            .map(|(mode, content)| (content, mode));
        if !expected_head.holds(base, file) {
            return Err(PynError::StaleBase {
                path: revision.path,
                expected: expected_head.revision(),
                actual: base,
            });
        }

        *st.versions.entry(key.clone()).or_default() += 1;
        if !revision.numbered() {
            return Ok(revision.unnumbered(*commit));
        }
        let previous = st
            .revisions
            .get(&key)
            .and_then(|v| v.last())
            .map(|r| r.hash.clone());
        let created = revision.create(
            RevisionId(head.map_or(0, |h| h.0).max(st.revision_floor) + 1),
            previous,
            base,
            *commit,
        );
        st.revisions
            .entry(key.clone())
            .or_default()
            .push(created.clone());
        if consumed {
            st.locks.remove(&key);
        }
        Ok(created)
    }
}

/// Where a memory store queues the events of a change: the webhook store it shares state with, if any.
#[derive(Default, Clone)]
struct Outbox(Option<Arc<MemoryWebhookStore>>);

impl Outbox {
    fn queue(&self, events: &[EventDraft]) -> Result<()> {
        match &self.0 {
            Some(hooks) => hooks.queue(events),
            None => Ok(()),
        }
    }

    fn disable_hooks_of(&self, user: &UserId, at: DateTime<Utc>) {
        if let Some(hooks) = &self.0 {
            hooks.disable_created_by(user, at);
        }
    }

    fn delete_hooks_of_org(&self, org: &AccountId) {
        if let Some(hooks) = &self.0 {
            hooks.delete_of_org(org);
        }
    }

    fn delete_hooks_of_repo(&self, repo: &RepoId) {
        if let Some(hooks) = &self.0 {
            hooks.delete_of_repo(repo);
        }
    }

    fn rename_hook_creator(&self, old: &UserId, new: &UserId) {
        if let Some(hooks) = &self.0 {
            hooks.rename_creator(old, new);
        }
    }
}

#[derive(Default)]
pub struct MemoryMetadataStore {
    state: Mutex<State>,
    outbox: Outbox,
    activity_ids: IdSequence,
    policy_claims: std::sync::Mutex<HashMap<RepoId, Arc<tokio::sync::Mutex<()>>>>,
}

/// Increasing ids from 1; clones share the sequence.
#[derive(Default, Clone)]
struct IdSequence(Arc<std::sync::atomic::AtomicI64>);

impl IdSequence {
    fn next(&self) -> i64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }
}

impl MemoryMetadataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuses what the agent tokens `ids` still do here and releases their live locks, in one step.
    fn stop_agents(
        &self,
        ids: HashSet<TokenId>,
        now: DateTime<Utc>,
        account: &dyn Fn(&UserId) -> Option<AccountId>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        let theirs =
            |l: &Lock| live(l, now) && l.holder.agent_id().is_some_and(|a| ids.contains(a));
        let mut released: Vec<_> = st.locks.iter().filter(|(_, l)| theirs(l)).collect();
        released.sort_by(|a, b| a.0.cmp(b.0));
        let mut drafts = Vec::new();
        for ((repo_id, _), lock) in &released {
            if let (Some(build), Some(repo)) = (agents, st.repos.get(repo_id))
                && let Some(owner_id) = account(&repo.owner)
            {
                drafts.push(
                    build(AgentRelease {
                        lock,
                        repo_id,
                        repo: &repo.name,
                        owner: &repo.owner,
                        owner_id: &owner_id,
                    })?
                    .event,
                );
            }
        }
        self.outbox.queue(&drafts)?;
        let gone: Vec<Key> = released.into_iter().map(|(k, _)| k.clone()).collect();
        for key in &gone {
            st.locks.remove(key);
        }
        st.stopped_agents.extend(ids);
        Ok(())
    }

    /// Sets whether agent tokens may work in `owner`'s repositories; turning them off releases their live locks in the
    /// same step.
    fn set_agents_blocked(
        &self,
        owner: &UserId,
        blocked: bool,
        now: DateTime<Utc>,
        account: &dyn Fn(&UserId) -> Option<AccountId>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        if !blocked {
            st.blocked_owners.remove(owner);
            return Ok(());
        }
        let theirs = |(k, l): &(&Key, &Lock)| {
            live(l, now)
                && l.holder.agent_id().is_some()
                && st.repos.get(&k.0).is_some_and(|r| &r.owner == owner)
        };
        let mut released: Vec<_> = st.locks.iter().filter(theirs).collect();
        released.sort_by(|a, b| a.0.cmp(b.0));
        let mut drafts = Vec::new();
        for ((repo_id, _), lock) in &released {
            if let (Some(build), Some(repo)) = (agents, st.repos.get(repo_id))
                && let Some(owner_id) = account(&repo.owner)
            {
                drafts.push(
                    build(AgentRelease {
                        lock,
                        repo_id,
                        repo: &repo.name,
                        owner: &repo.owner,
                        owner_id: &owner_id,
                    })?
                    .event,
                );
            }
        }
        self.outbox.queue(&drafts)?;
        let gone: Vec<Key> = released.into_iter().map(|(k, _)| k.clone()).collect();
        for key in &gone {
            st.locks.remove(key);
        }
        st.blocked_owners.insert(owner.clone());
        Ok(())
    }

    /// Numbers pull request activity in the sequence of `audit`'s events, as stores of one database do.
    pub fn with_audit_ids(mut self, audit: &MemoryAuditStore) -> Self {
        self.activity_ids = audit.ids.clone();
        self
    }

    /// Queues the events of repository changes in `hooks`, under the lock that makes the change.
    pub fn with_outbox(mut self, hooks: Arc<MemoryWebhookStore>) -> Self {
        self.outbox = Outbox(Some(hooks));
        self
    }

    #[cfg(feature = "test-support")]
    pub fn set_revision_floor(&self, floor: u64) {
        self.state.locked().revision_floor = floor;
    }

    /// Drops the records of shared versions, as a later release will.
    #[cfg(feature = "test-support")]
    pub fn forget_shared_revisions(&self) {
        let mut st = self.state.locked();
        for revisions in st.revisions.values_mut() {
            revisions.retain(|r| r.mode != Some(Mode::Shared));
        }
    }

    /// Rewrites a stored revision in place, the way an attacker with database access would.
    #[cfg(feature = "test-support")]
    #[allow(
        clippy::expect_used,
        reason = "test support behind a feature, never in a runtime build"
    )]
    pub fn tamper(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
        f: impl FnOnce(&mut Revision),
    ) {
        let mut st = self.state.locked();
        let rev = st
            .revisions
            .get_mut(&(repo.clone(), path.clone()))
            .and_then(|v| v.iter_mut().find(|r| r.id == id))
            .expect("revision to tamper with");
        f(rev);
    }
}

#[cfg(feature = "test-support")]
#[allow(
    clippy::expect_used,
    reason = "test support behind a feature, never in a runtime build"
)]
impl MemoryMetadataStore {
    /// Lists the repositories in the state an upgrade finds, as a database migration does.
    pub fn note_removed_policies(&self) {
        let mut st = self.state.locked();
        let policy = RepoPath::from_stored(POLICY_PATH).expect("a valid path");
        let removed = |(repo, all): (&RepoId, &Vec<Branch>)| {
            let head = all.iter().find(|b| b.default)?.head?;
            let at = *st.pointers_at(repo, &head).get(&policy)?;
            let rev = st.revision(repo, &policy, at)?;
            rev.deleted.then(|| (repo.clone(), rev.commit))
        };
        st.removed_policies = st.branches.iter().filter_map(removed).collect();
    }

    /// Sets the applied policy marks as the migration that adds them does: the default branch's policy file, if present.
    pub fn note_applied_policies(&self) {
        let mut st = self.state.locked();
        let policy = RepoPath::from_stored(POLICY_PATH).expect("a valid path");
        let marked = |(repo, all): (&RepoId, &Vec<Branch>)| {
            let head = all.iter().find(|b| b.default)?.head?;
            let at = *st.pointers_at(repo, &head).get(&policy)?;
            let rev = st.revision(repo, &policy, at)?;
            (!rev.deleted).then(|| (repo.clone(), rev.commit))
        };
        st.applied_policies = st.branches.iter().filter_map(marked).collect();
    }

    /// Drops every revision of `paths` and the pointers to them, as for files that never had any.
    pub fn forget_revisions(&self, repo: &RepoId, paths: &[RepoPath]) {
        let mut st = self.state.locked();
        for path in paths {
            st.revisions.remove(&(repo.clone(), path.clone()));
        }
        for ((r, _), pointed) in &mut st.pointers {
            if r == repo {
                pointed.retain(|(p, _)| !paths.contains(p));
            }
        }
    }

    /// Replaces a stored tree body, or removes it.
    pub fn tamper_tree(&self, repo: &RepoId, id: &ObjectId, body: Option<Vec<u8>>) {
        let mut st = self.state.locked();
        let key = (repo.clone(), *id);
        match body {
            Some(body) => st.trees.insert(key, body),
            None => st.trees.remove(&key),
        };
    }

    /// Stores `lock` under `repo`, which need not be registered and may be deleted, as an older server could leave it.
    pub fn leave_lock(&self, repo: &RepoId, lock: Lock) {
        let key = (repo.clone(), lock.path.clone());
        self.state.locked().locks.insert(key, lock);
    }

    /// Makes every tree read fail, or work again.
    pub fn fail_tree_reads(&self, fail: bool) {
        self.state.locked().trees_unreadable = fail;
    }

    /// Takes the applied policy mark of `repo` away.
    pub fn forget_applied_policy(&self, repo: &RepoId) {
        self.state.locked().applied_policies.remove(repo);
    }

    /// Rewrites a stored commit record in place, the way an attacker with database access would.
    pub fn tamper_commit(&self, repo: &RepoId, id: &ObjectId, f: impl FnOnce(&mut Commit)) {
        let mut st = self.state.locked();
        let commit = st
            .commits
            .get_mut(repo)
            .and_then(|v| v.iter_mut().find(|c| &c.id == id))
            .expect("commit to tamper with");
        f(commit);
    }

    /// Rewrites a commit's pointer cache in place.
    pub fn tamper_pointers(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        f: impl FnOnce(&mut Vec<(RepoPath, RevisionId)>),
    ) {
        let mut st = self.state.locked();
        f(st.pointers.entry((repo.clone(), *id)).or_default());
    }
}

fn live(lock: &Lock, now: DateTime<Utc>) -> bool {
    lock.expires_at > now
}

#[async_trait]
impl MetadataStore for MemoryMetadataStore {
    async fn acquire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_locks: u32,
        max_hold: Option<chrono::Duration>,
        base: Option<LockBase<'_>>,
        take_over: bool,
        events: Option<LockEventBuilder<'_>>,
        _audit: Option<&LockAudit>,
    ) -> Result<LockGrant> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.agent_works(repo, who, now)?;
        if let Some(base) = base {
            let actual = st.pointer_on(repo, base.branch, path)?;
            if actual != base.head {
                return Err(PynError::StaleBase {
                    path: path.clone(),
                    expected: base.head,
                    actual,
                });
            }
        }
        let fold = fold_key(path.as_str());
        let spelling = st
            .locks
            .iter()
            .filter(|((r, p), l)| r == repo && p != path && !who.holds(l) && live(l, now))
            .filter(|((_, p), _)| fold_key(p.as_str()) == fold)
            .map(|(_, l)| l)
            .min_by(|a, b| a.path.cmp(&b.path));
        if let Some(l) = spelling {
            return Err(who.refusal(l));
        }
        let key = (repo.clone(), path.clone());
        if !st.locks.get(&key).is_some_and(|l| live(l, now)) {
            let held = st
                .locks
                .iter()
                .filter(|((r, _), l)| {
                    r == repo && l.holder.account() == who.account() && live(l, now)
                })
                .count();
            if held >= max_locks as usize {
                return Err(PynError::LockLimitReached { limit: max_locks });
            }
        }
        let taken_over = st
            .locks
            .get(&key)
            .filter(|l| take_over && live(l, now) && who.commands(l))
            .cloned();
        let (acquired_at, renewal) = match st.locks.get(&key) {
            _ if taken_over.is_some() => (now, false),
            Some(l) if live(l, now) && !who.holds(l) => return Err(who.refusal(l)),
            // Renewal keeps the original acquisition time.
            Some(l) if live(l, now) => (l.acquired_at, true),
            _ => (now, false),
        };
        let expires_at = match st.locks.get(&key) {
            Some(l) if renewal => crate::store::renewed_expiry(l, expires_at, max_hold),
            _ => crate::store::lease_end(now, max_hold, who.until())
                .map_or(expires_at, |e| expires_at.min(e)),
        };
        if !renewal {
            st.expiry_warned.remove(&key);
        }
        let holder = match st.locks.get(&key).filter(|l| renewal && live(l, now)) {
            Some(l) => l.holder.clone(),
            None => who.holder().clone(),
        };
        let lock = Lock {
            path: path.clone(),
            holder,
            acquired_at,
            expires_at,
        };
        if let Some(build) = events {
            let mut drafts = Vec::new();
            if let Some(lapsed) = st.locks.get(&key).filter(|l| !live(l, now)) {
                drafts.push(build(LockChange::Expired(lapsed))?);
            }
            if let Some(taken) = &taken_over {
                drafts.push(build(LockChange::Released(taken))?);
            }
            if !renewal {
                drafts.push(build(LockChange::Acquired(&lock))?);
            }
            self.outbox.queue(&drafts)?;
        }
        st.locks.insert(key, lock.clone());
        Ok(LockGrant { lock, taken_over })
    }

    async fn renew_locks(
        &self,
        repo: &RepoId,
        who: &Claimant,
        paths: Option<&[RepoPath]>,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        max_hold: Option<chrono::Duration>,
        _audit: Option<&LockAudit>,
    ) -> Result<LeaseRenewal> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let held = |l: &Lock| who.holds(l) && live(l, now);
        let targets: Vec<Lock> = match paths {
            Some(paths) => {
                let mut out = Vec::with_capacity(paths.len());
                for p in paths {
                    let Some(l) = st.locks.get(&(repo.clone(), p.clone())).filter(|l| held(l))
                    else {
                        return Err(PynError::NotLockHolder(p.clone()));
                    };
                    if let Some(until) = crate::store::hold_reached(l, max_hold) {
                        return Err(PynError::LeaseLimitReached {
                            path: p.clone(),
                            until,
                        });
                    }
                    out.push(l.clone());
                }
                out
            }
            None => st
                .locks
                .iter()
                .filter(|((r, _), l)| r == repo && held(l))
                .map(|(_, l)| l.clone())
                .collect(),
        };
        let mut renewal = LeaseRenewal::default();
        for mut lock in targets {
            if crate::store::hold_reached(&lock, max_hold).is_some() {
                renewal.at_limit.push(lock);
                continue;
            }
            lock.expires_at = crate::store::renewed_expiry(&lock, expires_at, max_hold);
            st.locks
                .insert((repo.clone(), lock.path.clone()), lock.clone());
            renewal.renewed.push(lock);
        }
        renewal.renewed.sort_by(|a, b| a.path.cmp(&b.path));
        renewal.at_limit.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(renewal)
    }

    async fn expiring_locks(
        &self,
        now: DateTime<Utc>,
        lead: chrono::Duration,
        limit: u32,
        except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        let st = self.state.locked();
        let mut out: Vec<(RepoId, Lock)> = st
            .locks
            .iter()
            .filter(|(k, l)| {
                live(l, now)
                    && l.expires_at <= now + lead
                    && st.expiry_warned.get(*k) != Some(&l.expires_at)
                    && !except.contains(&k.0)
            })
            .map(|((r, _), l)| (r.clone(), l.clone()))
            .collect();
        out.sort_by_key(|(_, l)| l.expires_at);
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn count_expiring_locks_of(
        &self,
        holder: &Holder,
        repos: &[RepoId],
        now: DateTime<Utc>,
        lead: chrono::Duration,
    ) -> Result<u64> {
        let st = self.state.locked();
        Ok(st
            .locks
            .iter()
            .filter(|((r, _), l)| {
                holder.lists(l) && repos.contains(r) && live(l, now) && l.expires_at <= now + lead
            })
            .count() as u64)
    }

    async fn warn_expiring_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        lead: chrono::Duration,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let key = (repo.clone(), path.clone());
        let Some(lock) = st
            .locks
            .get(&key)
            .filter(|l| {
                live(l, now)
                    && l.expires_at <= now + lead
                    && st.expiry_warned.get(&key) != Some(&l.expires_at)
            })
            .cloned()
        else {
            return Ok(None);
        };
        if let Some(build) = events {
            self.outbox.queue(&[build(LockChange::Expiring(&lock))?])?;
        }
        st.expiry_warned.insert(key, lock.expires_at);
        Ok(Some(lock))
    }

    async fn release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        who: &Claimant,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
        _audit: Option<&LockAudit>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let key = (repo.clone(), path.clone());
        match st.locks.get(&key) {
            Some(l) if live(l, now) && who.may_release(l) => {
                if let Some(build) = events {
                    self.outbox.queue(&[build(LockChange::Released(l))?])?;
                }
                st.locks.remove(&key);
                Ok(())
            }
            _ => Err(PynError::NotLockHolder(path.clone())),
        }
    }

    async fn lapsed_locks(
        &self,
        now: DateTime<Utc>,
        limit: u32,
        except: &[RepoId],
    ) -> Result<Vec<(RepoId, Lock)>> {
        let st = self.state.locked();
        let mut out: Vec<(RepoId, Lock)> = st
            .locks
            .iter()
            .filter(|((r, _), l)| !live(l, now) && !except.contains(r))
            .map(|((r, _), l)| (r.clone(), l.clone()))
            .collect();
        out.sort_by_key(|(_, l)| l.expires_at);
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn remove_unregistered_lapsed_locks(
        &self,
        repo: &RepoId,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let mut st = self.state.locked();
        if st.repos.contains_key(repo) {
            return Ok(0);
        }
        let gone: Vec<Key> = st
            .locks
            .iter()
            .filter(|((r, _), l)| r == repo && !live(l, now))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &gone {
            st.expiry_warned.remove(key);
            st.locks.remove(key);
        }
        Ok(gone.len() as u64)
    }

    async fn expire_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Option<Lock>> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let key = (repo.clone(), path.clone());
        let Some(lapsed) = st.locks.get(&key).filter(|l| !live(l, now)) else {
            return Ok(None);
        };
        if let Some(build) = events {
            self.outbox.queue(&[build(LockChange::Expired(lapsed))?])?;
        }
        st.expiry_warned.remove(&key);
        Ok(st.locks.remove(&key))
    }

    async fn get_lock(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
    ) -> Result<Option<Lock>> {
        let st = self.state.locked();
        Ok(st
            .locks
            .get(&(repo.clone(), path.clone()))
            .filter(|l| live(l, now))
            .cloned())
    }

    async fn force_release_lock_with_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        now: DateTime<Utc>,
        acquired: Option<DateTime<Utc>>,
        events: Option<LockEventBuilder<'_>>,
        _audit: Option<&LockAudit>,
    ) -> Result<Option<Lock>> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let key = (repo.clone(), path.clone());
        let taken = |l: &&Lock| acquired.is_none_or(|a| l.acquired_at == a);
        if let Some(l) = st.locks.get(&key).filter(|l| live(l, now)).filter(taken) {
            if let Some(build) = events {
                self.outbox.queue(&[build(LockChange::Forced(l))?])?;
            }
            return Ok(st.locks.remove(&key));
        }
        Ok(None)
    }

    async fn list_locks(&self, repo: &RepoId, now: DateTime<Utc>) -> Result<Vec<Lock>> {
        let st = self.state.locked();
        let mut out: Vec<Lock> = st
            .locks
            .iter()
            .filter(|((r, _), l)| r == repo && live(l, now))
            .map(|(_, l)| l.clone())
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    async fn list_locks_of(
        &self,
        holder: &Holder,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>> {
        let st = self.state.locked();
        let mut out: Vec<(RepoId, Lock)> = st
            .locks
            .iter()
            .filter(|(_, l)| holder.lists(l) && live(l, now))
            .map(|((r, _), l)| (r.clone(), l.clone()))
            .collect();
        out.sort_by(|a, b| (&a.0, &a.1.path).cmp(&(&b.0, &b.1.path)));
        Ok(out)
    }

    async fn list_locks_in_namespace(
        &self,
        namespace: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Vec<(RepoId, Lock)>> {
        let st = self.state.locked();
        let mut out: Vec<(RepoId, Lock)> = st
            .locks
            .iter()
            .filter(|((r, _), l)| {
                live(l, now) && st.repos.get(r).is_some_and(|rec| &rec.owner == namespace)
            })
            .map(|((r, _), l)| (r.clone(), l.clone()))
            .collect();
        out.sort_by(|a, b| (&a.0, &a.1.path).cmp(&(&b.0, &b.1.path)));
        Ok(out)
    }

    async fn head_revision(&self, repo: &RepoId, path: &RepoPath) -> Result<Option<Revision>> {
        let st = self.state.locked();
        Ok(st
            .revisions
            .get(&(repo.clone(), path.clone()))
            .and_then(|v| v.last().cloned()))
    }

    async fn commit_changeset_on_with_events(
        &self,
        repo: &RepoId,
        branch: &str,
        items: Vec<ChangesetItem>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<LockEventBuilder<'_>>,
        guard: &WriteGuard,
    ) -> Result<Vec<Revision>> {
        let Some(author) = items.first().map(|i| &i.revision.author) else {
            return Ok(Vec::new());
        };
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let held = st.repo_locks(repo);
        st.ensure_default_branch(repo, author, now);
        let head = st.branch(repo, branch)?.head;
        st.guard_holds(repo, branch, guard, now)?;
        let parent = head.and_then(|h| st.commit_record(repo, &h).cloned());
        let at_branch = head.map_or_else(BTreeMap::new, |h| st.pointers_at(repo, &h));
        st.check_spellings(
            repo,
            head.as_ref(),
            None,
            items
                .iter()
                .map(|i| (&i.revision.path, i.revision.deleted, i.revision.content)),
        )?;
        let draft = st.draft(repo, parent.as_ref(), &items)?;
        let commit = &draft.record.id;
        let names = object_record::Naming::of(items.iter().map(|i| &i.revision));
        st.check_names(repo, &names)?;
        let before = st.storage_of(repo).named;
        let mut work = st.clone();
        let written = Some(
            items
                .iter()
                .map(|i| i.revision.path.clone())
                .collect::<Vec<_>>(),
        );
        let out = work.apply_items(repo, items, now, commit, (head.as_ref(), &at_branch, None))?;
        // After the stale checks, so a file replaced by a submodule reads as moved.
        if let (Some(parent), Some(written)) = (&parent, written) {
            st.keeps_links(repo, parent.tree, &written)?;
        }
        work.name_objects(repo, &names)?;
        if let Some(cap) = &cap {
            let added = work.storage_of(repo).named.saturating_sub(before);
            work.check_caps(repo, cap, added)?;
        }
        *st = work;
        // A file that is as it was keeps its number.
        let unchanged = |r: &Revision| {
            let held = head.and_then(|h| st.entry(repo, &h, &r.path));
            !r.deleted && held == Some((r.file_mode, r.content))
        };
        let unnumbered = out.iter().filter(|r| !r.numbered() && !unchanged(r));
        let ended = st.versioned(repo, unnumbered.map(|r| &r.path));
        if let Some(build) = events {
            let mut drafts = st.consumed_drafts(held, build)?;
            let by = guard.writer().account();
            st.append_commit(repo, by, Some(branch), draft, (&out, &[]), ended);
            drafts.extend(st.moved_drafts(repo, branch, RevisionKind::Checkin, head, build)?);
            self.outbox.queue(&drafts)?;
        } else {
            let by = guard.writer().account();
            st.append_commit(repo, by, Some(branch), draft, (&out, &[]), ended);
        }
        Ok(out)
    }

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
    ) -> Result<PushWritten> {
        if commits.is_empty() {
            return Ok(PushWritten::default());
        }
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.agent_works(repo, guard.writer(), now)?;
        let guarded = st.guard_holds(repo, branch, guard, now);
        let held = st.repo_locks(repo);
        let existed = st.branch(repo, branch).is_ok();
        let previous = st.branch(repo, branch).ok().and_then(|b| b.head);
        let mut work = st.clone();
        let names = object_record::Naming::of(
            commits
                .iter()
                .filter(|c| !c.known)
                .flat_map(|c| c.items.iter()),
        );
        work.name_objects(repo, &names)?;
        let out = work.push(repo, branch, commits, pusher, now, guard.import())?;
        guarded?;
        if let Some(cap) = &cap {
            let added = work
                .storage_of(repo)
                .named
                .saturating_sub(st.storage_of(repo).named);
            work.check_caps(repo, cap, added)?;
        }
        let freed: Vec<Lock> = held
            .iter()
            .map(|(_, lock)| lock)
            .filter(|l| live(l, now) && guard.frees(&l.path))
            .cloned()
            .collect();
        if let Some(build) = events {
            let mut drafts = work.consumed_drafts(held, build)?;
            for lock in &freed {
                drafts.push(build(LockChange::Forced(lock))?);
            }
            if !existed {
                let head = work.branch(repo, branch)?.head;
                let made = BranchEvent {
                    kind: BranchAction::Created,
                    branch,
                    previous_name: None,
                    head: head.as_ref(),
                };
                drafts.push(build(LockChange::Branch(made))?);
            }
            drafts.extend(work.moved_drafts(repo, branch, RevisionKind::Push, previous, build)?);
            self.outbox.queue(&drafts)?;
        }
        for lock in &freed {
            work.locks.remove(&(repo.clone(), lock.path.clone()));
        }
        if let Some(applied) = guard.applies() {
            work.applied_policies.insert(repo.clone(), applied);
        }
        *st = work;
        Ok(PushWritten {
            revisions: out,
            released: freed,
        })
    }

    async fn commit_merge_on(
        &self,
        repo: &RepoId,
        branch: &str,
        merge: MergeWrite,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<MergeWritten> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let head = st.branch(repo, branch)?.head;
        if head != Some(merge.expected_head) {
            return Err(PynError::MergeStale(branch.to_string()));
        }
        if st.commit_record(repo, &merge.other).is_none() {
            return Err(PynError::CommitNotFound(merge.other.to_string()));
        }
        st.guard_holds(repo, branch, guard, now)?;
        let parent = st
            .commit_record(repo, &merge.expected_head)
            .cloned()
            .ok_or_else(|| PynError::CommitNotFound(merge.expected_head.to_string()))?;
        let at_branch = st.pointers_at(repo, &merge.expected_head);
        st.check_spellings(
            repo,
            Some(&merge.expected_head),
            Some(&merge.other),
            merge
                .adopted
                .iter()
                .map(|r| (&r.path, r.deleted, r.content))
                .chain(merge.taken.iter().map(|c| (&c.path, c.removed, c.id)))
                .chain(
                    merge
                        .items
                        .iter()
                        .map(|i| (&i.revision.path, i.revision.deleted, i.revision.content)),
                ),
        )?;
        let changes = merge
            .adopted
            .iter()
            .map(|r| TreeChange {
                path: r.path.clone(),
                mode: r.file_mode,
                id: r.content,
                removed: r.deleted,
            })
            .chain(merge.taken.iter().cloned())
            .chain(merge.items.iter().map(|i| i.revision.tree_change()))
            .chain(merge.links)
            .collect();
        let draft = st.draft_with(
            repo,
            Some(&parent),
            vec![merge.expected_head, merge.other],
            changes,
            (&merge.author, &merge.message, now),
            None,
        )?;
        let names = object_record::Naming::of(merge.items.iter().map(|i| &i.revision));
        st.check_names(repo, &names)?;
        let before = st.storage_of(repo).named;
        let mut work = st.clone();
        let made = work.apply_items(
            repo,
            merge.items,
            now,
            &draft.record.id,
            (Some(&merge.expected_head), &at_branch, Some(&merge.other)),
        )?;
        work.name_objects(repo, &names)?;
        if let Some(cap) = &cap {
            let added = work.storage_of(repo).named.saturating_sub(before);
            work.check_caps(repo, cap, added)?;
        }
        *st = work;
        let commit = draft.record.id;
        let unnumbered = made.iter().filter(|r| !r.numbered()).map(|r| &r.path);
        let unnumbered = unnumbered.chain(merge.taken.iter().map(|c| &c.path)).chain(
            merge
                .adopted
                .iter()
                .filter(|r| !r.numbered())
                .map(|r| &r.path),
        );
        let ended = st.versioned(repo, unnumbered);
        let pointed: Vec<Revision> = merge
            .adopted
            .into_iter()
            .chain(made.iter().cloned())
            .collect();
        let by = guard.writer().account();
        st.append_commit(
            repo,
            by,
            Some(branch),
            draft,
            (&pointed, &merge.lines),
            ended,
        );
        if let Some(build) = events {
            let moved = st.moved_drafts(repo, branch, RevisionKind::Merge, head, build)?;
            self.outbox.queue(&moved)?;
        }
        Ok(MergeWritten {
            commit,
            revisions: made,
        })
    }

    async fn fast_forward_branch(
        &self,
        repo: &RepoId,
        branch: &str,
        from: Option<&ObjectId>,
        to: &ObjectId,
        now: DateTime<Utc>,
        guard: &WriteGuard,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.commit_record(repo, to).is_none() {
            return Err(PynError::CommitNotFound(to.to_string()));
        }
        if st.branch(repo, branch)?.head.as_ref() != from {
            return Err(PynError::MergeStale(branch.to_string()));
        }
        st.guard_holds(repo, branch, guard, now)?;
        if let Some(b) = st
            .branches
            .get_mut(repo)
            .and_then(|v| v.iter_mut().find(|b| b.name == branch))
        {
            b.head = Some(*to);
        }
        if let Some(build) = events {
            let moved = st.moved_drafts(
                repo,
                branch,
                RevisionKind::FastForward,
                from.copied(),
                build,
            )?;
            self.outbox.queue(&moved)?;
        }
        Ok(())
    }

    async fn merge_bases(
        &self,
        repo: &RepoId,
        a: &ObjectId,
        b: &ObjectId,
    ) -> Result<Vec<ObjectId>> {
        let st = self.state.locked();
        let from_b = st.ancestors(repo, b);
        let common: Vec<ObjectId> = st
            .ancestors(repo, a)
            .into_iter()
            .filter(|c| from_b.contains(c))
            .collect();
        let mut shadowed = HashSet::new();
        for c in &common {
            let parents = st
                .commit_record(repo, c)
                .map(|r| r.parents.clone())
                .unwrap_or_default();
            for p in parents {
                shadowed.extend(st.ancestors(repo, &p));
            }
        }
        let mut bases: Vec<ObjectId> = common
            .into_iter()
            .filter(|c| !shadowed.contains(c))
            .collect();
        bases.sort_by_key(ObjectId::to_hex);
        Ok(bases)
    }

    async fn list_branches(&self, repo: &RepoId) -> Result<Vec<Branch>> {
        let st = self.state.locked();
        let mut all = st.branches.get(repo).cloned().unwrap_or_default();
        all.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.name.cmp(&b.name)));
        Ok(all)
    }

    async fn default_branch(&self, repo: &RepoId) -> Result<Option<Branch>> {
        Ok(self.state.locked().default_of(repo).cloned())
    }

    async fn get_branch(&self, repo: &RepoId, name: &str) -> Result<Option<Branch>> {
        let st = self.state.locked();
        Ok(st.branch(repo, name).ok().cloned())
    }

    async fn create_branch(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        by: &UserId,
        now: DateTime<Utc>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.commit_record(repo, at).is_none() {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let all = st.branches.entry(repo.clone()).or_default();
        if all.iter().any(|b| b.name == name) {
            return Err(PynError::BranchExists(name.to_string()));
        }
        if let Some(build) = events {
            let made = BranchEvent {
                kind: BranchAction::Created,
                branch: name,
                previous_name: None,
                head: Some(at),
            };
            self.outbox.queue(&[build(LockChange::Branch(made))?])?;
        }
        let all = st.branches.entry(repo.clone()).or_default();
        let branch = Branch {
            name: name.to_string(),
            head: Some(*at),
            default: false,
            created_at: now,
            created_by: by.clone(),
        };
        all.push(branch.clone());
        Ok(branch)
    }

    async fn delete_branch(
        &self,
        repo: &RepoId,
        name: &str,
        expected: Option<&ObjectId>,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let current = st.branch(repo, name)?;
        if current.default {
            return Err(PynError::InvalidRequest(
                "the default branch cannot be deleted".into(),
            ));
        }
        if expected.is_some_and(|e| current.head.as_ref() != Some(e)) {
            return Err(PynError::InvalidRequest(format!(
                "{name} moved while it was being deleted"
            )));
        }
        if let Some(build) = events {
            let gone = BranchEvent {
                kind: BranchAction::Deleted,
                branch: name,
                previous_name: None,
                head: current.head.as_ref(),
            };
            self.outbox.queue(&[build(LockChange::Branch(gone))?])?;
        }
        if let Some(all) = st.branches.get_mut(repo) {
            all.retain(|b| b.name != name);
        }
        st.author_records.remove(&(repo.clone(), name.to_string()));
        Ok(())
    }

    async fn rename_branch(
        &self,
        repo: &RepoId,
        from: &str,
        to: &str,
        events: Option<LockEventBuilder<'_>>,
    ) -> Result<Branch> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.branch(repo, from)?.default {
            return Err(PynError::InvalidRequest(
                "the default branch cannot be renamed".into(),
            ));
        }
        let all = st.branches.entry(repo.clone()).or_default();
        if all.iter().any(|b| b.name != from && conflicts(&b.name, to)) {
            return Err(PynError::BranchExists(to.to_string()));
        }
        let branch = all
            .iter_mut()
            .find(|b| b.name == from)
            .ok_or_else(|| PynError::BranchNotFound(from.to_string()))?;
        if let Some(build) = events {
            let renamed = BranchEvent {
                kind: BranchAction::Renamed,
                branch: to,
                previous_name: Some(from),
                head: branch.head.as_ref(),
            };
            self.outbox.queue(&[build(LockChange::Branch(renamed))?])?;
        }
        branch.name = to.to_string();
        let renamed = branch.clone();
        st.author_records.remove(&(repo.clone(), from.to_string()));
        Ok(renamed)
    }

    async fn list_tags(&self, repo: &RepoId) -> Result<Vec<Tag>> {
        let st = self.state.locked();
        let mut all = st.tags.get(repo).cloned().unwrap_or_default();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(all)
    }

    async fn get_tag(&self, repo: &RepoId, name: &str) -> Result<Option<Tag>> {
        let st = self.state.locked();
        Ok(st
            .tags
            .get(repo)
            .and_then(|all| all.iter().find(|t| t.name == name))
            .cloned())
    }

    async fn create_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.commit_record(repo, at).is_none() {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let all = st.tags.entry(repo.clone()).or_default();
        if all.iter().any(|t| t.name == name) {
            return Err(PynError::TagExists(name.to_string()));
        }
        let tag = Tag {
            name: name.to_string(),
            commit: *at,
            message: message.map(str::to_string),
            created_at: now,
            created_by: by.clone(),
        };
        all.push(tag.clone());
        Ok(tag)
    }

    async fn move_tag(
        &self,
        repo: &RepoId,
        name: &str,
        at: &ObjectId,
        message: Option<&str>,
        by: &UserId,
        now: DateTime<Utc>,
    ) -> Result<Tag> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if st.commit_record(repo, at).is_none() {
            return Err(PynError::CommitNotFound(at.to_string()));
        }
        let all = st.tags.entry(repo.clone()).or_default();
        let Some(tag) = all.iter_mut().find(|t| t.name == name) else {
            return Err(PynError::TagNotFound(name.to_string()));
        };
        let moved = Tag {
            name: name.to_string(),
            commit: *at,
            message: message.map(str::to_string),
            created_at: now,
            created_by: by.clone(),
        };
        Ok(std::mem::replace(tag, moved))
    }

    async fn delete_tag(&self, repo: &RepoId, name: &str) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let all = st.tags.entry(repo.clone()).or_default();
        let before = all.len();
        all.retain(|t| t.name != name);
        if all.len() == before {
            return Err(PynError::TagNotFound(name.to_string()));
        }
        Ok(())
    }

    async fn get_commit(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Commit>> {
        let st = self.state.locked();
        Ok(st.full_commit(repo, id))
    }

    async fn commits_by_id(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<Commit>> {
        let st = self.state.locked();
        Ok(st
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .filter(|c| ids.contains(&c.id))
            .map(|c| Commit {
                revisions: Vec::new(),
                ..c.clone()
            })
            .collect())
    }

    async fn commit_subjects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<CommitSubject>> {
        let st = self.state.locked();
        Ok(st
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .filter(|c| ids.contains(&c.id))
            .map(CommitSubject::of)
            .collect())
    }

    async fn commit_messages(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<Vec<(ObjectId, String)>> {
        let st = self.state.locked();
        Ok(st
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .filter(|c| ids.contains(&c.id))
            .map(|c| (c.id, c.message.clone()))
            .collect())
    }

    async fn commits_by_prefix(
        &self,
        repo: &RepoId,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<ObjectId>> {
        let st = self.state.locked();
        Ok(st
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .filter(|c| c.id.to_hex().starts_with(prefix))
            .take(limit)
            .map(|c| c.id)
            .collect())
    }

    async fn commits(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&ObjectId>,
        limit: usize,
    ) -> Result<Vec<Commit>> {
        if tip.is_some() {
            let all = CommitFilter::default();
            return self.commits_matching(repo, tip, before, &all, limit).await;
        }
        let st = self.state.locked();
        let order = st.log_order(repo, tip);
        Ok(after_cursor(&order, before)
            .iter()
            .take(limit)
            .filter_map(|id| st.full_commit(repo, id))
            .collect())
    }

    async fn commits_page(
        &self,
        repo: &RepoId,
        tip: Option<&ObjectId>,
        before: Option<&CommitCursor>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<CommitListing> {
        let st = self.state.locked();
        let excluded = filter
            .exclude
            .as_ref()
            .map(|e| st.ancestors(repo, e))
            .unwrap_or_default();
        let matches = |id: &ObjectId| {
            st.commit_record(repo, id)
                .is_some_and(|c| filter.matches_record(c))
        };
        if let (Some(tip), None) = (tip, &filter.path) {
            let keeps = |id: &ObjectId| !excluded.contains(id) && matches(id);
            let (ids, next) = st.walk_page(repo, tip, before, keeps, limit)?;
            let commits = ids
                .iter()
                .filter_map(|id| st.full_commit(repo, id))
                .collect();
            return Ok(CommitListing { commits, next });
        }
        let before = match before {
            None => None,
            Some(CommitCursor::After(id)) => Some(id),
            Some(CommitCursor::Waiting(_)) => {
                return Err(PynError::InvalidRequest("invalid commit cursor".into()));
            }
        };
        let order = st.log_order(repo, tip);
        let range = filter.path.is_some() && filter.exclude.is_some();
        let shown = filter
            .path
            .as_ref()
            .map(|p| st.path_log(repo, tip, p.as_str(), filter.exclude.as_ref()));
        let mut commits: Vec<Commit> = after_cursor(&order, before)
            .iter()
            .filter(|id| range || !excluded.contains(id))
            .filter(|id| matches(id))
            .filter_map(|id| st.full_commit(repo, id))
            .filter(|c| match &shown {
                Some(s) => {
                    s.contains(&c.id) || (filter.holds_exclusive(c) && !excluded.contains(&c.id))
                }
                None => true,
            })
            .take(limit.saturating_add(1))
            .collect();
        let more = commits.len() > limit;
        commits.truncate(limit);
        let next = commits.last().filter(|_| more);
        let next = next.map(|c| CommitCursor::After(c.id));
        Ok(CommitListing { commits, next })
    }

    async fn missing_commits(
        &self,
        repo: &RepoId,
        tips: &[ObjectId],
        haves: &[ObjectId],
        after: Option<&ObjectId>,
        limit: usize,
        max_examined: usize,
    ) -> Result<Vec<Commit>> {
        let st = self.state.locked();
        let all = st.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let index: HashMap<ObjectId, usize> =
            all.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let floor = match after {
            Some(a) => {
                *index
                    .get(a)
                    .ok_or_else(|| PynError::CommitNotFound(a.to_string()))?
                    + 1
            }
            None => 0,
        };
        let reach = |from: &[ObjectId]| -> Result<HashSet<usize>> {
            let mut seen = HashSet::new();
            let mut stack: Vec<usize> = from.iter().filter_map(|i| index.get(i).copied()).collect();
            while let Some(at) = stack.pop() {
                if at < floor || !seen.insert(at) {
                    continue;
                }
                if seen.len() > max_examined {
                    return Err(PynError::InvalidRequest(format!(
                        "the request would examine more than {max_examined} commits"
                    )));
                }
                if let Some(c) = all.get(at) {
                    stack.extend(c.parents.iter().filter_map(|p| index.get(p).copied()));
                }
            }
            Ok(seen)
        };
        let wanted = reach(tips)?;
        let owned = reach(haves)?;
        let mut out: Vec<usize> = wanted.difference(&owned).copied().collect();
        out.sort_unstable();
        Ok(out
            .into_iter()
            .take(limit)
            .filter_map(|i| all.get(i).cloned())
            .collect())
    }

    async fn is_ancestor(
        &self,
        repo: &RepoId,
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Result<bool> {
        let st = self.state.locked();
        Ok(st.ancestors(repo, descendant).contains(ancestor))
    }

    async fn ancestors_among(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
        descendant: &ObjectId,
    ) -> Result<HashSet<ObjectId>> {
        let found = self.state.locked().ancestors(repo, descendant);
        Ok(commits
            .iter()
            .filter(|c| found.contains(*c))
            .copied()
            .collect())
    }

    async fn path_history(
        &self,
        repo: &RepoId,
        roots: &[ObjectId],
        paths: &[RepoPath],
    ) -> Result<PathHistory> {
        Ok(self.state.locked().path_history(repo, roots, paths))
    }

    async fn revision_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<Revision>> {
        let st = self.state.locked();
        let at = st.pointers_at(repo, commit);
        Ok(at.get(path).and_then(|id| st.revision(repo, path, *id)))
    }

    async fn file_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileVersion>> {
        Ok(self.state.locked().file_at(repo, commit, path))
    }

    async fn last_changes(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        dir: Option<&RepoPath>,
    ) -> Result<HashMap<(String, bool), ObjectId>> {
        Ok(self.state.locked().last_changes(repo, commit, dir))
    }

    async fn removal_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileVersion>> {
        Ok(self.state.locked().removal_at(repo, commit, path))
    }

    async fn revisions_at(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let at = st.pointers_at(repo, commit);
        Ok(paths
            .iter()
            .filter_map(|path| at.get(path).and_then(|id| st.revision(repo, path, *id)))
            .collect())
    }

    async fn line_overrides(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        paths: &[RepoPath],
    ) -> Result<Vec<Revision>> {
        Ok(self.state.locked().line_overrides(repo, commit, paths))
    }

    async fn line_revisions(
        &self,
        repo: &RepoId,
        paths: &[RepoPath],
    ) -> Result<Vec<(RepoPath, RevisionId)>> {
        let st = self.state.locked();
        let wanted: HashSet<&RepoPath> = paths.iter().collect();
        let mut out: Vec<(RepoPath, RevisionId)> = st
            .lines
            .iter()
            .filter(|((r, _), _)| r == repo)
            .flat_map(|(_, rows)| rows)
            .filter(|(path, _)| wanted.contains(path))
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn pointed_among(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        commits: &[ObjectId],
    ) -> Result<Vec<RevisionId>> {
        let st = self.state.locked();
        let mut out: Vec<RevisionId> = commits
            .iter()
            .filter_map(|c| st.pointers.get(&(repo.clone(), *c)))
            .flatten()
            .filter(|(p, _)| p == path)
            .map(|(_, id)| *id)
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn commit_lines(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
    ) -> Result<Vec<(RepoPath, RevisionId)>> {
        let st = self.state.locked();
        let rows = st.lines.get(&(repo.clone(), *commit));
        let mut out = rows.cloned().unwrap_or_default();
        out.sort();
        Ok(out)
    }

    async fn commit_pointers(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let mut out: Vec<Revision> = st
            .pointers
            .get(&(repo.clone(), *commit))
            .into_iter()
            .flatten()
            .filter_map(|(path, id)| st.revision(repo, path, *id))
            .collect();
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    async fn removed_policies(&self) -> Result<RemovedPolicies> {
        Ok(RemovedPolicies {
            repos: self
                .state
                .locked()
                .removed_policies
                .iter()
                .map(|(repo, commit)| RemovedPolicy {
                    repo: repo.clone(),
                    commit: *commit,
                })
                .collect(),
            held: Box::new(()),
        })
    }

    async fn removed_policy_settled(&self, repo: &RepoId) -> Result<()> {
        self.state.locked().removed_policies.remove(repo);
        Ok(())
    }

    async fn policy_claim(&self, repo: &RepoId) -> Result<Box<dyn std::any::Any + Send>> {
        let claim = {
            let mut claims = self.policy_claims.lock().unwrap_or_else(|e| e.into_inner());
            claims.entry(repo.clone()).or_default().clone()
        };
        Ok(Box::new(claim.lock_owned().await))
    }

    async fn commit_seq(&self, repo: &RepoId, commit: &ObjectId) -> Result<Option<u64>> {
        Ok(self.state.locked().commit_seq(repo, commit))
    }

    async fn applied_policy(&self, repo: &RepoId) -> Result<Option<ObjectId>> {
        Ok(self.state.locked().applied_policies.get(repo).copied())
    }

    async fn set_applied_policy(&self, repo: &RepoId, commit: &ObjectId) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let kept = st.applied_policies.get(repo);
        if kept.is_none_or(|k| st.commit_seq(repo, k) < st.commit_seq(repo, commit)) {
            st.applied_policies.insert(repo.clone(), *commit);
        }
        Ok(())
    }

    async fn pending_policies(&self, limit: usize, except: &[RepoId]) -> Result<Vec<RepoId>> {
        let st = self.state.locked();
        let policy = RepoPath::from_stored(POLICY_PATH)?;
        let pending = |(repo, all): (&RepoId, &Vec<Branch>)| {
            let head = all.iter().find(|b| b.default)?.head?;
            let at = *st.pointers_at(repo, &head).get(&policy)?;
            let rev = st.revision(repo, &policy, at)?;
            let applied = st.applied_policies.get(repo);
            let owed =
                applied.is_none_or(|a| st.commit_seq(repo, a) < st.commit_seq(repo, &rev.commit));
            (!rev.deleted && owed && !except.contains(repo)).then(|| repo.clone())
        };
        Ok(st.branches.iter().filter_map(pending).take(limit).collect())
    }

    async fn revision_floor(&self) -> Result<u64> {
        Ok(self.state.locked().revision_floor)
    }

    async fn uploaded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>> {
        let st = self.state.locked();
        let size = |id: &ObjectId| Some((*id, st.row(repo, id)?.size));
        Ok(ids.iter().filter_map(size).collect())
    }

    async fn content_sizes(
        &self,
        repo: &RepoId,
        contents: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>> {
        let st = self.state.locked();
        Ok(contents
            .iter()
            .filter_map(|c| st.row(repo, c).filter(|r| r.named).map(|r| (*c, r.size)))
            .collect())
    }

    async fn has_content(&self, repo: &RepoId, content: &ObjectId) -> Result<bool> {
        Ok(self
            .state
            .locked()
            .row(repo, content)
            .is_some_and(|r| r.named))
    }

    async fn record_upload_pieces(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        pieces: &[(ObjectId, u64)],
        cap: u64,
        reservation: UploadReservation,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.record(repo, id, size, pieces, cap)?;
        // One budget count per byte: the hold leaves the reservation set in the same lock hold
        // that lands the bytes in `unreferenced`; a failed record keeps the hold releasable.
        st.reservations.remove(&reservation.0);
        Ok(())
    }

    async fn record_lfs_object_pieces(
        &self,
        repo: &RepoId,
        object: &LfsObject,
        pieces: &[(ObjectId, u64)],
        cap: Option<StorageCap>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        let key = (repo.clone(), object.oid.clone());
        if st.lfs.contains_key(&key) {
            return Ok(false);
        }
        let before = st.storage_of(repo).lfs;
        let mut work = st.clone();
        if !pieces.is_empty() {
            work.lfs_lists.insert(key.clone(), pieces.to_vec());
        }
        work.lfs.insert(key, object.clone());
        if let Some(cap) = &cap {
            let added = work.storage_of(repo).lfs.saturating_sub(before);
            work.check_caps(repo, cap, added)?;
        }
        *st = work;
        Ok(true)
    }

    async fn repo_storage(&self, repo: &RepoId) -> Result<crate::RepoStorage> {
        Ok(self.state.locked().storage_of(repo))
    }

    async fn lfs_object(&self, repo: &RepoId, oid: &str) -> Result<Option<LfsObject>> {
        let st = self.state.locked();
        Ok(st.lfs.get(&(repo.clone(), oid.to_string())).cloned())
    }

    async fn lfs_bytes(&self, repo: &RepoId) -> Result<u64> {
        Ok(self.state.locked().storage_of(repo).lfs)
    }

    async fn tus_session(&self, repo: &RepoId, oid: &str) -> Result<Option<TusSession>> {
        let st = self.state.locked();
        Ok(st.tus.get(&(repo.clone(), oid.to_string())).cloned())
    }

    async fn tus_open(&self, session: &TusSession, max_open: usize) -> Result<TusSession> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(&session.repo)?;
        let key = (session.repo.clone(), session.oid.clone());
        if let Some(have) = st.tus.get(&key) {
            return Ok(have.clone());
        }
        if st.tus.values().filter(|s| s.owner == session.owner).count() >= max_open {
            return Err(PynError::UploadsBusy {
                scope: "resumable uploads",
            });
        }
        st.tus.insert(key, session.clone());
        Ok(session.clone())
    }

    async fn tus_claim(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        range: std::ops::Range<u64>,
        now: DateTime<Utc>,
        busy_until: DateTime<Utc>,
    ) -> Result<TusClaim> {
        let mut st = self.state.locked();
        let Some(s) = st.tus.get_mut(&(repo.clone(), oid.to_string())) else {
            return Ok(TusClaim::Missing);
        };
        if &s.owner != owner || s.expires <= now {
            return Ok(TusClaim::Missing);
        }
        if s.busy_until.is_some_and(|b| b > now) {
            return Ok(TusClaim::Busy);
        }
        let (offset, len) = (range.start, range.end.saturating_sub(range.start));
        if offset != s.offset {
            return Ok(TusClaim::Offset { expected: s.offset });
        }
        if len > s.size.saturating_sub(s.offset) {
            return Ok(TusClaim::TooLong);
        }
        s.busy_until = Some(busy_until);
        Ok(TusClaim::Claimed(s.clone()))
    }

    async fn tus_commit(
        &self,
        repo: &RepoId,
        oid: &str,
        busy_until: DateTime<Utc>,
        part: Option<(ObjectId, u64)>,
        created: &[ObjectId],
        expires: DateTime<Utc>,
    ) -> Result<Option<TusSession>> {
        let mut st = self.state.locked();
        let key = (repo.clone(), oid.to_string());
        let Some(s) = st.tus.get_mut(&key) else {
            return Ok(None);
        };
        if s.busy_until != Some(busy_until) {
            return Ok(None);
        }
        if let Some((id, n)) = part {
            s.parts.push((id, n));
            s.offset += n;
        }
        s.created.extend_from_slice(created);
        s.expires = expires;
        s.busy_until = None;
        if s.offset == s.size {
            let done = st.tus.remove(&key);
            if let Some(d) = &done
                && let Some(id) = d.upload
            {
                st.queue_removal(d, id, true);
            }
            return Ok(done);
        }
        Ok(Some(s.clone()))
    }

    async fn tus_cancel(
        &self,
        repo: &RepoId,
        oid: &str,
        owner: &UserId,
        now: DateTime<Utc>,
    ) -> Result<TusCancel> {
        let mut st = self.state.locked();
        let key = (repo.clone(), oid.to_string());
        match st.tus.get(&key) {
            Some(s) if &s.owner == owner && s.busy_until.is_some_and(|b| b > now) => {
                Ok(TusCancel::Busy)
            }
            Some(s) if &s.owner == owner => {
                let removed = st.tus.remove(&key);
                if let Some(s) = &removed {
                    st.end_session(s);
                }
                Ok(removed.map_or(TusCancel::Missing, TusCancel::Removed))
            }
            _ => Ok(TusCancel::Missing),
        }
    }

    async fn tus_take_expired(
        &self,
        repo: Option<&RepoId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<TusSession>> {
        let mut st = self.state.locked();
        let keys: Vec<_> = st
            .tus
            .iter()
            .filter(|(_, s)| repo.is_none_or(|r| &s.repo == r))
            .filter(|(_, s)| s.expires <= now && !s.busy_until.is_some_and(|b| b > now))
            .map(|(k, _)| k.clone())
            .collect();
        let taken: Vec<TusSession> = keys.iter().filter_map(|k| st.tus.remove(k)).collect();
        for s in &taken {
            st.end_session(s);
        }
        Ok(taken)
    }

    async fn tus_removals_due(
        &self,
        repo: Option<&RepoId>,
    ) -> Result<Vec<(RepoId, crate::UploadId)>> {
        let now = Utc::now();
        let st = self.state.locked();
        let mut due: Vec<_> = st
            .tus_removals
            .iter()
            .filter(|r| repo.is_none_or(|want| &r.repo == want) && r.not_before <= now)
            .collect();
        due.sort_by_key(|r| r.not_before);
        Ok(due
            .into_iter()
            .take(500)
            .map(|r| (r.repo.clone(), r.upload))
            .collect())
    }

    async fn tus_removal_hold(
        &self,
        repo: &RepoId,
        upload: &crate::UploadId,
        hold: chrono::Duration,
    ) -> Result<()> {
        let mut st = self.state.locked();
        for r in &mut st.tus_removals {
            if &r.repo == repo && &r.upload == upload {
                r.not_before = Utc::now() + hold;
            }
        }
        Ok(())
    }

    async fn tus_removal_pending(&self, repo: &RepoId, upload: &crate::UploadId) -> Result<bool> {
        let st = self.state.locked();
        Ok(st
            .tus_removals
            .iter()
            .any(|r| &r.repo == repo && &r.upload == upload))
    }

    async fn tus_removal_done(&self, repo: &RepoId, upload: &crate::UploadId) -> Result<()> {
        let mut st = self.state.locked();
        st.tus_removals
            .retain(|r| !(&r.repo == repo && &r.upload == upload));
        Ok(())
    }

    async fn tus_owned_uploads(&self) -> Result<Vec<(RepoId, crate::UploadId)>> {
        let st = self.state.locked();
        let open = st
            .tus
            .values()
            .filter_map(|s| Some((s.repo.clone(), s.upload?)));
        let ended = st.tus_removals.iter().map(|r| (r.repo.clone(), r.upload));
        Ok(open.chain(ended).collect())
    }

    async fn record_failed_upload(&self, repo: &RepoId, bytes: u64) -> Result<()> {
        self.state.locked().fail(repo, bytes);
        Ok(())
    }

    async fn reclaim_failed_uploads(
        &self,
        repo: Option<&RepoId>,
        older_than: chrono::Duration,
    ) -> Result<u64> {
        let cutoff = Utc::now() - older_than;
        let mut st = self.state.locked();
        let mut released = 0;
        st.failed.retain(|(r, bytes, at)| {
            let gone = repo.is_none_or(|want| r == want) && *at <= cutoff;
            if gone {
                released += bytes;
            }
            !gone
        });
        Ok(released)
    }

    async fn tus_held_bytes(&self, repo: &RepoId) -> Result<u64> {
        Ok(self.state.locked().held_bytes(repo))
    }

    async fn tus_held_bytes_by_owner(&self, owner: &UserId) -> Result<u64> {
        let st = self.state.locked();
        let owned = |repo: &RepoId| st.repos.get(repo).is_some_and(|r| &r.owner == owner);
        let open: u64 = st
            .tus
            .values()
            .filter(|s| owned(&s.repo))
            .map(|s| s.offset)
            .sum();
        let waiting: u64 = st
            .tus_removals
            .iter()
            .filter(|r| owned(&r.repo) && !r.finished)
            .map(|r| r.size)
            .sum();
        Ok(open + waiting)
    }

    async fn object_is_recorded(
        &self,
        repo: &RepoId,
        area: crate::Area,
        id: &ObjectId,
    ) -> Result<bool> {
        let st = self.state.locked();
        Ok(match area {
            crate::Area::Upload(_) => false,
            crate::Area::Content => st.row(repo, id).is_some(),
            crate::Area::Lfs => st
                .lfs
                .iter()
                .any(|((r, _), o)| r == repo && &o.object == id),
        })
    }

    fn referenced_objects(
        &self,
        repo: Option<&RepoId>,
    ) -> futures_util::stream::BoxStream<'_, Result<crate::Referenced>> {
        use crate::Area;
        let st = self.state.locked();
        let mut found: HashSet<(RepoId, Area, ObjectId)> = HashSet::new();
        found.extend(
            st.revisions.iter().flat_map(|((r, _), revs)| {
                revs.iter().map(|v| (r.clone(), Area::Content, v.content))
            }),
        );
        found.extend(
            st.objects
                .keys()
                .map(|(r, id)| (r.clone(), Area::Content, *id)),
        );
        found.extend(
            st.lfs
                .iter()
                .map(|((r, _), o)| (r.clone(), Area::Lfs, o.object)),
        );
        found.extend(st.repos.values().filter_map(|r| {
            r.about
                .icon
                .as_ref()
                .map(|i| (r.id.clone(), Area::Content, i.content))
        }));
        let out: Vec<_> = found
            .into_iter()
            .filter(|(r, _, _)| repo.is_none_or(|want| r == want))
            .filter_map(|(r, area, id)| {
                let owner = st.repos.get(&r)?.owner.clone();
                Some(Ok(crate::Referenced {
                    repo: r,
                    owner,
                    area,
                    id,
                }))
            })
            .collect();
        Box::pin(futures_util::stream::iter(out))
    }

    async fn record_assembled(
        &self,
        repo: &RepoId,
        id: &ObjectId,
        size: u64,
        chunks: &[ObjectId],
        cap: u64,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        if let Some(c) = chunks.iter().find(|c| !st.knows(repo, c)) {
            return Err(PynError::ObjectMissing(c.to_string()));
        }
        let pieces: Vec<(ObjectId, u64)> = chunks
            .iter()
            .map(|c| (*c, st.row(repo, c).map_or(0, |r| r.size)))
            .collect();
        st.record(repo, id, size, &pieces, cap)?;
        Ok(())
    }

    async fn reserve_upload(
        &self,
        repo: &RepoId,
        bytes: u64,
        cap: u64,
        now: DateTime<Utc>,
        ttl_secs: i64,
    ) -> Result<UploadReservation> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(repo)?;
        st.reservations.retain(|_, (_, _, until)| *until > now);
        let held: u64 = st
            .reservations
            .values()
            .filter(|(r, _, _)| r == repo)
            .map(|(_, b, _)| b)
            .sum();
        let used = st.unreferenced(repo).saturating_add(held);
        if used.saturating_add(bytes) > cap {
            return Err(PynError::StorageLimitReached {
                owner: repo.to_string(),
                limit: cap,
                used,
            });
        }
        st.next_reservation += 1;
        let id = st.next_reservation;
        let ttl = Duration::try_seconds(ttl_secs).unwrap_or(Duration::MAX);
        let until = crate::clock::saturating_add(now, ttl);
        st.reservations.insert(id, (repo.clone(), bytes, until));
        Ok(UploadReservation(id))
    }

    async fn release_upload(&self, _repo: &RepoId, reservation: UploadReservation) -> Result<()> {
        self.state.locked().reservations.remove(&reservation.0);
        Ok(())
    }

    async fn unknown_objects(&self, repo: &RepoId, ids: &[ObjectId]) -> Result<Vec<ObjectId>> {
        let st = self.state.locked();
        Ok(ids
            .iter()
            .filter(|id| !st.knows(repo, id))
            .copied()
            .collect())
    }

    async fn recorded_sizes(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
    ) -> Result<HashMap<ObjectId, u64>> {
        let st = self.state.locked();
        Ok(ids
            .iter()
            .filter_map(|id| Some((*id, st.row(repo, id)?.size)))
            .filter(|(_, size)| *size > 0)
            .collect())
    }

    async fn unreferenced_bytes(&self, repo: &RepoId) -> Result<u64> {
        Ok(self.state.locked().unreferenced(repo))
    }

    async fn get_tree(&self, repo: &RepoId, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        if self.state.locked().trees_unreadable {
            return Err(PynError::Storage("the store timed out".into()));
        }
        let st = self.state.locked();
        Ok(st.trees.get(&(repo.clone(), *id)).cloned())
    }

    async fn path_events(
        &self,
        repo: &RepoId,
        path: &RepoPath,
    ) -> Result<Vec<crate::tree_index::PathEvent>> {
        let st = self.state.locked();
        let all = st.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let mut read = |id: &ObjectId| {
            let body = st.trees.get(&(repo.clone(), *id))?;
            pyn_object::parse_tree(id.algorithm(), body).ok()
        };
        let wanted = crate::tree_index::prefixes(path.as_str());
        let mut found = Vec::new();
        for (n, commit) in all.iter().enumerate() {
            let first = commit
                .parents
                .first()
                .and_then(|p| all.iter().find(|c| &c.id == p))
                .map(|c| c.tree);
            let Some(events) = crate::tree_index::presence_events(first, commit.tree, &mut read)
            else {
                continue;
            };
            for event in events.into_iter().filter(|e| wanted.contains(e)) {
                found.push(crate::tree_index::PathEvent {
                    path: event,
                    seq: u64::try_from(n).unwrap_or(u64::MAX).saturating_add(1),
                });
            }
        }
        found.sort_by_key(|a| (a.path.len(), a.seq));
        Ok(found)
    }

    async fn snapshot(&self, repo: &RepoId, commit: &ObjectId) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        Ok(st
            .pointers_at(repo, commit)
            .into_iter()
            .filter_map(|(path, id)| st.revision(repo, &path, id))
            .filter(|r| !r.deleted)
            .collect())
    }

    async fn snapshot_page(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        prefix: Option<&str>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        Ok(st
            .pointers_at(repo, commit)
            .into_iter()
            .filter(|(path, _)| {
                prefix.is_none_or(|p| path.as_str().starts_with(p))
                    && after.is_none_or(|a| path > a)
            })
            .filter_map(|(path, id)| st.revision(repo, &path, id))
            .filter(|r| !r.deleted)
            .take(limit)
            .collect())
    }

    async fn get_revision(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        id: RevisionId,
    ) -> Result<Option<Revision>> {
        let st = self.state.locked();
        let revs = st.revisions.get(&(repo.clone(), path.clone()));
        Ok(revs.and_then(|v| v.iter().find(|r| r.id == id).cloned()))
    }

    async fn head_counts(&self, repo: &RepoId, commit: &ObjectId) -> Result<HeadCounts> {
        let st = self.state.locked();
        let Some(tree) = st.commit_record(repo, commit).map(|c| c.tree) else {
            return Err(PynError::CommitNotFound(commit.to_hex()));
        };
        let mut counts = HeadCounts {
            files: st.file_count(repo, &tree),
            ..HeadCounts::default()
        };
        let mut next = Some(*commit);
        while let Some(id) = next {
            let record = st.commit_record(repo, &id);
            let pointed = st.pointers.get(&(repo.clone(), id));
            for (path, rev) in pointed.into_iter().flatten() {
                let at = st.revision(repo, path, *rev).map(|r| r.created_at);
                counts.updated_at = counts.updated_at.max(at);
            }
            next = record.and_then(|c| c.parents.first().copied());
            // A shared file may change with no pointer; the commit's time stands for it.
            if pointed.is_none_or(|p| p.iter().all(|(_, n)| *n == RevisionId::NONE))
                && let Some(record) = record
                && next
                    .and_then(|p| st.commit_record(repo, &p))
                    .map(|p| p.tree)
                    != Some(record.tree)
            {
                counts.updated_at = counts.updated_at.max(Some(record.created_at));
            }
        }
        for rev in st
            .pointers_at(repo, commit)
            .into_iter()
            .filter_map(|(path, id)| st.revision(repo, &path, id))
            .filter(|r| !r.deleted)
        {
            counts.exclusive_files += u64::from(rev.mode == Some(Mode::Exclusive));
        }
        Ok(counts)
    }

    async fn list_head_revisions(
        &self,
        repo: &RepoId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let mut heads: Vec<Revision> = st
            .revisions
            .iter()
            .filter(|((r, p), _)| r == repo && after.is_none_or(|a| p > a))
            .filter_map(|(_, revs)| revs.last().cloned())
            .collect();
        heads.sort_by(|a, b| a.path.cmp(&b.path));
        heads.truncate(limit);
        Ok(heads)
    }

    async fn history(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let reachable = within.map(|t| st.ancestors(repo, t));
        Ok(st
            .revisions
            .get(&(repo.clone(), path.clone()))
            .into_iter()
            .flatten()
            .filter(|r| reachable.as_ref().is_none_or(|a| a.contains(&r.commit)))
            .cloned()
            .collect())
    }

    async fn history_page(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: Option<&ObjectId>,
        seek: PathSeek,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let reachable = within.map(|t| st.ancestors(repo, t));
        let all = st
            .revisions
            .get(&(repo.clone(), path.clone()))
            .map_or(&[][..], Vec::as_slice);
        let ordered: Box<dyn Iterator<Item = &Revision>> = match seek {
            PathSeek::After(a) => Box::new(all.iter().filter(move |r| a.is_none_or(|a| r.id > a))),
            PathSeek::Before(b) => {
                Box::new(all.iter().rev().filter(move |r| b.is_none_or(|b| r.id < b)))
            }
        };
        Ok(ordered
            .filter(|r| reachable.as_ref().is_none_or(|a| a.contains(&r.commit)))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn history_commits(
        &self,
        repo: &RepoId,
        ids: &[ObjectId],
        numbers: &[u64],
        window: usize,
    ) -> Result<Vec<HistoryCommit>> {
        let st = self.state.locked();
        let all = st.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let named: Vec<usize> = all
            .iter()
            .zip(1u64..)
            .enumerate()
            .filter(|(_, (c, n))| ids.contains(&c.id) || numbers.contains(n))
            .map(|(at, _)| at)
            .collect();
        let lowest = named.first().copied().unwrap_or(0);
        Ok((lowest.saturating_sub(window)..lowest)
            .chain(named)
            .filter_map(|at| Some((at, all.get(at)?)))
            .map(|(at, c)| HistoryCommit {
                number: at as u64 + 1,
                id: c.id,
                parents: c.parents.clone(),
                tree: c.tree,
                pushed_by: st.pushed_by.get(&(repo.clone(), c.id)).cloned(),
                created_at: c.created_at,
                changeset: c.changeset.clone(),
                raw: Some(c.raw.clone()),
                numbered: st
                    .pointers
                    .get(&(repo.clone(), c.id))
                    .into_iter()
                    .flatten()
                    .filter_map(|(path, id)| st.revision(repo, path, *id))
                    .any(|r| r.commit == c.id && r.mode != Some(Mode::Shared)),
                indexed: false,
            })
            .collect())
    }

    async fn history_rows(
        &self,
        repo: &RepoId,
        commit: &ObjectId,
        below: Option<&RepoPath>,
        limit: usize,
    ) -> Result<Vec<Revision>> {
        let st = self.state.locked();
        let mut rows: Vec<Revision> = st
            .pointers
            .get(&(repo.clone(), *commit))
            .into_iter()
            .flatten()
            .filter(|(path, _)| below.is_none_or(|b| path < b))
            .filter_map(|(path, id)| st.revision(repo, path, *id))
            .filter(|r| r.commit == *commit && r.mode != Some(Mode::Shared))
            .collect();
        rows.sort_by(|a, b| b.path.cmp(&a.path));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn history_path_rows(
        &self,
        repo: &RepoId,
        path: &RepoPath,
        within: &ObjectId,
        below: Option<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, Revision)>> {
        let st = self.state.locked();
        let reachable = st.ancestors(repo, within);
        let numbers: HashMap<ObjectId, u64> = st
            .commits
            .get(repo)
            .into_iter()
            .flatten()
            .zip(1u64..)
            .map(|(c, n)| (c.id, n))
            .collect();
        let mut rows: Vec<(u64, Revision)> = st
            .revisions
            .get(&(repo.clone(), path.clone()))
            .into_iter()
            .flatten()
            .filter(|r| r.mode != Some(Mode::Shared) && reachable.contains(&r.commit))
            .filter_map(|r| Some((*numbers.get(&r.commit)?, r.clone())))
            .filter(|(n, _)| below.is_none_or(|b| *n < b))
            .collect();
        rows.sort_by_key(|(n, r)| std::cmp::Reverse((*n, r.id)));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn path_last_change(
        &self,
        _repo: &RepoId,
        _commit: &ObjectId,
        _path: &RepoPath,
    ) -> Result<Option<ObjectId>> {
        Ok(None)
    }

    async fn history_first_parent(
        &self,
        repo: &RepoId,
        from: &ObjectId,
        numbers: &[u64],
    ) -> Result<Option<ObjectId>> {
        let st = self.state.locked();
        let all = st.commits.get(repo).map_or(&[][..], Vec::as_slice);
        let mut at = Some(*from);
        while let Some(id) = at {
            let Some((c, n)) = all.iter().zip(1u64..).find(|(c, _)| c.id == id) else {
                break;
            };
            if numbers.contains(&n) {
                return Ok(Some(id));
            }
            at = c.parents.first().copied();
        }
        Ok(None)
    }

    async fn author_records(
        &self,
        repo: &RepoId,
        commits: &[ObjectId],
    ) -> Result<HashMap<ObjectId, Vec<String>>> {
        let st = self.state.locked();
        Ok(st
            .author_records
            .iter()
            .filter(|((r, _), (c, _))| r == repo && commits.contains(c))
            .map(|(_, (c, authors))| (*c, authors.clone()))
            .collect())
    }

    async fn put_author_record(
        &self,
        repo: &RepoId,
        branch: &str,
        commit: &ObjectId,
        authors: &[String],
    ) -> Result<()> {
        let mut st = self.state.locked();
        if st.deleted.contains(repo) {
            return Ok(());
        }
        st.author_records.insert(
            (repo.clone(), branch.to_string()),
            (*commit, authors.to_vec()),
        );
        Ok(())
    }

    async fn create_repo_capped_with_events(
        &self,
        repo: RepoRecord,
        default_branch: &str,
        max_repos: Option<u64>,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let mut st = self.state.locked();
        if st
            .repos
            .values()
            .any(|r| r.owner == repo.owner && r.name.eq_ignore_ascii_case(&repo.name))
        {
            return Err(PynError::RepoExists(repo.address()));
        }
        if let Some(limit) = max_repos
            && st.repos.values().filter(|r| r.owner == repo.owner).count() as u64 >= limit
        {
            return Err(PynError::RepoLimitReached {
                owner: repo.owner.to_string(),
                limit,
            });
        }
        self.outbox.queue(events)?;
        st.redirects
            .remove(&(repo.owner.clone(), repo.name.to_lowercase()));
        st.ensure_default_branch(&repo.id, &repo.owner, repo.created_at);
        st.set_default(&repo.id, default_branch);
        st.repos.insert(repo.id.clone(), repo.clone());
        Ok(repo)
    }

    async fn fork_repo_with_events(
        &self,
        fork: RepoRecord,
        copy: &ForkCopy,
        limits: ForkLimits,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let mut st = self.state.locked();
        let source = fork
            .fork_of
            .clone()
            .filter(|s| st.repos.contains_key(s))
            .ok_or_else(|| PynError::RepoNotFound(fork.address()))?;
        let owner = &fork.owner;
        if st
            .repos
            .values()
            .any(|r| &r.owner == owner && r.name.eq_ignore_ascii_case(&fork.name))
        {
            return Err(PynError::RepoExists(fork.address()));
        }
        let owned = st.repos.values().filter(|r| &r.owner == owner);
        if let Some(limit) = limits.repositories
            && owned.clone().count() as u64 >= limit
        {
            return Err(PynError::RepoLimitReached {
                owner: owner.to_string(),
                limit,
            });
        }
        if let Some(limit) = limits.per_repository
            && st
                .repos
                .values()
                .filter(|r| r.fork_of.as_ref() == Some(&source))
                .count() as u64
                >= limit
        {
            let what = st
                .repos
                .get(&source)
                .ok_or_else(|| PynError::RepoNotFound(source.to_string()))?
                .address();
            return Err(PynError::ForkLimitReached { what, limit });
        }
        if let Some(limit) = limits.per_owner
            && owned.filter(|r| r.fork_of.is_some()).count() as u64 >= limit
        {
            let what = owner.to_string();
            return Err(PynError::ForkLimitReached { what, limit });
        }
        let pick = match copy {
            ForkCopy::All => None,
            ForkCopy::DefaultBranch { name, head, lfs } => {
                st.branch(&source, name)
                    .map_err(|_| PynError::PolicyChanged)?;
                let lfs: HashSet<&str> = lfs.iter().map(String::as_str).collect();
                let at = (name.as_str(), *head);
                Some((st.branch_pick(&source, head.as_ref())?, at, lfs))
            }
        };
        let keep_lfs = |oid: &str| pick.as_ref().is_none_or(|(_, _, lfs)| lfs.contains(oid));
        let lfs_objects: HashSet<ObjectId> = st
            .lfs
            .iter()
            .filter(|((r, oid), _)| r == &source && keep_lfs(oid))
            .map(|(_, o)| o.object)
            .collect();
        let keep_content = |id: &ObjectId| {
            pick.as_ref()
                .is_none_or(|(p, _, _)| p.contents.contains(id))
        };
        let mut work = st.clone();
        let (from, to) = (&source, &fork.id);
        fn copy_rows<K: Clone + Eq + std::hash::Hash, V: Clone>(
            map: &mut HashMap<K, V>,
            pick: impl Fn(&K, &V) -> Option<(K, V)>,
        ) {
            let copies: Vec<_> = map.iter().filter_map(|(k, v)| pick(k, v)).collect();
            map.extend(copies);
        }
        let swap = |r: &RepoId| (r == from).then(|| to.clone());
        let commit = |id: &ObjectId| pick.as_ref().is_none_or(|(p, _, _)| p.commits.contains(id));
        let tree = |id: &ObjectId| pick.as_ref().is_none_or(|(p, _, _)| p.trees.contains(id));
        let object = |id: &ObjectId| keep_content(id) || lfs_objects.contains(id);
        let revision_kept = |path: &RepoPath, id: RevisionId| {
            id == RevisionId::NONE
                || pick
                    .as_ref()
                    .is_none_or(|(p, _, _)| p.last.get(path).is_some_and(|last| id <= *last))
        };
        let revision = |path: &RepoPath, v: &Revision| revision_kept(path, v.id);
        copy_rows(&mut work.revisions, |(r, p), revs| {
            let kept: Vec<_> = revs.iter().filter(|v| revision(p, v)).cloned().collect();
            swap(r)
                .filter(|_| !kept.is_empty())
                .map(|r| ((r, p.clone()), kept))
        });
        match &pick {
            None => copy_rows(&mut work.versions, |(r, p), n| {
                swap(r).map(|r| ((r, p.clone()), *n))
            }),
            Some((p, _, _)) => work.count_branch_fork(from, to, &p.commits)?,
        }
        copy_rows(&mut work.trees, |(r, c), v| {
            swap(r).filter(|_| tree(c)).map(|r| ((r, *c), v.clone()))
        });
        let record = |id: &ObjectId| pick.as_ref().is_none_or(|(p, _, _)| p.records.contains(id));
        copy_rows(&mut work.pushed_by, |(r, c), v| {
            swap(r).filter(|_| record(c)).map(|r| ((r, *c), v.clone()))
        });
        copy_rows(&mut work.pointers, |(r, c), v| {
            let kept: Vec<_> = v
                .iter()
                .filter(|(p, id)| revision_kept(p, *id))
                .cloned()
                .collect();
            swap(r)
                .filter(|_| record(c) && !kept.is_empty())
                .map(|r| ((r, *c), kept))
        });
        copy_rows(&mut work.lines, |(r, c), v| {
            let kept: Vec<_> = v
                .iter()
                .filter(|(p, id)| revision_kept(p, *id))
                .cloned()
                .collect();
            swap(r)
                .filter(|_| record(c) && !kept.is_empty())
                .map(|r| ((r, *c), kept))
        });
        let pieces: HashSet<ObjectId> = st
            .objects
            .iter()
            .filter(|((r, c), _)| r == from && object(c))
            .flat_map(|(_, row)| row.chunks.iter().flatten().copied())
            .collect();
        copy_rows(&mut work.objects, |(r, c), v| {
            swap(r)
                .filter(|_| object(c) || pieces.contains(c))
                .map(|r| ((r, *c), v.clone()))
        });
        copy_rows(&mut work.lfs_lists, |(r, o), v| {
            swap(r)
                .filter(|_| keep_lfs(o))
                .map(|r| ((r, o.clone()), v.clone()))
        });
        copy_rows(&mut work.lfs, |(r, o), v| {
            swap(r)
                .filter(|_| keep_lfs(o))
                .map(|r| ((r, o.clone()), v.clone()))
        });
        copy_rows(&mut work.commits, |r, v| {
            let kept = v.iter().filter(|c| record(&c.id)).cloned().collect();
            swap(r).map(|r| (r, kept))
        });
        copy_rows(&mut work.branches, |r, v| {
            let kept = match &pick {
                None => v.clone(),
                Some((_, (name, head), _)) => v
                    .iter()
                    .filter(|b| b.name == *name)
                    .map(|b| Branch {
                        head: *head,
                        default: true,
                        ..b.clone()
                    })
                    .collect(),
            };
            swap(r).map(|r| (r, kept))
        });
        copy_rows(&mut work.tags, |r, v| {
            let kept = v.iter().filter(|t| commit(&t.commit)).cloned().collect();
            swap(r).map(|r| (r, kept))
        });
        // The policy at the head copied, not the source's mark, which may name a commit the fork lacks.
        let policy = RepoPath::from_stored(POLICY_PATH)?;
        let applied = work
            .branches
            .get(to)
            .and_then(|all| all.iter().find(|b| b.default)?.head)
            .and_then(|head| {
                let at = *work.pointers_at(to, &head).get(&policy)?;
                let rev = work.revision(to, &policy, at)?;
                (!rev.deleted).then_some(rev.commit)
            });
        if let Some(applied) = applied {
            work.applied_policies.insert(to.clone(), applied);
        }
        let needed = work.counted(to);
        if let Some(limit) = limits.storage_bytes {
            let used = st.counted_by(owner);
            if used.saturating_add(needed) > limit {
                return Err(PynError::ForkStorageLimitReached {
                    owner: owner.to_string(),
                    limit,
                    used,
                    needed,
                });
            }
        }
        if let Some(group) = &limits.group {
            let used = st.counted_by_all(&group.owners);
            if used.saturating_add(needed) > group.max_bytes {
                return Err(PynError::ForkStorageLimitReached {
                    owner: format!("resource owner {}", group.name),
                    limit: group.max_bytes,
                    used,
                    needed,
                });
            }
        }
        self.outbox.queue(events)?;
        work.redirects
            .remove(&(fork.owner.clone(), fork.name.to_lowercase()));
        work.repos.insert(fork.id.clone(), fork.clone());
        *st = work;
        Ok(fork)
    }

    async fn fork_contents(&self, repo: &RepoId, head: &ObjectId) -> Result<Vec<(ObjectId, u64)>> {
        let st = self.state.locked();
        let pick = st.branch_pick(repo, Some(head))?;
        Ok(pick
            .contents
            .into_iter()
            .map(|c| (c, st.row(repo, &c).map_or(0, |r| r.size)))
            .collect())
    }

    async fn list_forks(&self, source: &RepoId) -> Result<Vec<RepoRecord>> {
        let st = self.state.locked();
        let mut forks: Vec<_> = st
            .repos
            .values()
            .filter(|r| r.fork_of.as_ref() == Some(source))
            .cloned()
            .collect();
        forks.sort_by(|a, b| (a.owner.as_str(), &a.name).cmp(&(b.owner.as_str(), &b.name)));
        Ok(forks)
    }

    async fn count_forks(&self, source: &RepoId) -> Result<u64> {
        let st = self.state.locked();
        Ok(st
            .repos
            .values()
            .filter(|r| r.fork_of.as_ref() == Some(source))
            .count() as u64)
    }

    async fn find_repo(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>> {
        let st = self.state.locked();
        Ok(st
            .repos
            .values()
            .find(|r| &r.owner == owner && r.name.eq_ignore_ascii_case(name))
            .cloned())
    }

    async fn get_repo(&self, id: &RepoId) -> Result<Option<RepoRecord>> {
        Ok(self.state.locked().repos.get(id).cloned())
    }

    async fn repos_by_id(&self, ids: &[RepoId]) -> Result<Vec<RepoRecord>> {
        let st = self.state.locked();
        Ok(ids
            .iter()
            .filter_map(|id| st.repos.get(id).cloned())
            .collect())
    }

    async fn find_repo_redirect(&self, owner: &UserId, name: &str) -> Result<Option<RepoRecord>> {
        let st = self.state.locked();
        Ok(st
            .redirects
            .get(&(owner.clone(), name.to_lowercase()))
            .and_then(|id| st.repos.get(id))
            .cloned())
    }

    async fn rename_owner(
        &self,
        old: &UserId,
        new: &UserId,
        _now: DateTime<Utc>,
    ) -> Result<Vec<RepoRecord>> {
        let mut st = self.state.locked();
        let mut moved = Vec::new();
        for repo in st.repos.values_mut().filter(|r| &r.owner == old) {
            repo.owner = new.clone();
            moved.push(repo.clone());
        }
        for repo in &moved {
            st.redirects
                .insert((old.clone(), repo.name.to_lowercase()), repo.id.clone());
        }
        for lock in st.locks.values_mut() {
            lock.holder.rename(old, new);
        }
        for branch in st.branches.values_mut().flatten() {
            if &branch.created_by == old {
                branch.created_by = new.clone();
            }
        }
        for data in st.pulls.values_mut() {
            data.rename_user(old, new);
        }
        for data in st.issues.values_mut() {
            data.rename_user(old, new);
        }
        moved.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(moved)
    }

    async fn list_repos(&self, owner: Option<&UserId>) -> Result<Vec<RepoRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .repos
            .values()
            .filter(|r| owner.is_none_or(|o| &r.owner == o))
            .cloned()
            .collect();
        out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        Ok(out)
    }

    async fn list_public_repos(
        &self,
        after: Option<(&UserId, &str)>,
        limit: usize,
    ) -> Result<Vec<RepoRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .repos
            .values()
            .filter(|r| r.visibility == Visibility::Public)
            .filter(|r| {
                after.is_none_or(|(o, n)| (r.owner.as_str(), r.name.as_str()) > (o.as_str(), n))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        out.truncate(limit);
        Ok(out)
    }

    async fn update_repo_with_events(
        &self,
        id: &RepoId,
        update: RepoUpdate,
        events: &[EventDraft],
    ) -> Result<RepoRecord> {
        let mut st = self.state.locked();
        st.ensure_not_deleted(id)?;
        let mut repo = st
            .repos
            .get(id)
            .cloned()
            .ok_or_else(|| PynError::RepoNotFound(id.to_string()))?;
        if let Some(name) = update.name {
            repo.name = name;
        }
        if let Some(visibility) = update.visibility {
            repo.visibility = visibility;
        }
        if let Some(settings) = update.settings {
            repo.settings = settings;
        }
        if let Some(cap) = update.storage_cap {
            repo.storage_cap = cap;
        }
        if let Some(description) = update.description {
            repo.about.description = description;
        }
        if let Some(links) = update.links {
            repo.about.links = links;
        }
        if let Some(topics) = update.topics {
            repo.about.topics = topics;
        }
        if let Some(icon) = update.icon {
            repo.about.icon = icon;
        }
        if let Some(restriction) = update.restriction {
            repo.restriction = restriction;
        }
        if st.repos.values().any(|r| {
            &r.id != id && r.owner == repo.owner && r.name.eq_ignore_ascii_case(&repo.name)
        }) {
            return Err(PynError::RepoExists(repo.address()));
        }
        if let Some(to) = &update.default_branch {
            st.check_default(id, to, &update.default_heads)?;
        }
        self.outbox.queue(events)?;
        if let Some(to) = &update.default_branch {
            st.set_default(id, to);
        }
        st.redirects
            .remove(&(repo.owner.clone(), repo.name.to_lowercase()));
        st.repos.insert(id.clone(), repo.clone());
        Ok(repo)
    }

    fn pulls(&self) -> &dyn crate::pull::PullStore {
        self
    }

    fn issues(&self) -> &dyn crate::issue::IssueStore {
        self
    }

    async fn queue_detached(&self, events: &[EventDraft]) -> Result<()> {
        self.outbox.queue(events)
    }

    async fn delete_repo_with_events(
        &self,
        id: &RepoId,
        events: &[EventDraft],
        _audit: Option<&NewAuditEvent>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if !st.repos.contains_key(id) {
            return Ok(false);
        }
        self.outbox.queue(events)?;
        self.outbox.delete_hooks_of_repo(id);
        st.locks.retain(|(r, _), _| r != id);
        st.expiry_warned.retain(|(r, _), _| r != id);
        st.revisions.retain(|(r, _), _| r != id);
        st.versions.retain(|(r, _), _| r != id);
        st.commits.remove(id);
        st.trees.retain(|(r, _), _| r != id);
        st.pushed_by.retain(|(r, _), _| r != id);
        st.author_records.retain(|(r, _), _| r != id);
        st.branches.remove(id);
        st.removed_policies.remove(id);
        st.applied_policies.remove(id);
        st.tags.remove(id);
        st.pointers.retain(|(r, _), _| r != id);
        st.lines.retain(|(r, _), _| r != id);
        st.objects.retain(|(r, _), _| r != id);
        st.lfs_lists.retain(|(r, _), _| r != id);
        st.lfs.retain(|(r, _), _| r != id);
        st.tus.retain(|(r, _), _| r != id);
        st.failed.retain(|(r, _, _)| r != id);
        st.reservations.retain(|_, (r, _, _)| r != id);
        st.redirects.retain(|_, r| r != id);
        st.pulls.remove(id);
        st.issues.remove(id);
        st.deleted.insert(id.clone());
        for repo in st.repos.values_mut() {
            if repo.fork_of.as_ref() == Some(id) {
                repo.fork_of = None;
            }
        }
        Ok(st.repos.remove(id).is_some())
    }

    async fn owner_usage(&self, owner: &UserId) -> Result<Usage> {
        let st = self.state.locked();
        let owned = || {
            st.repos
                .values()
                .filter(|r| &r.owner == owner)
                .map(|r| &r.id)
        };
        Ok(Usage {
            repositories: st.repos.values().filter(|r| &r.owner == owner).count() as u64,
            members: None,
            owned_orgs: None,
            stored_bytes: owned().map(|r| st.storage_of(r).named).sum(),
            lfs_bytes: owned().map(|r| st.storage_of(r).lfs).sum(),
            failed_bytes: owned().map(|r| st.storage_of(r).leftover).sum(),
            unnamed_bytes: owned().map(|r| st.storage_of(r).unnamed).sum(),
            open_upload_bytes: owned().map(|r| st.held_bytes(r)).sum(),
            still_counting: false,
        })
    }

    async fn author_appears(&self, author: &UserId) -> Result<bool> {
        let wanted = author.as_str().to_lowercase();
        let st = self.state.locked();
        let is = |u: &UserId| u.as_str().to_lowercase() == wanted;
        Ok(st.revisions.values().flatten().any(|r| is(&r.author))
            || st.pushed_by.values().any(is)
            || st.issues.values().any(|d| d.names_person(is)))
    }

    async fn repo_breakdown(&self, repo: &RepoId) -> Result<RepoBreakdown> {
        let st = self.state.locked();
        let mut paths: HashMap<&str, (u64, u64)> = HashMap::new();
        for ((r, _), row) in &st.objects {
            let Some(path) = row.first_path.as_deref().filter(|_| r == repo) else {
                continue;
            };
            let entry = paths.entry(path).or_default();
            entry.0 += row.counted();
            entry.1 += u64::from(row.named);
        }
        let mut folders: HashMap<&str, (u64, u64)> = HashMap::new();
        for (path, (bytes, versions)) in &paths {
            let entry = folders.entry(top_folder(path)).or_default();
            entry.0 += bytes;
            entry.1 += u64::from(*versions > 0);
        }
        let folders = folders
            .into_iter()
            .map(|(folder, (stored_bytes, files))| FolderUsage {
                folder: folder.to_string(),
                stored_bytes,
                files,
            })
            .collect();
        let paths = paths
            .into_iter()
            .map(|(path, (stored_bytes, revisions))| PathUsage {
                path: path.to_string(),
                stored_bytes,
                revisions,
            })
            .collect();
        Ok(RepoBreakdown::new(folders, paths))
    }

    async fn repo_usage(&self, repo: &RepoId) -> Result<RepoUsage> {
        let st = self.state.locked();
        let in_repo = || st.versions.iter().filter(|((r, _), _)| r == repo);
        let totals = st.storage_of(repo);
        Ok(RepoUsage {
            stored_bytes: totals.named,
            lfs_bytes: totals.lfs,
            failed_bytes: totals.leftover,
            unnamed_bytes: totals.unnamed,
            open_upload_bytes: st.held_bytes(repo),
            files: in_repo().count() as u64,
            revisions: in_repo().map(|(_, n)| n).sum(),
            still_counting: false,
        })
    }
}

#[derive(Default)]
struct AccessState {
    /// Repositories whose access records were dropped: nothing new is written for them.
    gone: HashSet<RepoId>,
    /// Queued removals with when each was last attempted.
    removals: Vec<(QueuedRemoval, Option<DateTime<Utc>>)>,
    accounts: BTreeMap<UserId, AccountRecord>,
    verifications: HashMap<String, VerificationRecord>,
    password_resets: HashMap<String, VerificationRecord>,
    passwords: HashMap<UserId, String>,
    profiles: HashMap<UserId, Profile>,
    org_profiles: HashMap<UserId, OrgProfile>,
    invites: HashMap<InviteId, InviteRecord>,
    server_invitations: HashMap<InviteId, ServerInvitation>,
    announcements: BTreeMap<i64, Announcement>,
    last_announcement: i64,
    password_change: HashSet<UserId>,
    ssh_keys: Vec<SshKeyRecord>,
    roles: HashMap<(RepoId, UserId), Role>,
    stars: BTreeMap<(RepoId, UserId), DateTime<Utc>>,
    org_roles: HashMap<(UserId, UserId), OrgRole>,
    org_invitations: BTreeMap<(UserId, UserId), OrgInvitation>,
    teams: BTreeMap<(UserId, String), TeamRecord>,
    team_members: BTreeSet<(UserId, String, UserId)>,
    team_roles: BTreeMap<(RepoId, UserId, String), Role>,
    /// Repository to (owning organization, base role).
    base_roles: BTreeMap<RepoId, (UserId, Role)>,
    member_creation: HashMap<UserId, MemberCreation>,
    org_settings: HashMap<UserId, OrgSettings>,
    creation_rules: BTreeMap<(UserId, CreationSubject, CreationEffect), CreationScope>,
    definitions: HashMap<RepoId, RoleDefinitions>,
    tokens: HashMap<TokenId, TokenRecord>,
    service_credentials: HashMap<TokenId, ServiceCredentialRecord>,
    access_sessions: Vec<AccessSessionRecord>,
    access_reach: Vec<(TokenId, AccessSessionReach)>,
    sessions: HashMap<String, SessionRecord>,
    identities: Vec<ExternalIdentity>,
    oidc_flows: HashMap<String, OidcFlow>,
    device_generation: Option<String>,
    settings: Option<ServerSettings>,
    limits: BTreeMap<UserId, Limits>,
    resource_owners: BTreeMap<String, ResourceOwner>,
    resource_members: BTreeMap<UserId, String>,
    deletions: BTreeMap<UserId, AccountDeletion>,
    name_reservations: BTreeMap<String, NameReservation>,
    emails: Vec<self_service::EmailRow>,
    /// Keyed by account id, which survives renames and is never reissued.
    commit_emails: HashMap<AccountId, String>,
    /// Keyed by account id, like `commit_emails`.
    preferences: HashMap<AccountId, Preferences>,
    spans: Vec<crate::account_self::NameSpan>,
    two_factor: two_factor::TwoFactorState,
}

impl AccessState {
    /// Whether `key` (`session:<id hash>` or `token:<id>`) is a working credential of `user` at `now`.
    fn credential_live(&self, key: &str, user: &UserId, now: DateTime<Utc>) -> bool {
        match key.split_once(':') {
            Some(("session", id_hash)) => self
                .sessions
                .get(id_hash)
                .is_some_and(|s| &s.user == user && s.is_live(now)),
            Some(("token", id)) => self.tokens.get(&TokenId(id.to_string())).is_some_and(|t| {
                &t.user == user
                    && t.revoked_at.is_none()
                    && t.expires_at.is_none_or(|end| end > now)
            }),
            _ => false,
        }
    }

    /// Whether a working agent token of the account has the name of the agent token `new`.
    fn agent_name_taken(&self, new: &TokenRecord) -> bool {
        let key = agent_name_key(&new.name);
        new.agent.is_some()
            && self.tokens.values().any(|t| {
                t.agent.is_some()
                    && t.user == new.user
                    && t.revoked_at.is_none()
                    && t.expires_at.is_none_or(|end| end > new.created_at)
                    && agent_name_key(&t.name) == key
            })
    }

    /// Revokes the open server invitations `user` created and drops the organization invitations they sent.
    fn revoke_invitations_of(&mut self, user: &UserId, now: DateTime<Utc>) {
        for invitation in self.server_invitations.values_mut() {
            if &invitation.created_by == user && invitation.used_at.is_none() {
                invitation.revoked_at.get_or_insert(now);
            }
        }
        self.org_invitations.retain(|_, i| &i.invited_by != user);
    }

    fn owner_count(&self, org: &UserId) -> usize {
        self.org_roles
            .iter()
            .filter(|((o, _), r)| o == org && **r == OrgRole::Owner)
            .count()
    }

    /// Refuses an invitation made at `now` when members plus open invitations of both kinds reach `max_members`.
    fn check_free_seat(
        &self,
        org: &UserId,
        max_members: Option<u64>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let Some(limit) = max_members else {
            return Ok(());
        };
        let members = self.org_roles.keys().filter(|(o, _)| o == org).count() as u64;
        let invited = self
            .org_invitations
            .values()
            .filter(|i| &i.org == org && i.expires_at > now)
            .count() as u64;
        let org_id = self.accounts.get(org).map(|a| &a.id);
        let invited_to_server = self
            .server_invitations
            .values()
            .filter(|i| {
                matches!(&i.grant, Some(InvitationGrant::Organization { org: o, .. }) if o == org)
                    && i.org_id.as_ref() == org_id
                    && i.used_at.is_none()
                    && i.revoked_at.is_none()
                    && i.expires_at > now
            })
            .count() as u64;
        let pending = invited + invited_to_server;
        if members + pending >= limit {
            return Err(PynError::MemberLimitReached {
                org: org.to_string(),
                limit,
                pending,
            });
        }
        Ok(())
    }

    fn add_member(
        &mut self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<bool> {
        let key = (org.clone(), user.clone());
        if self.org_roles.contains_key(&key) {
            return Ok(false);
        }
        if let Some(limit) = max_members
            && self.org_roles.keys().filter(|(o, _)| o == org).count() as u64 >= limit
        {
            return Err(PynError::MemberLimitReached {
                org: org.to_string(),
                limit,
                pending: 0,
            });
        }
        if role == OrgRole::Owner {
            self.check_owned_cap(user, max_owned)?;
        }
        self.org_roles.insert(key, role);
        Ok(true)
    }

    fn check_owned_cap(&self, user: &UserId, max_owned: Option<u64>) -> Result<()> {
        let owned = self
            .org_roles
            .iter()
            .filter(|((_, u), r)| u == user && **r == OrgRole::Owner)
            .count() as u64;
        match max_owned {
            Some(limit) if owned >= limit => Err(PynError::OwnedOrgLimitReached {
                user: user.to_string(),
                limit,
            }),
            _ => Ok(()),
        }
    }
}

fn plain_account(id: AccountId, user: &UserId, now: DateTime<Utc>) -> AccountRecord {
    AccountRecord {
        id,
        user: user.clone(),
        kind: AccountKind::User,
        email: None,
        email_verified_at: None,
        signup: SignupStage::Complete,
        disabled_at: None,
        disabled_reason: None,
        is_admin: false,
        created_at: now,
        deleting_since: None,
        frozen_at: None,
        frozen_reason: None,
    }
}

#[derive(Default)]
pub struct MemoryAccessStore {
    state: Mutex<AccessState>,
    outbox: Outbox,
    /// The store whose agent locks end with their tokens, always locked after `state`.
    locks: Option<Arc<MemoryMetadataStore>>,
    /// Always locked last, after `state` and the outbox.
    watches: Arc<Mutex<WatchRegistry>>,
}

impl AccessState {
    fn ensure_live(&self, repo: &RepoId) -> Result<()> {
        match self.gone.contains(repo) {
            true => Err(PynError::RepoNotFound(repo.to_string())),
            false => Ok(()),
        }
    }
}

impl MemoryAccessStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `repo` deleted and keeps its roles, as a deletion between the read of a role and its removal looks.
    #[cfg(test)]
    pub(crate) fn mark_deleted(&self, repo: &RepoId) {
        self.state.locked().gone.insert(repo.clone());
    }

    /// Queues the events of account and organization changes in `hooks`, under the lock that makes the change.
    pub fn with_outbox(mut self, hooks: Arc<MemoryWebhookStore>) -> Self {
        self.outbox = Outbox(Some(hooks));
        self
    }

    /// Ends the locks of agent tokens in `meta` with the tokens, as stores of one database do.
    pub fn with_locks(mut self, meta: Arc<MemoryMetadataStore>) -> Self {
        self.locks = Some(meta);
        self
    }

    /// Stops the agent tokens `ended` picks and releases their live locks, queueing each event `agents` builds.
    fn stop_agents(
        &self,
        st: &AccessState,
        ended: impl Fn(&TokenRecord) -> bool,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<()> {
        let Some(meta) = &self.locks else {
            return Ok(());
        };
        let tokens = st.tokens.values().filter(|t| t.agent.is_some() && ended(t));
        let ids: HashSet<TokenId> = tokens.map(|t| t.id.clone()).collect();
        let account = |owner: &UserId| st.accounts.get(owner).map(|a| a.id.clone());
        meta.stop_agents(ids, now, &account, agents)
    }

    /// The agent tokens of an account that is enabled again work again; the locks they had stay released.
    fn resume_agents(&self, st: &AccessState, user: &UserId) {
        if let Some(meta) = &self.locks {
            let works = |t: &&TokenRecord| &t.user == user && t.revoked_at.is_none();
            let mut state = meta.state.locked();
            for token in st.tokens.values().filter(works) {
                state.stopped_agents.remove(&token.id);
            }
        }
    }
}

#[async_trait]
impl AccessStore for MemoryAccessStore {
    async fn set_watch(
        &self,
        repo: &RepoId,
        user: &UserId,
        level: WatchLevel,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let st = self.state.locked();
        st.ensure_live(repo)?;
        self.watches.locked().set(repo, user, level, now);
        Ok(())
    }

    async fn clear_watch(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let st = self.state.locked();
        st.ensure_live(repo)?;
        Ok(self.watches.locked().clear(repo, user))
    }

    async fn watch_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<WatchLevel>> {
        Ok(self.watches.locked().level(repo, user))
    }

    async fn watcher_count(&self, repo: &RepoId) -> Result<u64> {
        Ok(self.watches.locked().count(repo))
    }

    async fn watches_of(&self, user: &UserId) -> Result<Vec<(RepoId, WatchLevel, DateTime<Utc>)>> {
        Ok(self.watches.locked().of(user))
    }

    async fn notifications_of(
        &self,
        user: &UserId,
        after: i64,
        limit: u32,
    ) -> Result<Vec<Notification>> {
        Ok(self.watches.locked().notifications(user, after, limit))
    }

    async fn ensure_user(&self, user: &UserId, now: DateTime<Utc>) -> Result<()> {
        let mut st = self.state.locked();
        if !st.accounts.contains_key(user) {
            let id = AccountId::generate(AccountKind::User)?;
            st.accounts
                .insert(user.clone(), plain_account(id, user, now));
        }
        Ok(())
    }

    async fn profile(&self, user: &UserId) -> Result<Profile> {
        let st = self.state.locked();
        Ok(st.profiles.get(user).cloned().unwrap_or_default())
    }

    async fn save_profile(
        &self,
        user: &UserId,
        fields: &ProfileFields,
        visibility: Option<&ProfileVisibility>,
        _now: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        if !st.accounts.contains_key(user) {
            return Err(PynError::UserNotFound(user.to_string()));
        }
        let profile = st.profiles.entry(user.clone()).or_default();
        profile.fields = fields.clone();
        if let Some(v) = visibility {
            profile.visibility = *v;
        }
        Ok(())
    }

    async fn set_avatar(
        &self,
        user: &UserId,
        avatar: Option<&Avatar>,
        _now: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.profiles.entry(user.clone()).or_default().avatar = avatar.cloned();
        Ok(())
    }

    async fn org_profile(&self, org: &UserId) -> Result<OrgProfile> {
        let st = self.state.locked();
        Ok(st.org_profiles.get(org).cloned().unwrap_or_default())
    }

    async fn owner_profiles(
        &self,
        owners: &[UserId],
    ) -> Result<Vec<Option<(AccountRecord, OwnerProfile)>>> {
        let st = self.state.locked();
        Ok(owners
            .iter()
            .map(|o| {
                let account = st.accounts.get(o)?.clone();
                let profile = match account.kind {
                    AccountKind::User => {
                        OwnerProfile::User(st.profiles.get(o).cloned().unwrap_or_default())
                    }
                    AccountKind::Org => {
                        OwnerProfile::Org(st.org_profiles.get(o).cloned().unwrap_or_default())
                    }
                };
                Some((account, profile))
            })
            .collect())
    }

    async fn set_org_fields(
        &self,
        org: &UserId,
        fields: &OrgProfileFields,
        _now: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        let profile = st.org_profiles.entry(org.clone()).or_default();
        profile.description = fields.description.clone();
        profile.display_name = fields.display_name.clone();
        profile.url = fields.url.clone();
        Ok(())
    }

    async fn set_org_avatar(
        &self,
        org: &UserId,
        avatar: Option<&Avatar>,
        _now: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.org_profiles.entry(org.clone()).or_default().avatar = avatar.cloned();
        Ok(())
    }

    async fn queue_removal(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()> {
        let mut st = self.state.locked();
        st.removals.retain(|(q, _)| q.removal != *removal);
        let queued = QueuedRemoval {
            removal: removal.clone(),
            queued_at: now,
        };
        st.removals.push((queued, None));
        Ok(())
    }

    async fn pending_removals(&self, limit: usize) -> Result<Vec<QueuedRemoval>> {
        let mut entries = self.state.locked().removals.clone();
        entries.sort_by_key(|(q, attempted)| (*attempted, q.queued_at));
        Ok(entries.into_iter().take(limit).map(|(q, _)| q).collect())
    }

    async fn removal_attempted(&self, removal: &Removal, now: DateTime<Utc>) -> Result<()> {
        for (q, attempted) in &mut self.state.locked().removals {
            if q.removal == *removal {
                *attempted = Some(now);
            }
        }
        Ok(())
    }

    async fn removal_queued_at(&self, removal: &Removal) -> Result<Option<DateTime<Utc>>> {
        let st = self.state.locked();
        let found = st.removals.iter().find(|(q, _)| q.removal == *removal);
        Ok(found.map(|(q, _)| q.queued_at))
    }

    async fn account_avatar(&self, id: &crate::AccountId) -> Result<Option<ObjectId>> {
        let st = self.state.locked();
        let Some((user, account)) = st.accounts.iter().find(|(_, a)| a.id == *id) else {
            return Ok(None);
        };
        let avatar = match account.kind {
            AccountKind::Org => st.org_profiles.get(user).and_then(|p| p.avatar.as_ref()),
            AccountKind::User => st.profiles.get(user).and_then(|p| p.avatar.as_ref()),
        };
        Ok(avatar.map(|a| a.content))
    }

    async fn finish_removal(&self, removal: &Removal, queued_at: DateTime<Utc>) -> Result<()> {
        self.state
            .locked()
            .removals
            .retain(|(q, _)| q.removal != *removal || q.queued_at != queued_at);
        Ok(())
    }

    fn avatar_objects(
        &self,
    ) -> futures_util::stream::BoxStream<'_, Result<(crate::AccountId, ObjectId)>> {
        let st = self.state.locked();
        let avatars = (st.profiles.iter())
            .filter_map(|(u, p)| p.avatar.as_ref().map(|a| (u, a)))
            .chain((st.org_profiles.iter()).filter_map(|(u, p)| p.avatar.as_ref().map(|a| (u, a))));
        let out: Vec<_> = avatars
            .filter_map(|(user, a)| Some(Ok((st.accounts.get(user)?.id.clone(), a.content))))
            .collect();
        Box::pin(futures_util::stream::iter(out))
    }

    async fn search_people(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<UserId>> {
        let st = self.state.locked();
        let matches = |a: &AccountRecord| {
            let Some(q) = query else { return true };
            let shown = st
                .profiles
                .get(&a.user)
                .filter(|p| p.visibility.display_name);
            a.user.as_str().to_lowercase().contains(q)
                || shown
                    .and_then(|p| p.fields.display_name.as_deref())
                    .is_some_and(|n| n.to_lowercase().contains(q))
        };
        Ok(st
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::User && a.status() == AccountStatus::Active)
            .filter(|a| !st.deletions.contains_key(&a.user))
            .filter(|a| after.is_none_or(|x| a.user.as_str() > x.as_str()) && matches(a))
            .map(|a| a.user.clone())
            .take(limit)
            .collect())
    }

    async fn set_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        let key = (repo.clone(), user.clone());
        if let Some(build) = events {
            self.outbox.queue(
                &build(st.roles.get(&key).copied().map(MaybeKnown::Known))?
                    .into_iter()
                    .collect::<Vec<_>>(),
            )?;
        }
        st.roles.insert(key, role);
        Ok(())
    }

    async fn remove_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        expected: MaybeKnown<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        let key = (repo.clone(), user.clone());
        if st.roles.get(&key).copied().map(MaybeKnown::Known) != Some(expected) {
            return Ok(false);
        }
        if let Some(build) = events {
            self.outbox
                .queue(&build(Some(expected))?.into_iter().collect::<Vec<_>>())?;
        }
        st.roles.remove(&key);
        Ok(true)
    }

    async fn replace_role_with_events(
        &self,
        repo: &RepoId,
        user: &UserId,
        member_of: Option<&UserId>,
        expected: Option<MaybeKnown<Role>>,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<RoleReplace> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        if member_of.is_some_and(|org| !st.org_roles.contains_key(&(org.clone(), user.clone()))) {
            return Ok(RoleReplace::NotMember);
        }
        let key = (repo.clone(), user.clone());
        if st.roles.get(&key).copied().map(MaybeKnown::Known) != expected {
            return Ok(RoleReplace::Changed);
        }
        if let Some(build) = events {
            self.outbox
                .queue(&build(expected)?.into_iter().collect::<Vec<_>>())?;
        }
        st.roles.insert(key, role);
        Ok(RoleReplace::Done)
    }

    async fn role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        Ok(self
            .state
            .locked()
            .roles
            .get(&(repo.clone(), user.clone()))
            .copied())
    }

    async fn members(&self, repo: &RepoId) -> Result<Vec<(UserId, Role)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .roles
            .iter()
            .filter(|((r, _), _)| r == repo)
            .map(|((_, u), role)| (u.clone(), *role))
            .collect();
        out.sort();
        Ok(out)
    }

    async fn repos_of(&self, user: &UserId) -> Result<Vec<RepoId>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .roles
            .keys()
            .filter(|(_, u)| u == user)
            .map(|(r, _)| r.clone())
            .collect();
        out.sort();
        Ok(out)
    }

    async fn add_star(&self, repo: &RepoId, user: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        Ok(st.stars.insert((repo.clone(), user.clone()), now).is_none())
    }

    async fn remove_star(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        Ok(st.stars.remove(&(repo.clone(), user.clone())).is_some())
    }

    async fn has_star(&self, repo: &RepoId, user: &UserId) -> Result<bool> {
        let st = self.state.locked();
        Ok(st.stars.contains_key(&(repo.clone(), user.clone())))
    }

    async fn star_count(&self, repo: &RepoId) -> Result<u64> {
        let st = self.state.locked();
        Ok(st.stars.keys().filter(|(r, _)| r == repo).count() as u64)
    }

    async fn stars_of(&self, user: &UserId) -> Result<Vec<(RepoId, DateTime<Utc>)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .stars
            .iter()
            .filter(|((_, u), _)| u == user)
            .map(|((r, _), at)| (r.clone(), *at))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    async fn delete_repo_access(&self, repo: &RepoId) -> Result<()> {
        let mut st = self.state.locked();
        st.gone.insert(repo.clone());
        self.watches.locked().drop_repo(repo);
        st.stars.retain(|(r, _), _| r != repo);
        st.roles.retain(|(r, _), _| r != repo);
        st.team_roles.retain(|(r, _, _), _| r != repo);
        st.base_roles.remove(repo);
        st.definitions.remove(repo);
        st.invites.retain(|_, i| &i.repo != repo);
        Ok(())
    }

    async fn role_definitions(&self, repo: &RepoId) -> Result<RoleDefinitions> {
        let st = self.state.locked();
        Ok(st
            .definitions
            .get(repo)
            .cloned()
            .unwrap_or_else(RoleDefinitions::defaults))
    }

    async fn set_role_permissions_with_events(
        &self,
        repo: &RepoId,
        role: Role,
        expected: &BTreeSet<Permission>,
        permissions: BTreeSet<Permission>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        let definitions = st
            .definitions
            .entry(repo.clone())
            .or_insert_with(RoleDefinitions::defaults);
        if definitions.get(role) != expected {
            return Ok(false);
        }
        if let Some(build) = events {
            self.outbox
                .queue(&build(None)?.into_iter().collect::<Vec<_>>())?;
        }
        definitions.set(role, permissions);
        Ok(true)
    }

    async fn create_user_with_events(
        &self,
        user: &UserId,
        id: &AccountId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if st.accounts.contains_key(user) {
            return Ok(false);
        }
        self.outbox.queue(events)?;
        let record = plain_account(id.clone(), user, now);
        st.accounts.insert(user.clone(), record);
        Ok(true)
    }

    async fn user_exists(&self, user: &UserId) -> Result<bool> {
        Ok(self.state.locked().accounts.contains_key(user))
    }

    async fn create_org_with_events(
        &self,
        org: &UserId,
        id: &AccountId,
        owner: &UserId,
        now: DateTime<Utc>,
        max_owned: Option<u64>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if st.accounts.contains_key(org) {
            return Ok(false);
        }
        st.check_owned_cap(owner, max_owned)?;
        let owner_id = match st.accounts.contains_key(owner) {
            true => None,
            false => Some(AccountId::generate(AccountKind::User)?),
        };
        self.outbox.queue(events)?;
        if let Some(owner_id) = owner_id {
            st.accounts
                .insert(owner.clone(), plain_account(owner_id, owner, now));
        }
        let record = AccountRecord {
            kind: AccountKind::Org,
            ..plain_account(id.clone(), org, now)
        };
        st.accounts.insert(org.clone(), record);
        st.org_roles
            .insert((org.clone(), owner.clone()), OrgRole::Owner);
        Ok(true)
    }

    async fn org_role(&self, org: &UserId, user: &UserId) -> Result<Option<OrgRole>> {
        let st = self.state.locked();
        Ok(st.org_roles.get(&(org.clone(), user.clone())).copied())
    }

    async fn orgs_of(&self, user: &UserId) -> Result<Vec<(UserId, OrgRole)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .org_roles
            .iter()
            .filter(|((_, u), _)| u == user)
            .map(|((o, _), r)| (o.clone(), *r))
            .collect();
        out.sort();
        Ok(out)
    }

    async fn delete_org_with_events(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(org_id) = st
            .accounts
            .get(org)
            .filter(|a| a.kind == AccountKind::Org)
            .map(|a| a.id.clone())
        else {
            return Ok(false);
        };
        self.outbox.delete_hooks_of_org(&org_id);
        self.outbox.queue(events)?;
        st.accounts.remove(org);
        st.limits.remove(org);
        st.resource_members.remove(org);
        st.org_profiles.remove(org);
        st.org_roles.retain(|(o, _), _| o != org);
        st.org_invitations.retain(|(o, _), _| o != org);
        st.teams.retain(|(o, _), _| o != org);
        st.team_members.retain(|(o, _, _)| o != org);
        st.team_roles.retain(|(_, o, _), _| o != org);
        st.base_roles.retain(|_, (o, _)| o != org);
        st.member_creation.remove(org);
        st.org_settings.remove(org);
        st.creation_rules.retain(|(o, _, _), _| o != org);
        let owned = st.tokens.values_mut();
        for token in owned.filter(|t| &t.owner == org && &t.user != org) {
            token.revoked_at.get_or_insert(now);
        }
        st.two_factor.forget_org(org);
        Ok(true)
    }

    async fn mark_org_deleting(
        &self,
        org: &UserId,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Result<OrgDeleteMark> {
        let mut st = self.state.locked();
        let Some(account) = st
            .accounts
            .get_mut(org)
            .filter(|a| a.kind == AccountKind::Org)
        else {
            return Ok(OrgDeleteMark::NotFound);
        };
        if account.deleting_since.is_some_and(|s| s > stale_before) {
            return Ok(OrgDeleteMark::Held);
        }
        account.deleting_since = Some(now);
        Ok(OrgDeleteMark::Set)
    }

    async fn clear_org_deleting(&self, org: &UserId) -> Result<()> {
        let mut st = self.state.locked();
        if let Some(account) = st.accounts.get_mut(org) {
            account.deleting_since = None;
        }
        Ok(())
    }

    async fn list_orgs(
        &self,
        query: Option<&str>,
        after: Option<&UserId>,
        limit: usize,
    ) -> Result<Vec<(AccountRecord, u64)>> {
        let st = self.state.locked();
        Ok(st
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::Org)
            .filter(|a| after.is_none_or(|x| a.user.as_str() > x.as_str()))
            .filter(|a| query.is_none_or(|q| a.user.as_str().to_lowercase().contains(q)))
            .take(limit)
            .map(|a| {
                let members = st.org_roles.keys().filter(|(o, _)| *o == a.user).count();
                (a.clone(), members as u64)
            })
            .collect())
    }

    async fn org_members(&self, org: &UserId) -> Result<Vec<(UserId, OrgRole)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .org_roles
            .iter()
            .filter(|((o, _), _)| o == org)
            .map(|((_, u), r)| (u.clone(), *r))
            .collect();
        out.sort();
        Ok(out)
    }

    async fn add_org_member_capped(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<bool> {
        self.state
            .locked()
            .add_member(org, user, role, max_members, max_owned)
    }

    async fn join_org_of_id(
        &self,
        org: &UserId,
        org_id: &AccountId,
        user: &UserId,
        role: OrgRole,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<Option<bool>> {
        let mut st = self.state.locked();
        let same = st
            .accounts
            .get(org)
            .is_some_and(|a| a.kind == AccountKind::Org && &a.id == org_id);
        if !same {
            return Ok(None);
        }
        st.add_member(org, user, role, max_members, max_owned)
            .map(Some)
    }

    async fn create_org_invitation(
        &self,
        invitation: &OrgInvitation,
        max_members: Option<u64>,
    ) -> Result<InvitationCreate> {
        let mut st = self.state.locked();
        let key = (invitation.org.clone(), invitation.user.clone());
        if st.org_roles.contains_key(&key) {
            return Ok(InvitationCreate::AlreadyMember);
        }
        if st.org_invitations.contains_key(&key) {
            return Ok(InvitationCreate::AlreadyInvited);
        }
        st.check_free_seat(&invitation.org, max_members, invitation.created_at)?;
        st.org_invitations.insert(key, invitation.clone());
        Ok(InvitationCreate::Created)
    }

    async fn org_invitations(&self, org: &UserId) -> Result<Vec<OrgInvitation>> {
        let st = self.state.locked();
        Ok(st
            .org_invitations
            .values()
            .filter(|i| &i.org == org)
            .cloned()
            .collect())
    }

    async fn org_invitations_for(&self, user: &UserId) -> Result<Vec<OrgInvitation>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .org_invitations
            .values()
            .filter(|i| &i.user == user)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.org.cmp(&b.org));
        Ok(out)
    }

    async fn delete_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
    ) -> Result<Option<OrgInvitation>> {
        let mut st = self.state.locked();
        Ok(st.org_invitations.remove(&(org.clone(), user.clone())))
    }

    async fn take_expired_org_invitations(
        &self,
        org: Option<&UserId>,
        user: Option<&UserId>,
        now: DateTime<Utc>,
    ) -> Result<Vec<OrgInvitation>> {
        let mut st = self.state.locked();
        let keys: Vec<_> = st
            .org_invitations
            .iter()
            .filter(|(_, i)| {
                i.expires_at <= now
                    && org.is_none_or(|o| &i.org == o)
                    && user.is_none_or(|u| &i.user == u)
            })
            .map(|(k, _)| k.clone())
            .collect();
        Ok(keys
            .iter()
            .filter_map(|k| st.org_invitations.remove(k))
            .collect())
    }

    async fn accept_org_invitation(
        &self,
        org: &UserId,
        user: &UserId,
        now: DateTime<Utc>,
        max_members: Option<u64>,
        max_owned: Option<u64>,
    ) -> Result<InvitationAccept> {
        let mut st = self.state.locked();
        let key = (org.clone(), user.clone());
        let Some(invitation) = st.org_invitations.get(&key).cloned() else {
            return Ok(InvitationAccept::Missing);
        };
        if invitation.expires_at <= now || st.org_roles.contains_key(&key) {
            st.org_invitations.remove(&key);
            return Ok(InvitationAccept::Missing);
        }
        if let Some(limit) = max_members
            && st.org_roles.keys().filter(|(o, _)| o == org).count() as u64 >= limit
        {
            return Err(PynError::MemberLimitReached {
                org: org.to_string(),
                limit,
                pending: 0,
            });
        }
        if invitation.role == OrgRole::Owner {
            st.check_owned_cap(user, max_owned)?;
        }
        st.org_invitations.remove(&key);
        st.org_roles.insert(key, invitation.role);
        Ok(InvitationAccept::Joined(invitation.role))
    }

    async fn owner_limits(&self, owner: &UserId) -> Result<Limits> {
        let st = self.state.locked();
        Ok(st.limits.get(owner).copied().unwrap_or_default())
    }

    async fn update_owner_limits(&self, owner: &UserId, change: LimitsChange) -> Result<Limits> {
        let mut st = self.state.locked();
        let updated = change.apply(st.limits.get(owner).copied().unwrap_or_default());
        st.limits.insert(owner.clone(), updated);
        Ok(updated)
    }

    async fn update_owner_limits_with_events(
        &self,
        owner: &UserId,
        change: LimitsChange,
        event: LimitsEvent<'_>,
    ) -> Result<Limits> {
        let mut st = self.state.locked();
        let updated = change.apply(st.limits.get(owner).copied().unwrap_or_default());
        self.outbox.queue(&[event(&updated)?])?;
        st.limits.insert(owner.clone(), updated);
        Ok(updated)
    }

    async fn list_owner_limits(&self) -> Result<Vec<(UserId, Limits)>> {
        let st = self.state.locked();
        Ok(st
            .limits
            .iter()
            .filter(|(_, l)| !l.is_unset())
            .map(|(o, l)| (o.clone(), *l))
            .collect())
    }

    async fn set_org_role(
        &self,
        org: &UserId,
        user: &UserId,
        role: OrgRole,
        max_owned: Option<u64>,
    ) -> Result<OrgMemberChange> {
        let mut st = self.state.locked();
        let key = (org.clone(), user.clone());
        let Some(&old) = st.org_roles.get(&key) else {
            return Ok(OrgMemberChange::NotMember);
        };
        if old == OrgRole::Owner && role != OrgRole::Owner && st.owner_count(org) == 1 {
            return Ok(OrgMemberChange::LastOwner);
        }
        if role == OrgRole::Owner && old != OrgRole::Owner {
            st.check_owned_cap(user, max_owned)?;
        }
        st.org_roles.insert(key, role);
        Ok(OrgMemberChange::Done(old.into()))
    }

    async fn create_resource_owner(&self, record: &ResourceOwner) -> Result<bool> {
        let mut st = self.state.locked();
        if st.resource_owners.values().any(|r| r.name == record.name) {
            return Ok(false);
        }
        st.resource_owners.insert(record.id.clone(), record.clone());
        Ok(true)
    }

    async fn resource_owner(&self, name: &str) -> Result<Option<ResourceOwner>> {
        let st = self.state.locked();
        Ok(st
            .resource_owners
            .values()
            .find(|r| r.name == name)
            .cloned())
    }

    async fn list_resource_owners(&self) -> Result<Vec<ResourceOwner>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st.resource_owners.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    async fn resource_owner_of(&self, owner: &UserId) -> Result<Option<ResourceOwner>> {
        let st = self.state.locked();
        Ok(st
            .resource_members
            .get(owner)
            .and_then(|id| st.resource_owners.get(id))
            .cloned())
    }

    async fn resource_owner_members(&self, id: &str) -> Result<Vec<UserId>> {
        let st = self.state.locked();
        Ok(st
            .resource_members
            .iter()
            .filter(|(_, g)| g.as_str() == id)
            .map(|(u, _)| u.clone())
            .collect())
    }

    async fn set_resource_owner_limit(
        &self,
        id: &str,
        storage_bytes: Option<u64>,
    ) -> Result<Option<ResourceOwner>> {
        let mut st = self.state.locked();
        Ok(st.resource_owners.get_mut(id).map(|r| {
            r.storage_bytes = storage_bytes;
            r.clone()
        }))
    }

    async fn move_into_resource_owner(
        &self,
        owner: &UserId,
        id: &str,
    ) -> Result<ResourceOwnerMove> {
        let mut st = self.state.locked();
        if !st.resource_owners.contains_key(id) {
            return Ok(ResourceOwnerMove::NoResourceOwner);
        }
        let previous = st.resource_members.insert(owner.clone(), id.to_string());
        Ok(ResourceOwnerMove::Moved(
            previous.and_then(|p| st.resource_owners.get(&p).cloned()),
        ))
    }

    async fn leave_resource_owner(
        &self,
        owner: &UserId,
        id: &str,
    ) -> Result<Option<ResourceOwner>> {
        let mut st = self.state.locked();
        if st.resource_members.get(owner).map(String::as_str) != Some(id) {
            return Ok(None);
        }
        st.resource_members.remove(owner);
        Ok(st.resource_owners.get(id).cloned())
    }

    async fn delete_resource_owner(&self, id: &str) -> Result<ResourceOwnerDelete> {
        let mut st = self.state.locked();
        if !st.resource_owners.contains_key(id) {
            return Ok(ResourceOwnerDelete::NotFound);
        }
        if st.resource_members.values().any(|g| g == id) {
            return Ok(ResourceOwnerDelete::NotEmpty);
        }
        st.resource_owners.remove(id);
        Ok(ResourceOwnerDelete::Deleted)
    }

    async fn remove_org_member(
        &self,
        org: &UserId,
        user: &UserId,
        repos: &[RepoId],
    ) -> Result<OrgMemberChange> {
        let mut st = self.state.locked();
        let key = (org.clone(), user.clone());
        let Some(&old) = st.org_roles.get(&key) else {
            return Ok(OrgMemberChange::NotMember);
        };
        if old == OrgRole::Owner && st.owner_count(org) == 1 {
            return Ok(OrgMemberChange::LastOwner);
        }
        st.org_roles.remove(&key);
        st.team_members.retain(|(o, _, u)| !(o == org && u == user));
        st.creation_rules
            .retain(|(o, s, _), _| !(o == org && *s == CreationSubject::User(user.clone())));
        for repo in repos {
            st.roles.remove(&(repo.clone(), user.clone()));
        }
        Ok(OrgMemberChange::Done(old.into()))
    }

    async fn create_team(&self, team: TeamRecord) -> Result<bool> {
        let mut st = self.state.locked();
        let key = (team.org.clone(), team.slug.clone());
        if st.teams.contains_key(&key) {
            return Ok(false);
        }
        st.teams.insert(key, team);
        Ok(true)
    }

    async fn team(&self, org: &UserId, slug: &str) -> Result<Option<TeamRecord>> {
        let st = self.state.locked();
        Ok(st.teams.get(&(org.clone(), slug.to_string())).cloned())
    }

    async fn teams(&self, org: &UserId) -> Result<Vec<TeamRecord>> {
        let st = self.state.locked();
        Ok(st
            .teams
            .values()
            .filter(|t| &t.org == org)
            .cloned()
            .collect())
    }

    async fn update_team(&self, team: &TeamRecord) -> Result<bool> {
        let mut st = self.state.locked();
        match st.teams.get_mut(&(team.org.clone(), team.slug.clone())) {
            Some(existing) => {
                existing.name = team.name.clone();
                existing.description = team.description.clone();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn delete_team_with_events(
        &self,
        org: &UserId,
        slug: &str,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if st.teams.remove(&(org.clone(), slug.to_string())).is_none() {
            return Ok(false);
        }
        self.outbox.queue(events)?;
        st.team_members.retain(|(o, t, _)| !(o == org && t == slug));
        st.team_roles
            .retain(|(_, o, t), _| !(o == org && t == slug));
        st.creation_rules
            .retain(|(o, s, _), _| !(o == org && *s == CreationSubject::Team(slug.to_string())));
        Ok(true)
    }

    async fn team_members(&self, org: &UserId, slug: &str) -> Result<Vec<UserId>> {
        let st = self.state.locked();
        Ok(st
            .team_members
            .iter()
            .filter(|(o, t, _)| o == org && t == slug)
            .map(|(_, _, u)| u.clone())
            .collect())
    }

    async fn add_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool> {
        let mut st = self.state.locked();
        if !st.teams.contains_key(&(org.clone(), slug.to_string()))
            || !st.org_roles.contains_key(&(org.clone(), user.clone()))
        {
            return Err(PynError::Storage(format!(
                "{user} cannot join team {slug} of {org}"
            )));
        }
        Ok(st
            .team_members
            .insert((org.clone(), slug.to_string(), user.clone())))
    }

    async fn remove_team_member(&self, org: &UserId, slug: &str, user: &UserId) -> Result<bool> {
        let mut st = self.state.locked();
        Ok(st
            .team_members
            .remove(&(org.clone(), slug.to_string(), user.clone())))
    }

    async fn teams_of(&self, org: &UserId, user: &UserId) -> Result<Vec<String>> {
        let st = self.state.locked();
        Ok(st
            .team_members
            .iter()
            .filter(|(o, _, u)| o == org && u == user)
            .map(|(_, t, _)| t.clone())
            .collect())
    }

    async fn set_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        role: Role,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        if !st.teams.contains_key(&(org.clone(), slug.to_string())) {
            return Err(PynError::Storage(format!("no team {slug} in {org}")));
        }
        let key = (repo.clone(), org.clone(), slug.to_string());
        if let Some(build) = events {
            self.outbox.queue(
                &build(st.team_roles.get(&key).copied().map(MaybeKnown::Known))?
                    .into_iter()
                    .collect::<Vec<_>>(),
            )?;
        }
        Ok(st.team_roles.insert(key, role).map(MaybeKnown::Known))
    }

    async fn remove_team_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        slug: &str,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        let key = (repo.clone(), org.clone(), slug.to_string());
        if let (Some(build), Some(old)) = (events, st.team_roles.get(&key).copied()) {
            self.outbox
                .queue(&build(Some(old.into()))?.into_iter().collect::<Vec<_>>())?;
        }
        Ok(st.team_roles.remove(&key).map(MaybeKnown::Known))
    }

    async fn team_grants(&self, repo: &RepoId) -> Result<Vec<(String, Role)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .team_roles
            .iter()
            .filter(|((r, _, _), _)| r == repo)
            .map(|((_, _, t), role)| (t.clone(), *role))
            .collect();
        out.sort();
        Ok(out)
    }

    async fn team_repos(
        &self,
        org: &UserId,
        slug: &str,
    ) -> Result<Vec<(RepoId, MaybeKnown<Role>)>> {
        let st = self.state.locked();
        Ok(st
            .team_roles
            .iter()
            .filter(|((_, o, t), _)| o == org && t == slug)
            .map(|((r, _, _), role)| (r.clone(), (*role).into()))
            .collect())
    }

    async fn team_role_of(&self, repo: &RepoId, user: &UserId) -> Result<Option<Role>> {
        let st = self.state.locked();
        Ok(st
            .team_roles
            .iter()
            .filter(|((r, o, t), _)| {
                r == repo
                    && st
                        .team_members
                        .contains(&(o.clone(), t.clone(), user.clone()))
            })
            .map(|(_, role)| *role)
            .max())
    }

    async fn team_repos_of(&self, user: &UserId) -> Result<Vec<RepoId>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .team_roles
            .keys()
            .filter(|(_, o, t)| {
                st.team_members
                    .contains(&(o.clone(), t.clone(), user.clone()))
            })
            .map(|(r, _, _)| r.clone())
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn base_role(&self, repo: &RepoId) -> Result<Option<Role>> {
        let st = self.state.locked();
        Ok(st.base_roles.get(repo).map(|(_, role)| *role))
    }

    async fn set_base_role_with_events(
        &self,
        repo: &RepoId,
        org: &UserId,
        role: Option<Role>,
        events: Option<MembershipEvent<'_>>,
    ) -> Result<Option<MaybeKnown<Role>>> {
        let mut st = self.state.locked();
        st.ensure_live(repo)?;
        if let Some(build) = events {
            let before = st.base_roles.get(repo).map(|(_, r)| MaybeKnown::Known(*r));
            self.outbox
                .queue(&build(before)?.into_iter().collect::<Vec<_>>())?;
        }
        let old = match role {
            Some(role) => st.base_roles.insert(repo.clone(), (org.clone(), role)),
            None => st.base_roles.remove(repo),
        };
        Ok(old.map(|(_, role)| MaybeKnown::Known(role)))
    }

    async fn org_base_roles(&self, org: &UserId) -> Result<Vec<(RepoId, Role)>> {
        let st = self.state.locked();
        Ok(st
            .base_roles
            .iter()
            .filter(|(_, (o, _))| o == org)
            .map(|(r, (_, role))| (r.clone(), *role))
            .collect())
    }

    async fn org_settings(&self, org: &UserId) -> Result<OrgSettings> {
        let st = self.state.locked();
        Ok(st.org_settings.get(org).copied().unwrap_or_default())
    }

    async fn set_org_settings(
        &self,
        org: &UserId,
        change: OrgSettingsChange,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<(OrgSettings, OrgSettings)> {
        let mut st = self.state.locked();
        let old = st.org_settings.get(org).copied().unwrap_or_default();
        let settings = change.applied(old);
        if let Some(meta) = &self.locks {
            let account = |owner: &UserId| st.accounts.get(owner).map(|a| a.id.clone());
            meta.set_agents_blocked(org, !settings.agent_tokens, now, &account, agents)?;
        }
        st.org_settings.insert(org.clone(), settings);
        Ok((old, settings))
    }

    async fn orgs_blocking_agents(&self) -> Result<Vec<UserId>> {
        let st = self.state.locked();
        let mut orgs: Vec<UserId> = st
            .org_settings
            .iter()
            .filter(|(_, s)| !s.agent_tokens)
            .map(|(o, _)| o.clone())
            .collect();
        orgs.sort();
        Ok(orgs)
    }

    async fn repo_policy(&self, org: &UserId) -> Result<RepoPolicy> {
        let st = self.state.locked();
        let mut rules: Vec<_> = st
            .creation_rules
            .iter()
            .filter(|((o, _, _), _)| o == org)
            .map(|((_, subject, effect), scope)| CreationRule {
                subject: subject.clone(),
                effect: *effect,
                scope: *scope,
            })
            .collect();
        rules.sort_by_key(|r| (r.subject.kind().as_str(), r.subject.name(), r.effect));
        Ok(RepoPolicy {
            base: st
                .member_creation
                .get(org)
                .copied()
                .unwrap_or(MemberCreation::None),
            rules,
        })
    }

    async fn set_member_creation(
        &self,
        org: &UserId,
        base: MemberCreation,
    ) -> Result<MemberCreation> {
        let mut st = self.state.locked();
        Ok(st
            .member_creation
            .insert(org.clone(), base)
            .unwrap_or(MemberCreation::None))
    }

    async fn set_creation_rule(&self, org: &UserId, rule: &CreationRule) -> Result<bool> {
        let mut st = self.state.locked();
        let present = match &rule.subject {
            CreationSubject::Team(slug) => st.teams.contains_key(&(org.clone(), slug.clone())),
            CreationSubject::User(user) => st.org_roles.contains_key(&(org.clone(), user.clone())),
            CreationSubject::Role(_) => true,
        };
        if present {
            st.creation_rules
                .insert((org.clone(), rule.subject.clone(), rule.effect), rule.scope);
        }
        Ok(present)
    }

    async fn remove_creation_rule(
        &self,
        org: &UserId,
        subject: &CreationSubject,
        effect: CreationEffect,
    ) -> Result<Option<CreationScope>> {
        let mut st = self.state.locked();
        Ok(st
            .creation_rules
            .remove(&(org.clone(), subject.clone(), effect)))
    }

    async fn create_account_with_events(
        &self,
        new: NewAccount,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if st.accounts.contains_key(&new.user) {
            return Ok(false);
        }
        self.outbox.queue(events)?;
        st.passwords.insert(new.user.clone(), new.password_hash);
        let account = AccountRecord {
            email: new.email,
            signup: new.signup,
            ..plain_account(new.id, &new.user, new.created_at)
        };
        st.accounts.insert(new.user, account);
        Ok(true)
    }

    async fn account(&self, user: &UserId) -> Result<Option<AccountRecord>> {
        Ok(self.state.locked().accounts.get(user).cloned())
    }

    async fn verified_email_owner(&self, email: &str) -> Result<Option<UserId>> {
        Ok(self.state.locked().verified_address_owner(email))
    }

    async fn pending_by_email(&self, email: &str) -> Result<Vec<AccountRecord>> {
        let st = self.state.locked();
        Ok(st
            .accounts
            .values()
            .filter(|a| {
                a.signup == SignupStage::PendingVerification && a.email.as_deref() == Some(email)
            })
            .cloned()
            .collect())
    }

    async fn account_emails(&self, user: &UserId) -> Result<Vec<AccountEmail>> {
        Ok(self.state.locked().emails_of(user))
    }

    async fn add_email(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<EmailAdd> {
        Ok(self.state.locked().add_email(user, address, now))
    }

    async fn confirm_added_email(
        &self,
        user: &UserId,
        address: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self.state.locked().confirm_added_email(user, address, now))
    }

    async fn set_primary_email(&self, user: &UserId, address: &str) -> Result<PrimaryChange> {
        Ok(self.state.locked().set_primary_email(user, address))
    }

    async fn remove_email(
        &self,
        user: &UserId,
        address: &str,
        keep_verified: bool,
    ) -> Result<EmailRemove> {
        Ok(self
            .state
            .locked()
            .remove_email(user, address, keep_verified))
    }

    async fn commit_email(&self, user: &UserId) -> Result<Option<CommitEmailChoice>> {
        Ok(self.state.locked().commit_email(user))
    }

    async fn set_commit_email(
        &self,
        user: &UserId,
        address: Option<&str>,
    ) -> Result<CommitEmailChange> {
        Ok(self.state.locked().set_commit_email(user, address))
    }

    async fn preferences(&self, user: &UserId) -> Result<Option<Preferences>> {
        Ok(self.state.locked().preferences(user))
    }

    async fn update_preferences(
        &self,
        user: &UserId,
        update: &PreferencesUpdate,
    ) -> Result<Option<Preferences>> {
        Ok(self.state.locked().update_preferences(user, update))
    }

    async fn factors_of(&self, user: &UserId) -> Result<Vec<FactorRecord>> {
        Ok(self.state.locked().two_factor.factors_of(user))
    }

    async fn create_factor(&self, factor: FactorRecord) -> Result<()> {
        self.state.locked().two_factor.create_factor(factor);
        Ok(())
    }

    async fn confirm_factor(&self, user: &UserId, id: &str, now: DateTime<Utc>) -> Result<bool> {
        Ok(self.state.locked().two_factor.confirm_factor(user, id, now))
    }

    async fn remove_factor(&self, user: &UserId, id: &str) -> Result<FactorRemoval> {
        Ok(self.state.locked().two_factor.remove_factor(user, id))
    }

    async fn accept_factor_step(&self, user: &UserId, id: &str, step: i64) -> Result<bool> {
        Ok(self
            .state
            .locked()
            .two_factor
            .accept_factor_step(user, id, step))
    }

    async fn replace_recovery_codes(
        &self,
        user: &UserId,
        hashes: &[String],
        _now: DateTime<Utc>,
    ) -> Result<()> {
        self.state
            .locked()
            .two_factor
            .replace_recovery_codes(user, hashes);
        Ok(())
    }

    async fn use_recovery_code(
        &self,
        user: &UserId,
        hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self
            .state
            .locked()
            .two_factor
            .use_recovery_code(user, hash, now))
    }

    async fn unused_recovery_codes(&self, user: &UserId) -> Result<usize> {
        Ok(self.state.locked().two_factor.unused_recovery_codes(user))
    }

    async fn count_factor_attempt(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<(), DateTime<Utc>>> {
        Ok(self.state.locked().two_factor.count_attempt(user, now))
    }

    async fn clear_factor_attempts(&self, user: &UserId) -> Result<()> {
        self.state.locked().two_factor.clear_attempts(user);
        Ok(())
    }

    async fn mark_fresh(
        &self,
        credential: &str,
        user: &UserId,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.state
            .locked()
            .two_factor
            .mark_fresh(credential, user, until, now);
        Ok(())
    }

    async fn fresh_until(&self, credential: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self.state.locked().two_factor.fresh_until(credential))
    }

    async fn passkeys_of(&self, user: &UserId) -> Result<Vec<PasskeyRecord>> {
        Ok(self.state.locked().two_factor.passkeys_of(user))
    }

    async fn passkey_by_credential(&self, credential_id: &[u8]) -> Result<Option<PasskeyRecord>> {
        Ok(self
            .state
            .locked()
            .two_factor
            .passkey_by_credential(credential_id))
    }

    async fn create_passkey(&self, passkey: PasskeyRecord) -> Result<bool> {
        Ok(self.state.locked().two_factor.create_passkey(passkey))
    }

    async fn rename_passkey(&self, user: &UserId, id: &str, name: &str) -> Result<bool> {
        Ok(self
            .state
            .locked()
            .two_factor
            .rename_passkey(user, id, name))
    }

    async fn remove_passkey(&self, user: &UserId, id: &str) -> Result<FactorRemoval> {
        Ok(self.state.locked().two_factor.remove_passkey(user, id))
    }

    async fn record_passkey_use(
        &self,
        user: &UserId,
        id: &str,
        previous: u32,
        sign_count: u32,
        backup_state: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self.state.locked().two_factor.record_passkey_use(
            user,
            id,
            previous,
            sign_count,
            backup_state,
            now,
        ))
    }

    async fn put_challenge(&self, challenge: ChallengeRecord) -> Result<()> {
        self.state.locked().two_factor.put_challenge(challenge);
        Ok(())
    }

    async fn delete_expired_challenges(&self, now: DateTime<Utc>) -> Result<()> {
        self.state
            .locked()
            .two_factor
            .delete_expired_challenges(now);
        Ok(())
    }

    async fn take_challenge(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<ChallengeRecord>> {
        Ok(self.state.locked().two_factor.take_challenge(id, now))
    }

    async fn clear_two_factor(&self, user: &UserId) -> Result<usize> {
        Ok(self.state.locked().two_factor.forget(user))
    }

    async fn seal_plaintext(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<(u64, u64)> {
        let mut st = self.state.locked();
        let mut hooks = self.outbox.0.as_ref().map(|h| h.state.locked());
        let sealed = match &hooks {
            Some(h) => h
                .secrets
                .iter()
                .map(|row| (!row.encrypted).then(|| secret(row)).transpose())
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        let seeds = st.two_factor.seal_plaintext(seed)?;
        let mut secrets = 0;
        if let Some(h) = &mut hooks {
            for (row, new) in h.secrets.iter_mut().zip(sealed) {
                if let Some(new) = new {
                    row.seal_scheme = new.scheme();
                    (row.secret, row.encrypted, row.key_id) = new.into_parts();
                    secrets += 1;
                }
            }
        }
        Ok((seeds, secrets))
    }

    async fn count_plaintext(&self) -> Result<(u64, u64)> {
        let seeds = self.state.locked().two_factor.count_plaintext();
        let secrets = self.outbox.0.as_ref().map_or(0, |h| {
            let h = h.state.locked();
            h.secrets.iter().filter(|s| !s.encrypted).count() as u64
        });
        Ok((seeds, secrets))
    }

    async fn reseal_all(
        &self,
        seed: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
        secret: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<Option<NewSecret>> + Send + Sync),
    ) -> Result<(u64, u64)> {
        let mut st = self.state.locked();
        let mut hooks = self.outbox.0.as_ref().map(|h| h.state.locked());
        let sealed = match &hooks {
            Some(h) => h.secrets.iter().map(secret).collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        let seeds = st.two_factor.reseal(seed)?;
        let mut secrets = 0;
        if let Some(h) = &mut hooks {
            for (row, new) in h.secrets.iter_mut().zip(sealed) {
                if let Some(new) = new {
                    row.seal_scheme = new.scheme();
                    (row.secret, row.encrypted, row.key_id) = new.into_parts();
                    secrets += 1;
                }
            }
        }
        Ok((seeds, secrets))
    }

    async fn reseal_factor_seeds(
        &self,
        reseal: &(dyn for<'a> Fn(&'a FactorRecord) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64> {
        self.state.locked().two_factor.reseal(reseal)
    }

    async fn rename_account(
        &self,
        user: &UserId,
        new: &UserId,
        at: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<RenameOutcome> {
        let mut st = self.state.locked();
        let outcome = st.rename_account(user, new, at);
        if matches!(outcome, RenameOutcome::Renamed { .. }) {
            self.watches.locked().rename_user(user, new);
            self.outbox.rename_hook_creator(user, new);
            self.outbox.queue(events)?;
        }
        Ok(outcome)
    }

    async fn current_names(
        &self,
        authors: &[(UserId, DateTime<Utc>)],
    ) -> Result<Vec<Option<UserId>>> {
        Ok(self.state.locked().current_names(authors))
    }

    async fn complete_verification_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        now: DateTime<Utc>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(email) = st.accounts.get(user).and_then(|a| a.email.clone()) else {
            return Ok(false);
        };
        if st
            .verified_address_owner(&email)
            .is_some_and(|o| &o != user)
        {
            return Ok(false);
        }
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(false);
        };
        self.outbox.queue(events)?;
        account.email_verified_at = Some(now);
        account.signup = signup;
        Ok(true)
    }

    async fn set_signup_with_events(
        &self,
        user: &UserId,
        signup: SignupStage,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(false);
        };
        self.outbox.queue(events)?;
        account.signup = signup;
        Ok(true)
    }

    async fn set_disabled_with_events(
        &self,
        user: &UserId,
        disabled: Option<(DateTime<Utc>, Option<String>)>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(false);
        };
        if let Some((at, _)) = &disabled {
            self.outbox.disable_hooks_of(user, *at);
        }
        self.outbox.queue(events)?;
        let enabled = disabled.is_none();
        (account.disabled_at, account.disabled_reason) = match disabled {
            Some((at, reason)) => (Some(at), reason),
            None => (None, None),
        };
        if let Some(at) = account.disabled_at {
            st.revoke_invitations_of(user, at);
            self.stop_agents(&st, |t| &t.user == user, at, None)?;
        }
        if enabled {
            self.resume_agents(&st, user);
        }
        Ok(true)
    }

    async fn set_frozen_with_events(
        &self,
        owner: &UserId,
        frozen: Option<(DateTime<Utc>, String)>,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(account) = st.accounts.get_mut(owner) else {
            return Ok(false);
        };
        self.outbox.queue(events)?;
        (account.frozen_at, account.frozen_reason) = match frozen {
            Some((at, reason)) => (Some(at), Some(reason)),
            None => (None, None),
        };
        Ok(true)
    }

    async fn disable_account_with_events(
        &self,
        user: &UserId,
        at: DateTime<Utc>,
        reason: Option<String>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountDisable> {
        let mut st = self.state.locked();
        let Some(target) = st.accounts.get(user) else {
            return Ok(AccountDisable::NoAccount);
        };
        if target.is_admin && target.disabled_at.is_none() {
            let others = st.accounts.values().any(|a| {
                &a.user != user
                    && a.kind == AccountKind::User
                    && a.is_admin
                    && a.disabled_at.is_none()
            });
            if !others {
                return Ok(AccountDisable::LastAdmin);
            }
        }
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(AccountDisable::NoAccount);
        };
        self.outbox.disable_hooks_of(user, at);
        self.outbox.queue(events)?;
        (account.disabled_at, account.disabled_reason) = (Some(at), reason);
        st.revoke_invitations_of(user, at);
        self.stop_agents(&st, |t| &t.user == user, at, agents)?;
        Ok(AccountDisable::Disabled)
    }

    async fn set_admin(&self, user: &UserId, admin: bool) -> Result<()> {
        if let Some(account) = self.state.locked().accounts.get_mut(user) {
            account.is_admin = admin;
        }
        Ok(())
    }

    async fn active_admin_count(&self) -> Result<u64> {
        let st = self.state.locked();
        Ok(st
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::User && a.is_admin && a.disabled_at.is_none())
            .count() as u64)
    }

    async fn revoke_admin(&self, user: &UserId) -> Result<AdminRevoke> {
        let mut st = self.state.locked();
        if !st.accounts.get(user).is_some_and(|a| a.is_admin) {
            return Ok(AdminRevoke::NotAdmin);
        }
        let others = st.accounts.values().any(|a| {
            &a.user != user && a.kind == AccountKind::User && a.is_admin && a.disabled_at.is_none()
        });
        if !others {
            return Ok(AdminRevoke::LastAdmin);
        }
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(AdminRevoke::NotAdmin);
        };
        account.is_admin = false;
        Ok(AdminRevoke::Revoked)
    }

    async fn list_accounts(
        &self,
        status: Option<AccountStatus>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::User)
            .filter(|a| status.is_none_or(|s| a.status() == s))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.user.cmp(&b.user))
        });
        out.truncate(limit);
        Ok(out)
    }

    async fn delete_stale_pending(
        &self,
        now: DateTime<Utc>,
        created_before: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        st.verifications.retain(|_, v| v.expires_at > now);
        st.password_resets.retain(|_, v| v.expires_at > now);
        let live: BTreeSet<UserId> = st.verifications.values().map(|v| v.user.clone()).collect();
        st.accounts.retain(|u, a| {
            a.signup != SignupStage::PendingVerification
                || a.created_at >= created_before
                || a.disabled_at.is_some()
                || live.contains(u)
        });
        let AccessState {
            accounts,
            passwords,
            ..
        } = &mut *st;
        passwords.retain(|u, _| accounts.contains_key(u));
        Ok(())
    }

    async fn put_verification(&self, record: VerificationRecord) -> Result<()> {
        let mut st = self.state.locked();
        st.verifications
            .retain(|_, v| v.user != record.user || v.email != record.email);
        st.verifications.insert(record.token_hash.clone(), record);
        Ok(())
    }

    async fn take_verification(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        Ok(self.state.locked().verifications.remove(token_hash))
    }

    async fn put_password_reset(&self, record: VerificationRecord) -> Result<()> {
        let mut st = self.state.locked();
        st.password_resets.retain(|_, v| v.user != record.user);
        st.password_resets.insert(record.token_hash.clone(), record);
        Ok(())
    }

    async fn take_password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        Ok(self.state.locked().password_resets.remove(token_hash))
    }

    async fn password_reset(&self, token_hash: &str) -> Result<Option<VerificationRecord>> {
        Ok(self.state.locked().password_resets.get(token_hash).cloned())
    }

    async fn complete_password_reset(
        &self,
        token_hash: &str,
        password_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(record) = st.password_resets.remove(token_hash) else {
            return Ok(false);
        };
        let user = record.user;
        st.passwords.insert(user.clone(), password_hash.to_string());
        st.password_change.remove(&user);
        for token in st.tokens.values_mut() {
            if token.sign_in && token.user == user {
                token.revoked_at.get_or_insert(now);
            }
        }
        st.sessions.retain(|_, s| s.user != user);
        Ok(true)
    }

    async fn delete_sessions_of(&self, user: &UserId) -> Result<()> {
        self.state.locked().sessions.retain(|_, s| &s.user != user);
        Ok(())
    }

    async fn delete_other_sessions(&self, user: &UserId, keep_id_hash: &str) -> Result<()> {
        self.state
            .locked()
            .sessions
            .retain(|id, s| &s.user != user || id == keep_id_hash);
        Ok(())
    }

    async fn create_external_account_with_events(
        &self,
        new: NewExternalAccount,
        events: &[EventDraft],
    ) -> Result<ExternalCreate> {
        let mut st = self.state.locked();
        if st.accounts.contains_key(&new.user) {
            return Ok(ExternalCreate::NameTaken);
        }
        if st
            .identities
            .iter()
            .any(|i| i.issuer == new.identity.issuer && i.subject == new.identity.subject)
        {
            return Ok(ExternalCreate::IdentityTaken);
        }
        if let Some(email) = &new.email
            && st
                .accounts
                .values()
                .any(|a| a.email_verified_at.is_some() && a.email.as_ref() == Some(email))
        {
            return Ok(ExternalCreate::EmailTaken);
        }
        self.outbox.queue(events)?;
        let verified_at = new.email.is_some().then_some(new.identity.created_at);
        let account = AccountRecord {
            email: new.email,
            email_verified_at: verified_at,
            ..plain_account(new.id, &new.user, new.identity.created_at)
        };
        st.accounts.insert(new.user, account);
        st.identities.push(new.identity);
        Ok(ExternalCreate::Created)
    }

    async fn find_external_identity(
        &self,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<ExternalIdentity>> {
        let st = self.state.locked();
        Ok(st
            .identities
            .iter()
            .find(|i| i.issuer == issuer && i.subject == subject)
            .cloned())
    }

    async fn link_external_identity(
        &self,
        identity: ExternalIdentity,
        started_by: Option<&str>,
    ) -> Result<IdentityLink> {
        let mut st = self.state.locked();
        let (user, now) = (&identity.user, identity.created_at);
        let live = started_by.is_none_or(|key| st.credential_live(key, user, now));
        if !live {
            return Ok(IdentityLink::CredentialEnded);
        }
        if st
            .identities
            .iter()
            .any(|i| i.issuer == identity.issuer && i.subject == identity.subject)
        {
            return Ok(IdentityLink::Taken);
        }
        st.identities.push(identity);
        Ok(IdentityLink::Linked)
    }

    async fn list_external_identities(&self, user: &UserId) -> Result<Vec<ExternalIdentity>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .identities
            .iter()
            .filter(|i| &i.user == user)
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(out)
    }

    async fn unlink_external_identity(&self, user: &UserId, id: &str) -> Result<IdentityUnlink> {
        let mut st = self.state.locked();
        let Some(pos) = st
            .identities
            .iter()
            .position(|i| i.id == id && &i.user == user)
        else {
            return Ok(IdentityUnlink::NotFound);
        };
        let links = st.identities.iter().filter(|i| &i.user == user).count();
        if links == 1 && !st.passwords.contains_key(user) {
            return Ok(IdentityUnlink::LastCredential);
        }
        st.identities.remove(pos);
        Ok(IdentityUnlink::Removed)
    }

    async fn touch_external_identity(
        &self,
        id: &str,
        email: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        if let Some(identity) = st.identities.iter_mut().find(|i| i.id == id) {
            identity.last_sign_in_at = Some(now);
            if let Some(email) = email {
                identity.email = Some(email.to_string());
            }
        }
        Ok(())
    }

    async fn put_oidc_flow(&self, flow: OidcFlow) -> Result<()> {
        self.state
            .locked()
            .oidc_flows
            .insert(flow.state_hash.clone(), flow);
        Ok(())
    }

    async fn take_oidc_flow(&self, state_hash: &str) -> Result<Option<OidcFlow>> {
        Ok(self.state.locked().oidc_flows.remove(state_hash))
    }

    async fn delete_expired_oidc_flows(&self, now: DateTime<Utc>) -> Result<()> {
        self.state
            .locked()
            .oidc_flows
            .retain(|_, f| f.expires_at > now);
        Ok(())
    }

    async fn account_deletion(&self, user: &UserId) -> Result<Option<AccountDeletion>> {
        Ok(self.state.locked().deletions.get(user).cloned())
    }

    async fn schedule_account_deletion_with_events(
        &self,
        deletion: AccountDeletion,
        disable: bool,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<DeletionSchedule> {
        let mut st = self.state.locked();
        let Some(target) = st.accounts.get(&deletion.user) else {
            return Ok(DeletionSchedule::NoAccount);
        };
        if disable && target.is_admin && target.disabled_at.is_none() {
            let others = st.accounts.values().any(|a| {
                a.user != deletion.user
                    && a.kind == AccountKind::User
                    && a.is_admin
                    && a.disabled_at.is_none()
            });
            if !others {
                return Ok(DeletionSchedule::LastAdmin);
            }
        }
        let Some(account) = st.accounts.get_mut(&deletion.user) else {
            return Ok(DeletionSchedule::NoAccount);
        };
        if disable {
            self.outbox
                .disable_hooks_of(&deletion.user, deletion.scheduled_at);
        }
        self.outbox.queue(events)?;
        if disable {
            account.disabled_at = Some(deletion.scheduled_at);
            account.disabled_reason = Some("account deletion requested".into());
        }
        if disable {
            st.revoke_invitations_of(&deletion.user, deletion.scheduled_at);
        }
        if disable
            || st
                .accounts
                .get(&deletion.user)
                .is_some_and(|a| a.disabled_at.is_some())
        {
            let at = deletion.scheduled_at;
            self.stop_agents(&st, |t| t.user == deletion.user, at, agents)?;
        }
        st.deletions.insert(deletion.user.clone(), deletion);
        Ok(DeletionSchedule::Scheduled)
    }

    async fn restore_account_with_events(
        &self,
        user: &UserId,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if !st.deletions.contains_key(user) {
            return Ok(false);
        }
        let Some(account) = st.accounts.get_mut(user) else {
            return Ok(false);
        };
        self.outbox.queue(events)?;
        (account.disabled_at, account.disabled_reason) = (None, None);
        st.deletions.remove(user);
        self.resume_agents(&st, user);
        Ok(true)
    }

    async fn clear_account_deletion(&self, user: &UserId) -> Result<bool> {
        Ok(self.state.locked().deletions.remove(user).is_some())
    }

    async fn deletions_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<AccountDeletion>> {
        let st = self.state.locked();
        let mut due: Vec<_> = st
            .deletions
            .values()
            .filter(|d| d.purge_at <= now)
            .cloned()
            .collect();
        due.sort_by(|a, b| {
            a.purge_at
                .cmp(&b.purge_at)
                .then_with(|| a.user.cmp(&b.user))
        });
        due.truncate(limit);
        Ok(due)
    }

    async fn disabled_accounts_before(
        &self,
        cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<AccountRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::User && !st.deletions.contains_key(&a.user))
            .filter(|a| a.disabled_at.is_some_and(|at| at <= cutoff))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.disabled_at
                .cmp(&b.disabled_at)
                .then_with(|| a.user.cmp(&b.user))
        });
        out.truncate(limit);
        Ok(out)
    }

    async fn purge_account_with_events(
        &self,
        user: &UserId,
        now: DateTime<Utc>,
        reserved_until: DateTime<Utc>,
        events: &[EventDraft],
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<AccountPurge> {
        let mut st = self.state.locked();
        let Some(account) = st
            .accounts
            .get(user)
            .filter(|a| a.kind == AccountKind::User)
        else {
            return Ok(AccountPurge::NoAccount);
        };
        if account.disabled_at.is_none() {
            return Ok(AccountPurge::NotDisabled);
        }
        self.outbox.queue(events)?;
        self.stop_agents(&st, |t| &t.user == user, now, agents)?;
        self.watches.locked().drop_user(user);
        st.forget_addresses(user);
        let Some(record) = st.accounts.remove(user) else {
            return Ok(AccountPurge::NoAccount);
        };
        st.passwords.remove(user);
        st.password_change.remove(user);
        st.verifications.retain(|_, v| &v.user != user);
        st.password_resets.retain(|_, v| &v.user != user);
        st.revoke_invitations_of(user, now);
        st.invites.retain(|_, i| &i.created_by != user);
        st.ssh_keys.retain(|k| &k.user != user);
        st.roles.retain(|(_, u), _| u != user);
        st.stars.retain(|(_, u), _| u != user);
        st.org_roles.retain(|(_, u), _| u != user);
        st.org_invitations.retain(|(_, u), _| u != user);
        st.team_members.retain(|(_, _, u)| u != user);
        st.creation_rules
            .retain(|(_, s, _), _| *s != CreationSubject::User(user.clone()));
        st.tokens.retain(|_, t| &t.user != user);
        st.sessions.retain(|_, s| &s.user != user);
        st.two_factor.forget_account(user);
        st.identities.retain(|i| &i.user != user);
        st.oidc_flows
            .retain(|_, f| f.link_user.as_ref() != Some(user));
        st.limits.remove(user);
        st.resource_members.remove(user);
        st.deletions.remove(user);
        st.preferences.remove(&record.id);
        let name = user.as_str().to_lowercase();
        st.name_reservations.insert(
            name.clone(),
            NameReservation {
                name,
                reserved_at: now,
                until: Some(reserved_until),
            },
        );
        Ok(AccountPurge::Purged(record))
    }

    async fn name_reservation(&self, name: &str) -> Result<Option<NameReservation>> {
        let st = self.state.locked();
        Ok(st.name_reservations.get(&name.to_lowercase()).cloned())
    }

    async fn expired_name_reservations(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<NameReservation>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .name_reservations
            .values()
            .filter(|r| r.until.is_some_and(|until| until <= now))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.until.cmp(&b.until).then_with(|| a.name.cmp(&b.name)));
        out.truncate(limit);
        Ok(out)
    }

    async fn make_name_reservation_permanent(&self, name: &str) -> Result<bool> {
        let mut st = self.state.locked();
        match st.name_reservations.get_mut(&name.to_lowercase()) {
            Some(r) => {
                r.until = None;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn release_name_reservation(&self, name: &str) -> Result<bool> {
        let mut st = self.state.locked();
        Ok(st.name_reservations.remove(&name.to_lowercase()).is_some())
    }

    async fn server_settings(&self) -> Result<Option<ServerSettings>> {
        Ok(self.state.locked().settings.clone())
    }

    async fn complete_setup_with_events(
        &self,
        admin: NewAccount,
        settings: ServerSettings,
        events: &[EventDraft],
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if st.settings.is_some() {
            return Ok(false);
        }
        if st.accounts.contains_key(&admin.user) {
            return Err(PynError::UserExists(admin.user));
        }
        self.outbox.queue(events)?;
        st.passwords.insert(admin.user.clone(), admin.password_hash);
        let account = AccountRecord {
            email: admin.email,
            signup: admin.signup,
            is_admin: true,
            ..plain_account(admin.id, &admin.user, admin.created_at)
        };
        st.accounts.insert(admin.user, account);
        st.settings = Some(settings);
        Ok(true)
    }

    async fn set_access_mode(&self, mode: AccessMode) -> Result<Option<AccessMode>> {
        let mut st = self.state.locked();
        Ok(st
            .settings
            .as_mut()
            .map(|s| std::mem::replace(&mut s.access_mode, mode)))
    }

    async fn set_registration_mode(
        &self,
        mode: RegistrationMode,
    ) -> Result<Option<Option<RegistrationMode>>> {
        let mut st = self.state.locked();
        Ok(st.settings.as_mut().map(|s| s.registration.replace(mode)))
    }

    async fn set_server_two_factor(&self, policy: Option<TwoFactorPolicy>) -> Result<bool> {
        let mut st = self.state.locked();
        Ok(st
            .settings
            .as_mut()
            .map(|s| s.two_factor = policy)
            .is_some())
    }

    async fn org_two_factor(&self, org: &UserId) -> Result<Option<TwoFactorPolicy>> {
        Ok(self.state.locked().two_factor.org_policy(org))
    }

    async fn set_org_two_factor(
        &self,
        org: &UserId,
        policy: Option<TwoFactorPolicy>,
    ) -> Result<Option<TwoFactorPolicy>> {
        let mut st = self.state.locked();
        Ok(st.two_factor.set_org_policy(org, policy))
    }

    async fn member_two_factor(&self, user: &UserId) -> Result<Vec<(UserId, TwoFactorPolicy)>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .org_roles
            .keys()
            .filter(|(_, u)| u == user)
            .filter_map(|(o, _)| st.two_factor.org_policy(o).map(|p| (o.clone(), p)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    async fn add_notice(&self, notice: NoticeRecord) -> Result<()> {
        self.state.locked().two_factor.add_notice(notice);
        Ok(())
    }

    async fn notices_of(&self, user: &UserId) -> Result<Vec<NoticeRecord>> {
        Ok(self.state.locked().two_factor.notices_of(user))
    }

    async fn dismiss_notice(&self, user: &UserId, id: &str) -> Result<bool> {
        Ok(self.state.locked().two_factor.dismiss_notice(user, id))
    }

    async fn set_password_hash(&self, user: &UserId, hash: &str) -> Result<()> {
        let mut st = self.state.locked();
        st.passwords.insert(user.clone(), hash.to_string());
        st.password_resets.retain(|_, v| &v.user != user);
        Ok(())
    }

    async fn replace_password_hash(
        &self,
        user: &UserId,
        expected: &str,
        new: &str,
    ) -> Result<bool> {
        match self.state.locked().passwords.get_mut(user) {
            Some(stored) if stored.as_str() == expected => {
                *stored = new.to_string();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn password_hash(&self, user: &UserId) -> Result<Option<String>> {
        Ok(self.state.locked().passwords.get(user).cloned())
    }

    async fn create_invite(&self, invite: InviteRecord, cap: Option<u64>) -> Result<bool> {
        let mut st = self.state.locked();
        st.ensure_live(&invite.repo)?;
        let held = st
            .invites
            .values()
            .filter(|i| i.created_by == invite.created_by)
            .filter(|i| {
                i.used_at.is_some() || (i.revoked_at.is_none() && i.expires_at > invite.created_at)
            })
            .count();
        if cap.is_some_and(|cap| u64::try_from(held).unwrap_or(u64::MAX) >= cap) {
            return Ok(false);
        }
        st.invites.insert(invite.id.clone(), invite);
        Ok(true)
    }

    async fn get_invite(&self, id: &InviteId) -> Result<Option<InviteRecord>> {
        Ok(self.state.locked().invites.get(id).cloned())
    }

    async fn list_invites(&self, repo: &RepoId) -> Result<Vec<InviteRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .invites
            .values()
            .filter(|i| &i.repo == repo)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn revoke_invite(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(invite) = st.invites.get_mut(id) else {
            return Ok(false);
        };
        invite.revoked_at.get_or_insert(now);
        Ok(true)
    }

    async fn use_invite(&self, id: &InviteId, user: &UserId, now: DateTime<Utc>) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(invite) = st.invites.get_mut(id) else {
            return Ok(false);
        };
        if invite.used_at.is_some() || invite.revoked_at.is_some() || invite.expires_at <= now {
            return Ok(false);
        }
        invite.used_at = Some(now);
        invite.used_by = Some(user.clone());
        Ok(true)
    }

    async fn create_server_invitation(
        &self,
        invitation: ServerInvitation,
        max_members: Option<u64>,
    ) -> Result<()> {
        let mut st = self.state.locked();
        if let Some(InvitationGrant::Organization { org, .. }) = &invitation.grant {
            st.check_free_seat(org, max_members, invitation.created_at)?;
        }
        st.server_invitations
            .insert(invitation.id.clone(), invitation);
        Ok(())
    }

    async fn get_server_invitation(&self, id: &InviteId) -> Result<Option<ServerInvitation>> {
        Ok(self.state.locked().server_invitations.get(id).cloned())
    }

    async fn list_server_invitations(&self) -> Result<Vec<ServerInvitation>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st.server_invitations.values().cloned().collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn revoke_server_invitation(&self, id: &InviteId, now: DateTime<Utc>) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(invitation) = st.server_invitations.get_mut(id) else {
            return Ok(false);
        };
        invitation.revoked_at.get_or_insert(now);
        Ok(true)
    }

    async fn use_server_invitation(
        &self,
        id: &InviteId,
        user: &UserId,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(invitation) = st.server_invitations.get_mut(id) else {
            return Ok(false);
        };
        if invitation.used_at.is_some()
            || invitation.revoked_at.is_some()
            || invitation.expires_at <= now
        {
            return Ok(false);
        }
        invitation.used_at = Some(now);
        invitation.used_by = Some(user.clone());
        Ok(true)
    }

    async fn create_announcement(&self, new: NewAnnouncement) -> Result<Announcement> {
        let mut st = self.state.locked();
        st.last_announcement += 1;
        let announcement = Announcement {
            id: st.last_announcement,
            title: new.title,
            body: new.body,
            link: new.link,
            created_by: new.created_by,
            created_at: new.created_at,
            expires_at: new.expires_at,
        };
        st.announcements
            .insert(announcement.id, announcement.clone());
        Ok(announcement)
    }

    async fn list_announcements(
        &self,
        before: Option<i64>,
        limit: usize,
        live_at: Option<DateTime<Utc>>,
    ) -> Result<Vec<Announcement>> {
        let st = self.state.locked();
        Ok(st
            .announcements
            .range(..before.unwrap_or(i64::MAX))
            .rev()
            .map(|(_, a)| a)
            .filter(|a| live_at.is_none_or(|now| !a.is_expired(now)))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn announcement(&self, id: i64) -> Result<Option<Announcement>> {
        Ok(self.state.locked().announcements.get(&id).cloned())
    }

    async fn update_announcement(
        &self,
        id: i64,
        edit: &AnnouncementEdit,
    ) -> Result<Option<Announcement>> {
        let mut st = self.state.locked();
        let Some(a) = st.announcements.get_mut(&id) else {
            return Ok(None);
        };
        if let Some(title) = &edit.title {
            a.title.clone_from(title);
        }
        if let Some(body) = &edit.body {
            a.body.clone_from(body);
        }
        if let Some(link) = &edit.link {
            a.link.clone_from(link);
        }
        if let Some(expires_at) = edit.expires_at {
            a.expires_at = expires_at;
        }
        Ok(Some(a.clone()))
    }

    async fn delete_announcement(&self, id: i64) -> Result<Option<Announcement>> {
        Ok(self.state.locked().announcements.remove(&id))
    }

    async fn set_password_change_required(&self, user: &UserId, required: bool) -> Result<()> {
        let mut st = self.state.locked();
        if required {
            st.password_change.insert(user.clone());
        } else {
            st.password_change.remove(user);
        }
        Ok(())
    }

    async fn password_change_required(&self, user: &UserId) -> Result<bool> {
        Ok(self.state.locked().password_change.contains(user))
    }

    async fn add_ssh_key(&self, key: SshKeyRecord) -> Result<bool> {
        let mut st = self.state.locked();
        if st.ssh_keys.iter().any(|k| k.fingerprint == key.fingerprint) {
            return Ok(false);
        }
        st.ssh_keys.push(key);
        Ok(true)
    }

    async fn create_session(&self, session: SessionRecord) -> Result<()> {
        self.state
            .locked()
            .sessions
            .insert(session.id_hash.clone(), session);
        Ok(())
    }

    async fn get_session(&self, id_hash: &str) -> Result<Option<SessionRecord>> {
        Ok(self.state.locked().sessions.get(id_hash).cloned())
    }

    async fn delete_session(&self, id_hash: &str) -> Result<bool> {
        Ok(self.state.locked().sessions.remove(id_hash).is_some())
    }

    async fn delete_expired_sessions(&self, now: DateTime<Utc>) -> Result<()> {
        self.state.locked().sessions.retain(|_, s| s.is_live(now));
        Ok(())
    }

    async fn sessions_of(&self, user: &UserId) -> Result<Vec<SessionRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .sessions
            .values()
            .filter(|s| &s.user == user)
            .cloned()
            .collect();
        out.sort_by(|a, b| (b.created_at, &b.id_hash).cmp(&(a.created_at, &a.id_hash)));
        Ok(out)
    }

    async fn touch_session(&self, id_hash: &str, now: DateTime<Utc>) -> Result<()> {
        if let Some(s) = self.state.locked().sessions.get_mut(id_hash)
            && last_use_is_stale(Some(s.last_used_at), now)
        {
            s.last_used_at = now;
        }
        Ok(())
    }

    async fn list_ssh_keys(&self, user: &UserId) -> Result<Vec<SshKeyRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .ssh_keys
            .iter()
            .filter(|k| &k.user == user)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn delete_ssh_key(&self, user: &UserId, id: &str) -> Result<bool> {
        let mut st = self.state.locked();
        let before = st.ssh_keys.len();
        st.ssh_keys.retain(|k| !(&k.user == user && k.id == id));
        Ok(st.ssh_keys.len() < before)
    }

    async fn find_ssh_key(&self, fingerprint: &str) -> Result<Option<SshKeyRecord>> {
        Ok(self
            .state
            .locked()
            .ssh_keys
            .iter()
            .find(|k| k.fingerprint == fingerprint)
            .cloned())
    }

    async fn touch_ssh_key(&self, fingerprint: &str, now: DateTime<Utc>) -> Result<()> {
        if let Some(k) = self
            .state
            .locked()
            .ssh_keys
            .iter_mut()
            .find(|k| k.fingerprint == fingerprint)
        {
            k.last_used_at = Some(now);
        }
        Ok(())
    }

    async fn create_token(&self, token: TokenRecord) -> Result<()> {
        let mut st = self.state.locked();
        if st.agent_name_taken(&token) {
            return Err(PynError::AgentTokenExists(token.name));
        }
        st.tokens.insert(token.id.clone(), token);
        Ok(())
    }

    async fn get_token(&self, id: &TokenId) -> Result<Option<TokenRecord>> {
        Ok(self.state.locked().tokens.get(id).cloned())
    }

    async fn list_tokens(&self, user: &UserId) -> Result<Vec<TokenRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .tokens
            .values()
            .filter(|t| &t.user == user)
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn revoke_token_with_events(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        if !st.tokens.contains_key(id) {
            return Ok(false);
        }
        self.stop_agents(&st, |t| &t.id == id, now, agents)?;
        if let Some(token) = st.tokens.get_mut(id) {
            token.revoked_at.get_or_insert(now);
        }
        Ok(true)
    }

    async fn create_token_from(
        &self,
        token: TokenRecord,
        started_by: &str,
    ) -> Result<CredentialInsert> {
        let mut st = self.state.locked();
        if !st.credential_live(started_by, &token.user, token.created_at) {
            return Ok(CredentialInsert::CreatorEnded);
        }
        if st.agent_name_taken(&token) {
            return Ok(CredentialInsert::NameTaken);
        }
        st.tokens.insert(token.id.clone(), token);
        Ok(CredentialInsert::Created)
    }

    async fn create_service_credential_from(
        &self,
        record: ServiceCredentialRecord,
        started_by: &str,
    ) -> Result<CredentialInsert> {
        let mut st = self.state.locked();
        if !st.credential_live(started_by, &record.created_by, record.created_at) {
            return Ok(CredentialInsert::CreatorEnded);
        }
        if st
            .service_credentials
            .values()
            .any(|c| c.name == record.name)
        {
            return Ok(CredentialInsert::NameTaken);
        }
        st.service_credentials.insert(record.id.clone(), record);
        Ok(CredentialInsert::Created)
    }

    async fn revoke_all_with_events(
        &self,
        revoke: &RevokeAll,
        agents: Option<AgentReleaseBuilder<'_>>,
    ) -> Result<Revoked> {
        let mut state = self.state.locked();
        let now = revoke.now;
        if revoke.include_tokens {
            self.stop_agents(&state, |_| true, now, agents)?;
        }
        let mut done = Revoked {
            web_sessions: state.sessions.len() as u64,
            verification_links: state.verifications.len() as u64,
            ..Revoked::default()
        };
        state.sessions.clear();
        state.verifications.clear();
        state.password_resets.clear();
        state.oidc_flows.clear();
        for token in state.tokens.values_mut() {
            if token.revoked_at.is_none() && (token.sign_in || revoke.include_tokens) {
                token.revoked_at = Some(now);
                match (token.sign_in, token.agent.is_some()) {
                    (true, _) => done.sign_in_tokens += 1,
                    (false, false) => done.tokens += 1,
                    (false, true) => {}
                }
            }
        }
        if revoke.include_tokens {
            for c in state.service_credentials.values_mut() {
                if c.revoked_at.is_none() {
                    c.revoked_at = Some(now);
                    done.service_credentials += 1;
                }
            }
        }
        for i in state.invites.values_mut() {
            if i.used_at.is_none() && i.revoked_at.is_none() {
                i.revoked_at = Some(now);
                done.invitations += 1;
            }
        }
        for i in state.server_invitations.values_mut() {
            if i.used_at.is_none() && i.revoked_at.is_none() {
                i.revoked_at = Some(now);
                done.invitations += 1;
            }
        }
        done.invitations += state.org_invitations.len() as u64;
        state.org_invitations.clear();
        let users: Vec<UserId> = state
            .accounts
            .values()
            .filter(|a| a.kind == AccountKind::User)
            .map(|a| a.user.clone())
            .collect();
        state.two_factor.end_all(users, revoke)?;
        state.device_generation = Some(revoke.device_generation.clone());
        Ok(done)
    }

    async fn device_generation(&self) -> Result<Option<String>> {
        Ok(self.state.locked().device_generation.clone())
    }

    async fn revoke_sign_in_tokens(&self, user: &UserId, now: DateTime<Utc>) -> Result<()> {
        for token in self.state.locked().tokens.values_mut() {
            if token.sign_in && &token.user == user {
                token.revoked_at.get_or_insert(now);
            }
        }
        Ok(())
    }

    async fn touch_token(&self, id: &TokenId, now: DateTime<Utc>) -> Result<()> {
        if let Some(token) = self.state.locked().tokens.get_mut(id)
            && last_use_is_stale(token.last_used_at, now)
        {
            token.last_used_at = Some(now);
        }
        Ok(())
    }

    async fn create_service_credential(&self, record: ServiceCredentialRecord) -> Result<bool> {
        let mut st = self.state.locked();
        if st
            .service_credentials
            .values()
            .any(|c| c.name == record.name)
        {
            return Ok(false);
        }
        st.service_credentials.insert(record.id.clone(), record);
        Ok(true)
    }

    async fn get_service_credential(
        &self,
        id: &TokenId,
    ) -> Result<Option<ServiceCredentialRecord>> {
        Ok(self.state.locked().service_credentials.get(id).cloned())
    }

    async fn list_service_credentials(&self) -> Result<Vec<ServiceCredentialRecord>> {
        let mut out: Vec<_> = self
            .state
            .locked()
            .service_credentials
            .values()
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn revoke_service_credential(&self, name: &str, now: DateTime<Utc>) -> Result<bool> {
        let mut st = self.state.locked();
        let Some(c) = st.service_credentials.values_mut().find(|c| c.name == name) else {
            return Ok(false);
        };
        c.revoked_at.get_or_insert(now);
        Ok(true)
    }

    async fn touch_service_credential(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        from: Option<&str>,
    ) -> Result<()> {
        if let Some(c) = self.state.locked().service_credentials.get_mut(id)
            && (last_use_is_stale(c.last_used_at, now) || c.last_used_from.as_deref() != from)
        {
            c.last_used_at = Some(now);
            c.last_used_from = from.map(str::to_string);
        }
        Ok(())
    }

    async fn account_by_id(&self, id: &AccountId) -> Result<Option<AccountRecord>> {
        Ok(self
            .state
            .locked()
            .accounts
            .values()
            .find(|a| &a.id == id)
            .cloned())
    }

    async fn create_access_session(&self, record: AccessSessionRecord) -> Result<()> {
        self.state.locked().access_sessions.push(record);
        Ok(())
    }

    async fn get_access_session(&self, id: &TokenId) -> Result<Option<AccessSessionRecord>> {
        Ok(self
            .state
            .locked()
            .access_sessions
            .iter()
            .find(|s| &s.id == id)
            .cloned())
    }

    async fn list_access_sessions(
        &self,
        account: Option<&AccountId>,
        limit: usize,
    ) -> Result<Vec<AccessSessionRecord>> {
        let st = self.state.locked();
        let mut out: Vec<_> = st
            .access_sessions
            .iter()
            .filter(|s| account.is_none_or(|a| &s.account_id == a))
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        out.truncate(limit);
        Ok(out)
    }

    async fn end_access_session(
        &self,
        id: &TokenId,
        now: DateTime<Utc>,
        end: AccessSessionEnd,
    ) -> Result<bool> {
        let mut st = self.state.locked();
        match st
            .access_sessions
            .iter_mut()
            .find(|s| &s.id == id && s.ended_at.is_none())
        {
            Some(s) => {
                s.ended_at = Some(now);
                s.end = Some(end);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn open_access_sessions(&self) -> Result<Vec<AccessSessionRecord>> {
        let state = self.state.locked();
        let open = state
            .access_sessions
            .iter()
            .filter(|r| r.ended_at.is_none());
        Ok(open.cloned().collect())
    }

    async fn expire_access_sessions(&self, now: DateTime<Utc>) -> Result<Vec<AccessSessionRecord>> {
        let mut st = self.state.locked();
        let mut expired = Vec::new();
        for s in st
            .access_sessions
            .iter_mut()
            .filter(|s| s.ended_at.is_none() && s.expires_at <= now)
        {
            s.ended_at = Some(s.expires_at);
            s.end = Some(AccessSessionEnd::Expired);
            expired.push(s.clone());
        }
        expired.sort_by(|a, b| {
            a.expires_at
                .cmp(&b.expires_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(expired)
    }

    async fn note_access_session_reach(
        &self,
        id: &TokenId,
        reach: AccessSessionReach,
        max_routes: usize,
    ) -> Result<ReachNote> {
        let mut st = self.state.locked();
        let same = |r: &AccessSessionReach, k: &AccessSessionReach| {
            (&r.method, &r.route, &r.target, r.refused)
                == (&k.method, &k.route, &k.target, k.refused)
        };
        if let Some((_, row)) = st
            .access_reach
            .iter_mut()
            .find(|(i, r)| i == id && same(r, &reach))
        {
            row.count += 1;
            row.last_at = reach.last_at;
            return Ok(ReachNote::Again);
        }
        let itemised = st
            .access_reach
            .iter()
            .filter(|(i, r)| {
                i == id && !(r.method == OVERFLOW_ROUTE.0 && r.route == OVERFLOW_ROUTE.1)
            })
            .count();
        if itemised < max_routes {
            st.access_reach.push((id.clone(), reach));
            return Ok(ReachNote::First);
        }
        let overflow = AccessSessionReach {
            method: OVERFLOW_ROUTE.0.into(),
            route: OVERFLOW_ROUTE.1.into(),
            target: String::new(),
            refused: false,
            ..reach
        };
        if let Some((_, row)) = st
            .access_reach
            .iter_mut()
            .find(|(i, r)| i == id && same(r, &overflow))
        {
            row.count += 1;
            row.last_at = overflow.last_at;
            return Ok(ReachNote::Again);
        }
        st.access_reach.push((id.clone(), overflow));
        Ok(ReachNote::Overflowed)
    }

    async fn access_session_reach(&self, id: &TokenId) -> Result<Vec<AccessSessionReach>> {
        Ok(self
            .state
            .locked()
            .access_reach
            .iter()
            .filter(|(i, _)| i == id)
            .map(|(_, r)| r.clone())
            .collect())
    }
}

#[derive(Default)]
pub struct MemoryAuditStore {
    events: Mutex<Vec<(String, AuditEvent)>>,
    ids: IdSequence,
}

impl MemoryAuditStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rewrites a stored event in place, the way an attacker with database access would.
    #[cfg(feature = "test-support")]
    #[allow(
        clippy::expect_used,
        reason = "test support behind a feature, never in a runtime build"
    )]
    pub fn tamper(&self, id: i64, f: impl FnOnce(&mut AuditEvent)) {
        let mut events = self.events.locked();
        let (_, e) = events
            .iter_mut()
            .find(|(_, e)| e.id == id)
            .expect("event to tamper with");
        f(e);
    }

    /// Drops an event, as if deleted from the table.
    #[cfg(feature = "test-support")]
    pub fn remove(&self, id: i64) {
        self.events.locked().retain(|(_, e)| e.id != id);
    }
}

#[async_trait]
impl AuditStore for MemoryAuditStore {
    fn inner(&self) -> Option<&dyn AuditStore> {
        None
    }

    async fn record(&self, scope: &AuditScope, event: NewAuditEvent) -> Result<()> {
        let mut events = self.events.locked();
        let id = self.ids.next();
        let key = scope.key();
        let previous = events
            .iter()
            .rev()
            .find(|(k, _)| *k == key)
            .map(|(_, e)| e.hash.clone());
        let hash = event.hash(scope, previous.as_deref());
        let hash_version = Some(event.hash_version());
        let ids = crate::correlation::current();
        events.push((
            key,
            AuditEvent {
                id,
                at: event.at,
                actor: event.actor,
                acting_admin: event.acting_admin,
                action: event.action.into(),
                path: event.path,
                detail: event.detail,
                times: event.times,
                previous,
                hash,
                hash_version,
                request_id: ids.as_ref().and_then(|c| c.request_id.clone()),
                operation_id: ids.map(|c| c.operation_id),
            },
        ));
        Ok(())
    }

    async fn actor_appears(&self, actor: &UserId) -> Result<bool> {
        let wanted = actor.as_str().to_lowercase();
        let events = self.events.locked();
        Ok(events
            .iter()
            .any(|(_, e)| e.actor.as_str().to_lowercase() == wanted))
    }

    async fn list(&self, scope: &AuditScope, query: &AuditQuery) -> Result<Vec<AuditEvent>> {
        Ok(self
            .list_across(std::slice::from_ref(scope), query)
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .collect())
    }

    async fn list_across(
        &self,
        scopes: &[AuditScope],
        query: &AuditQuery,
    ) -> Result<Vec<(AuditScope, AuditEvent)>> {
        let keys: HashSet<String> = scopes.iter().map(AuditScope::key).collect();
        let events = self.events.locked();
        Ok(events
            .iter()
            .rev()
            .filter(|(r, e)| {
                keys.contains(r)
                    && query.before.is_none_or(|b| e.id < b)
                    && query
                        .path
                        .as_ref()
                        .is_none_or(|p| e.path.as_ref() == Some(p))
                    && query.actor.as_ref().is_none_or(|a| &e.actor == a)
                    && query.action.is_none_or(|a| e.action == a)
                    && query
                        .request_id
                        .as_ref()
                        .is_none_or(|id| e.request_id.as_ref() == Some(id))
                    && query
                        .operation_id
                        .as_ref()
                        .is_none_or(|id| e.operation_id.as_ref() == Some(id))
                    && (query.actions.is_empty() || query.actions.iter().any(|a| e.action == *a))
            })
            .map(|(r, e)| (AuditScope::from_key(r), e.clone()))
            .take(query.limit)
            .collect())
    }
}

#[derive(Default)]
pub struct MemoryRateLimitStore {
    windows: Mutex<HashMap<String, RateState>>,
}

impl MemoryRateLimitStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl RateLimitStore for MemoryRateLimitStore {
    async fn hit(&self, key: &str, window: Duration, now: DateTime<Utc>) -> Result<RateState> {
        let mut windows = self.windows.locked();
        let live = windows.get(key).filter(|s| s.resets_at > now);
        let state = RateState {
            count: live.map_or(0, |s| s.count) + 1,
            resets_at: live.map_or(now + window, |s| s.resets_at),
        };
        windows.insert(key.to_string(), state);
        Ok(state)
    }

    async fn state(&self, key: &str, now: DateTime<Utc>) -> Result<Option<RateState>> {
        let windows = self.windows.locked();
        Ok(windows.get(key).filter(|s| s.resets_at > now).copied())
    }

    async fn refund(&self, key: &str, now: DateTime<Utc>) -> Result<()> {
        let mut windows = self.windows.locked();
        match windows.get_mut(key) {
            Some(s) if s.resets_at > now && s.count > 1 => s.count -= 1,
            Some(s) if s.resets_at > now => {
                windows.remove(key);
            }
            _ => {}
        }
        Ok(())
    }

    async fn reset(&self, key: &str) -> Result<()> {
        self.windows.locked().remove(key);
        Ok(())
    }

    async fn sweep(&self, now: DateTime<Utc>) -> Result<()> {
        self.windows.locked().retain(|_, s| s.resets_at > now);
        Ok(())
    }
}

#[derive(Default)]
struct WebhookState {
    next_subscription: i64,
    next_secret: i64,
    next_event: i64,
    limit_events: HashMap<(UserId, String), DateTime<Utc>>,
    subscriptions: BTreeMap<i64, Subscription>,
    secrets: Vec<WebhookSecret>,
    events: BTreeMap<i64, OutboxEvent>,
    event_repos: HashMap<i64, String>,
    deliveries: Vec<Delivery>,
}

impl WebhookState {
    fn append_event(
        &mut self,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
        repo_id: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<OutboxEvent> {
        let event = OutboxEvent {
            id: self.next_event + 1,
            event_type: event_type.to_string(),
            payload: payload.to_string(),
            created_at: now,
        };
        let repository_event = is_repository_event(event_type);
        let targets: Vec<i64> = self
            .subscriptions
            .values()
            .filter(|sub| {
                sub.wants(event_type)
                    && match &sub.scope {
                        WebhookScope::Server => !repository_event,
                        WebhookScope::Organization(id) => {
                            !repository_event && owner_id == Some(id.as_str())
                        }
                        WebhookScope::Repository(id) => {
                            repository_event && repo_id == Some(id.as_str())
                        }
                    }
            })
            .map(|sub| sub.id)
            .collect();
        for subscription_id in targets {
            let delivery = Self::delivery(subscription_id, event.id, now)?;
            self.deliveries.push(delivery);
        }
        self.next_event = event.id;
        self.events.insert(event.id, event.clone());
        Ok(event)
    }

    fn delivery(subscription_id: i64, event_id: i64, now: DateTime<Utc>) -> Result<Delivery> {
        Ok(Delivery {
            id: crate::webhook::event_id()?,
            subscription_id,
            event_id,
            attempt_count: 0,
            next_attempt_at: now,
            claimed_until: None,
            status: DeliveryStatus::Pending,
            last_status_code: None,
            last_error: None,
            created_at: now,
            delivered_at: None,
            failed_at: None,
        })
    }
}

/// In-memory webhook store; the passed `now` is its clock.
#[derive(Default)]
pub struct MemoryWebhookStore {
    state: Mutex<WebhookState>,
    watches: Option<Arc<Mutex<WatchRegistry>>>,
}

impl MemoryWebhookStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues the events of a repository for the watchers `access` holds, as it appends them.
    pub fn with_watchers(mut self, access: &MemoryAccessStore) -> Self {
        self.watches = Some(access.watches.clone());
        self
    }

    fn disable_created_by(&self, user: &UserId, at: DateTime<Utc>) {
        let mut st = self.state.locked();
        for s in st.subscriptions.values_mut() {
            if &s.created_by == user && s.enabled && s.scope == WebhookScope::Server {
                (s.enabled, s.updated_at) = (false, at);
            }
        }
    }

    fn delete_of_repo(&self, repo: &RepoId) {
        let mut st = self.state.locked();
        let gone: Vec<i64> = st
            .subscriptions
            .values()
            .filter(|s| s.scope.repo_id() == Some(repo))
            .map(|s| s.id)
            .collect();
        st.subscriptions.retain(|id, _| !gone.contains(id));
        st.secrets.retain(|x| !gone.contains(&x.subscription_id));
        st.deliveries.retain(|d| !gone.contains(&d.subscription_id));
    }

    fn delete_of_org(&self, org: &AccountId) {
        let mut st = self.state.locked();
        let gone: Vec<i64> = st
            .subscriptions
            .values()
            .filter(|s| s.scope.org_id() == Some(org))
            .map(|s| s.id)
            .collect();
        st.subscriptions.retain(|id, _| !gone.contains(id));
        st.secrets.retain(|x| !gone.contains(&x.subscription_id));
        st.deliveries.retain(|d| !gone.contains(&d.subscription_id));
    }

    fn rename_creator(&self, old: &UserId, new: &UserId) {
        for s in self.state.locked().subscriptions.values_mut() {
            if &s.created_by == old {
                s.created_by = new.clone();
            }
        }
    }

    fn queue(&self, events: &[EventDraft]) -> Result<()> {
        let mut st = self.state.locked();
        for e in events {
            let event = st.append_event(
                &e.event_type,
                &e.payload,
                e.at,
                e.repo_id.as_deref(),
                e.owner_id.as_deref(),
            )?;
            if let Some(repo) = &e.repo_id {
                st.event_repos.insert(event.id, repo.clone());
                if let Some(watches) = &self.watches {
                    watches
                        .locked()
                        .fan_out(&RepoId::new(repo.as_str()), &event);
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl WebhookStore for MemoryWebhookStore {
    async fn create_subscription(
        &self,
        new: NewSubscription,
        now: DateTime<Utc>,
    ) -> Result<Subscription> {
        self.create_capped_subscription(new, &[], now).await
    }

    async fn create_capped_subscription(
        &self,
        new: NewSubscription,
        caps: &[SubscriptionCap],
        now: DateTime<Utc>,
    ) -> Result<Subscription> {
        let mut s = self.state.locked();
        for cap in caps {
            let held = s.subscriptions.values().filter(|sub| match &cap.counted {
                Counted::Scope => sub.scope == new.scope,
                Counted::Repositories(repos) => {
                    sub.scope.repo_id().is_some_and(|r| repos.contains(r))
                }
            });
            if held.count() as u64 >= cap.limit {
                return Err(PynError::WebhookLimitReached {
                    what: cap.what.clone(),
                    limit: cap.limit,
                });
            }
        }
        s.next_subscription += 1;
        let sub = Subscription {
            id: s.next_subscription,
            scope: new.scope,
            name: new.name,
            url: new.url,
            event_types: new.event_types,
            enabled: new.enabled,
            created_at: now,
            updated_at: now,
            created_by: new.created_by,
        };
        s.subscriptions.insert(sub.id, sub.clone());
        Ok(sub)
    }

    async fn get_subscription(&self, id: i64) -> Result<Option<Subscription>> {
        Ok(self.state.locked().subscriptions.get(&id).cloned())
    }

    async fn list_subscriptions(&self, scope: &WebhookScope) -> Result<Vec<Subscription>> {
        Ok(self
            .state
            .locked()
            .subscriptions
            .values()
            .filter(|s| &s.scope == scope)
            .cloned()
            .collect())
    }

    async fn count_subscriptions(&self, scope: &WebhookScope) -> Result<u64> {
        let s = self.state.locked();
        Ok(s.subscriptions
            .values()
            .filter(|s| &s.scope == scope)
            .count() as u64)
    }

    async fn count_subscriptions_in(&self, repos: &[RepoId]) -> Result<u64> {
        let s = self.state.locked();
        Ok(s.subscriptions
            .values()
            .filter(|sub| matches!(&sub.scope, WebhookScope::Repository(id) if repos.contains(id)))
            .count() as u64)
    }

    async fn update_subscription(
        &self,
        id: i64,
        update: SubscriptionUpdate,
        now: DateTime<Utc>,
    ) -> Result<Option<Subscription>> {
        let mut s = self.state.locked();
        let Some(sub) = s.subscriptions.get_mut(&id) else {
            return Ok(None);
        };
        if let Some(v) = update.name {
            sub.name = v;
        }
        if let Some(v) = update.url {
            sub.url = v;
        }
        if let Some(v) = update.event_types {
            sub.event_types = v;
        }
        if let Some(v) = update.enabled {
            sub.enabled = v;
        }
        sub.updated_at = now;
        Ok(Some(sub.clone()))
    }

    async fn delete_subscription(&self, id: i64) -> Result<bool> {
        let mut s = self.state.locked();
        s.secrets.retain(|x| x.subscription_id != id);
        s.deliveries.retain(|d| d.subscription_id != id);
        Ok(s.subscriptions.remove(&id).is_some())
    }

    async fn add_secret(
        &self,
        subscription_id: i64,
        secret: NewSecret,
        now: DateTime<Utc>,
    ) -> Result<Option<WebhookSecret>> {
        let mut s = self.state.locked();
        if !s.subscriptions.contains_key(&subscription_id) {
            return Ok(None);
        }
        let active = s
            .secrets
            .iter()
            .filter(|x| x.subscription_id == subscription_id && x.retired_at.is_none())
            .count();
        if active >= MAX_ACTIVE_SECRETS {
            return Err(PynError::InvalidRequest(format!(
                "a webhook has at most {MAX_ACTIVE_SECRETS} active secrets; retire one first"
            )));
        }
        s.next_secret += 1;
        let seal_scheme = secret.scheme();
        let (secret, encrypted, key_id) = secret.into_parts();
        let row = WebhookSecret {
            id: s.next_secret,
            subscription_id,
            secret,
            encrypted,
            key_id,
            seal_scheme,
            created_at: now,
            retired_at: None,
        };
        s.secrets.push(row.clone());
        Ok(Some(row))
    }

    async fn retire_secret(
        &self,
        subscription_id: i64,
        secret_id: i64,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut s = self.state.locked();
        let found = s.secrets.iter_mut().find(|x| {
            x.id == secret_id && x.subscription_id == subscription_id && x.retired_at.is_none()
        });
        Ok(match found {
            Some(x) => {
                x.retired_at = Some(now);
                true
            }
            None => false,
        })
    }

    async fn list_active_secrets(&self, subscription_id: i64) -> Result<Vec<WebhookSecret>> {
        let s = self.state.locked();
        Ok(s.secrets
            .iter()
            .filter(|x| x.subscription_id == subscription_id && x.retired_at.is_none())
            .cloned()
            .collect())
    }

    async fn reseal_secrets(
        &self,
        reseal: &(dyn for<'a> Fn(&'a WebhookSecret) -> Result<NewSecret> + Send + Sync),
    ) -> Result<u64> {
        let mut guard = self.state.locked();
        let s = &mut *guard;
        let sealed = s
            .secrets
            .iter()
            .map(reseal)
            .collect::<Result<Vec<NewSecret>>>()?;
        let count = sealed.len() as u64;
        for (row, new) in s.secrets.iter_mut().zip(sealed) {
            row.seal_scheme = new.scheme();
            (row.secret, row.encrypted, row.key_id) = new.into_parts();
        }
        Ok(count)
    }

    async fn append_event(
        &self,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<OutboxEvent> {
        let mut s = self.state.locked();
        s.append_event(event_type, payload, now, None, None)
    }

    async fn append_direct_event(
        &self,
        subscription_id: i64,
        event_type: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<(OutboxEvent, Delivery)>> {
        let mut s = self.state.locked();
        if !s.subscriptions.contains_key(&subscription_id) {
            return Ok(None);
        }
        let event = OutboxEvent {
            id: s.next_event + 1,
            event_type: event_type.to_string(),
            payload: payload.to_string(),
            created_at: now,
        };
        let delivery = WebhookState::delivery(subscription_id, event.id, now)?;
        s.next_event = event.id;
        s.events.insert(event.id, event.clone());
        s.deliveries.push(delivery.clone());
        Ok(Some((event, delivery)))
    }

    async fn lock_events_after(
        &self,
        repo_id: &str,
        after: i64,
        limit: u32,
    ) -> Result<Vec<OutboxEvent>> {
        let s = self.state.locked();
        Ok(s.events
            .range(after + 1..)
            .map(|(_, e)| e)
            .filter(|e| {
                e.event_type.starts_with("lock.")
                    && s.event_repos.get(&e.id).is_some_and(|r| r == repo_id)
            })
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn lock_events_head(&self) -> Result<i64> {
        let s = self.state.locked();
        Ok(s.events
            .values()
            .rev()
            .find(|e| e.event_type.starts_with("lock."))
            .map_or(0, |e| e.id))
    }

    async fn append_limit_reached(
        &self,
        owner: &UserId,
        owner_id: &AccountId,
        limit: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<OutboxEvent>> {
        let mut s = self.state.locked();
        let key = (owner.clone(), limit.to_string());
        if s.limit_events
            .get(&key)
            .is_some_and(|last| now < *last + Duration::hours(1))
        {
            return Ok(None);
        }
        let event = s.append_event(
            "owner.limit_reached",
            payload,
            now,
            None,
            Some(owner_id.as_str()),
        )?;
        s.limit_events.insert(key, now);
        Ok(Some(event))
    }

    async fn claim_due(
        &self,
        limit: u32,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Result<Vec<DueDelivery>> {
        let mut s = self.state.locked();
        let s = &mut *s;
        let mut due: Vec<(&mut Delivery, &OutboxEvent, &Subscription)> = s
            .deliveries
            .iter_mut()
            .filter(|d| {
                d.status == DeliveryStatus::Pending
                    && d.next_attempt_at <= now
                    && d.claimed_until.is_none_or(|c| c <= now)
            })
            .filter_map(|d| {
                let event = s.events.get(&d.event_id)?;
                let sub = s.subscriptions.get(&d.subscription_id)?;
                sub.enabled.then_some((d, event, sub))
            })
            .collect();
        due.sort_by_key(|(d, _, _)| (d.next_attempt_at, d.event_id));
        due.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let mut out = Vec::new();
        for (d, event, subscription) in due {
            d.claimed_until = Some(now + lease);
            out.push(DueDelivery {
                delivery: d.clone(),
                event: event.clone(),
                subscription: subscription.clone(),
            });
        }
        Ok(out)
    }

    async fn delivery_backlog(&self) -> Result<u64> {
        let s = self.state.locked();
        let pending = s.deliveries.iter().filter(|d| {
            d.status == DeliveryStatus::Pending
                && s.subscriptions
                    .get(&d.subscription_id)
                    .is_some_and(|sub| sub.enabled)
        });
        Ok(pending.count() as u64)
    }

    async fn mark_delivered(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        now: DateTime<Utc>,
    ) -> Result<Option<Delivery>> {
        let mut s = self.state.locked();
        let Some(d) = s.deliveries.iter_mut().find(|d| d.id == delivery_id) else {
            return Ok(None);
        };
        if d.status == DeliveryStatus::Pending {
            d.attempt_count += 1;
            d.status = DeliveryStatus::Delivered;
            d.last_status_code = status_code;
            d.last_error = None;
            d.claimed_until = None;
            d.delivered_at = Some(now);
        }
        Ok(Some(d.clone()))
    }

    async fn record_failure(
        &self,
        delivery_id: &str,
        status_code: Option<i32>,
        error: &str,
        now: DateTime<Utc>,
        jitter: &dyn Jitter,
    ) -> Result<Option<Delivery>> {
        let mut s = self.state.locked();
        let Some(d) = s.deliveries.iter_mut().find(|d| d.id == delivery_id) else {
            return Ok(None);
        };
        if d.status == DeliveryStatus::Pending {
            d.attempt_count += 1;
            d.last_status_code = status_code;
            d.last_error = Some(brief(error));
            d.claimed_until = None;
            match retry_delay(d.attempt_count, jitter.unit()) {
                Some(wait) => d.next_attempt_at = now + wait,
                None => {
                    d.status = DeliveryStatus::Failed;
                    d.failed_at = Some(now);
                }
            }
        }
        Ok(Some(d.clone()))
    }

    async fn list_deliveries(
        &self,
        subscription_id: i64,
        query: &DeliveryQuery,
    ) -> Result<Vec<Delivery>> {
        let s = self.state.locked();
        let mut rows: Vec<Delivery> = s
            .deliveries
            .iter()
            .filter(|d| {
                d.subscription_id == subscription_id
                    && query.status.is_none_or(|st| d.status == st)
                    && query.before_event.is_none_or(|b| d.event_id < b)
            })
            .cloned()
            .collect();
        rows.sort_by_key(|d| std::cmp::Reverse(d.event_id));
        rows.truncate(query.limit as usize);
        Ok(rows)
    }

    async fn get_delivery(&self, delivery_id: &str) -> Result<Option<Delivery>> {
        let s = self.state.locked();
        Ok(s.deliveries.iter().find(|d| d.id == delivery_id).cloned())
    }

    async fn redeliver(&self, delivery_id: &str, now: DateTime<Utc>) -> Result<Option<Delivery>> {
        let mut s = self.state.locked();
        let Some(d) = s.deliveries.iter_mut().find(|d| d.id == delivery_id) else {
            return Ok(None);
        };
        d.status = DeliveryStatus::Pending;
        d.attempt_count = 0;
        d.next_attempt_at = now;
        d.claimed_until = None;
        d.last_status_code = None;
        d.last_error = None;
        d.delivered_at = None;
        d.failed_at = None;
        Ok(Some(d.clone()))
    }

    async fn purge(&self, retention: Duration, now: DateTime<Utc>) -> Result<u64> {
        let mut s = self.state.locked();
        let cutoff = now - retention;
        let old: Vec<i64> = s
            .events
            .values()
            .filter(|e| e.created_at < cutoff)
            .map(|e| e.id)
            .collect();
        if let Some(watches) = &self.watches {
            watches.locked().purge_before(cutoff);
        }
        for id in &old {
            s.events.remove(id);
            s.event_repos.remove(id);
        }
        s.deliveries.retain(|d| !old.contains(&d.event_id));
        Ok(old.len() as u64)
    }
}
