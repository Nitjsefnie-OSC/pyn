use std::sync::Arc;

use pyn_core::contract::{Access, Audit, Store};
use pyn_postgres::PgMetadataStore;

async fn connect() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

async fn access() -> Access {
    connect().await
}

async fn audit() -> Audit {
    connect().await
}

async fn meta() -> Store {
    connect().await
}

pyn_core::account_deletion_contract_tests!(access(), #[ignore = "needs PYN_DATABASE_URL"]);
pyn_core::author_lookup_contract_tests!(meta(), #[ignore = "needs PYN_DATABASE_URL"]);
pyn_core::actor_lookup_contract_tests!(audit(), #[ignore = "needs PYN_DATABASE_URL"]);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn deletions_are_recorded_with_their_time() {
    use chrono::{TimeDelta, Utc};
    use pyn_core::{AccessStore, MetadataStore, UserId};

    let store = connect().await;
    let (alice, org) = (UserId::new("alice"), UserId::new("acme"));
    let now = Utc::now();
    store.create_user(&alice, now).await.unwrap();
    store.create_org(&org, &alice, now).await.unwrap();
    let org_id = store.account(&org).await.unwrap().unwrap().id;
    let repo = pyn_core::RepoRecord {
        id: pyn_core::RepoId::new("r-deleted"),
        owner: alice.clone(),
        name: "game".into(),
        visibility: pyn_core::Visibility::Private,
        settings: pyn_core::RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: now,
        about: Default::default(),
        fork_of: None,
        restriction: None,
    };
    store.create_repo(repo.clone()).await.unwrap();
    let none = store.deleted_owners_and_repositories(None).await.unwrap();
    assert!(none.0.is_empty() && none.1.is_empty());

    store.delete_repo(&repo.id).await.unwrap();
    store
        .delete_org_with_events(&org, chrono::Utc::now(), &[])
        .await
        .unwrap();
    let hour = TimeDelta::hours(1);
    let later = store
        .deleted_owners_and_repositories(Some(Utc::now() + hour))
        .await
        .unwrap();
    assert_eq!(later, (vec![repo.id], vec![org_id]));
    let earlier = store
        .deleted_owners_and_repositories(Some(now - hour))
        .await
        .unwrap();
    assert!(earlier.0.is_empty() && earlier.1.is_empty());
}
