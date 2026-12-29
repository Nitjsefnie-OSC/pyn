//! A repository's number sequence on a database the previous release also writes to (#2895).

use chrono::Utc;
use pyn_core::pull::NewPull;
use pyn_core::{MetadataStore, RepoId, UserId};
use pyn_postgres::PgMetadataStore;

async fn open(store: &PgMetadataStore, head: &str) -> u64 {
    let new = NewPull {
        title: "t".into(),
        body: String::new(),
        draft: false,
        base: "main".into(),
        head: head.into(),
        author: UserId::new("alice"),
        now: Utc::now(),
        acting_admin: None,
    };
    let repo = RepoId::new("game");
    store
        .pulls()
        .create_pull(&repo, new, None)
        .await
        .unwrap()
        .number
}

/// As the release before numbers them: one past the highest pull, with no counter.
async fn open_as_previous_release(store: &PgMetadataStore, head: &str) {
    sqlx::query(
        "INSERT INTO pull_requests (repo, number, title, body, state, draft, base, head, author, created_at, updated_at)
         SELECT 'game', COALESCE(MAX(number), 0) + 1, 't', '', 'open', false, 'main', $1, 'alice', now(), now()
         FROM pull_requests WHERE repo = 'game'",
    )
    .bind(head)
    .execute(store.pool())
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn numbers_pass_both_the_counter_and_the_previous_releases_pulls() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    open_as_previous_release(&store, "a").await;
    assert_eq!(open(&store, "b").await, 2);
    open_as_previous_release(&store, "c").await;
    assert_eq!(open(&store, "d").await, 4);
    // Numbers taken by something that is not a pull request.
    sqlx::query("UPDATE repo_numbers SET last = 9 WHERE repo = 'game'")
        .execute(store.pool())
        .await
        .unwrap();
    assert_eq!(open(&store, "e").await, 10);
}
