//! Paged branch, lock and fork listings: store order (bytewise), the cursor, and filters applied before the cut.

use super::*;
use crate::{BranchView, LockView};

async fn every_page<T>(
    mut page: impl AsyncFnMut(Option<String>) -> (Vec<T>, Option<String>),
) -> Vec<Vec<T>> {
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let (items, next) = page(after.take()).await;
        pages.push(items);
        match next {
            Some(n) => after = Some(n),
            None => return pages,
        }
    }
}

pub async fn branch_pages_put_the_default_first_and_follow_names_bytewise(store: Store) {
    let h = harness(store.clone());
    put_on(&h, "main", "alice", &path("a.txt"), "a", None).await;
    for (name, by) in [
        ("zz", "bob"),
        ("alpha", "bob"),
        ("Zed", "carol"),
        ("f/b", "carol"),
    ] {
        h.svc.create_branch(&who(by), name, None).await.unwrap();
    }
    let repo = RepoId::new("game");
    let names = |bs: Vec<crate::Branch>| bs.into_iter().map(|b| b.name).collect::<Vec<_>>();
    assert_eq!(
        names(store.list_branches_page(&repo, None, 2).await.unwrap()),
        ["main", "Zed"]
    );
    assert_eq!(
        names(
            store
                .list_branches_page(&repo, Some("Zed"), 9)
                .await
                .unwrap()
        ),
        ["alpha", "f/b", "zz"]
    );
    assert_eq!(
        names(store.list_branches_page(&repo, Some(""), 9).await.unwrap()),
        ["Zed", "alpha", "f/b", "zz"],
        "after the default branch come all the others"
    );

    let stale = Duration::days(90);
    let pages = every_page(async |after: Option<String>| {
        let (found, next) = h
            .svc
            .branch_page(BranchView::All, None, stale, after.as_deref(), 1)
            .await
            .unwrap();
        (names(found.into_iter().map(|(b, _)| b).collect()), next)
    })
    .await;
    assert_eq!(
        pages,
        [["main"], ["Zed"], ["alpha"], ["f/b"], ["zz"]],
        "a page of one after the default branch still reaches names before it"
    );

    let (found, next) = h
        .svc
        .branch_page(BranchView::Yours, Some("bob"), stale, None, 1)
        .await
        .unwrap();
    assert_eq!(
        (
            names(found.into_iter().map(|(b, _)| b).collect()),
            next.as_deref()
        ),
        (vec!["alpha".to_string()], Some("alpha"))
    );
    let (found, next) = h
        .svc
        .branch_page(BranchView::Yours, Some("bob"), stale, Some("alpha"), 1)
        .await
        .unwrap();
    assert_eq!(
        (names(found.into_iter().map(|(b, _)| b).collect()), next),
        (vec!["zz".to_string()], None),
        "a filtered page is full and the last one has no cursor"
    );
}

pub async fn an_empty_repository_pages_its_default_branch(store: Store) {
    let h = harness(store);
    let (found, next) = h
        .svc
        .branch_page(BranchView::All, None, Duration::days(90), None, 5)
        .await
        .unwrap();
    assert_eq!(
        (
            found
                .iter()
                .map(|(b, _)| b.name.as_str())
                .collect::<Vec<_>>(),
            next
        ),
        (vec![crate::DEFAULT_BRANCH], None)
    );
}

pub async fn lock_pages_follow_paths_bytewise_and_keep_only_what_the_view_asks_for(store: Store) {
    let h = harness(store.clone());
    let first = h
        .svc
        .checkout(&path("Content/b.umap"), &user("bob"), None)
        .await
        .unwrap();
    h.clock.advance(Duration::hours(2));
    for (p, by) in [("Content/c.umap", "alice"), ("Content/A.umap", "alice")] {
        h.svc.checkout(&path(p), &user(by), None).await.unwrap();
    }
    let repo = RepoId::new("game");
    let now = h.clock.now();
    let paths = |ls: Vec<crate::Lock>| {
        ls.into_iter()
            .map(|l| l.path.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(store.list_locks_page(&repo, now, None, 2).await.unwrap()),
        ["Content/A.umap", "Content/b.umap"]
    );
    assert_eq!(
        paths(
            store
                .list_locks_page(&repo, now, Some(&path("Content/A.umap")), 9)
                .await
                .unwrap()
        ),
        ["Content/b.umap", "Content/c.umap"]
    );

    let page = |view: LockView, after: Option<String>| {
        let h = &h;
        async move {
            let after = after.map(|a| path(&a));
            let (found, next) = h
                .svc
                .lock_page(&view, None, after.as_ref(), 1)
                .await
                .unwrap();
            (paths(found), next)
        }
    };
    assert_eq!(
        every_page(async |a| page(LockView::All, a).await).await,
        [["Content/A.umap"], ["Content/b.umap"], ["Content/c.umap"]]
    );
    assert_eq!(
        every_page(async |a| page(LockView::HeldBy(crate::Holder::person(user("alice"))), a).await)
            .await,
        [["Content/A.umap"], ["Content/c.umap"]]
    );
    let lease = first.expires_at - first.acquired_at;
    assert_eq!(
        every_page(async |a| page(LockView::ExpiringWithin(lease - Duration::hours(1)), a).await)
            .await,
        [["Content/b.umap"]],
        "only the lease that ends within the lead"
    );

    h.clock.advance(lease - Duration::hours(1));
    assert_eq!(
        paths(
            store
                .list_locks_page(&repo, h.clock.now(), None, 9)
                .await
                .unwrap()
        ),
        ["Content/A.umap", "Content/c.umap"],
        "an expired lease is not listed"
    );
}

pub async fn a_lock_list_narrows_to_one_path_lists_stale_leases_and_counts_live_ones(store: Store) {
    let h = harness(store.clone());
    let first = h
        .svc
        .checkout(&path("Content/b.umap"), &user("bob"), None)
        .await
        .unwrap();
    h.clock.advance(Duration::hours(2));
    for p in ["Content/c.umap", "Content/A.umap"] {
        h.svc
            .checkout(&path(p), &user("alice"), None)
            .await
            .unwrap();
    }
    let repo = RepoId::new("game");
    assert_eq!(store.count_locks(&repo, h.clock.now()).await.unwrap(), 3);
    let one = |view: LockView, p: &str| {
        let (h, p) = (&h, path(p));
        async move {
            let (found, next) = h.svc.lock_page(&view, Some(&p), None, 50).await.unwrap();
            assert_eq!(next, None);
            found
                .into_iter()
                .map(|l| (l.path.to_string(), l.holder.account().to_string()))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        one(LockView::All, "Content/c.umap").await,
        [("Content/c.umap".to_string(), "alice".to_string())]
    );
    assert!(one(LockView::All, "Content/none.umap").await.is_empty());
    assert!(
        one(
            LockView::HeldBy(crate::Holder::person(user("bob"))),
            "Content/c.umap"
        )
        .await
        .is_empty(),
        "the view still applies to the one path"
    );
    assert!(one(LockView::Stale, "Content/b.umap").await.is_empty());

    h.clock
        .advance(first.expires_at - first.acquired_at - Duration::hours(1));
    assert_eq!(store.count_locks(&repo, h.clock.now()).await.unwrap(), 2);
    let (stale, next) = h
        .svc
        .lock_page(&LockView::Stale, None, None, 50)
        .await
        .unwrap();
    assert_eq!(
        stale.iter().map(|l| l.path.to_string()).collect::<Vec<_>>(),
        ["Content/b.umap"],
        "a lapsed lease not yet swept is stale"
    );
    assert_eq!(next, None);
    assert!(one(LockView::All, "Content/b.umap").await.is_empty());
    assert_eq!(one(LockView::Stale, "Content/b.umap").await.len(), 1);
    assert_eq!(h.svc.lock_count().await.unwrap(), 2);
}

pub async fn fork_pages_follow_owner_then_name_bytewise(store: Store) {
    store
        .create_repo(repo_record("game", "alice", "game"))
        .await
        .unwrap();
    for (id, owner, name) in [
        ("f1", "bob", "zeta"),
        ("f2", "bob", "Game"),
        ("f3", "carol", "game"),
        ("f4", "Dan", "game"),
    ] {
        let mut r = repo_record(id, owner, name);
        r.fork_of = Some(RepoId::new("game"));
        store.create_repo(r).await.unwrap();
    }
    let source = RepoId::new("game");
    let addresses = |rs: Vec<RepoRecord>| rs.iter().map(RepoRecord::address).collect::<Vec<_>>();
    assert_eq!(
        addresses(store.list_forks_page(&source, None, 2).await.unwrap()),
        ["Dan/game", "bob/Game"]
    );
    assert_eq!(
        addresses(
            store
                .list_forks_page(&source, Some((&user("bob"), "Game")), 9)
                .await
                .unwrap()
        ),
        ["bob/zeta", "carol/game"]
    );
}
