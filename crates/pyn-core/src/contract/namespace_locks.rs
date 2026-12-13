//! The live locks across one owner's repositories, for the owner-wide lock list.

use chrono::Duration;

use super::{Store, harness, path, repo_record, service_in, user};
use crate::clock::Clock;

pub async fn a_namespaces_live_locks_are_listed_across_its_repositories(store: Store) {
    let h = harness(store.clone());
    for (id, owner, name) in [
        ("n1", "acme", "game"),
        ("n2", "acme", "tools"),
        ("n3", "bob", "side"),
    ] {
        store
            .create_repo(repo_record(id, owner, name))
            .await
            .unwrap();
    }
    let (a, b) = (path("Content/a.umap"), path("Content/b.umap"));
    let (game, tools, side) = (
        service_in(&store, &h, "n1"),
        service_in(&store, &h, "n2"),
        service_in(&store, &h, "n3"),
    );
    tools.checkout(&a, &user("carol"), None).await.unwrap();
    game.checkout(&b, &user("alice"), None).await.unwrap();
    game.checkout(&a, &user("bob"), None).await.unwrap();
    side.checkout(&a, &user("bob"), None).await.unwrap();
    h.svc.checkout(&a, &user("bob"), None).await.unwrap();

    let now = h.clock.now();
    let found = store
        .list_locks_in_namespace(&user("acme"), now)
        .await
        .unwrap();
    let listed: Vec<_> = found
        .iter()
        .map(|(r, l)| (r.as_str(), l.path.as_str(), l.holder.account().as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("n1", "Content/a.umap", "bob"),
            ("n1", "Content/b.umap", "alice"),
            ("n2", "Content/a.umap", "carol"),
        ],
        "only the namespace's repositories, by repository then path"
    );
    assert!(
        store
            .list_locks_in_namespace(&user("nobody"), now)
            .await
            .unwrap()
            .is_empty()
    );

    h.clock.advance(Duration::hours(9));
    assert!(
        store
            .list_locks_in_namespace(&user("acme"), h.clock.now())
            .await
            .unwrap()
            .is_empty(),
        "a lapsed lease is not listed"
    );
}
