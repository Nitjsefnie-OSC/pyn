//! Paths that differ only by case or normalization (decision #1827).

use super::push::{Files, build, build_merge, objects, set};
use super::push_merge::push;
use super::{Harness, Store, blob, harness, path, user, who};
use crate::{
    ChangeEntry, Deletion, FileMode, MergeRequest, ObjectId, PynError, RevisionId, UserId,
};

async fn put(h: &Harness, p: &str, content: ObjectId) -> crate::Result<()> {
    h.svc
        .checkin(&who("alice"), &path(p), content, None, "add".into())
        .await
        .map(drop)
}

fn held_on(err: PynError, locked: &str, by: &str) {
    assert!(
        matches!(err, PynError::LockHeld { path: ref p, ref owner, .. }
            if p == &path(locked) && owner == &user(by)),
        "{err}"
    );
}

fn collides(err: PynError, new: &str, existing: &str, same_bytes: bool) {
    assert_eq!(err.code(), "path_collision", "{err}");
    let text = err.to_string();
    assert!(text.contains(new) && text.contains(existing), "{text}");
    let said = if same_bytes { "identical" } else { "differ" };
    assert!(text.contains(said), "{text}");
}

pub async fn a_lock_covers_every_spelling_of_its_path(store: Store) {
    let h = harness(store);
    let map = path("Content/Arena.umap");
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    for other in ["Content/ARENA.umap", "Content/arena.UMAP"] {
        let err = h
            .svc
            .checkout(&path(other), &user("bob"), None)
            .await
            .unwrap_err();
        held_on(err, "Content/Arena.umap", "alice");
        let err = h
            .svc
            .lock_path(&path(other), &user("bob"))
            .await
            .unwrap_err();
        held_on(err, "Content/Arena.umap", "alice");
    }
    h.svc
        .checkout(&path("Content/ARENA.umap"), &user("alice"), None)
        .await
        .unwrap();
    h.svc.release(&map, &user("alice")).await.unwrap();
    h.svc
        .release(&path("Content/ARENA.umap"), &user("alice"))
        .await
        .unwrap();
    h.svc
        .checkout(&path("Content/ARENA.umap"), &user("bob"), None)
        .await
        .unwrap();
}

pub async fn a_lock_covers_a_normalization_variant(store: Store) {
    let h = harness(store);
    let (composed, split) = ("Content/Ar\u{e8}ne.umap", "Content/Are\u{300}ne.umap");
    h.svc
        .checkout(&path(composed), &user("alice"), None)
        .await
        .unwrap();
    let err = h
        .svc
        .checkout(&path(split), &user("bob"), None)
        .await
        .unwrap_err();
    held_on(err, composed, "alice");
}

pub async fn a_lock_stops_writes_to_other_spellings(store: Store) {
    let h = harness(store);
    let c = blob(&h, "v1").await;
    // Outside the exclusive folder by case, so the policy makes it shared.
    let other = "content/arena.umap";
    put(&h, other, c).await.unwrap();
    h.svc
        .checkout(&path("Content/Arena.umap"), &user("bob"), None)
        .await
        .unwrap();
    let c2 = blob(&h, "v2").await;
    let err = h
        .svc
        .checkin(
            &who("alice"),
            &path(other),
            c2,
            Some(RevisionId(1)),
            "bypass".into(),
        )
        .await
        .unwrap_err();
    held_on(err, "Content/Arena.umap", "bob");
    let removal = Deletion {
        path: path(other),
        base: Some(RevisionId(1)),
    };
    let err = h
        .svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            Vec::new(),
            vec![removal],
            "remove".into(),
        )
        .await
        .unwrap_err();
    held_on(err, "Content/Arena.umap", "bob");
}

pub async fn an_advisory_lock_stops_no_write_of_a_shared_spelling(store: Store) {
    let h = harness(store);
    h.svc
        .lock_path(&path("Notes.txt"), &user("bob"))
        .await
        .unwrap();
    put(&h, "notes.txt", blob(&h, "x").await).await.unwrap();
}

pub async fn names_that_differ_by_case_stay_separate_paths(store: Store) {
    let h = harness(store);
    put(&h, "Art/Arena.png", blob(&h, "a").await).await.unwrap();
    put(&h, "Art/arena.png", blob(&h, "b").await).await.unwrap();
    put(&h, "art/Arena.png", blob(&h, "c").await).await.unwrap();
}

pub async fn collisions_are_listed_by_key_in_pages(store: Store) {
    let h = harness(store);
    let c = blob(&h, "a").await;
    for p in [
        "Art/Arena.png",
        "Art/arena.png",
        "Art/solo.png",
        "z/B",
        "z/b",
    ] {
        put(&h, p, c).await.unwrap();
    }
    let at = h.svc.read_at(None, None).await.unwrap();
    let (first, next) = h.svc.collision_page(&at, None, 1).await.unwrap();
    assert_eq!(first[0].names, [["Art/Arena.png"], ["Art/arena.png"]]);
    assert_eq!(next.as_deref(), Some("art/arena.png"));
    let (rest, next) = h.svc.collision_page(&at, next.as_deref(), 1).await.unwrap();
    assert_eq!(rest[0].names, [["z/B"], ["z/b"]]);
    assert_eq!(next, None);

    let removal = Deletion {
        path: path("z/b"),
        base: Some(RevisionId(1)),
    };
    h.svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            Vec::new(),
            vec![removal],
            "rm".into(),
        )
        .await
        .unwrap();
    let at = h.svc.read_at(None, None).await.unwrap();
    let (left, _) = h.svc.collision_page(&at, None, 10).await.unwrap();
    assert_eq!(left.len(), 1);
}

pub async fn a_new_path_differing_only_in_extension_case_is_refused(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    put(&h, "Art/Hero.png", a).await.unwrap();
    let err = put(&h, "Art/Hero.PNG", a).await.unwrap_err();
    collides(err, "Art/Hero.PNG", "Art/Hero.png", true);
    let err = put(&h, "Art/Hero.Png", b).await.unwrap_err();
    collides(err, "Art/Hero.Png", "Art/Hero.png", false);
    assert!(h.svc.head(&path("Art/Hero.PNG")).await.unwrap().is_none());

    put(&h, "Art/Ar\u{e8}ne.png", a).await.unwrap();
    let err = put(&h, "Art/Are\u{300}ne.png", b).await.unwrap_err();
    assert_eq!(err.code(), "path_collision", "{err}");
}

pub async fn an_extension_case_rename_needs_the_same_bytes(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    put(&h, "Art/Hero.PNG", a).await.unwrap();
    let alice = who("alice");
    let rename = |content: ObjectId| {
        let entry = ChangeEntry {
            path: path("Art/Hero.png"),
            content,
            file_mode: FileMode::Regular,
            base: None,
        };
        let removal = Deletion {
            path: path("Art/Hero.PNG"),
            base: Some(RevisionId(1)),
        };
        h.svc
            .checkin_changes_on("main", &alice, vec![entry], vec![removal], "rename".into())
    };
    let err = rename(b).await.unwrap_err();
    collides(err, "Art/Hero.png", "Art/Hero.PNG", false);
    rename(a).await.unwrap();
    // The removed spelling cannot come back beside the new one.
    let err = put(&h, "Art/Hero.PNG", a).await.unwrap_err();
    assert!(
        matches!(err.code(), "path_collision" | "stale_base"),
        "{err}"
    );
}

pub async fn a_push_cannot_bring_a_colliding_pair(store: Store) {
    let h = harness(store);
    let (a, b) = (blob(&h, "a").await, blob(&h, "b").await);
    let mut files = Files::new();
    set(&mut files, "Art/Hero.png", a);
    set(&mut files, "Art/Hero.PNG", b);
    let both = build(&files, None, "both", 1);
    let err = push(&h, "alice", &[&both]).await.unwrap_err();
    collides(err, "Art/Hero.PNG", "Art/Hero.png", false);

    files.remove("Art/Hero.PNG");
    let first = build(&files, None, "one", 2);
    set(&mut files, "Art/Hero.PNG", a);
    let second = build(&files, Some(first.id), "two", 3);
    let err = push(&h, "alice", &[&first, &second]).await.unwrap_err();
    assert_eq!(err.code(), "path_collision", "{err}");
    assert_eq!(h.svc.head_of("main").await.unwrap(), None);
}

/// The stored spelling is in a file the pushed commits never touch.
pub async fn a_push_cannot_respell_a_stored_file_it_leaves(store: Store) {
    let h = harness(store);
    let mut files = Files::new();
    set(&mut files, "Art/Hero.png", blob(&h, "a").await);
    let base = build(&files, None, "base", 1);
    push(&h, "alice", &[&base]).await.unwrap();
    set(&mut files, "Source/a.cpp", blob(&h, "code").await);
    let first = build(&files, Some(base.id), "code", 2);
    set(&mut files, "Art/Hero.PNG", blob(&h, "b").await);
    let second = build(&files, Some(first.id), "respelled", 3);
    let err = push(&h, "alice", &[&first, &second]).await.unwrap_err();
    assert_eq!(err.code(), "path_collision", "{err}");
    assert_eq!(h.svc.head_of("main").await.unwrap(), Some(base.id));
}

/// `main` and `feature` each add one spelling of Art/Hero.png.
async fn diverged(h: &Harness) -> (Files, ObjectId, ObjectId) {
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(h, "base").await);
    let base = build(&files, None, "base", 1);
    push(h, "alice", &[&base]).await.unwrap();
    let mut theirs = files.clone();
    set(&mut theirs, "Art/Hero.PNG", blob(h, "theirs").await);
    let f1 = build(&theirs, Some(base.id), "feature", 2);
    h.svc
        .push_commits(&who("alice"), "feature", objects(&[&f1]))
        .await
        .unwrap();
    let hero = blob(h, "ours").await;
    set(&mut files, "Art/Hero.png", hero);
    let m1 = build(&files, Some(base.id), "main", 3);
    push(h, "alice", &[&m1]).await.unwrap();
    set(&mut files, "Art/Hero.PNG", theirs["Art/Hero.PNG"].1);
    (files, m1.id, f1.id)
}

pub async fn a_merge_cannot_bring_a_colliding_pair(store: Store) {
    let h = harness(store);
    let (both, ours, theirs) = diverged(&h).await;
    let request = MergeRequest {
        source: "feature".into(),
        target: None,
        fast_forward: Default::default(),
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    let err = h.svc.merge(&who("alice"), request).await.unwrap_err();
    assert_eq!(err.code(), "path_collision", "{err}");
    let merge = build_merge(&both, vec![ours, theirs], "merge", 4);
    let err = push(&h, "alice", &[&merge]).await.unwrap_err();
    assert_eq!(err.code(), "path_collision", "{err}");
    assert_eq!(h.svc.head_of("main").await.unwrap(), Some(ours));
}

pub async fn racing_spellings_land_once(store: Store) {
    let h = harness(store);
    let c = blob(&h, "a").await;
    let tasks: Vec<_> = ["png", "PNG", "Png", "pNg", "pnG", "PNg"]
        .into_iter()
        .map(|ext| {
            let svc = h.svc.clone();
            tokio::spawn(async move {
                let p = path(&format!("Art/Race.{ext}"));
                svc.checkin(&who("alice"), &p, c, None, "add".into())
                    .await
                    .is_ok()
            })
        })
        .collect();
    let mut wins = 0;
    for t in tasks {
        wins += usize::from(t.await.unwrap());
    }
    assert_eq!(wins, 1);
}

pub async fn racing_locks_on_two_spellings_have_one_winner(store: Store) {
    let h = harness(store);
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let svc = h.svc.clone();
            let name = ["Map", "MAP", "map", "mAp", "maP", "MAp", "mAP", "MaP"][i];
            tokio::spawn(async move {
                let p = path(&format!("Content/{name}.umap"));
                svc.checkout(&p, &UserId::new(format!("u{i}")), None)
                    .await
                    .is_ok()
            })
        })
        .collect();
    let mut wins = 0;
    for t in tasks {
        wins += usize::from(t.await.unwrap());
    }
    assert_eq!(wins, 1);
}
