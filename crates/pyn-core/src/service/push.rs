//! Receiving client-built commits (decision #300): everything is verified here, then one store primitive applies the
//! push or refuses it whole.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use pyn_object::{
    Algorithm, Kind, ObjectId, RESTORED_FROM, TreeEntry, hash_object, parse_restored, parse_tree,
};

use super::edited_from::EditedFrom;
use super::enforce::Admission;
use super::file_states::FileAt;
use super::pending::Pending;
use super::push_merge::Chain;
use super::tree_walk::{Found, Parsed, TreeWalk};
use super::{PolicyCommit, RepoService, changeset_id};
use crate::access::{Permission, Principal};
use crate::audit::{AuditAction, AuditScope, NewAuditEvent, PushAudit, brief};
use crate::branch::{conflicts, validate_branch_name};
use crate::commit_record::TreeChange;
use crate::enforce::{WriteGuard, WritePath};
use crate::error::{PynError, Result};
use crate::limits::StorageCap;
use crate::rules::{Mode, POLICY_PATH, Rules};
use crate::store::PushWritten;
use crate::stranded::StrandedVersion;
use crate::types::{
    Commit, Lock, MAX_COMMIT_CHANGES, MAX_IMPORT_CHANGES, MAX_IMPORT_COMMITS, MAX_IMPORT_MERGES,
    MAX_PUSH_CHANGES, MAX_PUSH_COMMITS, MAX_PUSH_MERGES, MAX_TREE_ENTRIES, NewRevision,
    PushedCommit, RepoPath, Revision, RevisionId,
};

/// Raw git objects a push carries: commits oldest first, and the trees they need that the server may not have.
#[derive(Debug, Default, Clone)]
pub struct PushObjects {
    pub commits: Vec<(ObjectId, Vec<u8>)>,
    pub trees: Vec<(ObjectId, Vec<u8>)>,
    /// What the pusher's exclusive edits were made from; a path left out claims nothing.
    pub edited_from: EditedFrom,
}

pub(super) fn unsupported(what: impl Into<String>) -> PynError {
    PynError::PushUnsupported(what.into())
}

fn removes_policy(commit: ObjectId) -> PynError {
    unsupported(format!(
        "commit {commit} removes {POLICY_PATH}; the policy file cannot be deleted"
    ))
}

/// What one push may hold: an import, the first push to a repository with no commits, may hold more.
#[derive(Clone, Copy)]
pub(super) struct Bounds {
    import: bool,
    commits: usize,
    merges: usize,
    commit_changes: usize,
    pub changes: usize,
}

impl Bounds {
    pub(super) fn of(import: bool) -> Self {
        if import {
            Self {
                import,
                commits: MAX_IMPORT_COMMITS,
                merges: MAX_IMPORT_MERGES,
                commit_changes: MAX_IMPORT_CHANGES,
                changes: MAX_IMPORT_CHANGES,
            }
        } else {
            Self {
                import,
                commits: MAX_PUSH_COMMITS,
                merges: MAX_PUSH_MERGES,
                commit_changes: MAX_COMMIT_CHANGES,
                changes: MAX_PUSH_CHANGES,
            }
        }
    }

    pub(super) fn cap(self, total: usize) -> ChangeCap {
        let left = self.changes.saturating_sub(total);
        ChangeCap {
            limit: left.min(self.commit_changes),
            push_bound: left < self.commit_changes,
            bounds: self,
        }
    }

    fn name(self) -> &'static str {
        if self.import { "first push" } else { "push" }
    }

    pub(super) fn too_large(self) -> PynError {
        PynError::PushTooLarge(format!(
            "a {} changes at most {} files across its commits; this one changes more",
            self.name(),
            self.changes
        ))
    }
}

/// How many changes one commit's diff may still produce, checked as each is found.
#[derive(Clone, Copy)]
pub(super) struct ChangeCap {
    limit: usize,
    push_bound: bool,
    bounds: Bounds,
}

impl ChangeCap {
    pub(super) fn admit(self, have: usize) -> Result<()> {
        if have < self.limit {
            return Ok(());
        }
        Err(if self.push_bound {
            self.bounds.too_large()
        } else {
            PynError::PushTooLarge(format!(
                "a commit changes at most {} files",
                self.bounds.commit_changes
            ))
        })
    }
}

pub(super) fn invalid(what: impl Into<String>) -> PynError {
    PynError::PushInvalid(what.into())
}

/// Where a pushed commit sits: on the default branch, and after a policy file exists.
#[derive(Clone, Copy)]
struct Stage {
    on_default: bool,
    has_policy: bool,
}

/// The revisions a push made and the shared versions its policy commits stranded.
#[derive(Debug, Clone)]
pub struct Pushed {
    /// The push created the branch.
    pub created: bool,
    /// Commits the branch moved over.
    pub commits: usize,
    /// The revisions made, in commit order; of an import, only the newest of each path on the branch.
    pub revisions: Vec<Revision>,
    /// How many revisions were made, those an import does not list too.
    pub made: usize,
    pub stranded: Vec<StrandedVersion>,
    /// Live locks the policy commits released because their paths became shared.
    pub released_locks: Vec<Lock>,
}

/// What one commit changes against its parent tree, and the trees of it that were pushed.
struct TreeDiff {
    changes: Vec<TreeChange>,
    trees: Vec<(ObjectId, Vec<u8>)>,
}

impl RepoService {
    /// Appends the pushed commits to `branch`, keeping their ids, or refuses the whole push. The author is not matched
    /// to the pusher; the revisions are the pusher's.
    pub async fn push_commits(
        &self,
        who: &Principal,
        branch: &str,
        objects: PushObjects,
    ) -> Result<Vec<Revision>> {
        Ok(self
            .push_commits_recorded(who, branch, objects)
            .await?
            .revisions)
    }

    /// Whether a push to `branch` would be an import, the first push to a repository with no commits.
    pub async fn takes_import(&self, branch: &str) -> Result<bool> {
        let default = self.default_branch().await?;
        let empty = default.name == branch && default.head.is_none();
        Ok(empty
            && self
                .meta
                .commits(&self.repo, None, None, 1)
                .await?
                .is_empty())
    }

    /// Like `push_commits`, with the stranded versions of the policy commits the push carried. On the default branch a
    /// commit that changes the policy file is validated like a direct policy commit, and refused whole if it is invalid;
    /// its rules apply to the commits after it and to the repository once the push is recorded.
    pub async fn push_commits_recorded(
        &self,
        who: &Principal,
        branch: &str,
        objects: PushObjects,
    ) -> Result<Pushed> {
        who.require(Permission::Checkin)?;
        self.ensure_writable().await?;
        if objects.commits.is_empty() {
            return Err(PynError::InvalidRequest(
                "a push needs at least one commit".into(),
            ));
        }
        let import = self.takes_import(branch).await?;
        let default = self.default_branch().await?;
        let on_default = default.name == branch;
        let bounds = Bounds::of(import);
        if objects.commits.len() > bounds.commits {
            return Err(PynError::InvalidRequest(format!(
                "a {} holds at most {} commits; this one has {}",
                bounds.name(),
                bounds.commits,
                objects.commits.len()
            )));
        }
        let mut pushed_trees = HashMap::new();
        for (id, body) in objects.trees {
            let actual = hash_object(self.algorithm(), Kind::Tree, &body)
                .map_err(|e| invalid(format!("tree {id}: {e}")))?;
            if actual != id {
                return Err(invalid(format!("tree {id} does not hash to its id")));
            }
            pushed_trees.insert(id, body);
        }
        let mut records = Vec::with_capacity(objects.commits.len());
        for (id, raw) in objects.commits {
            records.push(self.read_pushed_commit(id, raw)?);
        }
        let mut listed = HashSet::new();
        if let Some(twice) = records.iter().find(|r| !listed.insert(r.id)) {
            return Err(invalid(format!("commit {} is listed twice", twice.id)));
        }
        let merges = records.iter().filter(|r| r.parents.len() > 1).count();
        if merges > bounds.merges {
            return Err(PynError::PushTooLarge(format!(
                "a {} holds at most {} merge commits; this one has {merges}",
                bounds.name(),
                bounds.merges
            )));
        }
        if import {
            return self.push_import(who, branch, records, pushed_trees).await;
        }
        let line = first_parent_line(&records);
        let records = self.without_stored_sides(records, &line).await?;
        let mut pending = Pending::default();
        let mut walk = TreeWalk::new(false);
        // The policy version each side commit holds.
        let mut side_policies: HashMap<ObjectId, Option<PolicyRevision>> = HashMap::new();
        // The side revisions the branch ends up pointing at.
        let mut taken: HashSet<(ObjectId, RepoPath)> = HashSet::new();
        let created = self.meta.get_branch(&self.repo, branch).await?.is_none() && !on_default;
        if created {
            self.require_new_branch_name(branch).await?;
        }
        let first_parent = records
            .iter()
            .find(|r| line.contains(&r.id))
            .and_then(|r| r.parents.first().copied());
        let tip = if created {
            first_parent
        } else {
            self.head_of(branch).await?
        };
        let (mut rules, stamp) = if on_default {
            self.default_judgement(default.head.as_ref()).await?
        } else {
            let (rules, mut stamp) = self
                .judge_beside(default.head.as_ref(), tip.as_ref())
                .await?;
            // A branch the push creates has no head for the store to read.
            if created {
                stamp.branch = None;
            }
            (rules, stamp)
        };
        let policy_path = RepoPath::new(POLICY_PATH)?;
        let mut has_policy = match (on_default, &default.head) {
            (true, Some(head)) => self.policy_file_at(head).await?.is_some(),
            _ => false,
        };
        let mut rules_id = match (on_default, tip) {
            (false, Some(head)) => self.policy_made_at(&head).await?,
            _ => None,
        };
        let mut chain = records
            .iter()
            .any(|r| line.contains(&r.id) && r.parents.len() > 1)
            .then(|| Chain::new(first_parent, tip, on_default));
        // The stored commits whose history the branch has, with what each merge of the push brought in.
        let mut past: Vec<ObjectId> = tip.into_iter().chain(first_parent).collect();
        // The last commit of the push the server already has, where the branch stands for the ones after it.
        let mut onto = None;
        let mut merges = Vec::new();
        let mut arrivals = Vec::new();
        let mut commits = Vec::with_capacity(records.len());
        let mut present = Vec::new();
        let mut removed = Vec::new();
        let mut exclusive = Vec::new();
        let mut previous: Option<Commit> = None;
        let mut total_changes = 0usize;
        let mut in_known_prefix = true;
        // The policy the push leaves in force; versions before it are only history.
        let mut landed: Option<Arc<Rules>> = None;
        for record in records {
            if !line.contains(&record.id) {
                let Some(&parent) = record.parents.first() else {
                    return Err(invalid(format!(
                        "commit {} has no parent in the repository",
                        record.id
                    )));
                };
                let held = match side_policies.get(&parent) {
                    Some(found) => found.clone(),
                    None => self.policy_in(&pending, &parent, on_default).await?,
                };
                let side = self
                    .judge_side(
                        who,
                        &mut pending,
                        record,
                        (held, on_default, on_default && has_policy),
                        &pushed_trees,
                        (bounds, total_changes, &mut walk),
                    )
                    .await?;
                side_policies.insert(side.commit.record.id, side.policy);
                total_changes += side.commit.items.len() + side.commit.adopted.len();
                if total_changes > bounds.changes {
                    return Err(bounds.too_large());
                }
                note_paths(
                    &side.commit,
                    &side.mode_of,
                    (&mut present, &mut removed, &mut exclusive),
                );
                commits.push(side.commit);
                continue;
            }
            let known = in_known_prefix
                && self
                    .meta
                    .get_commit(&self.repo, &record.id)
                    .await?
                    .is_some();
            in_known_prefix = known;
            if known {
                past.push(record.id);
                if let Some(chain) = chain.as_mut() {
                    chain.holds_already(record.id);
                }
            }
            let parent_tree = match (&previous, record.parents.first()) {
                (Some(prev), Some(parent)) if parent == &prev.id => Some(prev.tree),
                (Some(_), _) => {
                    return Err(invalid(format!(
                        "commit {} must be a child of the commit before it",
                        record.id
                    )));
                }
                (None, Some(parent)) => Some(
                    self.commit_in(&pending, parent)
                        .await?
                        .ok_or_else(|| PynError::CommitNotFound(parent.to_string()))?
                        .tree,
                ),
                (None, None) => None,
            };
            let diff = self
                .diff_pushed(
                    parent_tree,
                    record.tree,
                    &pushed_trees,
                    bounds.cap(total_changes),
                    &mut walk,
                )
                .await?;
            let mut adopted = Vec::new();
            let mut lines = Vec::new();
            let mut minted = Vec::new();
            let mut arrived = Vec::new();
            let mut arriving = None;
            let mut changes = diff.changes.clone();
            if known && on_default && changes.iter().any(|c| c.path == policy_path) {
                return Err(invalid(format!(
                    "commit {} changes the policy and is already in the repository; commit the change again",
                    record.id
                )));
            }
            if let (Some(&second), Some(chain)) = (record.parents.get(1), chain.as_mut()) {
                if !on_default
                    && let Some((made, theirs)) = self.policy_in(&pending, &second, false).await?
                    && Some(made) > rules_id
                {
                    rules_id = Some(made);
                    rules = self.rules_of(&theirs).await?;
                }
                let out = self
                    .account_merge(who, &pending, chain, &record, &changes, &rules, known)
                    .await?;
                changes = out.news;
                adopted = out.adopted;
                lines = out.lines;
                minted = out.minted;
                arrived = out.taken;
                if let Some(tip) = &tip {
                    let at = onto.filter(|at| at != tip).unwrap_or(*tip);
                    let there = self.snapshot_of(&pending, chain, &at).await?;
                    let mut arriving: Vec<FileAt> = adopted
                        .iter()
                        .cloned()
                        .map(|rev| {
                            let from = lines.iter().find(|l| l.path == rev.path).cloned();
                            FileAt {
                                from,
                                ..FileAt::of(rev)
                            }
                        })
                        .chain(minted.iter().cloned())
                        .collect();
                    // What a stored merge made is judged by what it holds, not by what it would be judged as now.
                    if known {
                        let held = self.snapshot_of(&pending, chain, &record.id).await?;
                        let mut made: Vec<FileAt> = changes
                            .iter()
                            .filter_map(|c| held.get(&c.path).cloned())
                            .collect();
                        self.fill_lines(&pending, &record.id, made.iter_mut())
                            .await?;
                        arriving.extend(made);
                    }
                    arriving.retain(|f| rules.mode_for(&f.path) == Mode::Exclusive);
                    let mut moves: Vec<(Option<FileAt>, Option<FileAt>)> = arriving
                        .into_iter()
                        .map(|new| (there.get(&new.path).cloned(), Some(new)))
                        .collect();
                    self.require_readd_locks(who, &pending, (&at, &past), &moves)
                        .await?;
                    if on_default {
                        let replaced = moves.iter_mut().filter_map(|m| m.0.as_mut());
                        self.fill_lines(&pending, &at, replaced).await?;
                        self.require_replacement_locks(who, &pending, &at, &moves)
                            .await?;
                    }
                }
                past.extend(pending.stored_roots(&second));
                for rev in &adopted {
                    if rev.deleted {
                        removed.push(rev.path.clone());
                    } else {
                        present.push(rev.path.clone());
                    }
                    if rules.mode_for(&rev.path) == Mode::Exclusive {
                        exclusive.push(rev.path.clone());
                    }
                }
                for change in &arrived {
                    if change.removed {
                        removed.push(change.path.clone());
                    } else {
                        present.push(change.path.clone());
                    }
                    if rules.mode_for(&change.path) == Mode::Exclusive {
                        exclusive.push(change.path.clone());
                    }
                }
                if !known {
                    merges.push((record.id, second));
                }
                if on_default
                    && let Some(rev) = adopted.iter().find(|r| r.path == policy_path)
                    // Taking over a deletion where there is no policy file changes nothing.
                    && (has_policy || !rev.deleted)
                {
                    if known {
                        return Err(invalid(format!(
                            "commit {} brings in a policy change and is already in the repository",
                            record.id
                        )));
                    }
                    if rev.deleted {
                        return Err(removes_policy(record.id));
                    }
                    if pending.made(rev) {
                        return Err(side_policy(record.id));
                    }
                    let parsed = self.check_policy_edit(who, &rev.content).await?;
                    arrivals.push(record.id);
                    arriving = Some(parsed);
                }
            }
            let (mut items, policy) = self
                .revisions_of(
                    &record,
                    &changes,
                    &rules,
                    who,
                    Stage {
                        on_default,
                        has_policy,
                    },
                )
                .await?;
            // A stored commit keeps the revisions it was recorded with.
            if !known {
                self.mark_restores(who, &record, &mut items).await?;
            }
            if let Some(rules_in) = arriving {
                has_policy = true;
                rules = Arc::new(rules_in);
                landed = Some(rules.clone());
            }
            // Taking a version is no write of the pusher's; the default branch asks for their lock above.
            let mut unlocked: Vec<RepoPath> = minted.iter().map(|f| f.path.clone()).collect();
            if let Some(new) = policy {
                if !has_policy {
                    unlocked.push(policy_path.clone());
                }
                has_policy = true;
                rules = Arc::new(new);
                landed = Some(rules.clone());
            }
            for item in &items {
                if item.deleted {
                    removed.push(item.path.clone());
                } else {
                    present.push(item.path.clone());
                }
                if item.mode == Mode::Exclusive {
                    exclusive.push(item.path.clone());
                }
            }
            total_changes += items.len() + adopted.len();
            if total_changes > bounds.changes {
                return Err(bounds.too_large());
            }
            let mut record = record;
            if items.len() > 1 && !known {
                record.changeset = Some(changeset_id()?);
            }
            let items: Vec<NewRevision> = items
                .into_iter()
                .map(|mut i| {
                    i.changeset = record.changeset.clone();
                    i
                })
                .collect();
            previous = Some(record.clone());
            // Moved only here: a stored merge is judged against what comes before it.
            if known {
                onto = Some(record.id);
            }
            taken.extend(
                adopted
                    .iter()
                    .filter(|r| pending.made(r))
                    .map(|r| (r.commit, r.path.clone())),
            );
            if let Some(second) = record.parents.get(1) {
                for change in &arrived {
                    let maker = if change.removed {
                        pending.removal(second, &change.path)
                    } else {
                        let found = self.version_in(&pending, second, &change.path).await?;
                        found.map(|f| f.1)
                    };
                    taken.extend(maker.map(|c| (c, change.path.clone())));
                }
            }
            // Only a merge asks about the commits before it.
            if !known && chain.is_some() {
                let merged = (adopted.as_slice(), lines.as_slice(), arrived.as_slice());
                self.add_pending(&mut pending, &record, &diff.changes, &items, merged)
                    .await?;
            }
            commits.push(PushedCommit {
                record,
                trees: if known { Vec::new() } else { diff.trees },
                items,
                unlocked,
                adopted: if known { Vec::new() } else { adopted },
                lines: if known { Vec::new() } else { lines },
                taken: arrived,
                known,
                side: false,
            });
        }
        if let Some(policy) = landed {
            policy.check_new()?;
        }
        if let Some(last) = commits.last() {
            self.check_edited_from(
                &objects.edited_from,
                (tip, last.record.tree),
                &pushed_trees,
                (&exclusive, &rules),
            )
            .await?;
        }
        let commits_ids: Vec<ObjectId> = commits.iter().map(|c| c.record.id).collect();
        let now = self.clock.now();
        let cap = self.storage_cap().await?;
        self.ensure_writable().await?;
        let guard = self
            .admit(
                who,
                Admission {
                    path: WritePath::Push,
                    branch,
                    stamp: Some(stamp),
                    present,
                    removed,
                    exclusive,
                    pull: None,
                },
            )
            .await?;
        let made = created.then(|| commits_ids.last().copied()).flatten();
        let moved = commits_ids.last().copied();
        let moved = moved.filter(|head| !created && Some(*head) != tip);
        let audit = self.push_audit(
            who,
            (branch, made, moved),
            merges,
            None,
            briefs_of(&commits),
        );
        let events = self.lock_events(Some(who.into()), None).await;
        let revs = self
            .write_push(who, branch, commits, now, cap, events, guard, audit)
            .await?
            .revisions;
        let owes = !arrivals.is_empty()
            || (on_default && revs.iter().any(|r| r.path.as_str() == POLICY_PATH));
        let (mut stranded, mut released) = (Vec::new(), Vec::new());
        if owes {
            (stranded, released) = self.apply_pending_policy(who).await?;
        }
        // A side revision the branch does not point at is no part of what the push did to it.
        let revs: Vec<Revision> = revs
            .into_iter()
            .filter(|r| line.contains(&r.commit) || taken.contains(&(r.commit, r.path.clone())))
            .collect();
        Ok(Pushed {
            created,
            commits: commits_ids.len(),
            made: revs.len(),
            revisions: revs,
            stranded,
            released_locks: released,
        })
    }

    /// Writes the judged push and its audit entries, in one step when the store keeps the log too.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn write_push(
        &self,
        who: &Principal,
        branch: &str,
        commits: Vec<PushedCommit>,
        now: DateTime<Utc>,
        cap: Option<StorageCap>,
        events: Option<super::LockEvents>,
        guard: WriteGuard,
        audit: PushAudit,
    ) -> Result<PushWritten> {
        let in_store = self.log_in_store();
        let guard = if in_store {
            guard.auditing(audit.clone())
        } else {
            guard
        };
        let pusher = who.claimant();
        let written = self.meta.push_commits_on_with_events(
            &self.repo,
            branch,
            commits,
            &pusher,
            now,
            cap,
            events.as_deref(),
            &guard,
        );
        let written = self.limit_result(written.await).await?;
        if !in_store {
            let entries = audit.pages(&written).flatten().collect();
            self.audit.record_all(&audit.scope, entries).await?;
        } else if self.audit.inner().is_some() {
            for events in audit.pages(&written) {
                self.audit.appended(&audit.scope, &events);
            }
        }
        Ok(written)
    }

    /// The entries a push audits: the branch it creates, its revisions and merges, and an import's policy and released
    /// locks. A push that has none of these but moved the branch to `moved` audits that.
    pub(super) fn push_audit(
        &self,
        who: &Principal,
        (branch, created, moved): (&str, Option<ObjectId>, Option<ObjectId>),
        merges: Vec<(ObjectId, ObjectId)>,
        policy: Option<ObjectId>,
        briefs: HashMap<ObjectId, String>,
    ) -> PushAudit {
        let (actor, acting_admin, at) =
            (who.user.clone(), who.acting_admin.clone(), self.clock.now());
        let branch = branch.to_string();
        let event = move |action, path: Option<&RepoPath>, detail: String| NewAuditEvent {
            at,
            actor: actor.clone(),
            acting_admin: acting_admin.clone(),
            action,
            path: path.cloned(),
            detail,
            times: Default::default(),
        };
        PushAudit::new(AuditScope::Repo(self.repo.clone()), move |written, page| {
            let mut events = Vec::new();
            let last = page.end == written.revisions.len();
            if let (0, Some(head)) = (page.start, created) {
                let detail = format!("{branch} at {head} (push)");
                events.push(event(AuditAction::BranchCreated, None, detail));
            }
            for rev in written.revisions.get(page).unwrap_or_default() {
                let action = if rev.deleted {
                    AuditAction::Delete
                } else {
                    AuditAction::Checkin
                };
                let brief = briefs.get(&rev.commit).map_or("", String::as_str);
                let detail = rev.labelled(format!("{brief} (push)"));
                events.push(event(action, Some(&rev.path), detail));
                if let Some(source) = rev.restored_from {
                    let detail = format!("r{} restored from r{source} (push)", rev.id);
                    events.push(event(AuditAction::Restore, Some(&rev.path), detail));
                }
            }
            if !last {
                return events;
            }
            for (commit, other) in &merges {
                let detail = format!("{other} into {branch} at {commit} (push)");
                events.push(event(AuditAction::BranchMerged, None, detail));
            }
            for lock in &written.released {
                let detail = super::released_by_policy(lock);
                events.push(event(AuditAction::ForceUnlock, Some(&lock.path), detail));
            }
            if let Some(id) = &policy
                && let Ok(path) = RepoPath::new(POLICY_PATH)
            {
                let detail = format!(
                    "{} applied by the first push; {} lock(s) released",
                    super::policy_name(id),
                    written.released.len()
                );
                events.push(event(AuditAction::PolicyChanged, Some(&path), detail));
            }
            if written.revisions.is_empty()
                && events.is_empty()
                && let Some(head) = moved
            {
                let detail = format!("{branch} at {head} (push)");
                events.push(event(AuditAction::Checkin, None, detail));
            }
            events
        })
    }

    /// A side commit the repository already holds is not sent again.
    async fn without_stored_sides(
        &self,
        records: Vec<Commit>,
        line: &HashSet<ObjectId>,
    ) -> Result<Vec<Commit>> {
        if let Some(stray) = strays(&records, line) {
            return Err(not_on_line(stray));
        }
        let mut kept = Vec::with_capacity(records.len());
        for record in records {
            if line.contains(&record.id)
                || self
                    .meta
                    .get_commit(&self.repo, &record.id)
                    .await?
                    .is_none()
            {
                kept.push(record);
            }
        }
        Ok(kept)
    }

    /// Judges a side commit as a push to a branch of its own would, and records it for the merges that bring it in.
    async fn judge_side(
        &self,
        who: &Principal,
        pending: &mut Pending,
        record: Commit,
        (held, on_default, filed): (Option<PolicyRevision>, bool, bool),
        pushed_trees: &HashMap<ObjectId, Vec<u8>>,
        (bounds, total, walk): (Bounds, usize, &mut TreeWalk),
    ) -> Result<Side> {
        let mut parent_trees = Vec::new();
        for parent in &record.parents {
            let found = self.commit_in(pending, parent).await?.ok_or_else(|| {
                invalid(format!(
                    "commit {} comes before its parent {parent}",
                    record.id
                ))
            })?;
            parent_trees.push(found.tree);
        }
        let diff = self
            .diff_pushed(
                parent_trees.first().copied(),
                record.tree,
                pushed_trees,
                bounds.cap(total),
                walk,
            )
            .await?;
        let mut changes = diff.changes.clone();
        let mut adopted = Vec::new();
        let mut lines = Vec::new();
        let mut unlocked = Vec::new();
        let mut taken = Vec::new();
        let mut judged = held.clone();
        if let Some(second) = record.parents.get(1) {
            let theirs = self.policy_in(pending, second, on_default).await?;
            if theirs.as_ref().map(|p| p.0) > judged.as_ref().map(|p| p.0) {
                judged = theirs;
            }
        }
        let rules = match &judged {
            Some((_, rev)) => self.rules_of(rev).await?,
            // The push's own first policy file counts as filed.
            None if filed => self.initial.clone(),
            None => self.unfiled_rules().await?,
        };
        if let (Some(&first), Some(_)) = (record.parents.first(), record.parents.get(1)) {
            let mut chain = Chain::new(Some(first), Some(first), false);
            let out = self
                .account_merge(who, pending, &mut chain, &record, &changes, &rules, false)
                .await?;
            changes = out.news;
            adopted = out.adopted;
            lines = out.lines;
            unlocked = out.minted.into_iter().map(|f| f.path).collect();
            taken = out.taken;
        }
        let stage = Stage {
            on_default: false,
            has_policy: false,
        };
        let (mut items, _) = self
            .revisions_of(&record, &changes, &rules, who, stage)
            .await?;
        if items.iter().any(|i| i.path.as_str() == POLICY_PATH) {
            return Err(side_policy(record.id));
        }
        self.mark_restores(who, &record, &mut items).await?;
        let merged = (adopted.as_slice(), lines.as_slice(), taken.as_slice());
        self.add_pending(pending, &record, &diff.changes, &items, merged)
            .await?;
        let mut record = record;
        if items.len() > 1 {
            record.changeset = Some(changeset_id()?);
        }
        for item in &mut items {
            item.changeset.clone_from(&record.changeset);
        }
        let policy = match adopted.iter().any(|r| r.path.as_str() == POLICY_PATH) {
            true => self.policy_in(pending, &record.id, on_default).await?,
            false => held,
        };
        let mode_of = adopted
            .iter()
            .map(|r| &r.path)
            .chain(taken.iter().map(|c| &c.path))
            .map(|p| (p.clone(), rules.mode_for(p)))
            .collect();
        Ok(Side {
            commit: PushedCommit {
                record,
                trees: diff.trees,
                items,
                unlocked,
                adopted,
                lines,
                taken,
                known: false,
                side: true,
            },
            policy,
            mode_of,
        })
    }

    /// The commit that made `commit`'s effective policy.
    async fn policy_made_at(&self, commit: &ObjectId) -> Result<Option<PolicyCommit>> {
        match self.policy_revision_at(commit).await? {
            Some(rev) => Ok(Some(self.policy_commit(rev.commit).await?)),
            None => Ok(None),
        }
    }

    /// The policy version `commit` holds, as it will read once the commits before it are stored. The push's own count
    /// only on the default branch; otherwise the newest of the stored history it builds on.
    async fn policy_in(
        &self,
        pending: &Pending,
        commit: &ObjectId,
        on_default: bool,
    ) -> Result<Option<PolicyRevision>> {
        let roots = if pending.contains(commit) {
            let path = RepoPath::new(POLICY_PATH)?;
            if let Some(rev) = self.pointer_in(pending, commit, &path).await? {
                let counts = match pending.made(&rev) {
                    true => on_default,
                    false => match self.default_head().await? {
                        Some(tip) => self.meta.is_ancestor(&self.repo, &rev.commit, &tip).await?,
                        None => false,
                    },
                };
                if counts {
                    let seq = self.seq_in(pending, &rev.commit).await?.unwrap_or(0);
                    let made = PolicyCommit {
                        seq,
                        id: rev.commit,
                    };
                    return Ok(Some((made, rev)));
                }
            }
            pending.stored_roots(commit)
        } else {
            vec![*commit]
        };
        let mut newest: Option<PolicyRevision> = None;
        for stored in roots {
            if let Some(rev) = self.policy_revision_at(&stored).await? {
                let made = self.policy_commit(rev.commit).await?;
                if newest.as_ref().is_none_or(|(n, _)| made > *n) {
                    newest = Some((made, rev));
                }
            }
        }
        Ok(newest)
    }

    /// The rules of the policy file in the tip commit's tree, which an import records every revision under.
    pub(super) async fn tip_policy(
        &self,
        who: &Principal,
        tip: &Commit,
        pushed: &HashMap<ObjectId, Vec<u8>>,
    ) -> Result<Option<Rules>> {
        let mut tree = tip.tree;
        let mut names = POLICY_PATH.split('/').peekable();
        while let Some(name) = names.next() {
            let (entries, _) = self.load_tree(&tree, pushed).await?;
            let Some(entry) = entries.iter().find(|e| e.name == name.as_bytes()) else {
                return Ok(None);
            };
            if names.peek().is_some() {
                if !entry.mode.is_tree() {
                    return Ok(None);
                }
                tree = entry.id;
            } else if entry.mode.is_tree() {
                return Ok(None);
            } else {
                return self.check_new_policy(who, &entry.id).await.map(Some);
            }
        }
        Ok(None)
    }

    /// A name a new branch may take: valid, and not clashing with an existing branch's path-like name.
    async fn require_new_branch_name(&self, name: &str) -> Result<()> {
        validate_branch_name(name)?;
        if self
            .branches()
            .await?
            .iter()
            .any(|b| conflicts(&b.name, name))
        {
            return Err(PynError::BranchExists(name.to_string()));
        }
        Ok(())
    }

    /// The record the raw bytes describe, or why the push cannot carry it.
    fn read_pushed_commit(&self, id: ObjectId, raw: Vec<u8>) -> Result<Commit> {
        let actual = hash_object(self.algorithm(), Kind::Commit, &raw)
            .map_err(|e| invalid(format!("commit {id}: {e}")))?;
        if actual != id {
            return Err(invalid(format!("commit {id} does not hash to its id")));
        }
        let parsed = pyn_object::Commit::parse(self.algorithm(), &raw)
            .map_err(|e| invalid(format!("commit {id} is not a git commit: {e}")))?;
        if parsed.parents.len() > 2 || matches!(parsed.parents.as_slice(), [a, b] if a == b) {
            return Err(unsupported(format!(
                "commit {id} has {} parents; a merge commit has two different ones",
                parsed.parents.len()
            )));
        }
        let record = Commit::from_raw(self.algorithm(), raw, None)
            .map_err(|e| invalid(format!("commit {id}: {e}")))?;
        record.verify().map_err(|_| {
            unsupported(format!(
                "commit {id} cannot be recorded as sent; its message must end with a newline"
            ))
        })?;
        Ok(record)
    }

    /// A tree's entries, from the push first, then the server, and whether it came from the push.
    pub(super) async fn load_tree(
        &self,
        id: &ObjectId,
        pushed: &HashMap<ObjectId, Vec<u8>>,
    ) -> Result<(Vec<TreeEntry>, bool)> {
        let (body, from_push) = match pushed.get(id) {
            Some(body) => (body.clone(), true),
            None => match self.meta.get_tree(&self.repo, id).await? {
                Some(body) => (body, false),
                None => {
                    return Err(invalid(format!(
                        "tree {id} is neither in the push nor on the server"
                    )));
                }
            },
        };
        let entries = parse_tree(self.algorithm(), &body)
            .map_err(|e| invalid(format!("tree {id} is not a git tree: {e}")))?;
        if from_push && entries.len() > MAX_TREE_ENTRIES {
            return Err(invalid(format!(
                "tree {id} holds more than {MAX_TREE_ENTRIES} entries"
            )));
        }
        Ok((entries, from_push))
    }

    /// A tree of the push or the server, as the walk keeps it.
    async fn walked_tree(
        &self,
        id: Option<ObjectId>,
        pushed: &HashMap<ObjectId, Vec<u8>>,
        walk: &mut TreeWalk,
    ) -> Result<Option<Parsed>> {
        let Some(id) = id else { return Ok(None) };
        if let Some(found) = walk.tree(&id) {
            return Ok(Some(found));
        }
        let (entries, _) = self.load_tree(&id, pushed).await?;
        Ok(Some(walk.keep_tree(id, entries)))
    }

    /// The files `new` adds, changes or removes against `parent`; a submodule is refused.
    async fn diff_pushed(
        &self,
        parent: Option<ObjectId>,
        new: ObjectId,
        pushed: &HashMap<ObjectId, Vec<u8>>,
        cap: ChangeCap,
        walk: &mut TreeWalk,
    ) -> Result<TreeDiff> {
        let mut changes = Vec::new();
        let mut trees = Vec::new();
        let mut seen = HashSet::new();
        walk.start(parent, new);
        while let Some(found) = walk.next()? {
            match found {
                Found::Folder(pair) => {
                    if let Some(id) = pair.1
                        && let Some(body) = pushed.get(&id)
                        && seen.insert(id)
                    {
                        trees.push((id, body.clone()));
                    }
                    if !walk.enter_known(&pair) {
                        let old = self.walked_tree(pair.0, pushed, walk).await?;
                        let new = self.walked_tree(pair.1, pushed, walk).await?;
                        walk.enter_compared(pair, old, new)?;
                    }
                }
                Found::File { id, mode, removed } => {
                    cap.admit(changes.len())?;
                    let path = walk.path();
                    changes.push(TreeChange {
                        path: match removed {
                            true => RepoPath::from_stored(path)?,
                            false => RepoPath::new(path)?,
                        },
                        mode,
                        id,
                        removed,
                    });
                }
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(TreeDiff { changes, trees })
    }

    /// Applies the commit's `pyn-restored-from` headers: each needs the restore permission and names a revision whose
    /// content the commit gives the path.
    async fn mark_restores(
        &self,
        who: &Principal,
        record: &Commit,
        items: &mut [NewRevision],
    ) -> Result<()> {
        for (item, revision) in restored(self.algorithm(), record, items, who)? {
            let Some(item) = items.get_mut(item) else {
                continue;
            };
            let source = self
                .meta
                .get_revision(&self.repo, &item.path, RevisionId(revision))
                .await?
                .filter(|r| !r.deleted)
                .map(|r| r.content);
            settle_restore(record, item, revision, source)?;
        }
        Ok(())
    }

    /// One revision per changed path, after checking the blobs are stored and the mode is one a file can have. On the
    /// default branch a changed policy file is validated and its parsed rules returned; removing it is refused.
    async fn revisions_of(
        &self,
        record: &Commit,
        changes: &[TreeChange],
        rules: &Rules,
        who: &Principal,
        at: Stage,
    ) -> Result<(Vec<NewRevision>, Option<Rules>)> {
        let Stage {
            on_default,
            has_policy,
        } = at;
        let message: Arc<str> = record
            .message
            .strip_suffix('\n')
            .unwrap_or(&record.message)
            .into();
        let ids: Vec<ObjectId> = changes.iter().map(|c| c.id).collect();
        // A recorded length also proves the repository knows the object.
        let sizes = self.meta.recorded_sizes(&self.repo, &ids).await?;
        let rest: Vec<ObjectId> = ids.into_iter().filter(|i| !sizes.contains_key(i)).collect();
        if !rest.is_empty()
            && let Some(missing) = self.meta.unknown_objects(&self.repo, &rest).await?.first()
        {
            return Err(PynError::ObjectMissing(missing.to_string()));
        }
        let mut policy = None;
        let mut items = Vec::with_capacity(changes.len());
        for c in changes {
            let mut mode: Mode = rules.mode_for(&c.path);
            if on_default && c.path.as_str() == POLICY_PATH {
                if c.removed {
                    return Err(removes_policy(record.id));
                }
                who.require(Permission::EditPolicy)?;
                let new = self.parse_policy(&c.id).await?;
                if !has_policy {
                    mode = new.mode_for(&c.path);
                }
                policy = Some(new);
            }
            if !c.removed {
                super::check_file_mode(&c.path, c.mode)?;
            }
            // Unrecorded or of unknown length (an older history): ask the store.
            let size = match sizes.get(&c.id) {
                Some(size) => *size,
                None => self.stored_size(&c.id).await?,
            };
            items.push(NewRevision {
                path: c.path.clone(),
                content: c.id,
                file_mode: c.mode,
                author: who.user.clone(),
                person: record.author.clone(),
                message: message.clone(),
                created_at: record.created_at,
                restored_from: None,
                mode,
                deleted: c.removed,
                size,
                changeset: None,
                from_client: true,
                pieces: Vec::new(),
            });
        }
        Ok((items, policy))
    }
}

/// What each pushed commit's audit entries quote of its message.
pub(super) fn briefs_of(commits: &[PushedCommit]) -> HashMap<ObjectId, String> {
    commits
        .iter()
        .map(|c| {
            let message = &c.record.message;
            (
                c.record.id,
                brief(message.strip_suffix('\n').unwrap_or(message)),
            )
        })
        .collect()
}

/// The items of `record` that its `pyn-restored-from` headers name, each with the revision it restores.
pub(super) fn restored(
    algorithm: Algorithm,
    record: &Commit,
    items: &[NewRevision],
    who: &Principal,
) -> Result<Vec<(usize, u64)>> {
    let parsed = pyn_object::Commit::parse(algorithm, &record.raw)
        .map_err(|e| invalid(format!("commit {}: {e}", record.id)))?;
    let mut found = Vec::new();
    for (name, value) in &parsed.extra_headers {
        if name.as_slice() != RESTORED_FROM {
            continue;
        }
        let bad = |why: String| invalid(format!("commit {}: {why}", record.id));
        let (path, revision) = parse_restored(value).map_err(|e| bad(e.to_string()))?;
        who.require(Permission::Restore)?;
        let path = RepoPath::new(path)?;
        let at = items.binary_search_by(|i| i.path.cmp(&path)).ok();
        let Some((at, item)) = at.and_then(|at| Some((at, items.get(at).filter(|i| !i.deleted)?)))
        else {
            return Err(bad(format!("restores {path}, which it does not write")));
        };
        // A restore applies to exclusive files; a shared one is an ordinary change.
        if item.mode == Mode::Exclusive {
            found.push((at, revision));
        }
    }
    Ok(found)
}

/// Marks `item` as a restore of `revision`, whose content is `source`.
pub(super) fn settle_restore(
    record: &Commit,
    item: &mut NewRevision,
    revision: u64,
    source: Option<ObjectId>,
) -> Result<()> {
    let path = &item.path;
    let bad = |why: String| invalid(format!("commit {}: {why}", record.id));
    let source =
        source.ok_or_else(|| bad(format!("{path} has no revision {revision} to restore")))?;
    if source != item.content {
        return Err(bad(format!(
            "{path} does not hold the content of r{revision}"
        )));
    }
    item.restored_from = Some(RevisionId(revision));
    Ok(())
}

pub(super) fn not_on_line(commit: ObjectId) -> PynError {
    invalid(format!(
        "commit {commit} must be a child of the commit before it, or one a merge of the push brings in"
    ))
}

/// The first commit that is neither on the line nor brought in by a merge of it.
pub(super) fn strays(records: &[Commit], line: &HashSet<ObjectId>) -> Option<ObjectId> {
    let by_id: HashMap<ObjectId, &Commit> = records.iter().map(|r| (r.id, r)).collect();
    let mut queue: Vec<ObjectId> = records
        .iter()
        .filter(|r| line.contains(&r.id))
        .filter_map(|r| r.parents.get(1).copied())
        .collect();
    let mut reached = HashSet::new();
    while let Some(id) = queue.pop() {
        if !line.contains(&id)
            && let Some(record) = by_id.get(&id)
            && reached.insert(id)
        {
            queue.extend(record.parents.iter().copied());
        }
    }
    let mut ids = records.iter().map(|r| r.id);
    ids.find(|id| !line.contains(id) && !reached.contains(id))
}

/// The commits of `records` on the first-parent line of the last one, which is what the branch moves along.
pub(super) fn first_parent_line(records: &[Commit]) -> HashSet<ObjectId> {
    // Without a merge there is nothing to bring side commits in: every commit has to be on the line.
    if records.iter().all(|r| r.parents.len() < 2) {
        return records.iter().map(|r| r.id).collect();
    }
    let by_id: HashMap<ObjectId, &Commit> = records.iter().map(|r| (r.id, r)).collect();
    let mut line = HashSet::new();
    let mut at = records.last().map(|r| r.id);
    while let Some(record) = at.and_then(|id| by_id.get(&id)) {
        if !line.insert(record.id) {
            break;
        }
        at = record.parents.first().copied();
    }
    line
}

fn side_policy(commit: ObjectId) -> PynError {
    unsupported(format!(
        "commit {commit} changes the policy file on a merged branch; push that branch first"
    ))
}

/// A version of the policy file and the commit that made it.
type PolicyRevision = (PolicyCommit, Revision);

/// A judged side commit: the policy it holds and the modes of the paths it adopts.
struct Side {
    commit: PushedCommit,
    policy: Option<PolicyRevision>,
    mode_of: HashMap<RepoPath, Mode>,
}

/// Adds the paths a side commit writes or adopts to what admission checks.
fn note_paths(
    commit: &PushedCommit,
    mode_of: &HashMap<RepoPath, Mode>,
    (present, removed, exclusive): (&mut Vec<RepoPath>, &mut Vec<RepoPath>, &mut Vec<RepoPath>),
) {
    let written = commit
        .items
        .iter()
        .map(|i| (&i.path, i.deleted, Some(i.mode)));
    let adopted = commit
        .adopted
        .iter()
        .map(|r| (&r.path, r.deleted, mode_of.get(&r.path).copied()));
    let taken = commit
        .taken
        .iter()
        .map(|c| (&c.path, c.removed, mode_of.get(&c.path).copied()));
    for (path, deleted, mode) in written.chain(adopted).chain(taken) {
        match deleted {
            true => removed.push(path.clone()),
            false => present.push(path.clone()),
        }
        if mode == Some(Mode::Exclusive) {
            exclusive.push(path.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_may_change_exactly_the_cap_and_no_more() {
        let cap = Bounds::of(false).cap(0);
        assert!(cap.admit(MAX_COMMIT_CHANGES - 1).is_ok());
        assert!(cap.admit(MAX_COMMIT_CHANGES).is_err());
    }

    #[test]
    fn what_is_left_of_the_push_bounds_a_commit() {
        let cap = Bounds::of(false).cap(MAX_PUSH_CHANGES - 3);
        assert!(cap.admit(2).is_ok());
        let err = cap.admit(3).unwrap_err();
        assert!(err.to_string().contains("across its commits"), "{err}");
    }
}
