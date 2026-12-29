//! Submodule entries (pyn#2559): kept in the tree, listed as links, never files.

use std::sync::Arc;

use super::push::{Files, build, objects, set};
use super::{Harness, RULES, Store, blob, harness, harness_on, who};
use crate::RepoId;
use crate::memory::MemoryObjectStore;
use crate::service::{ChangeEntry, MergePull, OpenPull};
use crate::{
    ConflictKind, DiffOptions, FastForward, FetchQuery, FileMode, LinkChange, MergeOutcome,
    MergeReport, MergeRequest, Mode, ObjectId, PynError, RepoPath, Result, WritePath,
};

const SUB: &str = "Source/vendor/lib";

/// A SHA-1 commit id of another repository, padded as a SHA-256 tree holds it (pyn#2926).
fn other(n: u8) -> ObjectId {
    let mut bytes = [0; 32];
    bytes[..20].fill(n);
    ObjectId::from_bytes(crate::REPO_ALGORITHM, &bytes).unwrap()
}

fn link(files: &mut Files, n: u8) {
    files.insert(SUB.into(), (FileMode::Gitlink, other(n)));
}

fn moved(old: Option<u8>, new: Option<u8>, conflict: bool) -> LinkChange {
    LinkChange {
        path: RepoPath::new(SUB).unwrap(),
        old: old.map(other),
        new: new.map(other),
        conflict,
    }
}

async fn push(
    h: &Harness,
    branch: &str,
    files: &Files,
    parent: Option<ObjectId>,
    n: i64,
) -> ObjectId {
    let built = build(files, parent, "c", n);
    h.svc
        .push_commits(&who("alice"), branch, objects(&[&built]))
        .await
        .unwrap();
    built.id
}

async fn links_of(h: &Harness, at: &str, dir: &str) -> Vec<ObjectId> {
    let at = h.svc.read_at(None, Some(at)).await.unwrap();
    let dir = RepoPath::new(dir).unwrap();
    let found = h.svc.tree_links(&at, Some(&dir)).await.unwrap();
    found.into_iter().map(|l| l.commit).collect()
}

async fn sound(h: &Harness) {
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

pub async fn a_submodule_is_kept_and_is_no_file(store: Store) {
    let h = harness(store);
    let a = blob(&h, "a").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let base = push(&h, "main", &files, None, 1).await;
    link(&mut files, 1);
    let built = build(&files, Some(base), "add", 2);
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "main", objects(&[&built]))
        .await
        .unwrap();
    assert!(pushed.revisions.is_empty());
    let added = built.id;
    link(&mut files, 2);
    let after = push(&h, "main", &files, Some(added), 3).await;

    assert_eq!(links_of(&h, "main", "Source/vendor").await, [other(2)]);
    assert_eq!(h.svc.summary(10).await.unwrap().files, 1);
    let at = h.svc.read_at(None, None).await.unwrap();
    let listed = h.svc.files_at(&at, None, 100).await.unwrap();
    assert_eq!(listed.len(), 1);
    let folder = RepoPath::new("Source").unwrap();
    let children = h.svc.tree_at(&at, Some(&folder)).await.unwrap();
    let names: Vec<&str> = children.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["vendor", "a.cpp"]);
    let vendor = RepoPath::new("Source/vendor").unwrap();
    assert!(h.svc.tree_at(&at, Some(&vendor)).await.unwrap().is_empty());

    let log = h.svc.commits(None, None).await.unwrap().commits;
    assert_eq!(log.len(), 3);
    let versions = h.svc.commit_versions(&log).await.unwrap();
    assert_eq!(versions.iter().map(Vec::len).sum::<usize>(), 1);
    let diff = h.svc.commit_diff(&after, 3).await.unwrap();
    assert!(diff.files.is_empty());
    assert_eq!(diff.submodules, [moved(Some(1), Some(2), false)]);
    let compared = h.svc.compare(Some(&base.to_hex()), "main").await.unwrap();
    assert!(compared.changes.is_empty());
    assert_eq!(compared.submodules, [moved(None, Some(2), false)]);

    let page = h.svc.fetch(&FetchQuery::default()).await.unwrap();
    let sent: Vec<_> = page.commits.iter().flat_map(|c| c.trees.clone()).collect();
    for tree in &built.trees {
        assert!(
            sent.contains(tree),
            "a tree with the link is sent as pushed"
        );
    }
    assert!(
        h.svc
            .blobs_between(&after, Some(&base))
            .await
            .unwrap()
            .is_empty()
    );

    let path = RepoPath::new(SUB).unwrap();
    let alice = who("alice");
    let refused = h.svc.checkin_on(
        "main",
        &alice,
        &path,
        a,
        FileMode::Regular,
        None,
        "over".into(),
    );
    assert!(matches!(refused.await, Err(PynError::InvalidRequest(_))));

    files.remove(SUB);
    push(&h, "main", &files, Some(after), 4).await;
    assert!(links_of(&h, "main", "Source").await.is_empty());
    sound(&h).await;
}

pub async fn an_import_keeps_the_submodules_of_its_history(store: Store) {
    let h = harness(store);
    let a = blob(&h, "a").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    link(&mut files, 1);
    let first = build(&files, None, "with", 1);
    files.remove(SUB);
    let second = build(&files, Some(first.id), "dropped", 2);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap();
    assert_eq!(
        links_of(&h, &first.id.to_hex(), "Source/vendor").await,
        [other(1)]
    );
    let diff = h.svc.commit_diff(&second.id, 3).await.unwrap();
    assert_eq!(diff.submodules, [moved(Some(1), None, false)]);
    sound(&h).await;
}

/// `main` and `side` from a base holding the submodule at 1, each with its own next commit.
async fn diverged(h: &Harness, ours: u8, theirs: u8) {
    let (a, b) = (blob(h, "a").await, blob(h, "b").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    link(&mut files, 1);
    let base = push(h, "main", &files, None, 1).await;
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    let mut side = files.clone();
    link(&mut side, theirs);
    push(h, "side", &side, Some(base), 2).await;
    set(&mut files, "Source/b.cpp", b);
    link(&mut files, ours);
    push(h, "main", &files, Some(base), 3).await;
    let open = OpenPull {
        base: Some("main".into()),
        head: "side".into(),
        title: "move".into(),
        body: String::new(),
        draft: false,
    };
    h.svc.open_pull(&who("alice"), open).await.unwrap();
}

pub async fn a_merge_takes_the_side_that_moved_a_submodule(store: Store) {
    let h = harness(store);
    diverged(&h, 1, 2).await;
    let diff = h
        .svc
        .pull_diff(1, DiffOptions::default().context)
        .await
        .unwrap();
    assert!(diff.files.is_empty());
    assert_eq!(diff.submodules, [moved(Some(1), Some(2), false)]);
    let detail = h.svc.pull_detail(1).await.unwrap();
    assert_eq!(detail.mergeability.unwrap().outcome, MergeOutcome::Merge);
    h.svc
        .merge_pull(&who("alice"), 1, MergePull::default())
        .await
        .unwrap();
    assert_eq!(links_of(&h, "main", "Source/vendor").await, [other(2)]);
    let at = h.svc.read_at(None, None).await.unwrap();
    assert_eq!(h.svc.files_at(&at, None, 100).await.unwrap().len(), 2);
    sound(&h).await;
}

pub async fn a_submodule_both_sides_moved_is_not_merged(store: Store) {
    let h = harness(store);
    diverged(&h, 3, 2).await;
    let detail = h.svc.pull_detail(1).await.unwrap();
    assert_eq!(
        detail.mergeability.as_ref().unwrap().outcome,
        MergeOutcome::Conflicted
    );
    let refused = h
        .svc
        .merge_pull(&who("alice"), 1, MergePull::default())
        .await;
    let path = RepoPath::new(SUB).unwrap();
    assert!(matches!(refused, Err(PynError::SubmoduleConflict(p)) if p == [path.clone()]));
    let listed = detail.mergeability.unwrap().conflicts;
    assert_eq!(listed, [(path, Mode::Shared, ConflictKind::Binary)]);
    // Never a report: one with no file conflicts reads as a clean merge to an older client.
    let preview = merge_side(&h, true).await;
    assert!(
        matches!(preview, Err(PynError::SubmoduleConflict(_))),
        "{preview:?}"
    );
    assert_eq!(links_of(&h, "main", "Source/vendor").await, [other(3)]);
}

/// An exclusive path, so it can be locked before anything is there.
const HELD: &str = "Content/lib";

/// A repository of its own for each case of one test.
fn fresh(store: &Store, n: usize) -> Harness {
    let objects = Arc::new(MemoryObjectStore::new());
    let repo = RepoId::new(format!("game{n}"));
    harness_on(store.clone(), objects, repo, RULES)
}

async fn lock(h: &Harness, path: &str) {
    let path = RepoPath::new(path).unwrap();
    h.svc
        .checkout(&path, &crate::UserId::new("bob"), None)
        .await
        .unwrap();
}

async fn try_push(
    h: &Harness,
    branch: &str,
    files: &Files,
    parent: Option<ObjectId>,
    n: i64,
) -> Result<()> {
    let built = build(files, parent, "c", n);
    let pushed = h
        .svc
        .push_commits(&who("alice"), branch, objects(&[&built]))
        .await;
    pushed.map(drop)
}

async fn merge_side(h: &Harness, preview: bool) -> Result<MergeReport> {
    let request = MergeRequest {
        source: "side".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    match preview {
        true => h.svc.merge_preview(&request).await,
        false => h.svc.merge(&who("alice"), request).await,
    }
}

fn held_by_bob<T: std::fmt::Debug>(result: Result<T>) {
    assert!(
        matches!(&result, Err(PynError::LockHeld { path, .. }) if path.as_str() == HELD),
        "{result:?}"
    );
}

/// `main` with `Source/a.cpp` and `side` branched from it with `change` applied.
async fn branched(h: &Harness, base: &Files, change: &Files) -> (Files, ObjectId) {
    let start = push(h, "main", base, None, 1).await;
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    push(h, "side", change, Some(start), 2).await;
    (base.clone(), start)
}

async fn plain(h: &Harness) -> Files {
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(h, "a").await);
    files
}

pub async fn a_lock_stops_a_push_that_writes_a_submodule(store: Store) {
    let h = harness(store);
    let mut files = plain(&h).await;
    lock(&h, HELD).await;
    let mut with = files.clone();
    with.insert(HELD.into(), (FileMode::Gitlink, other(1)));
    held_by_bob(try_push(&h, "main", &with, None, 1).await);
    let base = push(&h, "main", &files, None, 2).await;
    held_by_bob(try_push(&h, "main", &with, Some(base), 3).await);

    let path = RepoPath::new(HELD).unwrap();
    h.svc
        .release(&path, &crate::UserId::new("bob"))
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    let added = push(&h, "main", &with, Some(base), 4).await;
    // Taken on a branch without the submodule.
    h.svc
        .checkout_on("side", &path, &crate::UserId::new("bob"), None)
        .await
        .unwrap();
    with.insert(HELD.into(), (FileMode::Gitlink, other(2)));
    held_by_bob(try_push(&h, "main", &with, Some(added), 5).await);
    files.remove(HELD);
    held_by_bob(try_push(&h, "main", &files, Some(added), 6).await);
}

pub async fn a_lock_stops_a_merge_that_writes_a_submodule(store: Store) {
    let h = harness(store);
    let mut files = plain(&h).await;
    let mut side = files.clone();
    side.insert(HELD.into(), (FileMode::Gitlink, other(1)));
    let (_, base) = branched(&h, &files, &side).await;
    set(&mut files, "Source/b.cpp", blob(&h, "b").await);
    push(&h, "main", &files, Some(base), 3).await;
    lock(&h, HELD).await;
    held_by_bob(merge_side(&h, false).await);
    assert!(links_of(&h, "main", "Content").await.is_empty());
}

pub async fn a_pull_lists_the_lock_on_a_submodule_it_changes(store: Store) {
    let h = harness(store);
    let files = plain(&h).await;
    let mut side = files.clone();
    side.insert(HELD.into(), (FileMode::Gitlink, other(1)));
    branched(&h, &files, &side).await;
    let open = OpenPull {
        base: Some("main".into()),
        head: "side".into(),
        title: "add".into(),
        body: String::new(),
        draft: false,
    };
    h.svc.open_pull(&who("alice"), open).await.unwrap();
    lock(&h, HELD).await;
    let locks = h.svc.pull_detail(1).await.unwrap().locks;
    let held: Vec<&str> = locks.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(held, [HELD]);
    let refused = h
        .svc
        .merge_pull(&who("alice"), 1, MergePull::default())
        .await;
    assert!(
        matches!(&refused, Err(PynError::PullLocksHeld(p)) if p[0].path.as_str() == HELD),
        "{refused:?}"
    );
}

pub async fn a_lock_stops_a_fast_forward_that_writes_a_submodule(store: Store) {
    let h = harness(store);
    let files = plain(&h).await;
    let mut side = files.clone();
    side.insert(HELD.into(), (FileMode::Gitlink, other(1)));
    branched(&h, &files, &side).await;
    lock(&h, HELD).await;
    held_by_bob(merge_side(&h, false).await);
    assert!(links_of(&h, "main", "Content").await.is_empty());
}

pub async fn a_submodule_pushed_during_a_write_is_not_written_over(store: Store) {
    for (n, (via, path)) in [
        (WritePath::Checkin, SUB),
        (WritePath::Changeset, SUB),
        (WritePath::Checkin, "Source/vendor"),
    ]
    .into_iter()
    .enumerate()
    {
        let h = fresh(&store, n);
        let mut files = plain(&h).await;
        let base = push(&h, "main", &files, None, 1).await;
        link(&mut files, 1);
        let (svc, built) = (h.svc.clone(), build(&files, Some(base), "add", 2));
        h.svc.before_next_write(via, async move {
            svc.push_commits(&who("alice"), "main", objects(&[&built]))
                .await
                .unwrap();
        });
        let content = blob(&h, "over").await;
        let path = RepoPath::new(path).unwrap();
        let written = match via {
            WritePath::Changeset => {
                let entry = ChangeEntry {
                    path,
                    content,
                    file_mode: FileMode::Regular,
                    base: None,
                };
                let who = who("alice");
                let done =
                    h.svc
                        .checkin_changes_on("main", &who, vec![entry], Vec::new(), "m".into());
                done.await.map(drop)
            }
            _ => {
                let who = who("alice");
                let done = h.svc.checkin_on(
                    "main",
                    &who,
                    &path,
                    content,
                    FileMode::Regular,
                    None,
                    "over".into(),
                );
                done.await.map(drop)
            }
        };
        assert!(
            matches!(written, Err(PynError::InvalidRequest(_))),
            "{written:?}"
        );
        assert_eq!(links_of(&h, "main", "Source/vendor").await, [other(1)]);
    }
}

pub async fn a_submodule_no_client_can_write_is_refused(store: Store) {
    let h = harness(store);
    let files = plain(&h).await;
    for (n, name) in ["aux", "a:b", ".pyn", "pyn~1"].into_iter().enumerate() {
        let mut with = files.clone();
        with.insert(name.into(), (FileMode::Gitlink, other(1)));
        let refused = try_push(&h, "main", &with, None, n as i64).await;
        assert!(
            matches!(&refused, Err(e) if e.code() == "invalid_path"),
            "{name}: {refused:?}"
        );
    }
    let base = push(&h, "main", &files, None, 9).await;
    let mut with = files.clone();
    with.insert("aux".into(), (FileMode::Gitlink, other(1)));
    let refused = try_push(&h, "main", &with, Some(base), 10).await;
    assert!(
        matches!(&refused, Err(e) if e.code() == "invalid_path"),
        "{refused:?}"
    );
}

pub async fn a_merge_that_puts_a_file_over_a_submodule_says_so_in_preview(store: Store) {
    for (n, file) in ["Source/vendor", "Source/vendor/lib/x"]
        .into_iter()
        .enumerate()
    {
        let h = fresh(&store, n);
        let mut files = plain(&h).await;
        let mut side = files.clone();
        link(&mut side, 1);
        let (_, base) = branched(&h, &files, &side).await;
        set(&mut files, file, blob(&h, "f").await);
        push(&h, "main", &files, Some(base), 3).await;
        // The same refusal either way: a preview never promises what the merge refuses.
        let refused = merge_side(&h, true).await.unwrap_err();
        assert!(
            matches!(
                refused,
                PynError::InvalidRequest(_) | PynError::SubmoduleConflict(_)
            ),
            "{file}: {refused:?}"
        );
        let merged = merge_side(&h, false).await.unwrap_err();
        assert_eq!(refused.to_string(), merged.to_string(), "{file}");
    }
}

/// A submodule replaced by a file or a folder, and the other way around, on one side only.
pub async fn a_merge_turns_a_submodule_into_files_and_back(store: Store) {
    for (n, (from, to)) in [
        (None, "Source/vendor/lib"),
        (None, "Source/vendor/lib/x"),
        (Some("Source/vendor/lib"), ""),
        (Some("Source/vendor/lib/x"), ""),
    ]
    .into_iter()
    .enumerate()
    {
        let h = fresh(&store, n);
        let content = blob(&h, "f").await;
        let mut files = plain(&h).await;
        match from {
            Some(file) => set(&mut files, file, content),
            None => link(&mut files, 1),
        }
        let mut side = files.clone();
        match from {
            Some(file) => {
                side.remove(file);
                link(&mut side, 1);
            }
            None => {
                side.remove(SUB);
                set(&mut side, to, content);
            }
        }
        let (_, base) = branched(&h, &files, &side).await;
        set(&mut files, "Source/b.cpp", content);
        push(&h, "main", &files, Some(base), 3).await;
        assert_eq!(
            merge_side(&h, true).await.unwrap().outcome,
            MergeOutcome::Merge
        );
        merge_side(&h, false).await.unwrap();
        let held = links_of(&h, "main", "Source/vendor").await;
        assert_eq!(held.len(), usize::from(from.is_some()), "{from:?} {to}");
        let at = h.svc.read_at(None, None).await.unwrap();
        let listed = h.svc.files_at(&at, None, 100).await.unwrap();
        assert_eq!(
            listed.len(),
            2 + usize::from(from.is_none()),
            "{from:?} {to}"
        );
        sound(&h).await;
    }
}
