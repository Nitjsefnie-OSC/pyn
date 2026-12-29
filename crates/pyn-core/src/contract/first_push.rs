//! The first push to a repository with no commits is an import (decision #2274): merges and side-branch policy
//! commits are accepted and no lock is asked for, all or nothing.

use super::push::{Built, Files, build, build_merge, objects, set};
use super::{Harness, Store, blob, harness, path, user, who};
use crate::enforce::WritePath;
use crate::{Mode, ObjectId, PynError};

const MAP: &str = "Content/e.umap";
const POLICY: &str = ".pyn/pyn.toml";

async fn push(h: &Harness, who_: &str, parts: &[&Built]) -> Result<crate::Pushed, PynError> {
    h.svc
        .push_commits_recorded(&who(who_), "main", objects(parts))
        .await
}

async fn head(h: &Harness) -> Option<ObjectId> {
    h.svc.head_of("main").await.unwrap()
}

async fn untouched(h: &Harness, parts: &[&Built]) {
    assert_eq!(head(h).await, None);
    assert!(h.svc.history(&path(MAP)).await.unwrap().is_empty());
    assert!(h.svc.commits(None, None).await.unwrap().commits.is_empty());
    for part in parts {
        assert!(h.svc.get_commit(&part.id).await.is_err(), "stored");
    }
}

async fn verified(h: &Harness) {
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    super::counts::counts_agree_with_snapshots(h).await;
}

pub(super) struct History {
    root: Built,
    side: Built,
    side2: Built,
    local: Built,
    merge: Built,
    files: Files,
}

impl History {
    pub(super) fn all(&self) -> [&Built; 5] {
        [
            &self.root,
            &self.side,
            &self.side2,
            &self.local,
            &self.merge,
        ]
    }
}

/// A root, a side line editing the exclusive map twice, a local line editing it too, and the merge that settles it.
pub(super) async fn history(h: &Harness) -> History {
    let (text, e0) = (blob(h, "1\n2\n3\n").await, blob(h, "e0").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", text);
    set(&mut files, MAP, e0);
    let root = build(&files, None, "root", 1);
    let mut side_files = files.clone();
    set(&mut side_files, MAP, blob(h, "e1").await);
    let side = build(&side_files, Some(root.id), "side one", 2);
    set(&mut side_files, MAP, blob(h, "e2").await);
    let side2 = build(&side_files, Some(side.id), "side two", 3);
    let mut local_files = files.clone();
    set(&mut local_files, MAP, blob(h, "e3").await);
    set(
        &mut local_files,
        "Source/a.cpp",
        blob(h, "1\n2\n3\n4\n").await,
    );
    let local = build(&local_files, Some(root.id), "local", 4);
    set(&mut local_files, MAP, blob(h, "e4").await);
    let merge = build_merge(&local_files, vec![local.id, side2.id], "merge", 5);
    History {
        root,
        side,
        side2,
        local,
        merge,
        files: local_files,
    }
}

pub async fn a_first_push_with_merges_and_exclusive_edits_needs_no_lock(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    let pushed = push(&h, "alice", &g.all()).await.unwrap();
    assert_eq!(head(&h).await, Some(g.merge.id));
    assert_eq!(pushed.commits, 5);
    for part in g.all() {
        let stored = h.svc.get_commit(&part.id).await.unwrap();
        assert_eq!(stored.raw, part.raw, "ids and bytes are kept");
    }
    // One revision per edit, in the order the commits came.
    let history = h.svc.history(&path(MAP)).await.unwrap();
    let mut seen: Vec<_> = history.iter().map(|r| (r.id.0, r.content)).collect();
    seen.sort_by_key(|(id, _)| *id);
    let wanted: Vec<_> = ["e0", "e1", "e2", "e3", "e4"]
        .iter()
        .enumerate()
        .map(|(i, text)| (i as u64 + 1, pyn_object_id(text)))
        .collect();
    assert_eq!(seen, wanted);
    assert_eq!(
        h.svc.head(&path(MAP)).await.unwrap().unwrap().id.0,
        5,
        "the merge's resolution is the newest"
    );
    assert!(h.svc.locks().await.unwrap().is_empty());
    verified(&h).await;
    let report = h.svc.verify(None, false).await.unwrap();
    assert_eq!(report.commits, 5);
}

fn pyn_object_id(text: &str) -> ObjectId {
    pyn_object::hash_object(
        pyn_object::Algorithm::Sha256,
        pyn_object::Kind::Blob,
        text.as_bytes(),
    )
    .unwrap()
}

pub async fn commits_list_in_git_order_whatever_order_they_arrived(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    let arrival = [&g.root, &g.local, &g.side, &g.side2, &g.merge];
    push(&h, "alice", &arrival).await.unwrap();
    let want = [&g.merge, &g.local, &g.side2, &g.side, &g.root].map(|b| b.id);
    let page = h.svc.commits(None, Some(2)).await.unwrap();
    let got: Vec<_> = page.commits.iter().map(|c| c.id).collect();
    assert_eq!((got, page.next), (want[..2].to_vec(), Some(want[1])));
    let rest = h.svc.commits(page.next.as_ref(), Some(10)).await.unwrap();
    let got: Vec<_> = rest.commits.iter().map(|c| c.id).collect();
    assert_eq!((got, rest.next), (want[2..].to_vec(), None));
    let filter = crate::CommitFilter {
        grep: Some("side".into()),
        ..Default::default()
    };
    let found = h
        .svc
        .commits_filtered("main", None, &filter, None, Some(10))
        .await
        .unwrap();
    let got: Vec<_> = found.commits.iter().map(|c| c.id).collect();
    assert_eq!(got, vec![g.side2.id, g.side.id]);
}

pub async fn the_push_after_an_import_is_judged_as_any_push(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    push(&h, "alice", &g.all()).await.unwrap();
    let mut files = g.files.clone();
    set(&mut files, MAP, blob(&h, "e5").await);
    let next = build(&files, Some(g.merge.id), "next", 6);
    let err = push(&h, "alice", &[&next]).await.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    assert_eq!(head(&h).await, Some(g.merge.id));
}

/// A root with a docs folder, a side line adding `policy`, a local line, and the merge of the side into the local one.
async fn with_side_policy(h: &Harness, policy: &str) -> Vec<Built> {
    let mut base = Files::new();
    set(&mut base, "Source/a.cpp", blob(h, "1\n").await);
    set(&mut base, "Docs/a.md", blob(h, "doc\n").await);
    let root = build(&base, None, "root", 1);
    let policy = blob(h, policy).await;
    let mut side_files = base.clone();
    set(&mut side_files, POLICY, policy);
    let side = build(&side_files, Some(root.id), "side policy", 2);
    let mut local_files = base.clone();
    set(&mut local_files, "Docs/b.md", blob(h, "other\n").await);
    let local = build(&local_files, Some(root.id), "local", 3);
    set(&mut local_files, POLICY, policy);
    let merge = build_merge(&local_files, vec![local.id, side.id], "merge", 4);
    vec![root, side, local, merge]
}

pub async fn a_policy_changed_on_a_side_branch_is_in_effect_after_the_import(store: Store) {
    let h = harness(store);
    let policy = "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"Content/\", \"Docs/\"]\n";
    let built = with_side_policy(&h, policy).await;
    assert_eq!(h.svc.mode_for(&path("Docs/a.md")), Mode::Shared);
    let parts: Vec<&Built> = built.iter().collect();
    push(&h, "alice", &parts).await.unwrap();
    assert_eq!(head(&h).await, Some(built[3].id));
    assert_eq!(h.svc.mode_for(&path("Docs/a.md")), Mode::Exclusive);
    let policy_rev = h.svc.head(&path(POLICY)).await.unwrap().unwrap();
    assert_eq!(policy_rev.commit, built[1].id, "the side commit's revision");
    assert_eq!(policy_rev.mode, Some(Mode::Exclusive));
    let docs = h.svc.history(&path("Docs/a.md")).await.unwrap();
    assert_eq!(docs.len(), 1, "no conversion revision");
    assert_eq!(docs[0].mode, Some(Mode::Exclusive));
    assert_eq!(
        h.svc.commits(None, None).await.unwrap().commits.len(),
        4,
        "the server adds no commit of its own"
    );
    verified(&h).await;
}

pub async fn a_policy_that_does_not_validate_at_the_tip_refuses_the_import(store: Store) {
    let h = harness(store);
    let built = with_side_policy(&h, "this is not [valid toml").await;
    let parts: Vec<&Built> = built.iter().collect();
    let err = push(&h, "alice", &parts).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRules(_)), "{err}");
    untouched(&h, &parts).await;
    assert_eq!(h.svc.mode_for(&path("Docs/a.md")), Mode::Shared);

    // The repository is still empty, so the next first push is an import again.
    let g = history(&h).await;
    push(&h, "alice", &g.all()).await.unwrap();
}

pub async fn unrelated_histories_come_in_one_import(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a\n").await, blob(&h, "b\n").await);
    let mut one = Files::new();
    set(&mut one, "Source/a.cpp", a);
    let root = build(&one, None, "root", 1);
    let mut two = Files::new();
    set(&mut two, "Source/b.cpp", b);
    let other = build(&two, None, "other root", 2);
    let mut joined = one.clone();
    set(&mut joined, "Source/b.cpp", b);
    let merge = build_merge(&joined, vec![root.id, other.id], "join", 3);
    // A second root outside any merge is no part of the line.
    let err = push(&h, "alice", &[&root, &other]).await.unwrap_err();
    assert!(matches!(err, PynError::PushInvalid(_)), "{err}");
    untouched(&h, &[&root, &other]).await;

    let pushed = push(&h, "alice", &[&root, &other, &merge]).await.unwrap();
    assert_eq!(pushed.commits, 3);
    assert_eq!(head(&h).await, Some(merge.id));
    h.svc.get_commit(&other.id).await.unwrap();
    assert!(h.svc.read(&path("Source/b.cpp"), None).await.is_ok());
    verified(&h).await;
}

pub async fn an_import_may_hold_a_root_over_the_commit_cap(store: Store) {
    let h = harness(store);
    let id = blob(&h, "x").await;
    let mut files = Files::new();
    for i in 0..=crate::MAX_COMMIT_CHANGES {
        set(&mut files, &format!("Bulk/f{i:06}.txt"), id);
    }
    let big = build(&files, None, "root over the cap", 1);
    let pushed = push(&h, "alice", &[&big]).await.unwrap();
    assert_eq!(pushed.revisions.len(), crate::MAX_COMMIT_CHANGES + 1);
    assert_eq!(head(&h).await, Some(big.id));
    verified(&h).await;
}

pub async fn an_import_may_hold_more_merges_than_a_push(store: Store) {
    let h = harness(store);
    let (a, b, c) = (
        blob(&h, "a\n").await,
        blob(&h, "b\n").await,
        blob(&h, "c\n").await,
    );
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let root = build(&files, None, "root", 1);
    let mut side_files = files.clone();
    set(&mut side_files, "Source/b.cpp", b);
    let side = build(&side_files, Some(root.id), "side", 2);
    let mut ours = files.clone();
    set(&mut ours, "Source/c.cpp", c);
    let local = build(&ours, Some(root.id), "local", 3);
    set(&mut ours, "Source/b.cpp", b);
    let mut parts = vec![root, side.clone_of(), local];
    for n in 0..=crate::MAX_PUSH_MERGES {
        let prev = parts.last().unwrap().id;
        parts.push(build_merge(
            &ours,
            vec![prev, side.id],
            &format!("merge {n}"),
            4 + n as i64,
        ));
    }
    let refs: Vec<&Built> = parts.iter().collect();
    push(&h, "alice", &refs).await.unwrap();
    assert_eq!(head(&h).await, parts.last().map(|p| p.id));
    verified(&h).await;
}

pub async fn a_refused_import_leaves_the_repository_empty(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    let parts = g.all();
    h.svc
        .checkout(&path(MAP), &user("bob"), None)
        .await
        .unwrap();
    let err = push(&h, "alice", &parts).await.unwrap_err();
    assert!(matches!(err, PynError::LockHeld { .. }), "{err}");
    untouched(&h, &parts).await;
    assert_eq!(
        h.svc.locks().await.unwrap().len(),
        1,
        "the other person's lock is kept"
    );

    let mut files = Files::new();
    set(
        &mut files,
        "Source/gone.cpp",
        pyn_object_id("never uploaded"),
    );
    let missing = build(&files, None, "missing blob", 6);
    let err = push(&h, "alice", &[&missing]).await.unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");
    untouched(&h, &[&missing]).await;

    h.svc.release(&path(MAP), &user("bob")).await.unwrap();
    push(&h, "alice", &parts).await.unwrap();
    verified(&h).await;
}

pub async fn the_importers_own_lock_is_used_up_by_the_import(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    h.svc
        .checkout(&path(MAP), &user("alice"), None)
        .await
        .unwrap();
    push(&h, "alice", &g.all()).await.unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn a_commit_made_meanwhile_turns_the_import_off(store: Store) {
    let h = harness(store);
    let g = history(&h).await;
    let mut other = Files::new();
    set(&mut other, "Source/z.cpp", blob(&h, "z").await);
    let landed = build(&other, None, "landed first", 9);
    let (svc, first) = (h.svc.clone(), objects(&[&landed]));
    h.svc.before_next_write(WritePath::Push, async move {
        svc.push_commits(&who("bob"), "main", first).await.unwrap();
    });
    let err = push(&h, "alice", &g.all()).await.unwrap_err();
    assert!(matches!(err, PynError::NotFastForward(_)), "{err}");
    assert_eq!(head(&h).await, Some(landed.id));
    for part in g.all() {
        assert!(h.svc.get_commit(&part.id).await.is_err(), "stored");
    }
}

pub async fn two_first_pushes_at_once_leave_one_import(store: Store) {
    let h = harness(store);
    let mut pushes = Vec::new();
    for i in 0..4 {
        let mut files = Files::new();
        set(&mut files, MAP, blob(&h, &format!("v{i}")).await);
        let root = build(&files, None, &format!("root {i}"), i);
        set(&mut files, MAP, blob(&h, &format!("w{i}")).await);
        let child = build(&files, Some(root.id), &format!("child {i}"), 10 + i);
        pushes.push(objects(&[&root, &child]));
    }
    let tasks: Vec<_> = pushes
        .into_iter()
        .map(|o| {
            let svc = h.svc.clone();
            tokio::spawn(async move { svc.push_commits(&who("alice"), "main", o).await })
        })
        .collect();
    let mut wins = 0;
    for t in tasks {
        match t.await.unwrap() {
            Ok(_) => wins += 1,
            Err(e) => assert!(matches!(e, PynError::NotFastForward(_)), "{e}"),
        }
    }
    assert_eq!(wins, 1);
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 2);
    assert_eq!(h.svc.history(&path(MAP)).await.unwrap().len(), 2);
    verified(&h).await;
}

impl Built {
    fn clone_of(&self) -> Built {
        Built {
            id: self.id,
            raw: self.raw.clone(),
            trees: self.trees.clone(),
        }
    }
}

pub async fn a_first_push_takes_commits_that_change_no_file(store: Store) {
    let h = harness(store);
    let root = build(&Files::new(), None, "start", 1);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "x").await);
    let added = build(&files, Some(root.id), "add", 2);
    let empty = build(&files, Some(added.id), "again", 3);
    push(&h, "alice", &[&root, &added, &empty]).await.unwrap();
    assert_eq!(head(&h).await, Some(empty.id));
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 3);
    verified(&h).await;
}
