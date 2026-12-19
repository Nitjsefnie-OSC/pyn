use std::sync::Arc;

use pyn_core::contract::Store;
use pyn_core::memory::MemoryMetadataStore;

async fn memory() -> Store {
    Arc::new(MemoryMetadataStore::new())
}

pyn_core::contract_tests!(memory());

#[tokio::test]
async fn the_largest_honest_pushes_fit() {
    pyn_core::contract::the_largest_honest_pushes_fit(memory().await).await;
}

#[tokio::test]
async fn a_branch_that_left_a_path_alone_meets_no_conflict_when_main_removed_it_as_exclusive() {
    pyn_core::contract::a_branch_that_left_a_path_alone_meets_no_conflict_when_main_removed_it_as_exclusive(
        memory().await,
    )
    .await;
}
