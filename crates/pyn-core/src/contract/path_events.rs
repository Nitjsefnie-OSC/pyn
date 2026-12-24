//! Presence events: where a path or a folder above it appeared, vanished or changed between file and folder.

use super::push::{Files, build, build_merge, set};
use super::{Store, blob, harness, who};
use crate::merge::{FastForward, MergeRequest};
use crate::tree_index::PathEvent;
use crate::{CommitFilter, FileMode, MetadataStore, RepoPath};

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

/// A new exclusive revision of the content the other side committed as shared hides none of that side's history.
pub async fn a_path_log_keeps_the_side_that_changed_a_file_made_exclusive(store: Store) {
    let h = harness(store.clone());
    let alice = who("alice");
    let (zero, one) = (blob(&h, "zero").await, blob(&h, "one").await);
    let policy = blob(
        &h,
        "[meta]\ndefault = \"shared\"\n[exclusive]\npaths = [\"f\"]\n",
    )
    .await;
    let f = RepoPath::new("f").unwrap();
    let push = |built: &super::push::Built| super::push::objects(&[built]);

    let mut files = Files::new();
    set(&mut files, "f", zero);
    let base = build(&files, None, "base", 1);
    h.svc
        .push_commits_recorded(&alice, "main", push(&base))
        .await
        .unwrap();
    h.svc
        .create_branch(&alice, "feature", Some("main"))
        .await
        .unwrap();
    set(&mut files, "f", one);
    let p = build(&files, Some(base.id), "p", 2);
    h.svc
        .push_commits_recorded(&alice, "feature", push(&p))
        .await
        .unwrap();

    let toml = RepoPath::new(".pyn/pyn.toml").unwrap();
    h.svc
        .checkin_recorded(
            "main",
            &alice,
            &toml,
            policy,
            FileMode::Regular,
            None,
            "policy".into(),
        )
        .await
        .unwrap();
    let converted = h.svc.head_of("main").await.unwrap().unwrap();
    let current = store
        .head_revision(h.svc.repo(), &f)
        .await
        .unwrap()
        .unwrap();
    h.svc.checkout(&f, &alice, Some(current.id)).await.unwrap();
    h.svc
        .checkin_recorded(
            "main",
            &alice,
            &f,
            one,
            FileMode::Regular,
            Some(current.id),
            "q".into(),
        )
        .await
        .unwrap();
    let q = h.svc.head_of("main").await.unwrap().unwrap();
    let merge = MergeRequest {
        source: "main".to_string(),
        target: Some("feature".to_string()),
        fast_forward: FastForward::Allow,
        message: None,
        expect_target: None,
        resolutions: Vec::new(),
    };
    h.svc.merge(&alice, merge).await.unwrap();
    let tip = h.svc.head_of("feature").await.unwrap().unwrap();

    let filter = CommitFilter {
        path: Some(f.clone()),
        ..Default::default()
    };
    let page = h
        .svc
        .commits_filtered("feature", None, &filter, None, None)
        .await
        .unwrap();
    let mut shown: Vec<_> = page.commits.iter().map(|c| c.id.to_hex()).collect();
    shown.sort();
    let mut want = [q, converted, p.id, base.id].map(|c| c.to_hex());
    want.sort();
    assert_eq!(shown, want);
    let file = store
        .file_at(h.svc.repo(), &tip, &f)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file.commit, q);
}

/// Generates the presence-event and file-at-commit cases for the metadata store built by `$factory`.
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

        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn a_path_log_keeps_the_side_that_changed_a_file_made_exclusive() {
            let store: $crate::contract::Store = ($factory).await;
            $crate::contract::a_path_log_keeps_the_side_that_changed_a_file_made_exclusive(store)
                .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        $(#[$attr])*
        async fn a_file_at_a_commit_reads_from_trees() {
            let store: $crate::contract::Store = ($factory).await;
            $crate::contract::a_file_at_a_commit_reads_from_trees(store).await;
        }
    };
}
