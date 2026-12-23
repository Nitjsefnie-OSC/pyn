//! A write names the commit its copy is based on (decision #2646): a shared path is stale only when its content, file
//! mode or presence there differs from the branch's, an exclusive one whenever its revision does.

use std::collections::BTreeMap;

use super::{CountingStore, Harness, Store, blob, harness, path, user, who};
use crate::{
    Base, ChangeEntry, Deletion, FileMode, ObjectId, PynError, Recorded, Result, RevisionId,
};

const S: &str = "Source/s.txt";
const E: &str = "Content/e.umap";

async fn head(h: &Harness) -> ObjectId {
    h.svc.head_of("main").await.unwrap().unwrap()
}

async fn write(
    h: &Harness,
    p: &str,
    text: &str,
    file_mode: FileMode,
    base: Base,
) -> Result<Recorded> {
    let content = blob(h, text).await;
    h.svc
        .checkin_based(
            "main",
            &who("alice"),
            &path(p),
            content,
            file_mode,
            &base,
            text.into(),
        )
        .await
}

async fn write_from(h: &Harness, p: &str, text: &str, commit: &ObjectId) -> Result<Recorded> {
    let base = Base::Commit(commit.to_hex());
    write(h, p, text, FileMode::Regular, base).await
}

async fn add(h: &Harness, p: &str, text: &str) -> ObjectId {
    let base = Base::Revision(None);
    write(h, p, text, FileMode::Regular, base).await.unwrap();
    head(h).await
}

fn stale(result: Result<Recorded>) {
    let err = result.unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
}

async fn delete(h: &Harness, commit: &ObjectId) -> Result<()> {
    let deletion = Deletion {
        path: path(S),
        base: None,
    };
    let commits = BTreeMap::from([(path(S), commit.to_hex())]);
    h.svc
        .checkin_changes_from(
            "main",
            &who("alice"),
            Vec::<ChangeEntry>::new(),
            vec![deletion],
            &commits,
            "delete".into(),
        )
        .await
        .map(drop)
}

pub async fn a_shared_change_made_and_undone_is_not_stale(store: Store) {
    let h = harness(store);
    let one = add(&h, S, "one").await;
    let two = write_from(&h, S, "two", &one).await.unwrap().revision;
    stale(write_from(&h, S, "mine", &one).await);
    assert_eq!(head(&h).await, two.commit, "a refusal writes nothing");

    write_from(&h, S, "one", &two.commit).await.unwrap();
    let made = write_from(&h, S, "mine", &one).await.unwrap().revision;
    assert_eq!(made.base, Some(RevisionId(3)), "the head it replaced");
}

pub async fn a_shared_path_is_stale_when_its_mode_or_presence_differs(store: Store) {
    let h = harness(store);
    let empty = add(&h, "Source/other.txt", "other").await;
    let one = add(&h, S, "one").await;
    // Absent at the base, present now.
    stale(write_from(&h, S, "two", &empty).await);

    let base = Base::Commit(one.to_hex());
    write(&h, S, "one", FileMode::Executable, base)
        .await
        .unwrap();
    stale(write_from(&h, S, "two", &one).await);

    let executable = head(&h).await;
    delete(&h, &executable).await.unwrap();
    stale(write_from(&h, S, "two", &executable).await);
    // Absent at both.
    write_from(&h, S, "again", &empty).await.unwrap();
}

pub async fn a_deletion_names_its_base_commit(store: Store) {
    let h = harness(store);
    let one = add(&h, S, "one").await;
    let two = write_from(&h, S, "two", &one).await.unwrap().revision;
    let err = delete(&h, &one).await.unwrap_err();
    assert!(matches!(err, PynError::StaleBase { .. }), "{err}");
    delete(&h, &two.commit).await.unwrap();
}

pub async fn two_writes_from_one_commit_on_a_shared_path_take_one(store: Store) {
    let h = harness(store);
    let one = add(&h, S, "one").await;
    let (a, b) = tokio::join!(write_from(&h, S, "a", &one), write_from(&h, S, "b", &one));
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    stale(if a.is_err() { a } else { b });
}

pub async fn an_exclusive_path_is_stale_even_after_a_change_is_undone(store: Store) {
    let h = harness(store);
    let lock = async |base| {
        h.svc
            .checkout(&path(E), &user("alice"), base)
            .await
            .unwrap();
    };
    lock(None).await;
    let one = add(&h, E, "one").await;
    lock(Some(RevisionId(1))).await;
    write_from(&h, E, "two", &one).await.unwrap();
    lock(Some(RevisionId(2))).await;
    let base = Base::Revision(Some(RevisionId(2)));
    write(&h, E, "one", FileMode::Regular, base).await.unwrap();
    lock(Some(RevisionId(3))).await;
    stale(write_from(&h, E, "mine", &one).await);
    let tip = head(&h).await;
    write_from(&h, E, "mine", &tip).await.unwrap();
}

/// Each commit named is resolved and read once, however many paths name it and however it is spelled.
pub async fn a_changeset_reads_each_base_commit_once(store: Store) {
    let counting = CountingStore::new(store);
    let h = harness(counting.clone());
    let paths = ["a.txt", "b.txt", "c.txt", "d.txt"];
    let one = add(&h, paths[0], "0").await;
    add(&h, paths[1], "1").await;
    add(&h, paths[2], "2").await;
    let two = add(&h, paths[3], "3").await;
    let mut entries = Vec::new();
    let mut commits = BTreeMap::new();
    let spelled = [two.to_hex(), two.to_hex().to_uppercase(), two.to_hex()];
    for (p, spec) in paths.iter().zip([one.to_hex()].into_iter().chain(spelled)) {
        entries.push(ChangeEntry {
            path: path(p),
            content: blob(&h, "new").await,
            file_mode: FileMode::Regular,
            base: None,
        });
        commits.insert(path(p), spec);
    }
    counting.take_base_reads();

    h.svc
        .checkin_changes_from(
            "main",
            &who("alice"),
            entries,
            Vec::new(),
            &commits,
            "all".into(),
        )
        .await
        .unwrap();
    assert_eq!(counting.take_base_reads(), 4, "two commits, each once");
}

pub async fn a_base_commit_must_name_a_commit(store: Store) {
    let h = harness(store);
    add(&h, S, "one").await;
    let code = async |spec: &str| {
        let base = Base::Commit(spec.into());
        let written = write(&h, S, "two", FileMode::Regular, base).await;
        written.unwrap_err().code()
    };
    assert_eq!(code("").await, "invalid_request");
    assert_eq!(code("main").await, "invalid_request");
    assert_eq!(code("0000000000").await, "commit_not_found");
}
