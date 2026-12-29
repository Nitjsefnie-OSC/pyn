//! Client-built commits pushed to a branch (decision #300), through `RepoService::push_commits`: every store must
//! take the whole push or none of it.

use super::{checkin, checkin_on};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::Duration;
use pyn_object::{Algorithm, Kind, Signature, hash_object};

use super::{
    Harness, Store, blob, capped_service, harness, harness_with, path, repo_record, user, who,
};
use crate::commit_record::{TreeChange, tree_of};
use crate::{
    AuditAction, AuditQuery, FileMode, Mode, ObjectId, Permission, Principal, PushObjects,
    PynError, RevisionId,
};

pub(super) type Files = BTreeMap<String, (FileMode, ObjectId)>;

/// A commit and the trees of its whole snapshot, as a client would build them.
pub(super) struct Built {
    pub(super) id: ObjectId,
    pub(super) raw: Vec<u8>,
    pub(super) trees: Vec<(ObjectId, Vec<u8>)>,
}

/// When `build` and `build_merge` date a commit from.
pub(super) const T0: i64 = 1_790_000_000;

fn who_signed(at: i64) -> Signature {
    Signature {
        name: b"carol".to_vec(),
        email: b"carol@example.test".to_vec(),
        time: at,
        offset_minutes: 120,
    }
}

pub(super) fn commit_raw(
    tree: ObjectId,
    parents: Vec<ObjectId>,
    message: &[u8],
    author: i64,
    committer: i64,
) -> Vec<u8> {
    pyn_object::Commit {
        tree,
        parents,
        author: who_signed(author),
        committer: who_signed(committer),
        extra_headers: vec![],
        message: message.to_vec(),
    }
    .encode(Algorithm::Sha256)
    .unwrap()
}

/// `build` with the header saying `p` is revision `revision` again.
pub(super) fn restoring(files: &Files, parent: ObjectId, p: &str, revision: u64, n: i64) -> Built {
    let tree = snapshot_tree(files);
    let raw = pyn_object::Commit {
        tree: tree.root,
        parents: vec![parent],
        author: who_signed(T0 + n),
        committer: who_signed(T0 + n),
        extra_headers: vec![pyn_object::restored_header(p, revision)],
        message: b"back\n".to_vec(),
    }
    .encode(Algorithm::Sha256)
    .unwrap();
    built_from(raw, tree.trees)
}

pub(super) fn built_from(raw: Vec<u8>, trees: Vec<(ObjectId, Vec<u8>)>) -> Built {
    let id = hash_object(Algorithm::Sha256, Kind::Commit, &raw).unwrap();
    Built { id, raw, trees }
}

fn snapshot_tree(files: &Files) -> crate::commit_record::TreeBuild {
    tree_of(
        files
            .iter()
            .map(|(p, (mode, id))| TreeChange {
                path: crate::RepoPath::from_stored(p.as_str()).unwrap(),
                mode: *mode,
                id: *id,
                removed: false,
            })
            .collect(),
    )
    .unwrap()
}

pub(super) fn build(files: &Files, parent: Option<ObjectId>, message: &str, n: i64) -> Built {
    let tree = snapshot_tree(files);
    let raw = commit_raw(
        tree.root,
        parent.into_iter().collect(),
        format!("{message}\n").as_bytes(),
        T0 + n,
        T0 + n,
    );
    built_from(raw, tree.trees)
}

pub(super) fn build_merge(files: &Files, parents: Vec<ObjectId>, message: &str, n: i64) -> Built {
    let tree = snapshot_tree(files);
    let raw = commit_raw(
        tree.root,
        parents,
        format!("{message}\n").as_bytes(),
        T0 + n,
        T0 + n,
    );
    built_from(raw, tree.trees)
}

pub(super) fn objects(parts: &[&Built]) -> PushObjects {
    PushObjects {
        commits: parts.iter().map(|b| (b.id, b.raw.clone())).collect(),
        trees: parts.iter().flat_map(|b| b.trees.clone()).collect(),
        ..Default::default()
    }
}

pub(super) fn set(files: &mut Files, p: &str, id: ObjectId) {
    files.insert(p.to_string(), (FileMode::Regular, id));
}

async fn head(h: &Harness, branch: &str) -> Option<ObjectId> {
    h.svc.head_of(branch).await.unwrap()
}

async fn absent(h: &Harness, ids: &[ObjectId]) {
    for id in ids {
        let err = h.svc.get_commit(id).await.unwrap_err();
        assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    }
}

/// A message of 1 MB on commits that change 10000 files is held once per commit: no revision carries it, and it
/// reads back byte for byte from the commit.
pub async fn a_long_message_on_a_commit_of_many_files_is_held_once(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let message = format!("subject\r\n\r\n{}", "\u{e9}".repeat(500_000));
    let mut parent = None;
    let mut ids = Vec::new();
    for (n, content) in [a, b].into_iter().enumerate() {
        let files: Files = (0..10_000)
            .map(|i| (format!("Source/f{i:05}"), (FileMode::Regular, content)))
            .collect();
        let built = build(&files, parent, &message, n as i64);
        let pushed = h
            .svc
            .push_commits_recorded(&who("alice"), "main", objects(&[&built]))
            .await
            .unwrap();
        assert_eq!(pushed.revisions.len(), 10_000);
        for r in &pushed.revisions {
            assert_eq!((r.hash_version, &r.legacy_message), (4, &None));
        }
        parent = Some(built.id);
        ids.push(built.id);
    }
    for &id in &ids {
        let commit = h.svc.get_commit(&id).await.unwrap();
        assert_eq!(commit.message, format!("{message}\n"));
        assert!(commit.revisions.is_empty(), "shared files have no numbers");
        let changed = h.svc.commit_versions(std::slice::from_ref(&commit)).await;
        assert_eq!(changed.unwrap()[0].len(), 10_000);
        let said = h.svc.commit_messages([id]).await.unwrap();
        assert_eq!(said, vec![(id, message.clone())]);
    }
    let listed = h.svc.commit_subjects(ids.iter().copied()).await.unwrap();
    for (c, id) in listed.iter().zip(&ids) {
        let shown = (c.id, c.subject.as_str(), c.subject_truncated, c.has_body);
        assert_eq!(shown, (*id, "subject", false, true));
    }
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

/// A listing shows a commit's first line, cut to `MAX_SUBJECT_BYTES` on a character boundary, as GitHub shortens long
/// titles in lists; the message itself stays whole.
pub async fn a_listing_shows_a_commits_subject_within_its_bound(store: Store) {
    let h = harness(store);
    let long = format!("a{}", "\u{e9}".repeat(600));
    let late_body = format!("subject\n\n{}", "b".repeat(9000));
    let cases = [
        ("short", "short", false, false),
        ("first\r\n\r\nthe body", "first", false, true),
        (
            "\n  \nfirst  \r\n second\t\n \nbody",
            "first  second",
            false,
            true,
        ),
        ("one\ntwo\n\n", "one two", false, false),
        (long.as_str(), &long[..1023], true, false),
        (late_body.as_str(), "subject", false, true),
        ("", "", false, false),
    ];
    let mut ids = Vec::new();
    for (n, (message, ..)) in cases.iter().enumerate() {
        let content = blob(&h, &format!("v{n}")).await;
        let made = checkin(
            &h,
            &who("alice"),
            &path(&format!("f{n}.txt")),
            content,
            None,
            (*message).into(),
        )
        .await;
        let Ok(rev) = made else {
            assert!(message.is_empty(), "{message:?} was refused");
            continue;
        };
        ids.push(rev.commit);
    }
    let listed = h
        .svc
        .commit_subjects(ids.iter().rev().copied())
        .await
        .unwrap();
    let shown: Vec<_> = listed
        .iter()
        .rev()
        .map(|c| (c.subject.as_str(), c.subject_truncated, c.has_body))
        .collect();
    let wanted: Vec<_> = cases
        .iter()
        .take(ids.len())
        .map(|(_, subject, cut, body)| (*subject, *cut, *body))
        .collect();
    assert_eq!(shown, wanted);
    assert_eq!(listed.iter().map(|c| c.id).rev().collect::<Vec<_>>(), ids);
    let whole = h.svc.commit_messages([ids[4]]).await.unwrap();
    assert_eq!(whole[0].1, long, "the stored message is whole");
}

/// One paragraph past the 8,192 characters a listing reads is shown cut and marked truncated.
pub async fn a_listing_marks_a_paragraph_past_its_read_bound_truncated(store: Store) {
    let h = harness(store);
    let para = "p".repeat(9000);
    let content = blob(&h, "v").await;
    let rev = checkin(
        &h,
        &who("alice"),
        &path("f.txt"),
        content,
        None,
        para.clone(),
    )
    .await
    .unwrap();
    let listed = h.svc.commit_subjects([rev.commit]).await.unwrap();
    assert_eq!(listed[0].subject, para[..1024]);
    assert!(listed[0].subject_truncated);
}

pub async fn a_push_lands_its_commits_under_their_own_ids(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a1").await, blob(&h, "b1").await);
    let a2 = blob(&h, "a2").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    set(&mut files, "Source/b.cpp", b);
    let first = build(&files, None, "first", 1);
    set(&mut files, "Source/a.cpp", a2);
    files.insert("Tools/run.sh".into(), (FileMode::Executable, b));
    let second = build(&files, Some(first.id), "second", 2);

    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap();
    assert_eq!(head(&h, "main").await, Some(second.id));

    let stored = h.svc.get_commit(&first.id).await.unwrap();
    assert_eq!(stored.raw, first.raw);
    assert_eq!(&*stored.author.name, "carol");
    assert_eq!(stored.author.offset_minutes, 120);
    let stored = h.svc.get_commit(&second.id).await.unwrap();
    assert_eq!(stored.parents, vec![first.id]);
    let changed = h.svc.commit_versions(std::slice::from_ref(&stored)).await;
    let changed = changed.unwrap().remove(0);
    let paths: Vec<_> = changed.iter().map(|v| v.path().as_str()).collect();
    assert_eq!(paths, ["Source/a.cpp", "Tools/run.sh"]);

    // An import lists the newest revision of each path.
    let listed: Vec<_> = revs.iter().map(|r| (r.path.as_str(), r.id.0)).collect();
    assert_eq!(
        listed,
        [
            ("Source/b.cpp", 0),
            ("Source/a.cpp", 0),
            ("Tools/run.sh", 0)
        ]
    );
    let at = h.svc.read_at(Some("main"), None).await.unwrap();
    let a = path("Source/a.cpp");
    let log = h.svc.path_log_at(&at, &a, None, None).await.unwrap();
    let listed = &log.revisions;
    let made: Vec<_> = listed.iter().map(|v| v.commit()).collect();
    assert_eq!(made, [second.id, first.id]);
    assert_eq!((listed[0].content(), listed[0].number()), (a2, None));
    let by = h.svc.get_commit(&second.id).await.unwrap();
    assert_eq!((&*by.author.name, by.author.offset_minutes), ("carol", 120));
    assert_eq!(by.created_at.timestamp(), T0 + 2);
    assert_eq!(by.message.trim(), "second");
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(report.commits, 2);
    let snap = h.svc.snapshot_on("main").await.unwrap();
    assert_eq!(snap.entries.len(), 3);
    let run = snap.entries.iter().find(|e| e.path == path("Tools/run.sh"));
    assert_eq!(run.unwrap().file_mode, FileMode::Executable);
}

pub async fn a_pushed_restore_is_recorded_and_checked(store: Store) {
    let h = harness(store);
    let (one, two) = (blob(&h, "one").await, blob(&h, "two").await);
    let map = "Content/Mine map.umap";
    let mut files = Files::new();
    set(&mut files, map, one);
    let first = build(&files, None, "first", 1);
    set(&mut files, map, two);
    let second = build(&files, Some(first.id), "second", 2);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&first]))
        .await
        .unwrap();
    h.svc
        .checkout(&path(map), &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&second]))
        .await
        .unwrap();
    h.svc
        .checkout(&path(map), &user("alice"), Some(RevisionId(2)))
        .await
        .unwrap();

    set(&mut files, map, one);
    for (bad, why) in [
        (restoring(&files, second.id, map, 9, 3), "no revision"),
        (restoring(&files, second.id, map, 2, 4), "other content"),
        (
            restoring(&files, second.id, "Content/other.umap", 1, 5),
            "unchanged path",
        ),
    ] {
        let err = h
            .svc
            .push_commits(&who("alice"), "main", objects(&[&bad]))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::PushInvalid(_)), "{why}: {err}");
    }
    let back = restoring(&files, second.id, map, 1, 6);
    let weak = Principal {
        permissions: BTreeSet::from([Permission::Read, Permission::Checkin]),
        ..who("alice")
    };
    let err = h
        .svc
        .push_commits(&weak, "main", objects(&[&back]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::Restore)),
        "{err}"
    );
    assert_eq!(head(&h, "main").await, Some(second.id));

    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&back]))
        .await
        .unwrap();
    assert_eq!(revs[0].restored_from, Some(RevisionId(1)));
    let history = h.svc.history(&path(map)).await.unwrap();
    assert_eq!(history[2].restored_from, Some(RevisionId(1)));
    let log = h
        .svc
        .audit(&AuditQuery {
            action: Some(AuditAction::Restore),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(log.len(), 1);
    assert!(h.svc.verify(None, true).await.unwrap().problems.is_empty());
}

pub async fn a_push_must_fast_forward_the_branch(store: Store) {
    let h = harness(store);
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap();

    // Another root, as if built without the server's history.
    let mut other = Files::new();
    set(&mut other, "Source/z.cpp", y);
    let stray = build(&other, None, "stray", 2);
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&stray]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotFastForward(_)), "{err}");
    assert_eq!(err.code(), "not_fast_forward");

    // A commit based on an older head once the branch has moved on.
    set(&mut files, "Source/b.cpp", y);
    let next = build(&files, Some(root.id), "next", 3);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&next]))
        .await
        .unwrap();
    set(&mut files, "Source/c.cpp", y);
    let late = build(&files, Some(root.id), "late", 4);
    let err = h
        .svc
        .push_commits(&who("bob"), "main", objects(&[&late]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotFastForward(_)), "{err}");

    // Pushing what is already there is no fast-forward either.
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&next]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::NotFastForward(_)), "{err}");
    assert_eq!(head(&h, "main").await, Some(next.id));
    absent(&h, &[stray.id, late.id]).await;
    assert!(h.svc.head(&path("Source/z.cpp")).await.unwrap().is_none());
}

pub async fn a_commit_already_on_another_branch_is_moved_onto_not_duplicated(store: Store) {
    let h = harness(store);
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "feature", Some("main"))
        .await
        .unwrap();
    set(&mut files, "Source/b.cpp", y);
    let next = build(&files, Some(root.id), "next", 2);
    h.svc
        .push_commits(&who("alice"), "feature", objects(&[&next]))
        .await
        .unwrap();

    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&next]))
        .await
        .unwrap();
    assert!(revs.is_empty());
    assert_eq!(head(&h, "main").await, Some(next.id));
    assert_eq!(head(&h, "feature").await, Some(next.id));
    let kept = path("Source/b.cpp");
    assert!(h.svc.read_on("feature", &kept, None).await.is_ok());

    // Pushing it again, or an older commit the branch already has, still is no fast-forward.
    for again in [&next, &root] {
        let err = h
            .svc
            .push_commits(&who("alice"), "main", objects(&[again]))
            .await
            .unwrap_err();
        assert!(matches!(err, PynError::NotFastForward(_)), "{err}");
    }

    // Known commits followed by a new one.
    set(&mut files, "Source/c.cpp", y);
    let after = build(&files, Some(next.id), "after", 3);
    h.svc
        .create_branch(&who("alice"), "other", Some(&root.id.to_hex()))
        .await
        .unwrap();
    let revs = h
        .svc
        .push_commits(&who("alice"), "other", objects(&[&next, &after]))
        .await
        .unwrap();
    assert_eq!(revs.len(), 1);
    assert_eq!(head(&h, "other").await, Some(after.id));
}

pub async fn moving_a_branch_onto_a_known_commit_needs_the_locks_a_new_one_would(store: Store) {
    let h = harness(store);
    let (x, m) = (blob(&h, "x").await, blob(&h, "map").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    set(&mut files, "Content/Dungeon.umap", x);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "feature", Some("main"))
        .await
        .unwrap();
    set(&mut files, "Content/Dungeon.umap", m);
    let map = build(&files, Some(root.id), "map", 2);
    h.svc
        .checkout(
            &path("Content/Dungeon.umap"),
            &user("alice"),
            Some(RevisionId(1)),
        )
        .await
        .unwrap();
    h.svc
        .push_commits(&who("alice"), "feature", objects(&[&map]))
        .await
        .unwrap();

    let err = h
        .svc
        .push_commits(&who("bob"), "main", objects(&[&map]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    assert_eq!(head(&h, "main").await, Some(root.id));

    h.svc
        .checkout(
            &path("Content/Dungeon.umap"),
            &user("bob"),
            Some(RevisionId(1)),
        )
        .await
        .unwrap();
    h.svc
        .push_commits(&who("bob"), "main", objects(&[&map]))
        .await
        .unwrap();
    assert_eq!(head(&h, "main").await, Some(map.id));
}

pub async fn an_exclusive_path_needs_the_pushers_live_lock_at_push_time(store: Store) {
    let h = harness(store);
    let map = path("Content/Dungeon.umap");
    let (old, c) = (blob(&h, "old").await, blob(&h, "map").await);
    let mut files = Files::new();
    set(&mut files, "Content/Dungeon.umap", old);
    let base = build(&files, None, "base", 0);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    set(&mut files, "Content/Dungeon.umap", c);
    let commit = build(&files, Some(base.id), "map", 1);
    let at = Some(RevisionId(1));

    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    h.svc.checkout(&map, &user("bob"), at).await.unwrap();
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LockHeld { ref owner, .. } if owner == &user("bob")),
        "{err}"
    );
    assert_eq!(h.svc.locks().await.unwrap().len(), 1, "bob keeps his lock");

    h.svc.release(&map, &user("bob")).await.unwrap();
    h.svc.checkout(&map, &user("alice"), at).await.unwrap();
    h.clock.advance(Duration::hours(9));
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::LockRequired(_)),
        "a lapsed lease is refused: {err}"
    );
    absent(&h, &[commit.id]).await;

    h.svc.checkout(&map, &user("alice"), at).await.unwrap();
    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap();
    assert_eq!(revs[0].mode, Some(Mode::Exclusive));
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn a_lock_is_consumed_after_the_paths_last_revision_in_the_push(store: Store) {
    let h = harness(store);
    let (map, other) = (path("Content/a.umap"), path("Content/b.umap"));
    let (one, two, three) = (
        blob(&h, "one").await,
        blob(&h, "two").await,
        blob(&h, "three").await,
    );
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    h.svc.checkout(&other, &user("alice"), None).await.unwrap();
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", one);
    let first = build(&files, None, "one", 1);
    set(&mut files, "Content/a.umap", two);
    set(&mut files, "Content/b.umap", one);
    let second = build(&files, Some(first.id), "two", 2);
    set(&mut files, "Content/a.umap", three);
    let third = build(&files, Some(second.id), "three", 3);

    h.svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second, &third]))
        .await
        .unwrap();
    let hist = h.svc.history(&map).await.unwrap();
    assert_eq!(hist.iter().map(|r| r.id.0).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(
        hist.iter().map(|r| r.base.map(|b| b.0)).collect::<Vec<_>>(),
        [None, Some(1), Some(2)]
    );
    assert_eq!(h.svc.history(&other).await.unwrap().len(), 1);
    assert!(
        h.svc.locks().await.unwrap().is_empty(),
        "both locks used up"
    );

    // The next push needs a fresh lock.
    set(&mut files, "Content/a.umap", one);
    let fourth = build(&files, Some(third.id), "four", 4);
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&fourth]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
}

pub async fn a_push_keeps_the_locks_of_paths_it_does_not_change(store: Store) {
    let h = harness(store);
    let (map, other) = (path("Content/a.umap"), path("Content/b.umap"));
    let (one, two, three) = (
        blob(&h, "one").await,
        blob(&h, "two").await,
        blob(&h, "three").await,
    );
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    h.svc.checkout(&other, &user("alice"), None).await.unwrap();
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", one);
    set(&mut files, "Content/b.umap", one);
    set(&mut files, "Source/a.cpp", one);
    let base = build(&files, None, "base", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    let held = h
        .svc
        .checkout(&map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let mut pushes = Vec::new();
    let mut parent = base.id;
    for (n, branch) in [(2, "main"), (3, "feature"), (4, "feature")] {
        h.clock.advance(Duration::minutes(5));
        set(
            &mut files,
            "Source/a.cpp",
            if n % 2 == 0 { two } else { three },
        );
        let next = build(&files, Some(parent), "shared only", n);
        h.svc
            .push_commits(&who("alice"), branch, objects(&[&next]))
            .await
            .unwrap();
        assert_eq!(
            h.svc.locks().await.unwrap(),
            vec![held.clone()],
            "push {n} to {branch} leaves the lock and its lease"
        );
        parent = next.id;
        pushes.push(next);
    }

    h.svc
        .checkout_on("feature", &other, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    set(&mut files, "Content/b.umap", two);
    let changes_other = build(&files, Some(parent), "other map", 5);
    h.svc
        .push_commits(&who("alice"), "feature", objects(&[&changes_other]))
        .await
        .unwrap();
    assert_eq!(h.svc.locks().await.unwrap(), vec![held]);

    set(&mut files, "Content/a.umap", two);
    let changes_map = build(&files, Some(changes_other.id), "map", 6);
    h.svc
        .push_commits(&who("alice"), "feature", objects(&[&changes_map]))
        .await
        .unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn a_pushed_exclusive_revision_is_based_on_the_branchs_pointer(store: Store) {
    let h = harness(store);
    let map = path("Content/a.umap");
    let (v1, v2, v3) = (
        blob(&h, "v1").await,
        blob(&h, "v2").await,
        blob(&h, "v3").await,
    );
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    checkin(&h, &who("alice"), &map, v1, None, "one".into())
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "feature", Some("main"))
        .await
        .unwrap();
    h.svc
        .checkout_on("feature", &map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    checkin_on(
        &h,
        "feature",
        &who("alice"),
        &map,
        v2,
        FileMode::Regular,
        Some(RevisionId(1)),
        "feature".into(),
    )
    .await
    .unwrap();

    // main's pointer is still r1, so a push there is based on r1, not on the feature's r2.
    let main_head = head(&h, "main").await.unwrap();
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", v3);
    let commit = build(&files, Some(main_head), "main edit", 5);
    h.svc
        .checkout_on("main", &map, &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    let revs = h
        .svc
        .push_commits(&who("bob"), "main", objects(&[&commit]))
        .await
        .unwrap();
    assert_eq!(
        (revs[0].id, revs[0].base),
        (RevisionId(3), Some(RevisionId(1)))
    );
    assert_eq!(
        h.svc.revision_on("main", &map).await.unwrap().unwrap().id,
        RevisionId(3)
    );
    assert_eq!(
        h.svc
            .revision_on("feature", &map)
            .await
            .unwrap()
            .unwrap()
            .id,
        RevisionId(2)
    );
}

pub async fn a_rejected_push_leaves_nothing_behind(store: Store) {
    let h = harness(store);
    let (map, held) = (path("Content/a.umap"), path("Content/held.umap"));
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    h.svc.checkout(&held, &user("alice"), None).await.unwrap();
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", x);
    let base = build(&files, None, "base", 0);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    set(&mut files, "Source/a.cpp", x);
    let first = build(&files, Some(base.id), "shared part", 1);
    set(&mut files, "Content/a.umap", y);
    let second = build(&files, Some(first.id), "needs a lock", 2);

    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    assert_eq!(head(&h, "main").await, Some(base.id));
    absent(&h, &[first.id, second.id]).await;
    assert!(h.svc.head(&path("Source/a.cpp")).await.unwrap().is_none());
    assert_eq!(h.svc.history(&map).await.unwrap().len(), 1);
    assert_eq!(h.svc.locks().await.unwrap().len(), 1, "unrelated lock kept");
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 1);
    let report = h.svc.verify(None, false).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");

    h.svc
        .checkout(&map, &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap();
    assert_eq!(revs.len(), 2, "the same push lands once it is valid");
    assert_eq!(h.svc.locks().await.unwrap().len(), 1);
}

async fn refused(h: &Harness, what: &str, parts: &[&Built]) {
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(parts))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PushUnsupported(_)), "{what}: {err}");
    assert_eq!(err.code(), "push_unsupported");
    assert_eq!(head(h, "main").await, Some(parts[0].parents_of()));
}
impl Built {
    fn parents_of(&self) -> ObjectId {
        pyn_object::Commit::parse(Algorithm::Sha256, &self.raw)
            .unwrap()
            .parents[0]
    }
}

pub async fn a_push_records_commits_that_change_no_file(store: Store) {
    let h = harness(store);
    let root = build(&Files::new(), None, "start", 1);
    let again = build(&Files::new(), Some(root.id), "again", 2);
    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&root, &again]))
        .await
        .unwrap();
    assert!(revs.is_empty());
    assert_eq!(head(&h, "main").await, Some(again.id));

    let map = "Content/a.umap";
    let mut files = Files::new();
    set(&mut files, map, blob(&h, "m").await);
    let added = build(&files, Some(again.id), "add", 3);
    h.svc
        .checkout(&path(map), &user("alice"), None)
        .await
        .unwrap();
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&added]))
        .await
        .unwrap();

    // Another person's lock does not stop a commit that changes nothing.
    let held = Some(crate::RevisionId(1));
    h.svc
        .checkout(&path(map), &user("bob"), held)
        .await
        .unwrap();
    let empty = build(&files, Some(added.id), "rebuild", 4);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&empty]))
        .await
        .unwrap();
    assert_eq!(head(&h, "main").await, Some(empty.id));
    assert_eq!(h.svc.history(&path(map)).await.unwrap().len(), 1);

    let listed = h.svc.commits(None, None).await.unwrap().commits;
    let listed: Vec<_> = listed.iter().map(|c| c.id).collect();
    assert_eq!(listed, [empty.id, added.id, again.id, root.id]);
    let stored = h.svc.get_commit(&empty.id).await.unwrap();
    assert_eq!(stored.raw, empty.raw);
    let changed = h.svc.commit_versions(std::slice::from_ref(&stored)).await;
    assert!(changed.unwrap().remove(0).is_empty());
    let page = h.svc.fetch(&Default::default()).await.unwrap();
    let ids: Vec<_> = page.commits.iter().map(|c| c.id).collect();
    assert_eq!(ids, [root.id, again.id, added.id, empty.id]);
    let report = h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.commits, 4);
}

pub async fn a_push_refuses_what_it_cannot_record(store: Store) {
    let h = harness(store);
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    set(&mut files, "Source/b.cpp", x);
    let base = build(&files, None, "base", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();

    let mut changed = files.clone();
    set(&mut changed, "Source/a.cpp", y);
    let tree = snapshot_tree(&changed);
    let no_newline = commit_raw(tree.root, vec![base.id], b"no newline", T0 + 2, T0 + 2);
    refused(
        &h,
        "message without a final newline",
        &[&built_from(no_newline, tree.trees.clone())],
    )
    .await;
    let merge = commit_raw(
        tree.root,
        vec![base.id, base.id],
        b"merge\n",
        T0 + 2,
        T0 + 2,
    );
    refused(
        &h,
        "merge commit with the same parent twice",
        &[&built_from(merge, tree.trees.clone())],
    )
    .await;

    let mut gitlink = files.clone();
    gitlink.insert("Source/sub".into(), (FileMode::Gitlink, x));
    refused(
        &h,
        "submodule",
        &[&build(&gitlink, Some(base.id), "submodule", 2)],
    )
    .await;

    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 1);

    let ok = build(&changed, Some(base.id), "fine", 2);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&ok]))
        .await
        .unwrap();
}

pub async fn a_pushed_commit_keeps_its_author_time_and_non_utf8_bytes(store: Store) {
    let h = harness(store);
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    let base = build(&files, None, "base", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    set(&mut files, "Source/a.cpp", y);
    let tree = snapshot_tree(&files);
    let raw = pyn_object::Commit {
        tree: tree.root,
        parents: vec![base.id],
        author: Signature {
            name: b"Ren\xe9 \0Z".to_vec(),
            email: b"rene@example.test".to_vec(),
            time: T0 + 2,
            offset_minutes: -330,
        },
        committer: who_signed(T0 + 5),
        extra_headers: vec![],
        message: b"caf\xe9\n".to_vec(),
    }
    .encode(Algorithm::Sha256)
    .unwrap();
    let pushed = built_from(raw, tree.trees);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&pushed]))
        .await
        .unwrap();

    let stored = h.svc.get_commit(&pushed.id).await.unwrap();
    assert_eq!(stored.raw, pushed.raw, "the exact bytes are kept");
    assert_eq!(stored.authored_at.timestamp(), T0 + 2);
    assert_eq!(stored.created_at.timestamp(), T0 + 5);
    assert_eq!(stored.author.offset_minutes, -330);
    assert_eq!(stored.committer.offset_minutes, 120);
    assert_eq!(&*stored.author.name, "Ren\u{fffd} \u{fffd}Z");
    assert_eq!(stored.message, "caf\u{fffd}\n");
    stored.verify().unwrap();
    let report = h.svc.verify(None, false).await.unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
}

pub async fn a_push_is_checked_against_its_hashes_trees_and_objects(store: Store) {
    let h = harness(store);
    let (x, y) = (blob(&h, "x").await, blob(&h, "y").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", x);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap();
    set(&mut files, "Source/b.cpp", y);
    let next = build(&files, Some(root.id), "next", 2);

    let invalid = |err: PynError, what: &str| {
        assert!(matches!(err, PynError::PushInvalid(_)), "{what}: {err}");
        assert_eq!(err.code(), "push_invalid");
    };
    let push = |o: PushObjects| {
        let svc = h.svc.clone();
        async move { svc.push_commits(&who("alice"), "main", o).await }
    };

    let mut wrong_id = objects(&[&next]);
    wrong_id.commits[0].0 = root.id;
    invalid(push(wrong_id).await.unwrap_err(), "commit id");

    let mut wrong_tree = objects(&[&next]);
    wrong_tree.trees[0].1.push(0);
    invalid(push(wrong_tree).await.unwrap_err(), "tree hash");

    let mut no_trees = objects(&[&next]);
    no_trees.trees.clear();
    invalid(push(no_trees).await.unwrap_err(), "missing tree");

    let mut garbage = objects(&[&next]);
    garbage.commits[0].1 = b"not a commit".to_vec();
    garbage.commits[0].0 = hash_object(Algorithm::Sha256, Kind::Commit, b"not a commit").unwrap();
    invalid(push(garbage).await.unwrap_err(), "not a commit");

    let mut sha1_tree = objects(&[&next]);
    let sha1 = ObjectId::from_hex(Algorithm::Sha1, &"1".repeat(40)).unwrap();
    sha1_tree.commits[0].0 = sha1;
    invalid(push(sha1_tree).await.unwrap_err(), "wrong hash algorithm");

    // Commits out of order, or not a chain.
    set(&mut files, "Source/c.cpp", y);
    let third = build(&files, Some(next.id), "third", 3);
    let err = push(objects(&[&third, &next])).await.unwrap_err();
    assert!(
        matches!(err, PynError::CommitNotFound(_)),
        "a child before its parent: {err}"
    );
    let skipping = build(&files, Some(root.id), "skips next", 4);
    invalid(
        push(objects(&[&next, &skipping])).await.unwrap_err(),
        "not a chain",
    );

    // A blob the server never received.
    let mut missing = files.clone();
    let unknown = ObjectId::from_hex(crate::REPO_ALGORITHM, &"7".repeat(64)).unwrap();
    set(&mut missing, "Source/d.cpp", unknown);
    let err = push(objects(&[&build(&missing, Some(root.id), "no blob", 5)]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::ObjectMissing(_)), "{err}");

    // A parent the server does not have.
    let ghost = ObjectId::from_hex(crate::REPO_ALGORITHM, &"9".repeat(64)).unwrap();
    let err = push(objects(&[&build(&files, Some(ghost), "orphan", 6)]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");

    let err = push(PushObjects::default()).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");

    assert_eq!(head(&h, "main").await, Some(root.id));
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 1);
    assert!(h.svc.head(&path("Source/b.cpp")).await.unwrap().is_none());
    push(objects(&[&next, &third])).await.unwrap();
}

pub async fn an_unlisted_path_is_exclusive_in_a_push(store: Store) {
    let h = harness_with(store, "");
    let c = blob(&h, "x").await;
    let mut files = Files::new();
    set(&mut files, "Notes/todo.txt", c);
    let base = build(&files, None, "todo", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    set(&mut files, "Notes/todo.txt", blob(&h, "y").await);
    let commit = build(&files, Some(base.id), "more", 2);
    let err = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");

    h.svc
        .checkout(&path("Notes/todo.txt"), &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    let revs = h
        .svc
        .push_commits(&who("alice"), "main", objects(&[&commit]))
        .await
        .unwrap();
    assert_eq!(revs[0].mode, Some(Mode::Exclusive));
}

pub async fn a_push_needs_the_checkin_permission(store: Store) {
    let h = harness(store);
    let c = blob(&h, "x").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", c);
    let commit = build(&files, None, "a", 1);
    let reader = Principal {
        user: user("rita"),
        permissions: BTreeSet::from([Permission::Read]),
        email: None,
        acting_admin: None,
        outsider: false,
        narrowed: false,
        agent: None,
    };
    let err = h
        .svc
        .push_commits(&reader, "main", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, PynError::Forbidden(Permission::Checkin)),
        "{err}"
    );
}

pub async fn a_push_to_an_unknown_branch_creates_it_atomically(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a1").await, blob(&h, "b1").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let root = build(&files, None, "root", 1);

    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "feature", objects(&[&root]))
        .await
        .unwrap();
    assert!(pushed.created);
    assert_eq!(head(&h, "feature").await, Some(root.id));
    assert_eq!(head(&h, "main").await, None);

    set(&mut files, "Source/b.cpp", b);
    let next = build(&files, Some(root.id), "next", 2);
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "feature", objects(&[&next]))
        .await
        .unwrap();
    assert!(!pushed.created);

    set(&mut files, "Source/c.cpp", a);
    let later = build(&files, Some(next.id), "later", 3);
    let pushed = h
        .svc
        .push_commits_recorded(&who("alice"), "topic/x", objects(&[&later]))
        .await
        .unwrap();
    assert!(pushed.created);
    assert_eq!(head(&h, "topic/x").await, Some(later.id));
    assert_eq!(head(&h, "feature").await, Some(next.id));
}

pub async fn a_new_branch_must_start_from_a_commit_the_repository_has(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a1").await, blob(&h, "b1").await);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", a);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&root]))
        .await
        .unwrap();

    let mut other = Files::new();
    set(&mut other, "Source/b.cpp", b);
    let unrelated = build(&other, None, "unrelated", 2);
    let err = h
        .svc
        .push_commits(&who("alice"), "feature", objects(&[&unrelated]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PushInvalid(_)), "{err}");
    let ghost = build(&other, Some(unrelated.id), "ghost child", 3);
    let err = h
        .svc
        .push_commits(&who("alice"), "feature", objects(&[&ghost]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::CommitNotFound(_)), "{err}");
    assert!(
        h.svc
            .branches()
            .await
            .unwrap()
            .iter()
            .all(|b| b.name != "feature")
    );
    absent(&h, &[unrelated.id, ghost.id]).await;
}

pub async fn a_refused_push_to_an_unknown_branch_leaves_no_branch(store: Store) {
    let h = harness_with(store, "");
    let c = blob(&h, "x").await;
    let mut files = Files::new();
    set(&mut files, "Notes/todo.txt", c);
    let base = build(&files, None, "todo", 1);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&base]))
        .await
        .unwrap();
    set(&mut files, "Notes/todo.txt", blob(&h, "y").await);
    let commit = build(&files, Some(base.id), "more", 2);
    let err = h
        .svc
        .push_commits(&who("alice"), "feature", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    assert!(
        h.svc
            .branches()
            .await
            .unwrap()
            .iter()
            .all(|b| b.name != "feature")
    );
    absent(&h, &[commit.id]).await;

    let bad = h
        .svc
        .push_commits(&who("alice"), "bad..name", objects(&[&commit]))
        .await
        .unwrap_err();
    assert!(matches!(bad, PynError::InvalidBranchName(_)), "{bad}");
}

pub async fn a_new_branch_name_cannot_clash_with_an_existing_branch(store: Store) {
    let h = harness(store);
    let c = blob(&h, "x").await;
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", c);
    let root = build(&files, None, "root", 1);
    h.svc
        .push_commits(&who("alice"), "release", objects(&[&root]))
        .await
        .unwrap();
    set(&mut files, "Source/b.cpp", c);
    let next = build(&files, Some(root.id), "next", 2);
    let err = h
        .svc
        .push_commits(&who("alice"), "release/1", objects(&[&next]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::BranchExists(_)), "{err}");
    absent(&h, &[next.id]).await;
}

pub async fn a_push_past_the_storage_cap_applies_nothing(store: Store) {
    let h = harness(store.clone());
    let svc = Arc::new(capped_service(&store, &h, "game", Some(10)));
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    let (six, other) = (blob(&h, "123456").await, blob(&h, "abcdef").await);
    let mut files = Files::new();
    set(&mut files, "Source/a", six);
    let first = build(&files, None, "fits", 1);
    set(&mut files, "Source/b", other);
    let second = build(&files, Some(first.id), "past the cap", 2);

    let err = svc
        .push_commits(&who("alice"), "main", objects(&[&first, &second]))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::StorageLimitReached { .. }), "{err}");
    assert!(svc.head(&path("Source/a")).await.unwrap().is_none());
    assert_eq!(svc.head_of("main").await.unwrap(), None);
    svc.push_commits(&who("alice"), "main", objects(&[&first]))
        .await
        .unwrap();
}

pub async fn racing_pushes_to_one_branch_have_exactly_one_winner(store: Store) {
    let h = harness(store);
    let mut pushes = Vec::new();
    for i in 0..8 {
        let mut files = Files::new();
        set(
            &mut files,
            &format!("Source/f{i}.cpp"),
            blob(&h, &format!("v{i}")).await,
        );
        pushes.push(objects(&[&build(&files, None, &format!("c{i}"), i)]));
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
    assert_eq!(h.svc.commits(None, None).await.unwrap().commits.len(), 1);
}

pub async fn a_blob_is_read_by_id_only_when_a_revision_of_the_repository_names_it(store: Store) {
    use tokio::io::AsyncReadExt;
    let h = harness(store);
    let c = blob(&h, "hello world").await;
    let err = h.svc.read_blob(&c, None).await.err().unwrap();
    assert!(matches!(err, PynError::ObjectNotFound(_)), "{err}");

    let mut files = Files::new();
    set(&mut files, "Source/a.txt", c);
    h.svc
        .push_commits(
            &who("alice"),
            "main",
            objects(&[&build(&files, None, "a", 1)]),
        )
        .await
        .unwrap();
    let mut read = h.svc.read_blob(&c, Some(6..11)).await.unwrap();
    assert_eq!((read.total, read.range.clone()), (11, 6..11));
    let mut bytes = Vec::new();
    read.reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"world");

    let stray = blob(&h, "never referenced").await;
    let err = h.svc.read_blob(&stray, None).await.err().unwrap();
    assert!(matches!(err, PynError::ObjectNotFound(_)), "{err}");
}

async fn wide_push(h: &Harness, entries: usize) -> Result<Vec<crate::Revision>, PynError> {
    let blob = blob(h, "x").await;
    let wide: Vec<_> = (0..entries)
        .map(|i| pyn_object::TreeEntry {
            mode: FileMode::Regular,
            name: format!("f{i}").into_bytes(),
            id: blob,
        })
        .collect();
    let body = pyn_object::encode_tree(Algorithm::Sha256, &wide).unwrap();
    let tree = hash_object(Algorithm::Sha256, Kind::Tree, &body).unwrap();
    let raw = commit_raw(tree, vec![], b"wide\n", T0 + 1, T0 + 1);
    let part = built_from(raw, vec![(tree, body)]);
    h.svc
        .push_commits(&who("alice"), "main", objects(&[&part]))
        .await
}

pub async fn a_pushed_tree_over_the_entry_cap_is_refused(store: Store) {
    let h = harness(store);
    let err = wide_push(&h, crate::MAX_TREE_ENTRIES + 1)
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PushInvalid(_)), "{err}");
}
