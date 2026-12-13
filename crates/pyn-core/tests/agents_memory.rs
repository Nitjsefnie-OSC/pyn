use std::sync::Arc;

use pyn_core::contract::{Access, Store, Webhooks};
use pyn_core::memory::{MemoryAccessStore, MemoryMetadataStore, MemoryWebhookStore};

async fn memory() -> (Store, Access, Webhooks) {
    let hooks = Arc::new(MemoryWebhookStore::new());
    let meta = Arc::new(MemoryMetadataStore::new().with_outbox(hooks.clone()));
    let access = MemoryAccessStore::new()
        .with_outbox(hooks.clone())
        .with_locks(meta.clone());
    (meta, Arc::new(access), hooks)
}

pyn_core::agent_contract_tests!(memory());
