//! History listings give the same answers without the records of shared versions.

use std::sync::Arc;

use pyn_core::contract::{
    Forget, Store, a_file_deleted_long_ago_is_listed_on_the_first_page, merged_history,
    path_that_changes_mode,
};
use pyn_core::{MetadataStore, RepoId};
use pyn_object::{Algorithm, ObjectId};
use pyn_postgres::PgMetadataStore;

async fn pg() -> (Store, Forget) {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let pool = store.pool().clone();
    let forget = Box::pin(async move {
        let gone = sqlx::query("DELETE FROM revisions WHERE mode = 'shared'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(gone.rows_affected(), 0, "no shared version has a record");
    });
    (store, forget)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn merged_history_needs_no_shared_records() {
    let (store, forget) = pg().await;
    merged_history(store, forget).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_path_that_changes_mode_needs_no_shared_records() {
    let (store, forget) = pg().await;
    path_that_changes_mode(store, forget).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_deleted_files_history_needs_no_walk_to_the_removal() {
    let (store, _) = pg().await;
    a_file_deleted_long_ago_is_listed_on_the_first_page(store).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_earlier_releases_merge_is_never_listed_under_an_unproven_author() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    merged_history(store.clone(), Box::pin(async {})).await;
    let (repo, id): (String, String) =
        sqlx::query_as("SELECT repo, id FROM commits WHERE cardinality(parents) > 1 LIMIT 1")
            .fetch_one(store.pool())
            .await
            .unwrap();
    let run = async |sql: &'static str| {
        sqlx::query(sql)
            .bind(&repo)
            .bind(&id)
            .execute(store.pool())
            .await
            .unwrap();
    };
    let listed = async || {
        let repo = RepoId::new(repo.clone());
        let id = ObjectId::from_hex(Algorithm::Sha256, &id).unwrap();
        let all = store.history_commits(&repo, &[id], &[], 1).await.unwrap();
        let merge = all.into_iter().find(|c| c.id == id).unwrap();
        merge.pushed_by.map(|u| u.as_str().to_string())
    };
    sqlx::query(
        "INSERT INTO users (id, created_at) VALUES ('merger', now()) ON CONFLICT DO NOTHING",
    )
    .execute(store.pool())
    .await
    .unwrap();
    run("DELETE FROM revisions WHERE repo = $1 AND commit_id = $2").await;
    // Pushed by alice, written with another account's name.
    run("UPDATE commits SET pushed_by = NULL, author_name = 'merger', author_email = 'x@example.com'
         WHERE repo = $1 AND id = $2")
    .await;
    assert_eq!(listed().await, None);
    run("UPDATE commits SET author_email = 'merger@pyn.invalid' WHERE repo = $1 AND id = $2").await;
    assert_eq!(listed().await.as_deref(), Some("merger"));
    run("INSERT INTO pull_requests (repo, number, title, body, state, draft, base, head, author,
                                    created_at, updated_at, merged_by, merge_commit)
         VALUES ($1, 1, 't', '', 'merged', false, 'main', 'side', 'alice', now(), now(), 'carol', $2)")
    .await;
    assert_eq!(listed().await.as_deref(), Some("carol"));
}
