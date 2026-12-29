use std::sync::Arc;

use pyn_postgres::PgMetadataStore;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_deleted_repository_takes_no_access_tag_or_pull_write() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::a_deleted_repository_takes_no_access_tag_or_pull_write(
        store.clone(),
        store.clone(),
    )
    .await;
    for table in [
        "memberships",
        "team_repo_roles",
        "repo_base_roles",
        "role_permissions",
        "invites",
        "repo_stars",
        "repo_watches",
        "repo_tags",
        "pull_requests",
        "pull_review_rules",
        "repo_sequences",
        "issues",
        "labels",
        "issue_settings",
        "milestones",
        "item_milestones",
    ] {
        let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} WHERE repo = 'game'"
        )))
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(left, 0, "{table} keeps rows of a deleted repository");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn issue_people_follow_a_rename_and_outlive_their_account() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::issue_people_follow_a_rename_and_outlive_their_account(
        store.clone(),
        store,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn issue_authorship_follows_the_account() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    pyn_core::contract::issue_authorship_follows_the_account(store.clone(), store).await;
}
