use std::sync::Arc;

use pyn_core::contract::Store;
use pyn_core::memory::MemoryMetadataStore;

async fn memory() -> Store {
    Arc::new(MemoryMetadataStore::new())
}

pyn_core::path_events_contract_tests!(memory());

#[tokio::test]
async fn shared_files_read_the_same_without_revisions() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::shared_files_read_the_same_without_revisions(
        store,
        |repo, paths| async move {
            held.forget_revisions(&repo, &paths);
        },
    )
    .await;
}
