//! Reads at a branch, a tag or a commit every `MetadataStore` must serve, through `RepoService`.

use super::{Store, harness, path, put_on, user, who};
use crate::{ArchiveLimits, Deletion, HistoryBy, PynError, RefKind, RevisionId};

pub async fn a_ref_resolves_to_a_branch_then_a_tag_then_a_commit(store: Store) {
    let h = harness(store);
    let empty = h.svc.resolve_read("main").await.unwrap();
    assert_eq!((empty.kind, empty.commit), (RefKind::Branch, None));
    let err = h.svc.resolve_read("v1").await.unwrap_err();
    assert!(matches!(err, PynError::RefNotFound(_)), "{err}");

    let a = path("Source/a.cpp");
    let c1 = put_on(&h, "main", "alice", &a, "one", None).await.commit;
    h.svc
        .create_tag(&who("alice"), "v1", None, None)
        .await
        .unwrap();
    let c2 = put_on(&h, "main", "alice", &a, "two", Some(1)).await.commit;

    let tag = h.svc.resolve_read("v1").await.unwrap();
    assert_eq!(
        (tag.kind, tag.name.as_str(), tag.commit),
        (RefKind::Tag, "v1", Some(c1))
    );
    let main = h.svc.resolve_read("main").await.unwrap();
    assert_eq!((main.kind, main.commit), (RefKind::Branch, Some(c2)));
    let by_id = h.svc.resolve_read(&c1.to_hex()[..8]).await.unwrap();
    assert_eq!(
        (by_id.kind, by_id.name, by_id.commit),
        (RefKind::Commit, c1.to_hex(), Some(c1)),
        "an abbreviation reports the full id"
    );

    h.svc
        .create_branch(&who("alice"), "v1", Some("main"))
        .await
        .unwrap();
    let branch = h.svc.resolve_read("v1").await.unwrap();
    assert_eq!(
        (branch.kind, branch.commit),
        (RefKind::Branch, Some(c2)),
        "a branch wins over a tag of the same name"
    );
    let prefix = &c2.to_hex()[..8];
    h.svc
        .create_tag(&who("alice"), prefix, Some(&c1.to_hex()), None)
        .await
        .unwrap();
    let tagged = h.svc.resolve_read(prefix).await.unwrap();
    assert_eq!(
        (tagged.kind, tagged.commit),
        (RefKind::Tag, Some(c1)),
        "a tag wins over a commit abbreviation"
    );

    let err = h.svc.resolve_read("nope").await.unwrap_err();
    assert!(matches!(err, PynError::RefNotFound(_)), "{err}");
    let err = h.svc.read_at(Some("main"), Some("v1")).await.unwrap_err();
    assert!(matches!(err, PynError::InvalidRequest(_)), "{err}");
    let err = h.svc.read_at(Some("nope"), None).await.unwrap_err();
    assert!(
        matches!(err, PynError::BranchNotFound(_)),
        "branch keeps its error: {err}"
    );
    let default = h.svc.read_at(None, None).await.unwrap();
    assert_eq!(
        (default.kind, default.name.as_str()),
        (RefKind::Branch, "main")
    );
}

pub async fn a_read_at_a_tag_sees_its_commit_and_no_locks(store: Store) {
    let h = harness(store);
    let (a, b, m) = (
        path("Source/a.cpp"),
        path("Source/b.cpp"),
        path("Content/m.umap"),
    );
    put_on(&h, "main", "alice", &a, "one", None).await;
    h.svc
        .create_tag(&who("alice"), "v1", None, None)
        .await
        .unwrap();
    put_on(&h, "main", "bob", &a, "two", Some(1)).await;
    put_on(&h, "main", "bob", &b, "bee", None).await;
    h.svc.checkout(&m, &user("carol"), None).await.unwrap();

    let v1 = h.svc.resolve_read("v1").await.unwrap();
    let main = h.svc.read_at(None, None).await.unwrap();

    let files: Vec<_> = h
        .svc
        .files_at(&v1, None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|f| (f.path.to_string(), f.revision, f.lock.is_some()))
        .collect();
    assert_eq!(files, [("Source/a.cpp".into(), Some(RevisionId(1)), false)]);
    let on_main = h.svc.files_at(&main, None, 10).await.unwrap();
    assert_eq!(on_main.len(), 3, "the branch lists the locked path too");

    let root = h.svc.tree_at(&v1, None).await.unwrap();
    assert_eq!(
        root.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["Source"],
        "a lock-only folder is not part of a tag"
    );
    assert_eq!(root[0].locked_count, Some(0), "no live locks at a tag");
    let on_main = h.svc.tree_at(&main, None).await.unwrap();
    let counts: Vec<_> = on_main
        .iter()
        .map(|e| (e.name.as_str(), e.locked_count))
        .collect();
    assert_eq!(counts, [("Content", Some(1)), ("Source", Some(0))]);
    let source = h.svc.tree_at(&v1, Some(&path("Source"))).await.unwrap();
    assert_eq!(source.len(), 1);
    assert_eq!(source[0].last_change.as_ref().unwrap().id, RevisionId(1));
    let err = h
        .svc
        .tree_at(&v1, Some(&path("Content")))
        .await
        .unwrap_err();
    assert!(matches!(err, PynError::PathNotFound(_)), "{err}");

    let (rev, _) = h.svc.read_stream_at(&v1, &a, None, None).await.unwrap();
    assert_eq!(rev.number(), Some(RevisionId(1)));
    let err = h
        .svc
        .read_stream_at(&v1, &b, None, None)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, PynError::RevisionNotFound { .. }), "{err}");

    let page = h
        .svc
        .history_page_at(&v1, &a, crate::PathSeek::After(None), None)
        .await
        .unwrap();
    assert_eq!(page.revisions.len(), 1);
    let repo = h
        .svc
        .repo_history_by_at(&v1, &HistoryBy::default(), None, None)
        .await
        .unwrap();
    assert_eq!(repo.revisions.len(), 1);
    assert_eq!(h.svc.history_authors_at(&v1).await.unwrap(), ["alice"]);
    assert_eq!(
        h.svc.history_authors_at(&main).await.unwrap(),
        ["alice", "bob"]
    );

    let summary = h.svc.summary_at(&v1, 5).await.unwrap();
    assert_eq!(summary.files, 1);
    assert_eq!(
        summary.locks.len(),
        1,
        "locks in the summary stay repository-wide"
    );
}

pub async fn an_archive_holds_the_files_at_its_ref_within_its_limits(store: Store) {
    let h = harness(store);
    let main = h.svc.read_at(None, None).await.unwrap();
    let size = h
        .svc
        .archive_size(&main, ArchiveLimits::default())
        .await
        .unwrap();
    assert_eq!((size.files, size.bytes), (0, 0), "no commits, no files");

    let (a, b) = (path("Source/a.cpp"), path("Source/b.cpp"));
    put_on(&h, "main", "alice", &a, "one", None).await;
    put_on(&h, "main", "alice", &b, "bee!", None).await;
    h.svc
        .create_tag(&who("alice"), "v1", None, None)
        .await
        .unwrap();
    put_on(&h, "main", "alice", &a, "longer", Some(1)).await;
    h.svc
        .checkin_changes_on(
            "main",
            &who("alice"),
            Vec::new(),
            vec![Deletion {
                path: b.clone(),
                base: Some(RevisionId(1)),
            }],
            "drop b".into(),
        )
        .await
        .unwrap();

    let v1 = h.svc.resolve_read("v1").await.unwrap();
    let main = h.svc.read_at(None, None).await.unwrap();
    let size = h
        .svc
        .archive_size(&v1, ArchiveLimits::default())
        .await
        .unwrap();
    assert_eq!((size.files, size.bytes), (2, 7));
    let size = h
        .svc
        .archive_size(&main, ArchiveLimits::default())
        .await
        .unwrap();
    assert_eq!(
        (size.files, size.bytes),
        (1, 6),
        "a path deleted at the ref is not part of it"
    );

    let first = h.svc.archive_page(&v1, None, 1).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].path, a);
    let rest = h.svc.archive_page(&v1, Some(&a), 10).await.unwrap();
    assert_eq!(
        rest.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        ["Source/b.cpp"]
    );
    let read = h.svc.archive_read(&first[0]).await.unwrap();
    assert_eq!(
        crate::object::read_limited(read.reader, None)
            .await
            .unwrap(),
        b"one",
        "the tag's content, not the branch's"
    );

    let files = ArchiveLimits {
        max_files: 1,
        ..ArchiveLimits::default()
    };
    let err = h.svc.archive_size(&v1, files).await.unwrap_err();
    assert!(matches!(err, PynError::ArchiveTooLarge(_)), "{err}");
    let bytes = ArchiveLimits {
        max_bytes: 6,
        ..ArchiveLimits::default()
    };
    let err = h.svc.archive_size(&v1, bytes).await.unwrap_err();
    assert!(matches!(err, PynError::ArchiveTooLarge(_)), "{err}");
    let exact = ArchiveLimits {
        max_files: 2,
        max_bytes: 7,
    };
    assert!(
        h.svc.archive_size(&v1, exact).await.is_ok(),
        "limits are inclusive"
    );
}
