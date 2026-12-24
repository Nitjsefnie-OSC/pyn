//! The rule matrix of the enforcement point (pyn#1784): every rule against every way a branch moves, each refused when
//! the rule says so and allowed when it is met, plus the edge cases of renames, policy changes and racing writes.

use std::future::Future;
use std::sync::Arc;

use super::push::{Files, build, build_merge, objects, set};
use super::{Harness, HookedMeta, Store, harness_on, path, put_on, user, who};
use crate::Clock;
use crate::access::{Permission, Principal};
use crate::memory::MemoryObjectStore;
use crate::merge::{FastForward, MergeRequest, Resolution};
use crate::review::{ReviewRule, ReviewState};
use crate::rules::{Mode, POLICY_PATH};
use crate::service::{ChangeEntry, Deletion, MergePull, OpenPull, SubmitReview};
use crate::types::{ChangesetItem, NewRevision, Person};
use crate::{FileMode, ObjectId, PushObjects, PynError, RepoId, RepoPath, RevisionId, WritePath};

const RULES: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\"]\n";
const ASSETS_EXCLUSIVE: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Assets/\"]\n";

/// One way to drive a write path; a path with several store writes (a push, a merge) has a shape for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Checkin,
    Changeset,
    Restore,
    Push,
    PushedMerge,
    PushedFastForward,
    MergeCommit,
    FastForward,
    PullMergeCommit,
    PullFastForward,
    Conversion,
}

/// The shapes of a write path; a new `WritePath` does not compile until it has its shapes here.
fn shapes(path: WritePath) -> &'static [Shape] {
    match path {
        WritePath::Checkin => &[Shape::Checkin],
        WritePath::Changeset => &[Shape::Changeset],
        WritePath::Restore => &[Shape::Restore],
        WritePath::Push => &[Shape::Push, Shape::PushedMerge, Shape::PushedFastForward],
        WritePath::Merge => &[Shape::MergeCommit, Shape::FastForward],
        WritePath::PullMerge => &[Shape::PullMergeCommit, Shape::PullFastForward],
        WritePath::Conversion => &[Shape::Conversion],
    }
}

/// The position of a write path in `WritePath::ALL`; exhaustive, so `ALL` cannot miss a path the matrix runs.
fn ordinal(path: WritePath) -> usize {
    match path {
        WritePath::Checkin => 0,
        WritePath::Changeset => 1,
        WritePath::Restore => 2,
        WritePath::Push => 3,
        WritePath::Merge => 4,
        WritePath::PullMerge => 5,
        WritePath::Conversion => 6,
    }
}

impl Shape {
    fn path(self) -> WritePath {
        match self {
            Self::Checkin => WritePath::Checkin,
            Self::Changeset => WritePath::Changeset,
            Self::Restore => WritePath::Restore,
            Self::Push | Self::PushedMerge | Self::PushedFastForward => WritePath::Push,
            Self::MergeCommit | Self::FastForward => WritePath::Merge,
            Self::PullMergeCommit | Self::PullFastForward => WritePath::PullMerge,
            Self::Conversion => WritePath::Conversion,
        }
    }

    /// Brings content onto the default branch from a branch `f` instead of writing it there.
    fn merges_in(self) -> bool {
        matches!(
            self,
            Self::PushedMerge
                | Self::PushedFastForward
                | Self::MergeCommit
                | Self::FastForward
                | Self::PullMergeCommit
                | Self::PullFastForward
        )
    }

    fn diverged(self) -> bool {
        matches!(
            self,
            Self::PushedMerge | Self::MergeCommit | Self::PullMergeCommit
        )
    }

    fn pull(self) -> bool {
        matches!(self, Self::PullMergeCommit | Self::PullFastForward)
    }
}

/// Every shape the matrix drives, Conversion apart: it follows a policy commit and has cells of its own.
fn written_shapes() -> Vec<Shape> {
    WritePath::ALL
        .into_iter()
        .flat_map(|p| shapes(p).iter().copied())
        .filter(|s| *s != Shape::Conversion)
        .collect()
}

pub(super) fn limited(name: &str, permissions: &[Permission]) -> Principal {
    Principal {
        user: user(name),
        permissions: permissions.iter().copied().collect(),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    }
}

/// Writes, takes locks and edits nothing else.
fn writer(name: &str) -> Principal {
    limited(
        name,
        &[Permission::Read, Permission::Lock, Permission::Checkin],
    )
}

/// A repository administrator: the review rule lets them write the default branch directly.
fn admin(name: &str) -> Principal {
    limited(
        name,
        &[
            Permission::Read,
            Permission::Lock,
            Permission::Checkin,
            Permission::ManageRoles,
        ],
    )
}

fn forcer(name: &str) -> Principal {
    limited(
        name,
        &[
            Permission::Read,
            Permission::Lock,
            Permission::Checkin,
            Permission::ForceUnlock,
        ],
    )
}

fn fresh(store: &Store, id: &str) -> Harness {
    harness_on(
        store.clone(),
        Arc::new(MemoryObjectStore::new()),
        RepoId::new(id),
        RULES,
    )
}

/// The same repository as another server process sees it: its own policy cache.
fn replica(h: &Harness) -> Harness {
    harness_on(
        h.store.clone(),
        h.objects.clone(),
        h.svc.repo().clone(),
        RULES,
    )
}

async fn blob(h: &Harness, text: &str) -> ObjectId {
    super::blob(h, text).await
}

async fn pointer(h: &Harness, branch: &str, p: &RepoPath) -> Option<RevisionId> {
    h.svc.revision_on(branch, p).await.unwrap().map(|r| r.id)
}

async fn content_on(h: &Harness, branch: &str, p: &RepoPath) -> Option<ObjectId> {
    h.svc
        .revision_on(branch, p)
        .await
        .unwrap()
        .map(|r| r.content)
}

/// `owner` writes `text` at `p` on `branch`, locking an exclusive path first.
async fn owner_put(h: &Harness, branch: &str, p: &RepoPath, text: &str) {
    let base = pointer(h, branch, p).await;
    if h.svc.mode_for(p) == Mode::Exclusive {
        h.svc
            .checkout_on(branch, p, &user("owner"), base)
            .await
            .unwrap();
    }
    let c = blob(h, text).await;
    h.svc
        .checkin_on(
            branch,
            &who("owner"),
            p,
            c,
            FileMode::Regular,
            base,
            format!("{text} on {branch}"),
        )
        .await
        .unwrap();
}

/// A revision made before the server checked paths, written straight to the store.
async fn legacy_put(h: &Harness, branch: &str, p: &RepoPath, text: &str) {
    let mode = h.svc.mode_for(p);
    let expected_head = match mode {
        Mode::Exclusive => h.svc.head(p).await.unwrap().map(|r| r.id),
        Mode::Shared => pointer(h, branch, p).await,
    };
    let content = blob(h, text).await;
    let item = ChangesetItem {
        revision: NewRevision {
            path: p.clone(),
            content,
            file_mode: FileMode::Regular,
            author: user("owner"),
            person: Person::for_user(&user("owner"), None),
            message: format!("{text} (legacy)").into(),
            created_at: h.clock.now(),
            restored_from: None,
            mode,
            deleted: false,
            size: text.len() as u64,
            changeset: None,
            from_client: false,
            pieces: Vec::new(),
        },
        expected_head: expected_head.into(),
        lock_holder: None,
    };
    h.store
        .commit_changeset_on(h.svc.repo(), branch, vec![item], h.clock.now(), None)
        .await
        .unwrap();
}

async fn put(h: &Harness, branch: &str, p: &RepoPath, text: &str, legacy: bool) {
    if legacy {
        legacy_put(h, branch, p, text).await;
    } else {
        owner_put(h, branch, p, text).await;
    }
}

/// The repository a shape starts from: `Source/base.txt` on main, `target` there already when the shape needs a
/// version to replace, and for a shape that merges, `text` at `target` on branch `f` (main moved on as well when it
/// diverges), with pull request #1 for a pull shape. `legacy` writes `target` the way an older server could.
async fn prepare(h: &Harness, shape: Shape, target: &RepoPath, text: &str, legacy: bool) {
    owner_put(h, "main", &path("Source/base.txt"), "base").await;
    let exclusive = h.svc.mode_for(target) == Mode::Exclusive;
    if shape == Shape::Restore {
        put(h, "main", target, "r1", legacy).await;
        put(h, "main", target, "r2", legacy).await;
        return;
    }
    if exclusive {
        owner_put(h, "main", target, "r1").await;
    }
    if !shape.merges_in() {
        return;
    }
    h.svc
        .create_branch(&who("owner"), "f", Some("main"))
        .await
        .unwrap();
    put(h, "f", target, text, legacy).await;
    if shape.diverged() {
        owner_put(h, "main", &path("Source/main.txt"), "main moved").await;
    }
    if shape.pull() {
        h.svc
            .open_pull(
                &who("owner"),
                OpenPull {
                    title: "bring f".into(),
                    body: String::new(),
                    draft: false,
                    base: None,
                    head: "f".into(),
                },
            )
            .await
            .unwrap();
    }
}

/// Every file at `commit`, as a client would hold it.
async fn files_at(h: &Harness, commit: &ObjectId) -> Files {
    let mut files = Files::new();
    for e in h.svc.snapshot(Some(commit)).await.unwrap().entries {
        if !e.revision.deleted {
            files.insert(
                e.path.to_string(),
                (e.revision.file_mode, e.revision.content),
            );
        }
    }
    files
}

async fn head(h: &Harness, branch: &str) -> ObjectId {
    h.svc.head_of(branch).await.unwrap().unwrap()
}

/// Brings `text` at `target` onto main as `shape` does, as `actor`.
async fn run(
    h: &Harness,
    shape: Shape,
    actor: &Principal,
    target: &RepoPath,
    text: &str,
) -> Result<(), PynError> {
    let base = pointer(h, "main", target).await;
    match shape {
        Shape::Checkin => {
            let c = blob(h, text).await;
            h.svc
                .checkin_on(
                    "main",
                    actor,
                    target,
                    c,
                    FileMode::Regular,
                    base,
                    "write".into(),
                )
                .await
                .map(drop)
        }
        Shape::Changeset => {
            let content = blob(h, text).await;
            let entry = ChangeEntry {
                path: target.clone(),
                content,
                file_mode: FileMode::Regular,
                base,
            };
            h.svc
                .checkin_changes_on("main", actor, vec![entry], Vec::new(), "write".into())
                .await
                .map(drop)
        }
        Shape::Restore => {
            let history = h.svc.history_on("main", target).await.unwrap();
            let (first, last) = (history[0].id, history[history.len() - 1].id);
            h.svc
                .restore_on(
                    "main",
                    actor,
                    target,
                    first,
                    last,
                    &format!("{target}@r{last}"),
                    None,
                )
                .await
                .map(drop)
        }
        Shape::Push => {
            let tip = head(h, "main").await;
            let mut files = files_at(h, &tip).await;
            set(&mut files, target.as_str(), blob(h, text).await);
            let next = build(&files, Some(tip), "push", 10);
            h.svc
                .push_commits(actor, "main", objects(&[&next]))
                .await
                .map(drop)
        }
        Shape::PushedMerge => {
            let (ours, theirs) = (head(h, "main").await, head(h, "f").await);
            let mut files = files_at(h, &ours).await;
            files.extend(files_at(h, &theirs).await);
            let merge = build_merge(&files, vec![ours, theirs], "merge f", 10);
            h.svc
                .push_commits(actor, "main", objects(&[&merge]))
                .await
                .map(drop)
        }
        Shape::PushedFastForward => {
            let tip = head(h, "f").await;
            let raw = h.svc.get_commit(&tip).await.unwrap().raw;
            let known = PushObjects {
                commits: vec![(tip, raw)],
                trees: Vec::new(),
            };
            h.svc.push_commits(actor, "main", known).await.map(drop)
        }
        Shape::MergeCommit | Shape::FastForward => h
            .svc
            .merge(
                actor,
                MergeRequest {
                    source: "f".into(),
                    target: None,
                    fast_forward: FastForward::Allow,
                    message: None,
                    expect_target: None,
                    resolutions: Vec::new(),
                },
            )
            .await
            .map(drop),
        Shape::PullMergeCommit | Shape::PullFastForward => h
            .svc
            .merge_pull(actor, 1, MergePull::default())
            .await
            .map(drop),
        Shape::Conversion => unreachable!("a conversion follows a policy commit"),
    }
}

/// Whether the store write names the branch head it builds on, so a commit landing on that branch in between is
/// refused by that check before the guard's.
fn moves_the_head_it_checks(shape: Shape) -> bool {
    !matches!(shape, Shape::Checkin | Shape::Changeset | Shape::Restore)
}

/// A shared path, or an exclusive one for a restore, which only exclusive paths have.
fn target_for(shape: Shape) -> RepoPath {
    if shape == Shape::Restore {
        path("Content/t.umap")
    } else {
        path("Source/t.txt")
    }
}

fn refused(shape: Shape, cell: &str, result: Result<(), PynError>, code: &str) {
    match result {
        Err(e) => assert_eq!(e.code(), code, "{shape:?} {cell}: {e}"),
        Ok(()) => panic!("{shape:?} {cell}: the write went through"),
    }
}

fn allowed(shape: Shape, cell: &str, result: Result<(), PynError>) {
    if let Err(e) = result {
        panic!("{shape:?} {cell}: {e}");
    }
}

async fn require_approvals(h: &Harness) {
    h.svc
        .set_review_rule(
            &admin("ada"),
            ReviewRule {
                required_approvals: 1,
                dismiss_stale_approvals: true,
                block_on_requested_changes: true,
            },
        )
        .await
        .unwrap();
}

async fn approve(h: &Harness, reviewer: &str) {
    h.svc
        .submit_review(
            &writer(reviewer),
            1,
            SubmitReview {
                state: ReviewState::Approve,
                body: String::new(),
                commit: None,
                comments: Vec::new(),
            },
        )
        .await
        .unwrap();
}

/// Whether the shape writes the target itself, or carries revisions of it, so the writer needs its lock.
fn needs_own_lock(shape: Shape) -> bool {
    !shape.merges_in() || shape == Shape::PushedFastForward
}

/// Whether the shape moves the target's pointer to a revision someone else made, which needs no lock of the writer.
fn moves_without_writing(shape: Shape) -> bool {
    shape.merges_in() && !needs_own_lock(shape)
}

/// Gives `name` the lock on an exclusive target when the shape needs the writer's own lock.
async fn lock_for(h: &Harness, shape: Shape, target: &RepoPath, name: &str) {
    if needs_own_lock(shape) && h.svc.mode_for(target) == Mode::Exclusive {
        let base = pointer(h, "main", target).await;
        h.svc
            .checkout_on("main", target, &user(name), base)
            .await
            .unwrap();
    }
}

async fn policy_commit(h: &Harness, text: &str) {
    let p = path(POLICY_PATH);
    let base = pointer(h, "main", &p).await;
    let c = blob(h, text).await;
    if base.is_some() {
        let holder = user("owner");
        let lock = h.svc.checkout_on("main", &p, &holder, base);
        lock.await.unwrap();
    }
    h.svc
        .checkin_on(
            "main",
            &who("owner"),
            &p,
            c,
            FileMode::Regular,
            base,
            "policy".into(),
        )
        .await
        .unwrap();
}

pub async fn the_rule_matrix_drives_every_write_path(_store: Store) {
    for (i, p) in WritePath::ALL.into_iter().enumerate() {
        assert_eq!(ordinal(p), i, "{p:?} is not where WritePath::ALL lists it");
        assert!(!shapes(p).is_empty(), "{p:?} has no shape in the matrix");
        for s in shapes(p) {
            assert_eq!(s.path(), p, "{s:?}");
        }
    }
    let mut names: Vec<&str> = WritePath::ALL.iter().map(|p| p.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), WritePath::ALL.len());
}

/// pyn#1747: once the rule requires approvals, the default branch takes direct writes only from an administrator,
/// and a pull request merges only when approved.
pub async fn every_write_path_holds_the_review_rule(store: Store) {
    for (n, shape) in written_shapes().into_iter().enumerate() {
        let target = target_for(shape);
        let h = fresh(&store, &format!("review-no-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        require_approvals(&h).await;
        lock_for(&h, shape, &target, "mallory").await;
        let code = if shape.pull() {
            "pull_approvals_required"
        } else {
            "review_required"
        };
        refused(
            shape,
            "unreviewed",
            run(&h, shape, &writer("mallory"), &target, "new").await,
            code,
        );
        assert_ne!(
            content_on(&h, "main", &target).await,
            Some(blob(&h, "new").await)
        );

        let h = fresh(&store, &format!("review-yes-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        require_approvals(&h).await;
        let actor = if shape.pull() {
            approve(&h, "bob").await;
            writer("mallory")
        } else {
            admin("ada")
        };
        lock_for(&h, shape, &target, actor.user.as_str()).await;
        let result = run(&h, shape, &actor, &target, "new").await;
        allowed(shape, "reviewed", result);
    }
}

/// A conversion follows the policy commit that was admitted; the review rule does not stop it halfway.
pub async fn a_conversion_follows_its_admitted_policy_commit(store: Store) {
    let h = fresh(&store, "review-conversion");
    let asset = path("Assets/a.bin");
    owner_put(&h, "main", &asset, "a").await;
    require_approvals(&h).await;
    h.svc
        .create_branch(&who("owner"), "f", Some("main"))
        .await
        .unwrap();
    owner_put(&h, "f", &path(POLICY_PATH), ASSETS_EXCLUSIVE).await;
    h.svc
        .open_pull(
            &who("owner"),
            OpenPull {
                title: "assets exclusive".into(),
                body: String::new(),
                draft: false,
                base: None,
                head: "f".into(),
            },
        )
        .await
        .unwrap();
    approve(&h, "bob").await;
    let editor = limited(
        "eve",
        &[
            Permission::Read,
            Permission::Checkin,
            Permission::EditPolicy,
        ],
    );
    h.svc
        .merge_pull(&editor, 1, MergePull::default())
        .await
        .unwrap();
    let rev = h.svc.revision_on("main", &asset).await.unwrap().unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));
    let message = super::said(&h.svc, &rev).await;
    assert!(message.starts_with("Convert to exclusive"), "{message}");
}

/// pyn#1751: no write moves an exclusive path someone else holds a live lock on, whether the lock was there first or
/// taken between the check and the write; a `force_unlock` holder unlocks first, then writes.
pub async fn every_write_path_holds_other_peoples_locks(store: Store) {
    let target = path("Content/t.umap");
    for (n, shape) in written_shapes().into_iter().enumerate() {
        let h = fresh(&store, &format!("locks-held-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        let base = pointer(&h, "main", &target).await;
        h.svc
            .checkout_on("main", &target, &user("bob"), base)
            .await
            .unwrap();
        let code = if shape.pull() {
            "pull_locks_held"
        } else {
            "lock_held"
        };
        refused(
            shape,
            "locked first",
            run(&h, shape, &writer("mallory"), &target, "new").await,
            code,
        );
        assert_eq!(pointer(&h, "main", &target).await, base, "{shape:?}");

        if moves_without_writing(shape) {
            let h = fresh(&store, &format!("locks-between-{n}"));
            prepare(&h, shape, &target, "new", false).await;
            let base = pointer(&h, "main", &target).await;
            let (svc, t) = (h.svc.clone(), target.clone());
            h.svc.before_next_write(shape.path(), async move {
                svc.checkout_on("main", &t, &user("bob"), base)
                    .await
                    .unwrap();
            });
            refused(
                shape,
                "locked in between",
                run(&h, shape, &writer("mallory"), &target, "new").await,
                "lock_held",
            );
            assert_eq!(pointer(&h, "main", &target).await, base, "{shape:?}");
        }

        let h = fresh(&store, &format!("locks-forced-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        let base = pointer(&h, "main", &target).await;
        h.svc
            .checkout_on("main", &target, &user("bob"), base)
            .await
            .unwrap();
        refused(
            shape,
            "force_unlock without unlocking",
            run(&h, shape, &forcer("fay"), &target, "new").await,
            code,
        );
        h.svc
            .force_unlock(&target, &user("fay"), "taking over")
            .await
            .unwrap();
        lock_for(&h, shape, &target, "fay").await;
        allowed(
            shape,
            "force_unlock, then write",
            run(&h, shape, &forcer("fay"), &target, "new").await,
        );

        let h = fresh(&store, &format!("locks-free-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        lock_for(&h, shape, &target, "mallory").await;
        let result = run(&h, shape, &writer("mallory"), &target, "new").await;
        allowed(shape, "no one else's lock", result);
        assert_eq!(
            content_on(&h, "main", &target).await,
            Some(blob(&h, if shape == Shape::Restore { "r1" } else { "new" }).await),
            "{shape:?}"
        );
    }
}

/// A conversion keeps a path's content, so a lock taken on the newly exclusive path does not stop it.
pub async fn a_conversion_is_not_stopped_by_a_lock(store: Store) {
    let h = fresh(&store, "locks-conversion");
    let asset = path("Assets/a.bin");
    owner_put(&h, "main", &asset, "a").await;
    let (svc, a) = (h.svc.clone(), asset.clone());
    h.svc.before_next_write(WritePath::Conversion, async move {
        let base = svc.revision_on("main", &a).await.unwrap().map(|r| r.id);
        svc.checkout_on("main", &a, &user("bob"), base)
            .await
            .unwrap();
    });
    policy_commit(&h, ASSETS_EXCLUSIVE).await;
    let rev = h.svc.revision_on("main", &asset).await.unwrap().unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));
    assert_eq!(
        h.svc
            .lock_of(&asset)
            .await
            .unwrap()
            .unwrap()
            .holder
            .account(),
        &user("bob")
    );
}

/// pyn#2326: the two files pyn reads in `.pyn/` are regular files on every write path that names a mode.
pub async fn a_file_pyn_reads_cannot_be_written_as_a_symbolic_link(store: Store) {
    for (name, file) in [
        (".pyn/ignore", "ignore"),
        (".pyn/pyn.toml", "pyn.toml"),
        ("sub/.pyn", "nested"),
        ("a/b/.PYN", "nested-case"),
    ] {
        let h = fresh(&store, &format!("link-{file}"));
        let target = path(name);
        let content = blob(&h, "target").await;
        let who = admin("ada");
        let checkin = h
            .svc
            .checkin_on(
                "main",
                &who,
                &target,
                content,
                FileMode::Symlink,
                None,
                "link".into(),
            )
            .await;
        assert_eq!(checkin.unwrap_err().code(), "invalid_request", "{name}");
        let entry = ChangeEntry {
            path: target.clone(),
            content,
            file_mode: FileMode::Symlink,
            base: None,
        };
        let changeset = h
            .svc
            .checkin_changes_on("main", &who, vec![entry], Vec::new(), "link".into())
            .await;
        assert_eq!(changeset.unwrap_err().code(), "invalid_request", "{name}");
    }
    let h = fresh(&store, "link-merge");
    let ignore = path(".pyn/ignore");
    put_on(&h, "main", "ada", &ignore, "base\n", None).await;
    h.svc
        .create_branch(&who("ada"), "feature", Some("main"))
        .await
        .unwrap();
    put_on(&h, "feature", "ada", &ignore, "theirs\n", Some(1)).await;
    put_on(&h, "main", "ada", &ignore, "ours\n", Some(1)).await;
    let link = blob(&h, "target").await;
    let merge = MergeRequest {
        source: "feature".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: vec![Resolution {
            path: ignore.clone(),
            content: link,
            file_mode: FileMode::Symlink,
        }],
    };
    let merged = h.svc.merge(&who("ada"), merge).await;
    assert_eq!(merged.unwrap_err().code(), "invalid_request");

    let h = fresh(&store, "link-push");
    let mut files = Files::new();
    let link = blob(&h, "target").await;
    files.insert(".pyn/ignore".into(), (FileMode::Symlink, link));
    let pushed = build(&files, None, "link", 1);
    let result = h
        .svc
        .push_commits_recorded(&who("ada"), "main", objects(&[&pushed]))
        .await;
    assert_eq!(result.unwrap_err().code(), "invalid_request");

    let h = fresh(&store, "link-elsewhere");
    let content = blob(&h, "target").await;
    h.svc
        .checkin_on(
            "main",
            &admin("ada"),
            &path("Source/link"),
            content,
            FileMode::Symlink,
            None,
            "link".into(),
        )
        .await
        .unwrap();
}

/// pyn#1752: no write brings a path every client refuses to materialize onto a branch, also when an older server
/// let it onto another branch; such a path can still be removed.
pub async fn every_write_path_refuses_a_path_no_client_can_write(store: Store) {
    for (n, shape) in written_shapes().into_iter().enumerate() {
        let (bad, good) = if shape == Shape::Restore {
            (path("Content/aux.umap"), path("Content/ok.umap"))
        } else {
            (path("Source/aux.txt"), path("Source/ok.txt"))
        };
        let h = fresh(&store, &format!("paths-bad-{n}"));
        prepare(&h, shape, &bad, "new", true).await;
        lock_for(&h, shape, &bad, "mallory").await;
        let before = h.svc.head_of("main").await.unwrap();
        refused(
            shape,
            "bad path",
            run(&h, shape, &writer("mallory"), &bad, "new").await,
            "invalid_path",
        );
        assert_eq!(h.svc.head_of("main").await.unwrap(), before, "{shape:?}");

        let h = fresh(&store, &format!("paths-good-{n}"));
        prepare(&h, shape, &good, "new", false).await;
        lock_for(&h, shape, &good, "mallory").await;
        let result = run(&h, shape, &writer("mallory"), &good, "new").await;
        allowed(shape, "good path", result);
    }
    // a restore is of an exclusive file only, and is admitted by the same check
    let shapes = written_shapes();
    for (n, shape) in shapes
        .into_iter()
        .filter(|s| *s != Shape::Restore)
        .enumerate()
    {
        let spelling = [".pyn/local_only/x", ".pyn/Local_Only/x", ".pyn/local_~1/x"][n % 3];
        let state = RepoPath::from_stored(spelling).unwrap();
        let h = fresh(&store, &format!("paths-local-{n}"));
        prepare(&h, shape, &state, "new", true).await;
        lock_for(&h, shape, &state, "mallory").await;
        refused(
            shape,
            "local state",
            run(&h, shape, &writer("mallory"), &state, "new").await,
            "invalid_path",
        );

        let h = fresh(&store, &format!("paths-shared-{n}"));
        let shared = path(".pyn/hooks/pre-commit");
        prepare(&h, shape, &shared, "new", false).await;
        lock_for(&h, shape, &shared, "mallory").await;
        let result = run(&h, shape, &writer("mallory"), &shared, "new").await;
        allowed(shape, "file of the pyn folder", result);
    }
    for bad in [
        ".pyn/local_only/config.toml",
        "sub/.pyn/local_only/config.toml",
        "a/.PYN/LOCAL_~1/x",
        ".pyn/Local_Only",
        ".pyn/local_only./config.toml",
        ".PYN/x",
        ".pyn/PYN.toml",
        "Content/CON.uasset",
        "a:b",
        "name.",
    ] {
        let h = fresh(&store, "paths-names");
        let c = blob(&h, "x").await;
        let err = h
            .svc
            .checkin(
                &writer("mallory"),
                &RepoPath::from_stored(bad).unwrap(),
                c,
                None,
                "x".into(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid_path", "{bad}: {err}");
    }

    let h = fresh(&store, "paths-cleanup");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    let bad = path("Source/aux.txt");
    legacy_put(&h, "main", &bad, "legacy").await;
    let base = pointer(&h, "main", &bad).await;
    h.svc
        .checkin_changes_on(
            "main",
            &writer("mallory"),
            Vec::new(),
            vec![Deletion {
                path: bad.clone(),
                base,
            }],
            "remove what no client can write".into(),
        )
        .await
        .unwrap();
    assert_eq!(pointer(&h, "main", &bad).await, None);
}

/// pyn#2383: local state already in history is kept by a push that leaves it alone and removed by one that drops it;
/// changing it is refused.
pub async fn old_local_state_is_kept_changed_never_and_removed_by_a_push(store: Store) {
    let old = RepoPath::from_stored("sub/.pyn/local_only/state").unwrap();
    let setup = |name: &str| {
        let h = fresh(&store, name);
        async move {
            owner_put(&h, "main", &path("Source/base.txt"), "base").await;
            legacy_put(&h, "main", &old_path(), "legacy").await;
            h
        }
    };
    fn old_path() -> RepoPath {
        RepoPath::from_stored("sub/.pyn/local_only/state").unwrap()
    }
    let h = setup("old-keep").await;
    let tip = head(&h, "main").await;
    let mut files = files_at(&h, &tip).await;
    assert!(files.contains_key(old.as_str()));
    set(&mut files, "Source/more.txt", blob(&h, "more").await);
    let next = build(&files, Some(tip), "leave it", 10);
    h.svc
        .push_commits(&writer("mallory"), "main", objects(&[&next]))
        .await
        .unwrap();

    let h = setup("old-change").await;
    let tip = head(&h, "main").await;
    let mut files = files_at(&h, &tip).await;
    set(&mut files, old.as_str(), blob(&h, "changed").await);
    let next = build(&files, Some(tip), "change it", 10);
    let err = h
        .svc
        .push_commits(&writer("mallory"), "main", objects(&[&next]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_path", "{err}");

    let h = setup("old-remove").await;
    let tip = head(&h, "main").await;
    let mut files = files_at(&h, &tip).await;
    files.remove(old.as_str());
    let next = build(&files, Some(tip), "remove it", 10);
    h.svc
        .push_commits(&writer("mallory"), "main", objects(&[&next]))
        .await
        .unwrap();
    assert_eq!(pointer(&h, "main", &old).await, None);
}

/// pyn#1747: the review state a write was let through under is checked again in its own transaction: a rule that
/// starts requiring approvals, or a request for changes on the pull request, between the check and the write refuses it.
pub async fn every_write_path_is_judged_under_the_review_state_it_writes_with(store: Store) {
    for (n, shape) in written_shapes().into_iter().enumerate() {
        let target = target_for(shape);
        let h = fresh(&store, &format!("review-moved-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        lock_for(&h, shape, &target, "mallory").await;
        let svc = h.svc.clone();
        if shape.pull() {
            require_approvals(&h).await;
            approve(&h, "bob").await;
            h.svc.before_next_write(shape.path(), async move {
                let changes = SubmitReview {
                    state: ReviewState::RequestChanges,
                    body: "not yet".into(),
                    commit: None,
                    comments: Vec::new(),
                };
                svc.submit_review(&writer("rita"), 1, changes)
                    .await
                    .unwrap();
            });
        } else {
            h.svc.before_next_write(shape.path(), async move {
                let rule = ReviewRule {
                    required_approvals: 1,
                    dismiss_stale_approvals: false,
                    block_on_requested_changes: false,
                };
                svc.set_review_rule(&admin("ada"), rule).await.unwrap();
            });
        }
        refused(
            shape,
            "review moved",
            run(&h, shape, &writer("mallory"), &target, "new").await,
            "policy_changed",
        );
        assert_ne!(
            content_on(&h, "main", &target).await,
            Some(blob(&h, "new").await)
        );
    }
}

/// pyn#1756: a write is judged under the policy inside its own transaction; a policy commit that lands between the
/// check and the write refuses it with `policy_changed` (or the stale-head code of a write that names its head), and
/// sending it again is judged under the new policy.
pub async fn every_write_path_is_judged_under_the_policy_it_writes_with(store: Store) {
    for (n, shape) in written_shapes().into_iter().enumerate() {
        let target = target_for(shape);
        let h = fresh(&store, &format!("policy-moved-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        lock_for(&h, shape, &target, "mallory").await;
        let svc = h.svc.clone();
        h.svc.before_next_write(shape.path(), async move {
            let p = path(POLICY_PATH);
            let c = svc.upload_blob(ASSETS_EXCLUSIVE.into()).await.unwrap();
            svc.checkin_on(
                "main",
                &who("owner"),
                &p,
                c,
                FileMode::Regular,
                None,
                "policy".into(),
            )
            .await
            .unwrap();
        });
        let code = if moves_the_head_it_checks(shape) {
            if shape.merges_in() && !matches!(shape, Shape::PushedMerge | Shape::PushedFastForward)
            {
                "merge_stale"
            } else {
                "not_fast_forward"
            }
        } else {
            "policy_changed"
        };
        refused(
            shape,
            "policy moved",
            run(&h, shape, &writer("mallory"), &target, "new").await,
            code,
        );
        assert_ne!(
            content_on(&h, "main", &target).await,
            Some(blob(&h, "new").await)
        );

        let h = fresh(&store, &format!("policy-still-{n}"));
        prepare(&h, shape, &target, "new", false).await;
        lock_for(&h, shape, &target, "mallory").await;
        let result = run(&h, shape, &writer("mallory"), &target, "new").await;
        allowed(shape, "policy unchanged", result);
    }

    let h = fresh(&store, "policy-retry");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    let asset = path("Assets/a.bin");
    owner_put(&h, "main", &asset, "old").await;
    let at = pointer(&h, "main", &asset).await;
    let svc = h.svc.clone();
    h.svc.before_next_write(WritePath::Checkin, async move {
        let p = path(POLICY_PATH);
        let c = svc.upload_blob(ASSETS_EXCLUSIVE.into()).await.unwrap();
        svc.checkin_on(
            "main",
            &who("owner"),
            &p,
            c,
            FileMode::Regular,
            None,
            "policy".into(),
        )
        .await
        .unwrap();
    });
    let c = blob(&h, "a").await;
    let err = h
        .svc
        .checkin(&writer("mallory"), &asset, c, at, "a".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PolicyChanged), "{err}");
    let err = h
        .svc
        .checkin(&writer("mallory"), &asset, c, at, "a".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
}

/// pyn#1756 for the writes that name their branch head: a policy commit on the default branch while a push, a merge
/// commit or a fast-forward into another branch is in flight leaves that head alone, and the guard refuses the write.
pub async fn a_policy_commit_refuses_writes_to_other_branches_in_flight(store: Store) {
    for (n, case) in ["push", "fast-forward", "merge commit"]
        .into_iter()
        .enumerate()
    {
        let h = fresh(&store, &format!("policy-branch-{n}"));
        owner_put(&h, "main", &path("Source/base.txt"), "base").await;
        for name in ["f", "g"] {
            h.svc
                .create_branch(&who("owner"), name, Some("main"))
                .await
                .unwrap();
        }
        owner_put(&h, "f", &path("Source/f.txt"), "f").await;
        if case == "merge commit" {
            owner_put(&h, "g", &path("Source/g.txt"), "g").await;
        }
        let svc = h.svc.clone();
        let via = if case == "push" {
            WritePath::Push
        } else {
            WritePath::Merge
        };
        h.svc.before_next_write(via, async move {
            let p = path(POLICY_PATH);
            let c = svc.upload_blob(ASSETS_EXCLUSIVE.into()).await.unwrap();
            svc.checkin_on(
                "main",
                &who("owner"),
                &p,
                c,
                FileMode::Regular,
                None,
                "policy".into(),
            )
            .await
            .unwrap();
        });
        let before = head(&h, "g").await;
        let result = if case == "push" {
            let mut files = files_at(&h, &before).await;
            set(&mut files, "Source/x.txt", blob(&h, "x").await);
            let next = build(&files, Some(before), "push to g", 60);
            h.svc
                .push_commits(&writer("mallory"), "g", objects(&[&next]))
                .await
                .map(drop)
        } else {
            h.svc
                .merge(
                    &writer("mallory"),
                    MergeRequest {
                        source: "f".into(),
                        target: Some("g".into()),
                        fast_forward: FastForward::Allow,
                        message: None,
                        expect_target: None,
                        resolutions: Vec::new(),
                    },
                )
                .await
                .map(drop)
        };
        match result {
            Err(e) => assert_eq!(e.code(), "policy_changed", "{case}: {e}"),
            Ok(()) => panic!("{case}: the write went through"),
        }
        assert_eq!(head(&h, "g").await, before, "{case}");
    }
}

/// pyn#1756: another server process that has not seen a policy commit judges a write under it all the same.
pub async fn a_write_on_a_stale_process_is_judged_under_the_stored_policy(store: Store) {
    let h = fresh(&store, "policy-replica");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    let asset = path("Assets/a.bin");
    owner_put(&h, "main", &asset, "old").await;
    let stale = replica(&h);
    stale.svc.load_policy().await.unwrap();
    policy_commit(&h, ASSETS_EXCLUSIVE).await;
    let at = pointer(&h, "main", &asset).await;
    assert_eq!(
        stale.svc.mode_for(&asset),
        Mode::Shared,
        "the cache is stale"
    );

    let c = blob(&stale, "a").await;
    let err = stale
        .svc
        .checkin(&writer("mallory"), &asset, c, at, "a".into())
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    let tip = head(&h, "main").await;
    let mut files = files_at(&h, &tip).await;
    set(&mut files, asset.as_str(), c);
    let next = build(&files, Some(tip), "asset", 20);
    let err = stale
        .svc
        .push_commits(&writer("mallory"), "main", objects(&[&next]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    h.svc.checkout(&asset, &user("mallory"), at).await.unwrap();
    let revs = stale
        .svc
        .push_commits(&writer("mallory"), "main", objects(&[&next]))
        .await
        .unwrap();
    assert_eq!(revs[0].mode, Some(Mode::Exclusive));
}

/// A push renaming a path into or out of an exclusive folder is refused while someone else holds the exclusive side,
/// and so is a fast-forward that carries the rename; with the lock free both land.
pub async fn renames_into_and_out_of_exclusive_paths_respect_locks(store: Store) {
    let h = fresh(&store, "renames");
    let (src, inside) = (path("Source/a.umap"), path("Content/a.umap"));
    let (held, outside) = (path("Content/b.umap"), path("Source/b.umap"));
    owner_put(&h, "main", &src, "a").await;
    owner_put(&h, "main", &held, "b").await;
    let tip = head(&h, "main").await;
    let files = files_at(&h, &tip).await;
    let renamed = |from: &RepoPath, to: &RepoPath, n: i64| {
        let mut moved = files.clone();
        let entry = moved.remove(from.as_str()).unwrap();
        moved.insert(to.to_string(), entry);
        build(&moved, Some(tip), "rename", n)
    };
    let (rename_in, rename_out) = (renamed(&src, &inside, 30), renamed(&held, &outside, 31));

    h.svc
        .create_branch(&who("owner"), "f", Some("main"))
        .await
        .unwrap();
    let base = pointer(&h, "main", &held).await;
    h.svc.checkout(&held, &user("owner"), base).await.unwrap();
    h.svc
        .push_commits(&who("owner"), "f", objects(&[&rename_out]))
        .await
        .unwrap();

    h.svc.checkout(&inside, &user("bob"), None).await.unwrap();
    h.svc.checkout(&held, &user("bob"), base).await.unwrap();
    for (name, commit) in [("into", &rename_in), ("out of", &rename_out)] {
        let err = h
            .svc
            .push_commits(&writer("mallory"), "main", objects(&[commit]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "lock_held", "rename {name}: {err}");
    }
    let fast_forward = MergeRequest {
        source: "f".into(),
        target: None,
        fast_forward: FastForward::Only,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    let err = h
        .svc
        .merge(&writer("mallory"), fast_forward.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "lock_held", "{err}");
    assert_eq!(head(&h, "main").await, tip);

    h.svc.release(&held, &user("bob")).await.unwrap();
    h.svc.release(&inside, &user("bob")).await.unwrap();
    h.svc.merge(&writer("mallory"), fast_forward).await.unwrap();
    assert_eq!(pointer(&h, "main", &held).await, None);
    assert!(pointer(&h, "main", &outside).await.is_some());

    h.svc
        .checkout(&inside, &user("mallory"), None)
        .await
        .unwrap();
    let tip = head(&h, "main").await;
    let mut moved = files_at(&h, &tip).await;
    let entry = moved.remove(src.as_str()).unwrap();
    moved.insert(inside.to_string(), entry);
    let rename_in = build(&moved, Some(tip), "rename into Content", 32);
    h.svc
        .push_commits(&writer("mallory"), "main", objects(&[&rename_in]))
        .await
        .unwrap();
    let rev = h.svc.revision_on("main", &inside).await.unwrap().unwrap();
    assert_eq!(rev.mode, Some(Mode::Exclusive));
}

/// A push that changes the policy judges its later commits under the new policy, and is a policy edit the review
/// rule and the policy permission both govern.
pub async fn a_policy_change_in_the_same_push_applies_to_the_rest_of_it(store: Store) {
    let h = fresh(&store, "push-policy");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    owner_put(&h, "main", &path("Assets/a.bin"), "old").await;
    let tip = head(&h, "main").await;
    let mut files = files_at(&h, &tip).await;
    set(&mut files, POLICY_PATH, blob(&h, ASSETS_EXCLUSIVE).await);
    let policy = build(&files, Some(tip), "assets exclusive", 40);
    set(&mut files, "Assets/a.bin", blob(&h, "a").await);
    let asset = build(&files, Some(policy.id), "asset", 41);
    let editor = limited(
        "eve",
        &[
            Permission::Read,
            Permission::Lock,
            Permission::Checkin,
            Permission::EditPolicy,
        ],
    );

    let err = h
        .svc
        .push_commits(&writer("mallory"), "main", objects(&[&policy, &asset]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::EditPolicy)),
        "{err}"
    );
    let err = h
        .svc
        .push_commits(&editor, "main", objects(&[&policy, &asset]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    require_approvals(&h).await;
    let err = h
        .svc
        .push_commits(&editor, "main", objects(&[&policy, &asset]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ReviewRequired { .. }), "{err}");
    assert_eq!(head(&h, "main").await, tip);
}

/// Two pushes from the same base: one lands whole, the other is refused whole, whether they race or one lands
/// between the other's check and write.
pub async fn concurrent_pushes_land_one_at_a_time(store: Store) {
    let h = fresh(&store, "push-race");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    let tip = head(&h, "main").await;
    let files = files_at(&h, &tip).await;
    let mut a = files.clone();
    set(&mut a, "Source/a.txt", blob(&h, "a").await);
    let a = build(&a, Some(tip), "a", 50);
    let mut b = files.clone();
    set(&mut b, "Source/b.txt", blob(&h, "b").await);
    let b = build(&b, Some(tip), "b", 51);

    let (one, two) = (h.svc.clone(), h.svc.clone());
    let (oa, ob) = (objects(&[&a]), objects(&[&b]));
    let ta = tokio::spawn(async move { one.push_commits(&who("alice"), "main", oa).await });
    let tb = tokio::spawn(async move { two.push_commits(&who("bob"), "main", ob).await });
    let (ra, rb) = (ta.await.unwrap(), tb.await.unwrap());
    assert!(ra.is_ok() != rb.is_ok(), "{ra:?} {rb:?}");
    let lost = ra.err().or(rb.err()).unwrap();
    assert_eq!(lost.code(), "not_fast_forward", "{lost}");
    let landed = head(&h, "main").await;
    assert!(landed == a.id || landed == b.id);

    let h = fresh(&store, "push-between");
    owner_put(&h, "main", &path("Source/base.txt"), "base").await;
    let tip = head(&h, "main").await;
    let files = files_at(&h, &tip).await;
    let mut a = files.clone();
    set(&mut a, "Source/a.txt", blob(&h, "a").await);
    let a = build(&a, Some(tip), "a", 52);
    let mut b = files;
    set(&mut b, "Source/b.txt", blob(&h, "b").await);
    let b = build(&b, Some(tip), "b", 53);
    let (svc, ob) = (h.svc.clone(), objects(&[&b]));
    h.svc.before_next_write(WritePath::Push, async move {
        svc.push_commits(&who("bob"), "main", ob).await.unwrap();
    });
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&a]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_fast_forward", "{err}");
    assert_eq!(head(&h, "main").await, b.id);
    h.svc.get_commit(&a.id).await.unwrap_err();
}

/// pyn#1747: a pull request merges exactly the head its approvals were judged at, even when its branch moves on
/// between the check and the merge.
pub async fn a_pull_request_merges_the_head_it_was_approved_at(store: Store) {
    for (n, shape) in [Shape::PullFastForward, Shape::PullMergeCommit]
        .into_iter()
        .enumerate()
    {
        let h = fresh(&store, &format!("pull-race-{n}"));
        let target = path("Source/t.txt");
        prepare(&h, shape, &target, "approved", false).await;
        require_approvals(&h).await;
        approve(&h, "bob").await;
        let approved = head(&h, "f").await;
        let svc = h.svc.clone();
        h.svc.before_next_write(WritePath::PullMerge, async move {
            let c = svc.upload_blob(b"sneaked in".to_vec()).await.unwrap();
            let p = path("Source/t.txt");
            let base = svc.revision_on("f", &p).await.unwrap().map(|r| r.id);
            svc.checkin_on(
                "f",
                &who("owner"),
                &p,
                c,
                FileMode::Regular,
                base,
                "late".into(),
            )
            .await
            .unwrap();
        });
        h.svc
            .merge_pull(&writer("mallory"), 1, MergePull::default())
            .await
            .unwrap();
        assert_eq!(
            content_on(&h, "main", &target).await,
            Some(blob(&h, "approved").await),
            "{shape:?}"
        );
        let main = h.svc.get_commit(&head(&h, "main").await).await.unwrap();
        assert!(
            main.id == approved || main.parents.get(1) == Some(&approved),
            "{shape:?}"
        );
        let pull = h.svc.get_pull(1).await.unwrap();
        assert_eq!(
            pull.frozen.map(|(_, head)| head),
            Some(approved),
            "{shape:?}"
        );
        assert_ne!(head(&h, "f").await, approved);
    }
}

const ALL_SHARED: &str = "[meta]\ndefault = \"shared\"\n";
const ASSETS_AND_POLICY: &str =
    "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Assets/\"]\n";

/// A repository where bob holds a lock under `Assets/`, over a store that can run a hook after a branch read.
async fn held_lock_repo(store: &Store, id: &str) -> (Harness, Arc<HookedMeta>) {
    let hooked = HookedMeta::over(store.clone());
    let h = fresh(&(hooked.clone() as Store), id);
    policy_commit(&h, ASSETS_AND_POLICY).await;
    let asset = path("Assets/a.bin");
    owner_put(&h, "main", &asset, "old").await;
    let at = pointer(&h, "main", &asset).await;
    h.svc
        .checkout_on("main", &asset, &user("bob"), at)
        .await
        .unwrap();
    (h, hooked)
}

/// The policy commit that makes everything shared, as a future to run once a hook is armed.
async fn share_everything(
    h: &Harness,
) -> impl Future<Output = crate::Result<crate::Revision>> + use<> {
    let p = path(POLICY_PATH);
    let base = pointer(h, "main", &p).await;
    let c = blob(h, ALL_SHARED).await;
    let holder = user("owner");
    let lock = h.svc.checkout_on("main", &p, &holder, base);
    lock.await.unwrap();
    let svc = h.svc.clone();
    async move {
        svc.checkin_on(
            "main",
            &who("owner"),
            &p,
            c,
            FileMode::Regular,
            base,
            "policy".into(),
        )
        .await
    }
}

/// pyn#2495: a request that loads the new policy between the commit and its writer's apply does not cost the change its
/// conversions and lock releases.
pub async fn a_policy_loaded_by_another_request_first_still_releases_its_locks(store: Store) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut raced = 0;
    for skip in 0..12 {
        let (h, hooked) = held_lock_repo(&store, &format!("policy-loaded-{skip}")).await;
        let write = share_everything(&h).await;
        let fired = Arc::new(AtomicBool::new(false));
        let (svc, seen) = (h.svc.clone(), fired.clone());
        hooked.after_branch_read(
            skip,
            Box::new(move || {
                Box::pin(async move {
                    svc.load_policy().await.unwrap();
                    seen.store(
                        svc.mode_for(&path("Assets/a.bin")) == Mode::Shared,
                        Ordering::SeqCst,
                    );
                })
            }),
        );
        write.await.unwrap();
        if fired.load(Ordering::SeqCst) {
            raced += 1;
        }
        assert!(h.svc.locks().await.unwrap().is_empty(), "skip {skip}");
        assert!(
            store.pending_policies(100).await.unwrap().is_empty(),
            "skip {skip}"
        );
    }
    assert!(
        raced > 0,
        "no run loaded the policy before its writer applied it"
    );
}

/// pyn#2495: a process that stops between the policy commit and its apply leaves the change owed, and any copy finishes it.
pub async fn a_policy_change_a_stopped_process_left_owed_is_applied_by_another(store: Store) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut stopped = 0;
    for skip in 0..12 {
        let (h, hooked) = held_lock_repo(&store, &format!("policy-stopped-{skip}")).await;
        let base = pointer(&h, "main", &path(POLICY_PATH)).await;
        let write = share_everything(&h).await;
        let fired = Arc::new(AtomicBool::new(false));
        let seen = fired.clone();
        hooked.after_branch_read(
            skip,
            Box::new(move || {
                Box::pin(async move {
                    seen.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                })
            }),
        );
        let task = tokio::spawn(write);
        while !fired.load(Ordering::SeqCst) && !task.is_finished() {
            tokio::task::yield_now().await;
        }
        if !fired.load(Ordering::SeqCst) {
            task.await.unwrap().unwrap();
            continue;
        }
        task.abort();
        let _ = task.await;
        hooked.after_branch_read(usize::MAX, Box::new(|| Box::pin(async {})));
        if pointer(&h, "main", &path(POLICY_PATH)).await == base {
            continue;
        }
        stopped += 1;
        assert_eq!(
            store.pending_policies(100).await.unwrap(),
            [h.svc.repo().clone()],
            "skip {skip}"
        );
        let other = replica(&h);
        let who = Principal::unrestricted(user("@policy-upgrade"));
        other.svc.apply_pending_policy(&who).await.unwrap();
        assert!(h.svc.locks().await.unwrap().is_empty(), "skip {skip}");
        assert!(
            store.pending_policies(100).await.unwrap().is_empty(),
            "skip {skip}"
        );
    }
    assert!(stopped > 0, "no run stopped after the commit");
}

const OTHER_EXCLUSIVE: &str = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Other/\"]\n";

/// The repository of `held_lock_repo` with a shared file under `Other/`, and the policy change that turns `Assets/` shared
/// and `Other/` exclusive, as a future to run once a hook is armed.
async fn converting_repo(
    store: &Store,
    id: &str,
) -> (
    Harness,
    Arc<HookedMeta>,
    impl Future<Output = crate::Result<crate::Revision>> + use<>,
) {
    let (h, hooked) = held_lock_repo(store, id).await;
    owner_put(&h, "main", &path("Other/b.txt"), "shared").await;
    let p = path(POLICY_PATH);
    let base = pointer(&h, "main", &p).await;
    let c = blob(&h, OTHER_EXCLUSIVE).await;
    let holder = user("owner");
    let lock = h.svc.checkout_on("main", &p, &holder, base);
    lock.await.unwrap();
    let svc = h.svc.clone();
    let write = async move {
        svc.checkin_on(
            "main",
            &who("owner"),
            &p,
            c,
            FileMode::Regular,
            base,
            "policy".into(),
        )
        .await
    };
    (h, hooked, write)
}

/// What the audit log holds about the policy change, one line per entry.
async fn policy_trail(h: &Harness) -> Vec<String> {
    let query = crate::AuditQuery {
        limit: 1000,
        ..Default::default()
    };
    let mut lines: Vec<String> = h
        .svc
        .audit(&query)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| {
            [
                crate::AuditAction::ModeConverted,
                crate::AuditAction::PolicyChanged,
                crate::AuditAction::VersionStranded,
            ]
            .iter()
            .any(|a| e.action == *a)
        })
        .map(|e| {
            let at = e.path.map(|p| p.to_string()).unwrap_or_default();
            format!("{} {at} {}", e.action, e.detail)
        })
        .collect();
    lines.sort();
    lines
}

/// pyn#2495: a change of policy cut short and applied again writes no entry twice and no second conversion revision, even
/// after the converted file was checked in.
pub async fn a_policy_change_cut_short_repeats_cleanly(store: Store) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let other = path("Other/b.txt");
    let who = Principal::unrestricted(user("@policy-upgrade"));
    let (mut cut_after_conversion, mut stopped) = (0, 0);
    for skip in 0..24 {
        let (h, hooked, write) = converting_repo(&store, &format!("policy-repeat-{skip}")).await;
        let fired = Arc::new(AtomicBool::new(false));
        let seen = fired.clone();
        hooked.after_branch_read(
            skip,
            Box::new(move || {
                Box::pin(async move {
                    seen.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                })
            }),
        );
        let task = tokio::spawn(write);
        while !fired.load(Ordering::SeqCst) && !task.is_finished() {
            tokio::task::yield_now().await;
        }
        if !fired.load(Ordering::SeqCst) {
            task.await.unwrap().unwrap();
            continue;
        }
        task.abort();
        let _ = task.await;
        hooked.after_branch_read(usize::MAX, Box::new(|| Box::pin(async {})));
        let history = |h: &Harness| {
            let (store, repo, other) = (h.store.clone(), h.svc.repo().clone(), other.clone());
            async move { store.history(&repo, &other, None).await.unwrap().len() }
        };
        if history(&h).await > 1 {
            cut_after_conversion += 1;
            // Checked in under the new policy before the change is applied again.
            owner_put(&h, "main", &other, "edited").await;
        }
        stopped += 1;
        let before = history(&h).await;
        h.svc.apply_pending_policy(&who).await.unwrap();
        let once = policy_trail(&h).await;
        assert!(history(&h).await <= before.max(2), "skip {skip}");
        let mut unique = once.clone();
        unique.dedup();
        assert_eq!(once, unique, "skip {skip}: an entry twice");
        let entry = format!("{} applied", super::policy_named(&h.svc, 2).await);
        let applied = once.iter().filter(|l| l.contains(&entry)).count();
        assert!(applied <= 1, "skip {skip}: {once:?}");
        // Another copy that lost the mark finds it all done.
        let again = history(&h).await;
        h.svc.apply_pending_policy(&who).await.unwrap();
        assert_eq!(history(&h).await, again, "skip {skip}");
        assert_eq!(policy_trail(&h).await, once, "skip {skip}");
        assert!(
            store.pending_policies(100).await.unwrap().is_empty(),
            "skip {skip}"
        );
    }
    assert!(
        stopped > 0 && cut_after_conversion > 0,
        "{stopped} {cut_after_conversion}"
    );
}

/// pyn#2495: two copies applying the same change of policy at once convert once: the second finds it applied.
pub async fn two_copies_applying_a_policy_change_at_once_apply_it_once(store: Store) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let other_path = path("Other/b.txt");
    let who = Principal::unrestricted(user("@policy-upgrade"));
    let mut paused = 0;
    for skip in 0..24 {
        let (h, hooked, write) = converting_repo(&store, &format!("policy-race-{skip}")).await;
        let fired = Arc::new(AtomicBool::new(false));
        let seen = fired.clone();
        hooked.after_branch_read(
            skip,
            Box::new(move || {
                Box::pin(async move {
                    seen.store(true, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                })
            }),
        );
        let task = tokio::spawn(write);
        while !fired.load(Ordering::SeqCst) && !task.is_finished() {
            tokio::task::yield_now().await;
        }
        if !fired.load(Ordering::SeqCst) {
            task.await.unwrap().unwrap();
            continue;
        }
        task.abort();
        let _ = task.await;
        let copy = replica(&h);
        if store.pending_policies(100).await.unwrap().is_empty() {
            continue;
        }
        // The first copy stops inside its apply, the second starts meanwhile.
        let held = Arc::new(tokio::sync::Notify::new());
        let (stop, seen) = (held.clone(), fired.clone());
        seen.store(false, Ordering::SeqCst);
        let first_fired = fired.clone();
        hooked.after_branch_read(
            0,
            Box::new(move || {
                Box::pin(async move {
                    first_fired.store(true, Ordering::SeqCst);
                    stop.notified().await;
                })
            }),
        );
        let (first, second) = (h.svc.clone(), copy.svc.clone());
        let (w1, w2) = (who.clone(), who.clone());
        let t1 = tokio::spawn(async move { first.apply_pending_policy(&w1).await });
        while !fired.load(Ordering::SeqCst) && !t1.is_finished() {
            tokio::task::yield_now().await;
        }
        if t1.is_finished() {
            t1.await.unwrap().unwrap();
            continue;
        }
        paused += 1;
        let t2 = tokio::spawn(async move { second.apply_pending_policy(&w2).await });
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        held.notify_one();
        t1.await.unwrap().unwrap();
        t2.await.unwrap().unwrap();
        let history = store
            .history(h.svc.repo(), &other_path, None)
            .await
            .unwrap();
        let ours = history.iter().filter(|r| !r.deleted).count();
        assert_eq!(ours, 2, "skip {skip}: converted twice");
        let mut trail = policy_trail(&h).await;
        trail.extend(policy_trail(&copy).await);
        let entry = format!("{} applied", super::policy_named(&h.svc, 2).await);
        let applied = trail.iter().filter(|l| l.contains(&entry)).count();
        assert_eq!(applied, 1, "skip {skip}: applied twice: {trail:?}");
        assert!(
            store.pending_policies(100).await.unwrap().is_empty(),
            "skip {skip}"
        );
    }
    assert!(paused > 0, "no copy stopped inside its apply");
}

/// pyn#2495: a release by path does not free a lock taken later, under a newer policy.
pub async fn a_policy_release_never_frees_a_newer_lock(store: Store) {
    let (h, _hooked) = held_lock_repo(&store, "policy-newer-lock").await;
    let asset = path("Assets/a.bin");
    let now = h.clock.now();
    let held = store
        .get_lock(h.svc.repo(), &asset, now)
        .await
        .unwrap()
        .unwrap();
    let stale = held.acquired_at - chrono::Duration::seconds(1);
    let kept = store
        .force_release_lock_with_events(h.svc.repo(), &asset, now, Some(stale), None, None)
        .await
        .unwrap();
    assert!(kept.is_none());
    assert!(
        store
            .get_lock(h.svc.repo(), &asset, now)
            .await
            .unwrap()
            .is_some()
    );
    let freed = store
        .force_release_lock_with_events(
            h.svc.repo(),
            &asset,
            now,
            Some(held.acquired_at),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(freed.map(|l| l.path), Some(asset));
}
