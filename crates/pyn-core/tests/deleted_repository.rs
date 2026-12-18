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
