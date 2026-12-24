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

#[tokio::test]
async fn shared_files_write_without_revisions() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::shared_files_write_without_revisions(store, |repo, paths| async move {
        held.forget_revisions(&repo, &paths);
    })
    .await;
}

#[tokio::test]
async fn a_pushed_merge_takes_shared_files_without_revisions() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::a_pushed_merge_takes_shared_files_without_revisions(
        store,
        |repo, paths| async move {
            held.forget_revisions(&repo, &paths);
        },
    )
    .await;
}

#[tokio::test]
async fn a_stale_write_never_replaces_an_unnumbered_exclusive_file() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::a_stale_write_never_replaces_an_unnumbered_exclusive_file(
        store,
        |repo, paths| {
            held.forget_revisions(&repo, &paths);
            std::future::ready(())
        },
    )
    .await;
}

#[tokio::test]
async fn resolving_to_an_unnumbered_version_records_a_revision() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::resolving_to_an_unnumbered_version_records_a_revision(
        store,
        |repo, paths| {
            held.forget_revisions(&repo, &paths);
            std::future::ready(())
        },
    )
    .await;
}

#[tokio::test]
async fn a_recorded_removal_stays_and_an_arrival_is_numbered() {
    let store = std::sync::Arc::new(MemoryMetadataStore::new());
    let held = store.clone();
    pyn_core::contract::a_recorded_removal_stays_and_an_arrival_is_numbered(
        store,
        |repo, paths| {
            held.forget_revisions(&repo, &paths);
            std::future::ready(())
        },
    )
    .await;
}
