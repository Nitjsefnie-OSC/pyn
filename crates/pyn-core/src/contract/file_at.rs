//! A file at a commit, read from trees, against the revision rows while those are still written.

use chrono::Utc;

use super::push::{Built, Files, build, build_merge, objects, set};
use super::{Store, blob, harness, who};
use crate::merge::{FastForward, MergeRequest};
use crate::{
    FileMode, FileVersion, MetadataStore, Mode, NewRevision, ObjectId, Person, RepoId, RepoPath,
    RevisionId, UserId,
};

const PATHS: [&str; 9] = ["a", "a/x", "a/y", "b", "c/d", "later", "m", "tool", "never"];

/// Every path at every one of `commits` reads from trees as its revision rows say.
pub async fn file_at_matches_revisions(
    store: &dyn MetadataStore,
    repo: &RepoId,
    commits: &[ObjectId],
) {
    for (n, commit) in commits.iter().enumerate() {
        for path in PATHS {
            let path = RepoPath::new(path).unwrap();
            let file = store.file_at(repo, commit, &path).await.unwrap();
            let row = store.revision_at(repo, commit, &path).await.unwrap();
            let gone = store.removal_at(repo, commit, &path).await.unwrap();
            let read = |f: FileVersion| {
                (
                    (f.number, f.content, f.file_mode),
                    (f.commit, f.mode, f.pushed_by),
                )
            };
            // A version without a number has no row to agree with.
            let found = file.as_ref().or(gone.as_ref());
            if found.is_some_and(|f| f.number.is_none()) {
                assert!(row.is_none(), "{path} at commit {n}");
                continue;
            }
            let deleted = row.as_ref().map(|r| r.deleted);
            let row = row.map(|r| {
                (
                    (Some(r.id), r.content, r.file_mode),
                    (r.commit, r.mode, Some(r.author)),
                )
            });
            let (live, removed) = match deleted {
                Some(true) => (None, row),
                _ => (row, None),
            };
            assert_eq!(file.map(read), live, "{path} at commit {n}");
            assert_eq!(gone.map(read), removed, "removal of {path} at commit {n}");
        }
    }
}

/// Builds a history with a merge, removals and a folder turned into a file, checks it, and returns its commits.
pub async fn a_file_at_a_commit_reads_from_trees(store: Store) -> (RepoId, Vec<ObjectId>) {
    let h = harness(store.clone());
    let alice = who("alice");
    let (one, two) = (blob(&h, "one").await, blob(&h, "two").await);
    let mut commits = Vec::new();
    let mut push = async |branch: &str, built: &Built| {
        h.svc
            .push_commits_recorded(&alice, branch, objects(&[built]))
            .await
            .unwrap();
        commits.push(built.id);
    };

    let mut files = Files::new();
    for p in ["a/x", "a/y", "b", "tool"] {
        set(&mut files, p, one);
    }
    let c1 = build(&files, None, "c1", 1);
    push("main", &c1).await;
    set(&mut files, "a/x", two);
    files.insert("tool".into(), (FileMode::Executable, one));
    let c2 = build(&files, Some(c1.id), "c2", 2);
    push("main", &c2).await;

    let mut side = files.clone();
    set(&mut side, "a/y", two);
    set(&mut side, "m", one);
    side.remove("b");
    let s1 = build(&side, Some(c2.id), "s1", 3);
    push("side", &s1).await;

    set(&mut files, "c/d", one);
    let c3 = build(&files, Some(c2.id), "c3", 4);
    push("main", &c3).await;
    set(&mut side, "c/d", one);
    let merge = build_merge(&side, vec![c3.id, s1.id], "merge", 5);
    push("main", &merge).await;
    let mut files = side;

    files.remove("a/x");
    let c5 = build(&files, Some(merge.id), "c5", 6);
    push("main", &c5).await;
    set(&mut files, "a/x", one);
    let c6 = build(&files, Some(c5.id), "c6", 7);
    push("main", &c6).await;
    files.retain(|p, _| !p.starts_with("a/"));
    set(&mut files, "a", one);
    let c7 = build(&files, Some(c6.id), "c7", 8);
    push("main", &c7).await;
    files.remove("tool");
    let gone = build(&files, Some(c7.id), "gone", 9);
    push("gone", &gone).await;

    let repo = h.svc.repo().clone();
    let bob = UserId::new("bob");
    let path = RepoPath::new("m").unwrap();
    let head = store.revision_at(&repo, &c7.id, &path).await.unwrap();
    let checked_in = NewRevision {
        path,
        content: two,
        file_mode: FileMode::Regular,
        author: bob.clone(),
        person: Person::for_user(&bob, None),
        message: "checked in".into(),
        created_at: Utc::now(),
        restored_from: None,
        mode: Mode::Shared,
        deleted: false,
        size: 3,
        changeset: None,
        from_client: false,
        pieces: Vec::new(),
    };
    let made = store
        .commit_revision(&repo, checked_in, head.map(|r| r.id), None, Utc::now())
        .await
        .unwrap();
    commits.push(made.commit);

    // New revisions of unchanged content: a conversion to exclusive, then an identical check-in.
    let policy = blob(
        &h,
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"b\", \"c/d\"]\n",
    )
    .await;
    let checkin = async |path: &str, content, base: Option<RevisionId>| {
        let path = RepoPath::new(path).unwrap();
        h.svc
            .checkin_recorded(
                "main",
                &alice,
                &path,
                content,
                FileMode::Regular,
                base,
                "again".into(),
            )
            .await
            .unwrap();
        h.svc.head_of("main").await.unwrap().unwrap()
    };
    let converted = checkin(".pyn/pyn.toml", policy, None).await;
    commits.push(converted);
    let c_d = RepoPath::new("c/d").unwrap();
    let current = store.revision_at(&repo, &converted, &c_d).await.unwrap();
    let current = current.unwrap();
    assert_eq!(current.mode, Some(Mode::Exclusive));
    h.svc
        .checkout(&c_d, &alice, Some(current.id))
        .await
        .unwrap();
    commits.push(checkin("c/d", current.content, Some(current.id)).await);
    // Later commits that leave both alone.
    commits.push(checkin("later", one, None).await);
    // A merge that takes an identical check-in from its second parent.
    h.svc
        .create_branch(&alice, "restamp", Some("main"))
        .await
        .unwrap();
    let c_d_now = store.head_revision(&repo, &c_d).await.unwrap().unwrap();
    h.svc
        .checkout_on("restamp", &c_d, &alice, Some(c_d_now.id))
        .await
        .unwrap();
    h.svc
        .checkin_recorded(
            "restamp",
            &alice,
            &c_d,
            c_d_now.content,
            FileMode::Regular,
            Some(c_d_now.id),
            "once more".into(),
        )
        .await
        .unwrap();
    commits.push(h.svc.head_of("restamp").await.unwrap().unwrap());
    let later = RepoPath::new("later").unwrap();
    super::checkin_over(&h.svc, &alice, &later, two, "again".into())
        .await
        .unwrap();
    commits.push(h.svc.head_of("main").await.unwrap().unwrap());
    let merge = MergeRequest {
        source: "restamp".to_string(),
        target: Some("main".to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&alice, merge).await.unwrap();
    commits.push(h.svc.head_of("main").await.unwrap().unwrap());

    file_at_matches_revisions(&*store, &repo, &commits).await;
    (repo, commits)
}
