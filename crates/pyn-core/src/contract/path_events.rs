//! Presence events: where a path or a folder above it appeared, vanished or changed between file and folder.

use super::push::{Files, build, build_merge, set};
use super::{Store, blob, harness, who};
use crate::tree_index::PathEvent;
use crate::{MetadataStore, RepoPath};

async fn events(store: &dyn MetadataStore, repo: &crate::RepoId, path: &str) -> Vec<(String, u64)> {
    store
        .path_events(repo, &RepoPath::new(path).unwrap())
        .await
        .unwrap()
        .into_iter()
        .map(|PathEvent { path, seq }| (path, seq))
        .collect()
}

/// Events follow each commit's first parent and name the topmost entry, so a folder that appears is one event.
pub async fn path_events_name_the_topmost_entry_against_the_first_parent(store: Store) {
    let h = harness(store.clone());
    let alice = who("alice");
    let (one, two) = (blob(&h, "one").await, blob(&h, "two").await);
    let push = |parts: &[&super::push::Built]| super::push::objects(parts);

    let mut files = Files::new();
    set(&mut files, "a/x", one);
    set(&mut files, "a/y", one);
    set(&mut files, "b", one);
    let c1 = build(&files, None, "c1", 1);
    h.svc
        .push_commits_recorded(&alice, "main", push(&[&c1]))
        .await
        .unwrap();

    set(&mut files, "a/x", two);
    set(&mut files, "a/z", one);
    let c2 = build(&files, Some(c1.id), "c2", 2);
    h.svc
        .push_commits_recorded(&alice, "main", push(&[&c2]))
        .await
        .unwrap();

    let mut side = files.clone();
    set(&mut side, "m", one);
    let s1 = build(&side, Some(c2.id), "s1", 3);
    h.svc
        .push_commits_recorded(&alice, "side", push(&[&s1]))
        .await
        .unwrap();

    files.remove("b");
    set(&mut files, "c/d/e", one);
    let c3 = build(&files, Some(c2.id), "c3", 4);
    h.svc
        .push_commits_recorded(&alice, "main", push(&[&c3]))
        .await
        .unwrap();

    set(&mut files, "m", one);
    let merge = build_merge(&files, vec![c3.id, s1.id], "merge", 5);
    h.svc
        .push_commits_recorded(&alice, "main", push(&[&merge]))
        .await
        .unwrap();

    files.retain(|p, _| !p.starts_with("a/"));
    set(&mut files, "a", one);
    let c6 = build(&files, Some(merge.id), "flip", 6);
    h.svc
        .push_commits_recorded(&alice, "main", push(&[&c6]))
        .await
        .unwrap();

    let repo = h.svc.repo();
    let at = |p: &str, n: u64| (p.to_string(), n);
    assert_eq!(
        events(&*store, repo, "a/x").await,
        [at("a", 1), at("a", 6)],
        "a file inside a folder that appeared is not an event of its own"
    );
    assert_eq!(
        events(&*store, repo, "a/z").await,
        [at("a", 1), at("a", 6), at("a/z", 2)]
    );
    assert_eq!(events(&*store, repo, "b").await, [at("b", 1), at("b", 4)]);
    assert_eq!(
        events(&*store, repo, "c/d/e").await,
        [at("c", 4)],
        "a folder that appears with its contents is one event"
    );
    assert_eq!(
        events(&*store, repo, "m").await,
        [at("m", 3), at("m", 5)],
        "a merge is compared with its first parent only"
    );
    assert_eq!(events(&*store, repo, "never/there").await, []);
}

/// Generates the presence-event case for the metadata store built by `$factory`.
#[macro_export]
macro_rules! path_events_contract_tests {
    ($factory:expr $(, #[$attr:meta])*) => {
        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn path_events_name_the_topmost_entry_against_the_first_parent() {
            let store: $crate::contract::Store = ($factory).await;
            $crate::contract::path_events_name_the_topmost_entry_against_the_first_parent(store)
                .await;
        }
    };
}
