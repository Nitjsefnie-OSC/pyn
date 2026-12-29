use std::sync::Arc;

use pyn_core::memory::{MemoryAccessStore, MemoryMetadataStore};

#[tokio::test]
async fn a_deleted_repository_takes_no_access_tag_or_pull_write() {
    pyn_core::contract::a_deleted_repository_takes_no_access_tag_or_pull_write(
        Arc::new(MemoryMetadataStore::new()),
        Arc::new(MemoryAccessStore::new()),
    )
    .await;
}

#[tokio::test]
async fn issue_people_follow_a_rename_and_outlive_their_account() {
    pyn_core::contract::issue_people_follow_a_rename_and_outlive_their_account(
        Arc::new(MemoryMetadataStore::new()),
        Arc::new(MemoryAccessStore::new()),
    )
    .await;
}

#[tokio::test]
async fn issue_authorship_follows_the_account() {
    pyn_core::contract::issue_authorship_follows_the_account(
        Arc::new(MemoryMetadataStore::new()),
        Arc::new(MemoryAccessStore::new()),
    )
    .await;
}
