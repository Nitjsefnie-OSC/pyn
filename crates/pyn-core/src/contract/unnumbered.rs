//! Branch reads of shared files that have no revision rows.

use super::{Store, harness, path, put_on, user, who};
use crate::{ArchiveLimits, DiffOptions, Mode, PynError, RepoId, RepoPath, RevisionId};

/// The shared paths the history writes; a caller takes their revisions away.
const SHARED: [&str; 4] = [
    "Source/a.cpp",
    "Source/gone.cpp",
    "Source/sub/b.cpp",
    "top.txt",
];
const MAP: &str = "Content/m.umap";

/// Reads branches before and after `forget` drops the revisions of the shared files: only their numbers may go.
pub async fn shared_files_read_the_same_without_revisions<F, Fut>(store: Store, forget: F)
where
    F: FnOnce(RepoId, Vec<RepoPath>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let h = harness(store.clone());
    let map = path(MAP);
    for name in SHARED {
        put_on(&h, "main", "alice", &path(name), name, None).await;
    }
    h.svc.checkout(&map, &user("alice"), None).await.unwrap();
    put_on(&h, "main", "alice", &map, "m1", None).await;
    h.svc
        .create_branch(&who("alice"), "f", Some("main"))
        .await
        .unwrap();
    put_on(&h, "f", "alice", &path("Source/a.cpp"), "changed", Some(1)).await;
    put_on(&h, "f", "alice", &path("Source/sub/new.txt"), "new", None).await;
    h.svc
        .checkin_changes_on(
            "f",
            &who("alice"),
            Vec::new(),
            vec![crate::Deletion {
                path: path("Source/gone.cpp"),
                base: Some(RevisionId(1)),
            }],
            "remove".into(),
        )
        .await
        .unwrap();

    let read = || {
        let h = &h;
        let map = map.clone();
        async move {
            let at = h.svc.read_at(Some("f"), None).await.unwrap();
            let head = at.commit.unwrap();
            let snapshot = h.svc.snapshot(Some(&head)).await.unwrap();
            let files = h.svc.files_at(&at, None, 100).await.unwrap();
            let compare = h.svc.compare(None, "f").await.unwrap();
            let diff = h.svc.diff(None, "f", DiffOptions::default()).await.unwrap();
            let one = h.svc.commit_diff(&head, 3).await.unwrap();
            let tree = h.svc.tree_at(&at, Some(&path("Source"))).await.unwrap();
            let summary = h.svc.summary_at(&at, 0).await.unwrap();
            let size = h
                .svc
                .archive_size(&at, ArchiveLimits::default())
                .await
                .unwrap();
            let (_, bytes) = h
                .svc
                .read_on("f", &path("Source/a.cpp"), None)
                .await
                .unwrap();
            let lines = h
                .svc
                .file_lines("f", &path("Source/a.cpp"), 1, None)
                .await
                .unwrap();
            let numbers: Vec<_> = snapshot
                .entries
                .iter()
                .map(|e| (e.path.to_string(), e.revision.as_ref().map(|r| r.id.0)))
                .collect();
            let content: Vec<_> = snapshot
                .entries
                .iter()
                .map(|e| (e.path.clone(), e.mode, e.content, e.file_mode))
                .collect();
            assert!(
                files
                    .iter()
                    .any(|f| f.path == map && f.mode == Mode::Exclusive)
            );
            (
                numbers,
                lines.revision,
                (
                    content,
                    files
                        .into_iter()
                        .map(|f| (f.path, f.content, f.file_mode))
                        .collect::<Vec<_>>(),
                    compare.changes,
                    (diff.files, one.files),
                    tree.into_iter()
                        .map(|e| (e.path, e.mode))
                        .collect::<Vec<_>>(),
                    (summary.files, summary.exclusive_files, size),
                    (bytes, lines.lines),
                ),
            )
        }
    };
    let (numbers, lines, same) = read().await;
    assert!(numbers.iter().all(|(_, n)| n.is_some()));
    assert_eq!(lines, Some(2));

    let shared: Vec<RepoPath> = SHARED
        .iter()
        .chain(&["Source/sub/new.txt"])
        .map(|p| path(p))
        .collect();
    forget(h.svc.repo().clone(), shared).await;

    let (numbers, lines, after) = read().await;
    assert_eq!(after, same);
    assert_eq!(lines, None);
    for (name, number) in numbers {
        assert_eq!(number, (name == MAP).then_some(1), "{name}");
    }

    // A read ahead stops at its byte cap, after the first tree.
    let head = h
        .svc
        .read_at(Some("f"), None)
        .await
        .unwrap()
        .commit
        .unwrap();
    let repo = h.svc.repo();
    let root = store.get_commit(repo, &head).await.unwrap().unwrap().tree;
    for (cap, count) in [(0, 1), (usize::MAX, 2)] {
        let found = store.get_trees(repo, &[root, root], cap).await.unwrap();
        assert_eq!(found.len(), count, "cap {cap}");
    }

    let report = h.svc.verify(None, false).await.unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let one = h.svc.verify(Some(&path("top.txt")), false).await.unwrap();
    assert_eq!((one.paths, one.revisions), (1, 0));
    assert!(matches!(
        h.svc.verify(Some(&path("never.txt")), false).await,
        Err(PynError::PathNotFound(_))
    ));

    // The pointers a fetch carries are the revisions that exist.
    let page = h.svc.fetch(&crate::FetchQuery::default()).await.unwrap();
    let pointed: Vec<_> = page.commits.iter().flat_map(|c| &c.pointers).collect();
    assert!(!pointed.is_empty() && pointed.iter().all(|r| r.path == map));
}
