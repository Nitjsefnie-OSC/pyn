//! A file added again after a deletion on a side branch was written without a lock, so putting it over the default
//! branch's file needs the writer's (pyn#2189).

use super::push::{Built, Files, build, build_merge, objects, set};
use super::push_merge::push;
use super::{Harness, Store, blob, harness, path, user, who};
use crate::{
    ChangeEntry, Deletion, FastForward, FileMode, MergeRequest, ObjectId, PushObjects, PynError,
    Resolution, RevisionId,
};

const MAP: &str = "Content/a.umap";

async fn head(h: &Harness, branch: &str) -> ObjectId {
    h.svc.head_of(branch).await.unwrap().unwrap()
}

async fn checkin(h: &Harness, branch: &str, who_: &str, p: &str, text: &str) {
    checkin_on(h, branch, who_, p, text, None).await;
}

async fn checkin_on(
    h: &Harness,
    branch: &str,
    who_: &str,
    p: &str,
    text: &str,
    base: Option<RevisionId>,
) {
    let content = blob(h, text).await;
    let (p, person) = (path(p), who(who_));
    h.svc
        .checkin_on(
            branch,
            &person,
            &p,
            content,
            FileMode::Regular,
            base,
            text.into(),
        )
        .await
        .unwrap();
}

async fn delete(h: &Harness, branch: &str, base: RevisionId) {
    let deletion = Deletion {
        path: path(MAP),
        base: Some(base),
    };
    h.svc
        .checkin_changes_on(
            branch,
            &who("alice"),
            Vec::<ChangeEntry>::new(),
            vec![deletion],
            "delete".into(),
        )
        .await
        .unwrap();
}

/// Deletes `MAP` on a branch cut from `main` under alice's lock, then adds `added` on a branch cut from that one.
async fn readded(h: &Harness, added: &str, text: &str) {
    checkin(h, "main", "alice", "Source/a.cpp", "a").await;
    checkin(h, "main", "alice", MAP, "base").await;
    let base = h
        .svc
        .revision_on("main", &path(MAP))
        .await
        .unwrap()
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "gone", Some("main"))
        .await
        .unwrap();
    h.svc
        .checkout_on("gone", &path(MAP), &user("alice"), Some(base.id))
        .await
        .unwrap();
    delete(h, "gone", base.id).await;
    h.svc
        .create_branch(&who("alice"), "again", Some("gone"))
        .await
        .unwrap();
    h.svc
        .checkout_on("again", &path(added), &user("carol"), None)
        .await
        .unwrap();
    checkin(h, "again", "carol", added, text).await;
}

fn merge_of(target: &str, fast_forward: FastForward) -> MergeRequest {
    MergeRequest {
        source: "again".into(),
        target: Some(target.into()),
        fast_forward,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    }
}

fn needs_lock(err: PynError, p: &str) {
    assert!(
        matches!(&err, PynError::LockRequired(at) if at == &path(p)),
        "{err}"
    );
}

async fn lock_main_file(h: &Harness) {
    let base: RevisionId = h
        .svc
        .revision_on("main", &path(MAP))
        .await
        .unwrap()
        .unwrap()
        .id;
    h.svc
        .checkout(&path(MAP), &user("carol"), Some(base))
        .await
        .unwrap();
}

pub async fn a_file_added_again_needs_the_lock_to_replace_the_default_branches(store: Store) {
    let h = harness(store);
    readded(&h, MAP, "other").await;
    let before = head(&h, "main").await;
    for fast_forward in [FastForward::Allow, FastForward::Never] {
        let request = merge_of("main", fast_forward);
        let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
        needs_lock(err, MAP);
        assert_eq!(head(&h, "main").await, before);
    }

    // The same through a pushed merge that takes the added file.
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "a").await);
    set(&mut files, MAP, blob(&h, "other").await);
    let again = head(&h, "again").await;
    let merge = build_merge(&files, vec![before, again], "merge", 9);
    needs_lock(push(&h, "carol", &[&merge]).await.unwrap_err(), MAP);
    assert_eq!(head(&h, "main").await, before);

    lock_main_file(&h).await;
    let request = merge_of("main", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
    assert_eq!(head(&h, "main").await, again);
}

/// The old content again, or any other branch, needs no lock.
pub async fn a_file_added_again_unchanged_or_off_the_default_branch_needs_no_lock(store: Store) {
    let h = harness(store);
    readded(&h, MAP, "base").await;
    let again = head(&h, "again").await;
    let request = merge_of("main", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
    assert_eq!(head(&h, "main").await, again);
}

pub async fn a_file_added_again_may_replace_another_branches_without_a_lock(store: Store) {
    let h = harness(store);
    readded(&h, MAP, "other").await;
    checkin(&h, "main", "alice", "Source/b.cpp", "b").await;
    h.svc
        .create_branch(&who("alice"), "release", Some("main"))
        .await
        .unwrap();
    let request = merge_of("release", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
}

/// `early` is cut before `MAP` exists.
async fn early(h: &Harness) {
    checkin(h, "main", "alice", "Source/a.cpp", "a").await;
    h.svc
        .create_branch(&who("alice"), "early", Some("main"))
        .await
        .unwrap();
    checkin(h, "main", "alice", MAP, "base").await;
}

fn from_early(source: &str, target: &str, fast_forward: FastForward) -> MergeRequest {
    MergeRequest {
        source: source.into(),
        ..merge_of(target, fast_forward)
    }
}

async fn refused_from_early(h: &Harness) {
    let before = head(h, "main").await;
    for fast_forward in [FastForward::Allow, FastForward::Never] {
        let request = from_early("early", "main", fast_forward);
        let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
        needs_lock(err, MAP);
        assert_eq!(head(h, "main").await, before);
    }
}

/// The branch never had a pointer for the file, so the revision it adds has no base.
pub async fn a_file_added_where_the_deletion_left_no_pointer_needs_the_lock(store: Store) {
    let h = harness(store);
    early(&h).await;
    let base = h
        .svc
        .revision_on("main", &path(MAP))
        .await
        .unwrap()
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "gone", Some("main"))
        .await
        .unwrap();
    h.svc
        .checkout_on("gone", &path(MAP), &user("alice"), Some(base.id))
        .await
        .unwrap();
    delete(&h, "gone", base.id).await;
    checkin(&h, "early", "carol", "Source/b.cpp", "b").await;
    let request = from_early("gone", "early", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
    // The merge brought the deletion, so the file is added under the lock (decision #2666).
    h.svc
        .checkout_on("early", &path(MAP), &user("carol"), None)
        .await
        .unwrap();
    checkin(&h, "early", "carol", MAP, "other").await;
    refused_from_early(&h).await;
}

/// The addition is older than the locked edit it would replace.
pub async fn a_file_added_before_a_locked_edit_needs_the_lock_to_replace_it(store: Store) {
    let h = harness(store);
    early(&h).await;
    checkin(&h, "early", "carol", MAP, "other").await;
    let base = h
        .svc
        .revision_on("main", &path(MAP))
        .await
        .unwrap()
        .unwrap();
    h.svc
        .checkout(&path(MAP), &user("alice"), Some(base.id))
        .await
        .unwrap();
    checkin_on(&h, "main", "alice", MAP, "edited", Some(base.id)).await;

    // `early` settles the add/add for its own side, then gives the lock up.
    let held = h
        .svc
        .revision_on("early", &path(MAP))
        .await
        .unwrap()
        .unwrap();
    h.svc
        .checkout_on("early", &path(MAP), &user("carol"), Some(held.id))
        .await
        .unwrap();
    let mut request = from_early("main", "early", FastForward::Allow);
    request.resolutions = vec![Resolution {
        path: path(MAP),
        content: blob(&h, "other").await,
        file_mode: FileMode::Regular,
    }];
    h.svc.merge(&who("carol"), request).await.unwrap();
    h.svc.release(&path(MAP), &user("carol")).await.ok();
    refused_from_early(&h).await;
}

/// Edits whose history reaches the file they replace need no lock to merge.
pub async fn an_edited_file_merges_into_the_default_branch_without_a_lock(store: Store) {
    let h = harness(store);
    checkin(&h, "main", "alice", MAP, "base").await;
    h.svc
        .create_branch(&who("alice"), "early", Some("main"))
        .await
        .unwrap();
    for (n, text) in ["one", "two"].into_iter().enumerate() {
        let held = h
            .svc
            .revision_on("early", &path(MAP))
            .await
            .unwrap()
            .unwrap();
        h.svc
            .checkout_on("early", &path(MAP), &user("alice"), Some(held.id))
            .await
            .unwrap();
        checkin_on(&h, "early", "alice", MAP, text, Some(held.id)).await;
        assert_eq!(h.svc.locks().await.unwrap().len(), 0, "{n}");
    }
    let request = from_early("early", "main", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
}

pub async fn a_file_added_again_in_another_spelling_needs_the_lock(store: Store) {
    let h = harness(store);
    readded(&h, "Content/A.umap", "other").await;
    let before = head(&h, "main").await;
    let request = merge_of("main", FastForward::Allow);
    let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
    needs_lock(err, "Content/A.umap");
    assert_eq!(head(&h, "main").await, before);
}

/// The arriving branch never had the file, so adding it there took no lock (decision #2666).
pub async fn a_merge_brings_no_file_back_to_a_branch_that_deleted_it_without_the_lock(
    store: Store,
) {
    let h = harness(store);
    early(&h).await;
    h.svc
        .create_branch(&who("alice"), "release", Some("main"))
        .await
        .unwrap();
    for branch in ["main", "release"] {
        let base = h.svc.revision_on(branch, &path(MAP)).await.unwrap();
        let base = base.unwrap().id;
        h.svc
            .checkout_on(branch, &path(MAP), &user("alice"), Some(base))
            .await
            .unwrap();
        delete(&h, branch, base).await;
        // The same deletion at the same second would be one commit.
        h.clock.advance(chrono::Duration::seconds(1));
    }
    checkin(&h, "early", "carol", "Content/A.umap", "other").await;

    for target in ["main", "release"] {
        let before = head(&h, target).await;
        for fast_forward in [FastForward::Allow, FastForward::Never] {
            let request = from_early("early", target, fast_forward);
            let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
            needs_lock(err, "Content/A.umap");
            assert_eq!(head(&h, target).await, before);
        }
    }
    h.svc
        .checkout(&path("Content/A.umap"), &user("carol"), None)
        .await
        .unwrap();
    let request = from_early("early", "release", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
}

async fn push_to(h: &Harness, branch: &str, parts: &[&Built]) {
    h.svc
        .push_commits(&who("carol"), branch, objects(parts))
        .await
        .unwrap();
}

async fn lock_on(h: &Harness, branch: &str, p: &str) -> Option<RevisionId> {
    let base = h.svc.revision_on(branch, &path(p)).await.unwrap();
    let base = base.map(|r| r.id);
    h.svc
        .checkout_on(branch, &path(p), &user("alice"), base)
        .await
        .unwrap();
    base
}

/// Adds `MAP` on `main` under no lock and deletes it under alice's.
async fn added_then_deleted(h: &Harness) {
    checkin(h, "main", "alice", MAP, "base").await;
    let base = lock_on(h, "main", MAP).await.unwrap();
    delete(h, "main", base).await;
}

async fn refused_on_main(h: &Harness, p: &str) {
    let content = blob(h, "other").await;
    let err = h
        .svc
        .checkin_on(
            "main",
            &who("carol"),
            &path(p),
            content,
            FileMode::Regular,
            None,
            "back".into(),
        )
        .await
        .unwrap_err();
    needs_lock(err, p);
}

/// Decision #2666: a branch had the path if any ancestor of its head did, so a fast-forward forgets no deletion.
pub async fn a_merge_and_a_fast_forward_forget_no_deletion(store: Store) {
    let h = harness(store);
    checkin(&h, "main", "alice", "Source/a.cpp", "a").await;
    h.svc
        .create_branch(&who("alice"), "early", Some("main"))
        .await
        .unwrap();
    added_then_deleted(&h).await;
    checkin(&h, "early", "carol", "Source/b.cpp", "b").await;
    let request = from_early("main", "early", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
    let request = from_early("early", "main", FastForward::Only);
    h.svc.merge(&who("carol"), request).await.unwrap();
    refused_on_main(&h, MAP).await;
    refused_on_main(&h, "Content/A.umap").await;
}

async fn pushed_stored_merges(h: &Harness, without_pointer: bool) {
    checkin(h, "main", "alice", "Source/a.cpp", "a").await;
    for name in ["early", "side"] {
        h.svc
            .create_branch(&who("alice"), name, Some("main"))
            .await
            .unwrap();
    }
    if without_pointer {
        // Added and deleted on another branch, so `main` gets the deletion's history and no pointer.
        h.svc
            .create_branch(&who("alice"), "gone", Some("main"))
            .await
            .unwrap();
        checkin(h, "gone", "alice", MAP, "base").await;
        let base = lock_on(h, "gone", MAP).await.unwrap();
        delete(h, "gone", base).await;
        checkin(h, "main", "alice", "Source/c.cpp", "c").await;
        let request = from_early("gone", "main", FastForward::Allow);
        h.svc.merge(&who("carol"), request).await.unwrap();
    } else {
        added_then_deleted(h).await;
    }
    checkin(h, "early", "carol", "Content/A.umap", "other").await;
    checkin(h, "side", "carol", "Source/b.cpp", "b").await;
    let own = head(h, "side").await;
    let mut stored = vec![own];
    for source in ["early", "main"] {
        let request = from_early(source, "side", FastForward::Allow);
        h.svc.merge(&who("carol"), request).await.unwrap();
        stored.push(head(h, "side").await);
    }

    let before = head(h, "main").await;
    let request = from_early("side", "main", FastForward::Only);
    let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
    needs_lock(err, "Content/A.umap");
    let mut commits = Vec::new();
    for id in stored {
        commits.push((id, h.svc.get_commit(&id).await.unwrap().raw));
    }
    let pushed = PushObjects {
        commits,
        trees: Vec::new(),
    };
    let err = h
        .svc
        .push_commits(&who("carol"), "main", pushed)
        .await
        .unwrap_err();
    needs_lock(err, "Content/A.umap");
    assert_eq!(head(h, "main").await, before);
}

/// Pushing stored commits to move `main` onto a merge is judged as the fast-forward of the same history is.
pub async fn a_push_of_stored_merges_forgets_no_deletion(store: Store) {
    pushed_stored_merges(&harness(store), false).await;
}

/// The same where `main` holds the deletion's history and no pointer for the file.
pub async fn a_push_of_stored_merges_forgets_no_deletion_without_a_pointer(store: Store) {
    pushed_stored_merges(&harness(store), true).await;
}

/// The history a merge brings counts for the commits of the same push after it.
pub async fn a_push_cannot_add_back_what_its_own_merge_brought_in_deleted(store: Store) {
    let h = harness(store);
    checkin(&h, "main", "alice", "Source/a.cpp", "a").await;
    h.svc
        .create_branch(&who("alice"), "early", Some("main"))
        .await
        .unwrap();
    let cut = head(&h, "early").await;
    added_then_deleted(&h).await;
    let gone = head(&h, "main").await;

    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "a").await);
    set(&mut files, "Source/b.cpp", blob(&h, "b").await);
    let mine = build(&files, Some(cut), "mine", 5);
    let merge = build_merge(&files, vec![mine.id, gone], "merge", 6);
    set(&mut files, MAP, blob(&h, "other").await);
    let back = build(&files, Some(merge.id), "back", 7);
    let err = h
        .svc
        .push_commits(&who("carol"), "early", objects(&[&mine, &merge, &back]))
        .await
        .unwrap_err();
    needs_lock(err, MAP);
    push_to(&h, "early", &[&mine, &merge]).await;
}

pub async fn a_file_of_a_deleted_folder_needs_the_lock_to_be_added_back(store: Store) {
    let h = harness(store);
    let nested = "Content/maps/a.umap";
    checkin(&h, "main", "alice", "Source/a.cpp", "a").await;
    checkin(&h, "main", "alice", nested, "base").await;
    let base = lock_on(&h, "main", nested).await;
    let deletion = Deletion {
        path: path(nested),
        base,
    };
    h.svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            Vec::<ChangeEntry>::new(),
            vec![deletion],
            "delete".into(),
        )
        .await
        .unwrap();
    refused_on_main(&h, nested).await;
    checkin(&h, "main", "carol", "Content/maps/b.umap", "new").await;
}

/// A file added back while its path was shared, and so without a lock, is not exempt once it is exclusive.
pub async fn a_file_added_back_while_shared_needs_the_lock_once_exclusive(store: Store) {
    let h = harness(store);
    let policy = |mode: &str| {
        format!("[meta]\ndefault = \"shared\"\n[shared]\npaths = [\".pyn/pyn.toml\"]\n{mode}")
    };
    checkin(&h, "main", "owner", ".pyn/pyn.toml", &policy("")).await;
    checkin(&h, "main", "alice", MAP, "base").await;
    let base = h.svc.revision_on("main", &path(MAP)).await.unwrap();
    delete(&h, "main", base.unwrap().id).await;
    h.svc
        .create_branch(&who("alice"), "again", Some("main"))
        .await
        .unwrap();
    checkin(&h, "again", "carol", MAP, "other").await;
    let base = h.svc.revision_on("main", &path(".pyn/pyn.toml")).await;
    let base = base.unwrap().unwrap().id;
    h.svc
        .checkout(&path(".pyn/pyn.toml"), &user("owner"), Some(base))
        .await
        .ok();
    let locked = policy("[exclusive]\npaths = [\"Content/\"]\n");
    checkin_on(&h, "main", "owner", ".pyn/pyn.toml", &locked, Some(base)).await;
    let request = merge_of("main", FastForward::Allow);
    let err = h.svc.merge(&who("carol"), request).await.unwrap_err();
    needs_lock(err, MAP);
}

/// Renamed by case, deleted and added back under a lock: a branch that has the deletion takes it with no further lock.
pub async fn a_file_added_back_under_a_lock_merges_where_it_was_renamed_and_deleted(store: Store) {
    let h = harness(store);
    let other = "Content/A.umap";
    checkin(&h, "main", "alice", "Source/a.cpp", "a").await;
    checkin(&h, "main", "alice", MAP, "base").await;
    let base = lock_on(&h, "main", MAP).await;
    let deletion = Deletion {
        path: path(MAP),
        base,
    };
    let entry = ChangeEntry {
        path: path(other),
        content: blob(&h, "base").await,
        file_mode: FileMode::Regular,
        base: None,
    };
    h.svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            vec![entry],
            vec![deletion],
            "rename".into(),
        )
        .await
        .unwrap();
    let base = lock_on(&h, "main", other).await;
    let deletion = Deletion {
        path: path(other),
        base,
    };
    h.svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            Vec::<ChangeEntry>::new(),
            vec![deletion],
            "delete".into(),
        )
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "release", Some("main"))
        .await
        .unwrap();
    h.svc
        .checkout(&path(MAP), &user("alice"), None)
        .await
        .unwrap();
    checkin(&h, "main", "alice", MAP, "back").await;
    checkin(&h, "release", "carol", "Source/b.cpp", "b").await;
    let request = from_early("main", "release", FastForward::Allow);
    h.svc.merge(&who("carol"), request).await.unwrap();
}
