//! Adding an exclusive file the branch lacks needs no lock and takes no lock slot; changing one it has, under any
//! spelling, still does (decision #2172).

use super::push::{Built, Files, build, build_merge, objects, set};
use super::push_merge::push;
use super::{Harness, Store, blob, harness_with, path, user, who};
use crate::{
    ChangeEntry, Deletion, FastForward, FileMode, MergeRequest, ObjectId, PynError, Resolution,
    RevisionId, WritePath,
};

const LIMIT_ONE: &str =
    "[meta]\ndefault = \"shared\"\nmax_locks_per_user = 1\n[exclusive]\npaths = [\"Content/\"]\n";

async fn head(h: &Harness, branch: &str) -> Option<ObjectId> {
    h.svc.head_of(branch).await.unwrap()
}

async fn checkin(
    h: &Harness,
    branch: &str,
    who_: &str,
    p: &str,
    text: &str,
    base: Option<RevisionId>,
) -> crate::Result<()> {
    let c = blob(h, text).await;
    h.svc
        .checkin_on(
            branch,
            &who(who_),
            &path(p),
            c,
            FileMode::Regular,
            base,
            text.into(),
        )
        .await
        .map(drop)
}

async fn changeset(
    h: &Harness,
    entries: &[(&str, &str, Option<u64>)],
    deletions: &[(&str, u64)],
) -> crate::Result<()> {
    let mut changed = Vec::new();
    for (p, text, base) in entries {
        changed.push(ChangeEntry {
            path: path(p),
            content: blob(h, text).await,
            file_mode: FileMode::Regular,
            base: base.map(RevisionId),
        });
    }
    let deletions = deletions
        .iter()
        .map(|(p, base)| Deletion {
            path: path(p),
            base: Some(RevisionId(*base)),
        })
        .collect();
    h.svc
        .checkin_changes_on("main", &who("alice"), changed, deletions, "set".into())
        .await
        .map(drop)
}

fn needs_lock(err: &PynError, p: &str) {
    assert!(
        matches!(err, PynError::LockRequired(at) if at == &path(p)),
        "{err}"
    );
}

fn held_by_bob(err: &PynError) {
    assert!(
        matches!(err, PynError::LockHeld { owner, .. } if owner == &user("bob")),
        "{err}"
    );
}

pub async fn new_exclusive_files_need_no_lock_and_no_lock_slot(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    let mine = path("Content/mine.umap");
    h.svc.checkout(&mine, &user("alice"), None).await.unwrap();
    let x = blob(&h, "x").await;
    let mut files = Files::new();
    for p in ["Content/a.umap", "Content/b.umap", "Content/c.umap"] {
        set(&mut files, p, x);
    }
    let first = build(&files, None, "three", 1);
    push(&h, "alice", &[&first]).await.unwrap();
    checkin(&h, "main", "alice", "Content/d.umap", "d", None)
        .await
        .unwrap();
    changeset(
        &h,
        &[("Content/e.umap", "e", None), ("Content/f.umap", "f", None)],
        &[],
    )
    .await
    .unwrap();

    let held = h.svc.locks().await.unwrap();
    assert_eq!(held.len(), 1, "the unrelated lock is kept: {held:?}");
    assert_eq!(held[0].path, mine);

    // A lock the writer took on a new path is still used up by the write.
    checkin(&h, "main", "alice", mine.as_str(), "mine", None)
        .await
        .unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn someone_elses_lock_stops_a_new_file_in_any_spelling(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", "Source/a.cpp", "a", None)
        .await
        .unwrap();
    let tip = head(&h, "main").await;
    let (a, x) = (blob(&h, "a").await, blob(&h, "x").await);
    for locked in ["Content/new.umap", "Content/NEW.umap"] {
        let bob = path(locked);
        h.svc.checkout(&bob, &user("bob"), None).await.unwrap();
        let err = checkin(&h, "main", "alice", "Content/new.umap", "n", None).await;
        held_by_bob(&err.unwrap_err());
        let err = changeset(&h, &[("Content/new.umap", "n", None)], &[]).await;
        held_by_bob(&err.unwrap_err());
        let mut files = Files::new();
        set(&mut files, "Source/a.cpp", a);
        set(&mut files, "Content/new.umap", x);
        let add = build(&files, tip, "add", 2);
        held_by_bob(&push(&h, "alice", &[&add]).await.unwrap_err());
        let err = h
            .svc
            .push_commits(&who("alice"), "side", objects(&[&add]))
            .await
            .unwrap_err();
        held_by_bob(&err);
        assert_eq!(head(&h, "main").await, tip);
        h.svc.release(&bob, &user("bob")).await.unwrap();
    }
}

pub async fn a_lock_taken_while_a_new_file_is_written_stops_it(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    let p = path("Content/new.umap");
    let (svc, locked) = (h.svc.clone(), p.clone());
    h.svc.before_next_write(WritePath::Checkin, async move {
        svc.checkout(&locked, &user("bob"), None).await.unwrap();
    });
    let err = checkin(&h, "main", "alice", p.as_str(), "n", None).await;
    held_by_bob(&err.unwrap_err());
    assert!(h.svc.head(&p).await.unwrap().is_none());
}

/// The file added meanwhile is no longer new to the writer that raced it.
pub async fn a_file_added_while_another_adds_it_is_not_overwritten(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    let svc = h.svc.clone();
    let theirs = blob(&h, "theirs").await;
    let p = path("Content/new.umap");
    let at = p.clone();
    h.svc.before_next_write(WritePath::Checkin, async move {
        svc.checkin(&who("bob"), &at, theirs, None, "theirs".into())
            .await
            .unwrap();
    });
    let err = checkin(&h, "main", "alice", p.as_str(), "mine", None)
        .await
        .unwrap_err();
    needs_lock(&err, p.as_str());
    assert_eq!(h.svc.head(&p).await.unwrap().unwrap().content, theirs);
}

pub async fn an_existing_exclusive_file_is_not_changed_through_the_new_file_rule(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    let (old, new) = (blob(&h, "old").await, blob(&h, "new").await);
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", old);
    let base = build(&files, None, "base", 1);
    push(&h, "alice", &[&base]).await.unwrap();
    let at = Some(base.id);

    // Modified, with a new file beside it that needs no lock: nothing lands.
    let mut edit = files.clone();
    set(&mut edit, "Content/a.umap", new);
    set(&mut edit, "Content/b.umap", new);
    let edit = build(&edit, at, "edit", 2);
    needs_lock(
        &push(&h, "alice", &[&edit]).await.unwrap_err(),
        "Content/a.umap",
    );

    let none = Files::new();
    let gone = build(&none, at, "delete", 3);
    needs_lock(
        &push(&h, "alice", &[&gone]).await.unwrap_err(),
        "Content/a.umap",
    );
    let mut back = Files::new();
    set(&mut back, "Content/a.umap", new);
    let back = build(&back, Some(gone.id), "add again", 4);
    needs_lock(
        &push(&h, "alice", &[&gone, &back]).await.unwrap_err(),
        "Content/a.umap",
    );

    // Renamed, to another name and to another case.
    for (n, to) in ["Content/z.umap", "Content/A.umap"].into_iter().enumerate() {
        let mut moved = Files::new();
        set(&mut moved, to, old);
        let moved = build(&moved, at, "move", 5 + n as i64);
        let err = push(&h, "alice", &[&moved]).await.unwrap_err();
        assert!(matches!(err, PynError::LockRequired(_)), "{to}: {err}");
    }

    // Another case or normalization of the name beside the file is not a new file.
    let mut twin = files.clone();
    set(&mut twin, "Content/A.umap", new);
    let twin = build(&twin, at, "twin", 8);
    needs_lock(
        &push(&h, "alice", &[&twin]).await.unwrap_err(),
        "Content/A.umap",
    );
    let err = checkin(&h, "main", "alice", "Content/A.umap", "twin", None).await;
    needs_lock(&err.unwrap_err(), "Content/A.umap");
    let err = changeset(&h, &[("Content/A.umap", "twin", None)], &[]).await;
    needs_lock(&err.unwrap_err(), "Content/A.umap");
    let err = changeset(
        &h,
        &[("Content/A.umap", "twin", None)],
        &[("Content/a.umap", 1)],
    )
    .await;
    assert!(matches!(err, Err(PynError::LockRequired(_))), "{err:?}");

    let err = checkin(&h, "main", "alice", "Content/a.umap", "new", None).await;
    needs_lock(&err.unwrap_err(), "Content/a.umap");
    let err = changeset(&h, &[], &[("Content/a.umap", 1)]).await;
    needs_lock(&err.unwrap_err(), "Content/a.umap");

    // A new branch starts with the files of the commit it starts from.
    let err = h
        .svc
        .push_commits(&who("alice"), "side", objects(&[&edit]))
        .await
        .unwrap_err();
    needs_lock(&err, "Content/a.umap");

    assert_eq!(head(&h, "main").await, at);
    assert_eq!(
        h.svc.history(&path("Content/a.umap")).await.unwrap().len(),
        1
    );
    assert!(h.svc.head(&path("Content/b.umap")).await.unwrap().is_none());
}

pub async fn a_file_added_earlier_in_the_push_stays_new(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    let (one, two) = (blob(&h, "one").await, blob(&h, "two").await);
    let mut files = Files::new();
    set(&mut files, "Content/a.umap", one);
    let add = build(&files, None, "add", 1);
    set(&mut files, "Content/a.umap", two);
    let edit = build(&files, Some(add.id), "edit", 2);
    let gone = build(&Files::new(), Some(edit.id), "delete", 3);
    let back = build(&files, Some(gone.id), "back", 4);
    push(&h, "alice", &[&add, &edit, &gone, &back])
        .await
        .unwrap();
    let hist = h.svc.history(&path("Content/a.umap")).await.unwrap();
    assert_eq!(hist.len(), 4);

    // Once pushed it is a file of the branch.
    set(&mut files, "Content/a.umap", one);
    let next = build(&files, Some(back.id), "next", 5);
    needs_lock(
        &push(&h, "alice", &[&next]).await.unwrap_err(),
        "Content/a.umap",
    );
}

/// Decision #2666: a path the branch has deleted is added back only under the writer's lock, on every write path.
pub async fn a_deleted_file_needs_the_lock_and_one_only_on_another_branch_is_new(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", "Source/a.cpp", "a", None)
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    checkin(&h, "side", "alice", "Content/a.umap", "side", None)
        .await
        .unwrap();
    checkin(&h, "main", "bob", "Content/a.umap", "main", None)
        .await
        .unwrap();
    let p = path("Content/a.umap");
    let main = h.svc.revision_on("main", &p).await.unwrap().unwrap().id;
    h.svc
        .checkout(&p, &user("alice"), Some(main))
        .await
        .unwrap();
    changeset(&h, &[], &[("Content/a.umap", main.0)])
        .await
        .unwrap();
    let gone = head(&h, "main").await;

    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "a").await);
    for (n, to) in ["Content/a.umap", "Content/A.umap"].into_iter().enumerate() {
        let mut back = files.clone();
        set(&mut back, to, blob(&h, "main").await);
        let back = build(&back, gone, "back", 2 + n as i64);
        needs_lock(&push(&h, "alice", &[&back]).await.unwrap_err(), to);
        let err = checkin(&h, "main", "alice", to, "main", None).await;
        needs_lock(&err.unwrap_err(), to);
        let err = changeset(&h, &[(to, "main", None)], &[]).await;
        needs_lock(&err.unwrap_err(), to);
    }
    assert_eq!(head(&h, "main").await, gone);

    // A copy of the deleted file cannot take the lock; a caller with no copy of it can.
    let stale = h.svc.checkout(&p, &user("alice"), Some(main)).await;
    assert!(
        matches!(stale, Err(PynError::StaleBase { .. })),
        "{stale:?}"
    );
    h.svc.checkout(&p, &user("alice"), None).await.unwrap();
    checkin(&h, "main", "alice", p.as_str(), "unrelated", None)
        .await
        .unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}

/// Adding one path on two branches is not stopped by locks; merging the second one conflicts, and settling it changes
/// an existing file.
pub async fn the_same_file_added_on_two_branches_conflicts_when_merged(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", "Source/a.cpp", "a", None)
        .await
        .unwrap();
    for (branch, who_) in [("one", "alice"), ("two", "bob")] {
        h.svc
            .create_branch(&who("alice"), branch, Some("main"))
            .await
            .unwrap();
        checkin(&h, branch, who_, "Content/a.umap", branch, None)
            .await
            .unwrap();
    }
    let merge = |source: &str| MergeRequest {
        source: source.into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&who("alice"), merge("one")).await.unwrap();
    let before = head(&h, "main").await;
    let err = h.svc.merge(&who("bob"), merge("two")).await.unwrap_err();
    assert!(matches!(err, PynError::MergeConflict(_)), "{err}");
    assert_eq!(head(&h, "main").await, before);

    // A pushed merge that takes the other branch's version needs the lock.
    let one = before.unwrap();
    let two = head(&h, "two").await.unwrap();
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "a").await);
    set(&mut files, "Content/a.umap", blob(&h, "two").await);
    let settle = build_merge(&files, vec![one, two], "settle", 9);
    needs_lock(
        &push(&h, "bob", &[&settle]).await.unwrap_err(),
        "Content/a.umap",
    );
}

const MAP: &str = "Content/a.umap";

/// `main` is at `added`, which brought `MAP` onto `root`; `side` was cut at `root`, before the file existed.
struct Forked {
    h: Harness,
    root: Built,
    added: Built,
    files: Files,
}

async fn forked(store: Store) -> Forked {
    let h = harness_with(store, LIMIT_ONE);
    let mut files = Files::new();
    set(&mut files, "Source/a.cpp", blob(&h, "a").await);
    let root = build(&files, None, "root", 1);
    push(&h, "alice", &[&root]).await.unwrap();
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    set(&mut files, MAP, blob(&h, "theirs").await);
    let added = build(&files, Some(root.id), "add", 2);
    push(&h, "bob", &[&added]).await.unwrap();
    Forked {
        h,
        root,
        added,
        files,
    }
}

impl Forked {
    async fn with(&self, text: &str) -> Files {
        let mut files = self.files.clone();
        set(&mut files, MAP, blob(&self.h, text).await);
        files
    }

    fn without(&self) -> Files {
        let mut files = self.files.clone();
        files.remove(MAP);
        files
    }

    /// The push to `side` needs a lock; if it lands, what a fast-forward of `main` then does is reported.
    async fn refused(&self, what: &str, parts: &[&Built]) {
        let pushed = self
            .h
            .svc
            .push_commits(&who("alice"), "side", objects(parts))
            .await;
        match pushed {
            Err(e) => needs_lock(&e, MAP),
            Ok(_) => {
                let forwarded = self.forward().await;
                let content = self.h.svc.head(&path(MAP)).await.unwrap();
                panic!("{what} landed without a lock; main: {forwarded:?}, now {content:?}");
            }
        }
    }

    async fn forward(&self) -> crate::Result<Option<ObjectId>> {
        let request = MergeRequest {
            source: "side".into(),
            target: Some("main".into()),
            fast_forward: FastForward::Allow,
            message: None,
            expect_target: None,
            resolutions: Vec::new(),
        };
        self.h
            .svc
            .merge(&who("alice"), request)
            .await
            .map(|r| r.commit)
    }

    /// A commit on `side` alone, so merging `main` there is a real merge.
    async fn diverge(&self) -> (Built, Files) {
        let mut files = self.files.clone();
        files.remove(MAP);
        set(&mut files, "Source/side.cpp", blob(&self.h, "s").await);
        let own = build(&files, Some(self.root.id), "side", 3);
        self.h
            .svc
            .push_commits(&who("alice"), "side", objects(&[&own]))
            .await
            .unwrap();
        (own, files)
    }
}

pub async fn a_file_a_known_commit_brings_in_is_not_new_to_the_commits_after_it(store: Store) {
    let f = forked(store).await;
    let edit = build(&f.with("mine").await, Some(f.added.id), "edit", 4);
    f.refused("an edit", &[&f.added, &edit]).await;
    let gone = build(&f.without(), Some(f.added.id), "delete", 5);
    f.refused("a deletion", &[&f.added, &gone]).await;
    assert_eq!(head(&f.h, "side").await, Some(f.root.id));

    f.h.svc
        .checkout_on("side", &path(MAP), &user("alice"), None)
        .await
        .unwrap();
    f.h.svc
        .push_commits(&who("alice"), "side", objects(&[&f.added, &edit]))
        .await
        .unwrap();
    assert!(f.h.svc.locks().await.unwrap().is_empty());
    f.forward().await.unwrap();
}

/// A stored merge the branch moves over keeps the files of its second parent, which are not new after it.
pub async fn a_file_a_stored_merge_brings_in_is_not_new_to_the_commits_after_it(store: Store) {
    let f = forked(store).await;
    let before = blob(&f.h, "a changed").await;
    let mut with = f.files.clone();
    set(&mut with, "Source/a.cpp", before);
    let main = build(&with, Some(f.added.id), "main moves on", 4);
    f.h.svc
        .push_commits(&who("alice"), "main", objects(&[&main]))
        .await
        .unwrap();
    let stored = build_merge(&with, vec![f.root.id, main.id], "stored", 5);
    f.h.svc
        .push_commits(&who("alice"), "x", objects(&[&stored]))
        .await
        .unwrap();

    let mut changed = with.clone();
    set(&mut changed, MAP, blob(&f.h, "mine").await);
    let side = build(&changed, Some(stored.id), "side", 6);
    let merge = build_merge(&changed, vec![stored.id, side.id], "merge", 7);
    let mut between = with.clone();
    set(&mut between, "Source/b.cpp", before);
    let next = build(&between, Some(stored.id), "next", 8);
    let mut after = between.clone();
    set(&mut after, MAP, blob(&f.h, "mine").await);
    let later = build(&after, Some(next.id), "later side", 9);
    let joined = build_merge(&after, vec![next.id, later.id], "merge later", 10);
    for (what, parts) in [
        ("a side of it", vec![&stored, &side, &merge]),
        ("a side of its child", vec![&stored, &next, &later, &joined]),
    ] {
        let got =
            f.h.svc
                .push_commits(&who("carol"), "main", objects(&parts))
                .await;
        assert!(
            matches!(got, Err(PynError::LockRequired(_))),
            "{what}: {got:?}"
        );
        assert_eq!(head(&f.h, "main").await, Some(main.id), "{what}");
    }
}

/// A side line off a commit the branch already built on still sees that commit's files.
pub async fn a_side_line_sees_the_files_of_a_commit_with_two_children(store: Store) {
    let f = forked(store).await;
    let new = "Content/n.umap";
    let mut files = f.files.clone();
    set(&mut files, new, blob(&f.h, "new").await);
    let adds = build(&files, Some(f.added.id), "adds", 4);
    let mut ours = files.clone();
    set(&mut ours, "Source/b.cpp", blob(&f.h, "b").await);
    let local = build(&ours, Some(adds.id), "local", 5);
    let mut changed = files.clone();
    set(&mut changed, new, blob(&f.h, "edited").await);
    let edit = build(&changed, Some(adds.id), "edit", 6);
    let back = build(&files, Some(edit.id), "back", 7);
    let merge = build_merge(&ours, vec![local.id, back.id], "merge", 8);

    let err = push(&f.h, "carol", &[&adds, &local, &edit, &back, &merge])
        .await
        .unwrap_err();
    needs_lock(&err, new);
}

pub async fn a_pushed_merge_cannot_change_or_drop_a_file_it_brings_in(store: Store) {
    let f = forked(store).await;
    let (own, mine) = f.diverge().await;
    let parents = vec![own.id, f.added.id];
    for (what, content) in [
        ("a changing merge", Some("mine")),
        ("a dropping merge", None),
    ] {
        let mut files = mine.clone();
        if let Some(text) = content {
            set(&mut files, MAP, blob(&f.h, text).await);
        }
        let merge = build_merge(&files, parents.clone(), what, 6);
        f.refused(what, &[&merge]).await;
    }
    assert_eq!(head(&f.h, "side").await, Some(own.id));
}

pub async fn a_file_a_pushed_merge_adopts_is_not_new_to_the_commits_after_it(store: Store) {
    let f = forked(store).await;
    let (own, mine) = f.diverge().await;
    let mut files = mine.clone();
    set(&mut files, MAP, blob(&f.h, "theirs").await);
    let merge = build_merge(&files, vec![own.id, f.added.id], "merge", 6);
    set(&mut files, MAP, blob(&f.h, "mine").await);
    let edit = build(&files, Some(merge.id), "edit", 7);
    f.refused("an edit after a merge", &[&merge, &edit]).await;
    let mut dropped = files.clone();
    dropped.remove(MAP);
    let gone = build(&dropped, Some(merge.id), "delete", 8);
    f.refused("a deletion after a merge", &[&merge, &gone])
        .await;

    // Taking the file as it is needs no lock; changing it afterwards does.
    f.h.svc
        .push_commits(&who("alice"), "side", objects(&[&merge]))
        .await
        .unwrap();
    f.refused("a later push", &[&edit]).await;
    f.forward().await.unwrap();
}

/// The push creates the file itself, then merges the branch that already has it.
pub async fn a_file_the_push_created_stops_being_its_own_once_a_merge_has_it(store: Store) {
    let f = forked(store).await;
    let (own, mine) = f.diverge().await;
    for (n, text) in [(10, "mine"), (20, "theirs")] {
        let mut files = mine.clone();
        set(&mut files, MAP, blob(&f.h, text).await);
        let add = build(&files, Some(own.id), "add", n);
        set(&mut files, MAP, blob(&f.h, "third").await);
        // Both sides added it and the merge settles on other content.
        if text == "mine" {
            let merge = build_merge(&files, vec![add.id, f.added.id], "settle", n + 1);
            f.refused("an add/add resolution", &[&add, &merge]).await;
        } else {
            let merge_files = {
                let mut m = files.clone();
                set(&mut m, MAP, blob(&f.h, "theirs").await);
                m
            };
            let merge = build_merge(&merge_files, vec![add.id, f.added.id], "same", n + 1);
            let edit = build(&files, Some(merge.id), "edit", n + 2);
            f.refused("an edit after an identical add", &[&add, &merge, &edit])
                .await;
        }
    }
}

/// `main` added `MAP` and deleted it under bob's lock; `add` brings in another `MAP` from the commit before both.
async fn added_and_deleted(store: Store) -> (Forked, ObjectId, Built, Files) {
    let f = forked(store).await;
    let gone = build(&f.without(), Some(f.added.id), "delete", 4);
    f.h.svc
        .checkout(&path(MAP), &user("bob"), Some(RevisionId(1)))
        .await
        .unwrap();
    push(&f.h, "bob", &[&gone]).await.unwrap();
    let mine = f.with("mine").await;
    let add = build(&mine, Some(f.root.id), "mine", 5);
    (f, gone.id, add, mine)
}

/// Free on a branch that never had the file; the branch that deleted it takes it only under a lock (decision #2666).
pub async fn a_file_added_over_one_since_deleted_needs_the_lock_only_where_it_was_deleted(
    store: Store,
) {
    let (f, gone, add, mine) = added_and_deleted(store).await;
    let merge = build_merge(&mine, vec![add.id, gone], "merge", 6);
    needs_lock(
        &push(&f.h, "alice", &[&add, &merge]).await.unwrap_err(),
        MAP,
    );
    f.h.svc
        .push_commits(&who("alice"), "side", objects(&[&add, &merge]))
        .await
        .unwrap();
    let now =
        f.h.svc
            .revision_on("side", &path(MAP))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(now.content, blob(&f.h, "mine").await);
    assert!(f.h.svc.locks().await.unwrap().is_empty());
    let report = f.h.svc.verify(None, true).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);

    // `main` deleted it, and a fast-forward to a revision added without its lock would bring it back.
    needs_lock(&f.forward().await.unwrap_err(), MAP);

    // Once pushed it is a file of the branch.
    let next = build(&f.with("next").await, Some(merge.id), "next", 7);
    let err =
        f.h.svc
            .push_commits(&who("alice"), "side", objects(&[&next]))
            .await
            .unwrap_err();
    needs_lock(&err, MAP);
}

pub async fn someone_elses_lock_stops_a_file_added_over_a_deleted_one(store: Store) {
    let (f, gone, add, mine) = added_and_deleted(store).await;
    let merge = build_merge(&mine, vec![add.id, gone], "merge", 6);
    f.h.svc
        .checkout(&path(MAP), &user("bob"), None)
        .await
        .unwrap();
    held_by_bob(&push(&f.h, "alice", &[&add, &merge]).await.unwrap_err());
    assert_eq!(head(&f.h, "main").await, Some(gone));
}

/// The file is back on `main`: merging the old deletion on the way must not carry the push's own copy over it.
pub async fn merging_a_deletion_does_not_replace_a_live_file_without_a_lock(store: Store) {
    let (f, gone, add, mine) = added_and_deleted(store).await;
    let live = f.with("live").await;
    let back = build(&live, Some(gone), "back", 7);
    f.h.svc
        .checkout(&path(MAP), &user("bob"), None)
        .await
        .unwrap();
    push(&f.h, "bob", &[&back]).await.unwrap();
    let merge = build_merge(&mine, vec![add.id, gone], "merge", 8);

    let keep_mine = build_merge(&mine, vec![merge.id, back.id], "keep mine", 9);
    let third = f.with("third").await;
    let overwrite = build_merge(&third, vec![merge.id, back.id], "third", 10);
    for last in [&keep_mine, &overwrite] {
        let err = push(&f.h, "alice", &[&add, &merge, last])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PynError::MergeConflict(p) if p == &[path(MAP)])
                || matches!(&err, PynError::LockRequired(p) if p == &path(MAP)),
            "{err}"
        );
    }
    assert_eq!(head(&f.h, "main").await, Some(back.id));
}

/// An addition the server already has is a file from then on, over a deletion too.
pub async fn a_stored_addition_merged_over_a_deletion_needs_the_lock(store: Store) {
    let (f, gone, add, mine) = added_and_deleted(store).await;
    f.h.svc
        .push_commits(&who("alice"), "side", objects(&[&add]))
        .await
        .unwrap();
    let merge = build_merge(&mine, vec![add.id, gone], "merge", 6);
    needs_lock(
        &push(&f.h, "alice", &[&add, &merge]).await.unwrap_err(),
        MAP,
    );
    assert_eq!(head(&f.h, "main").await, Some(gone));
}

/// A server merge that brings back a file the target deleted changes what the source has.
pub async fn a_merge_resolution_of_a_file_only_the_source_has_needs_the_lock(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", MAP, "base", None)
        .await
        .unwrap();
    h.svc
        .create_branch(&who("alice"), "side", Some("main"))
        .await
        .unwrap();
    let at = Some(RevisionId(1));
    h.svc
        .checkout_on("side", &path(MAP), &user("alice"), at)
        .await
        .unwrap();
    checkin(&h, "side", "alice", MAP, "side", at).await.unwrap();
    h.svc
        .checkout(&path(MAP), &user("alice"), at)
        .await
        .unwrap();
    changeset(&h, &[], &[(MAP, 1)]).await.unwrap();
    let before = head(&h, "main").await;
    let request = MergeRequest {
        source: "side".into(),
        target: Some("main".into()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: vec![Resolution {
            path: path(MAP),
            content: blob(&h, "settled").await,
            file_mode: FileMode::Regular,
        }],
    };
    let err = h.svc.merge(&who("alice"), request).await.unwrap_err();
    needs_lock(&err, MAP);
    assert_eq!(head(&h, "main").await, before);
}

const OLD: &str = "Content/hero.png";
const NEW: &str = "Content/Hero.png";

/// One lock, on either name, covers a rename that only changes letter case, so it fits a lock limit of one.
pub async fn a_case_only_rename_in_a_changeset_needs_one_lock(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", OLD, "x", None).await.unwrap();
    let rename = async || changeset(&h, &[(NEW, "x", None)], &[(OLD, 1)]).await;
    let err = rename().await.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    h.svc
        .checkout(&path(NEW), &user("alice"), None)
        .await
        .unwrap();
    rename().await.unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}

pub async fn a_case_only_rename_in_a_push_needs_one_lock(store: Store) {
    let h = harness_with(store, LIMIT_ONE);
    checkin(&h, "main", "alice", OLD, "x", None).await.unwrap();
    let mut files = Files::new();
    set(&mut files, NEW, blob(&h, "x").await);
    let rename = build(&files, head(&h, "main").await, "rename", 2);
    let err = push(&h, "alice", &[&rename]).await.unwrap_err();
    assert!(matches!(err, PynError::LockRequired(_)), "{err}");
    h.svc
        .checkout(&path(OLD), &user("alice"), Some(RevisionId(1)))
        .await
        .unwrap();
    push(&h, "alice", &[&rename]).await.unwrap();
    assert!(h.svc.locks().await.unwrap().is_empty());
}
