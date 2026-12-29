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

#[tokio::test]
async fn a_first_push_above_a_revision_floor() {
    let store = Arc::new(MemoryMetadataStore::new());
    store.set_revision_floor(1_000_000_000);
    pyn_core::contract::a_first_push_above_a_revision_floor(store).await;
}

/// A memory store as a restored server's is, numbering above `floor`.
fn floored(floor: u64) -> Store {
    let store = Arc::new(MemoryMetadataStore::new());
    store.set_revision_floor(floor);
    store
}

#[tokio::test]
async fn an_import_records_what_pushing_each_commit_records_above_a_floor() {
    pyn_core::contract::an_import_records_what_pushing_each_commit_records(floored(1_000_000_000))
        .await;
}

#[tokio::test]
async fn an_import_accepts_a_restore_numbered_elsewhere_above_a_floor() {
    for floor in [1_000_000_000, 2_000_000_000] {
        pyn_core::contract::an_import_accepts_a_restore_numbered_elsewhere(floored(floor)).await;
    }
}
