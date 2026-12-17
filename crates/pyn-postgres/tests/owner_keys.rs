//! A rename moves the account, its repositories and its locks in one transaction, and owners are keyed to accounts (#2490).

use chrono::{TimeDelta, Utc};
use pyn_core::{
    AccessStore, AccountPurge, MetadataStore, RenameOutcome, RepoId, RepoRecord, RepoSettings,
    UserId, Visibility,
};
use pyn_postgres::PgMetadataStore;

async fn keyed() -> PgMetadataStore {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    for sql in [
        "ALTER TABLE repositories ADD CONSTRAINT repositories_owner_fk FOREIGN KEY (owner) REFERENCES users (id) ON UPDATE CASCADE NOT VALID",
        "ALTER TABLE locks ADD CONSTRAINT locks_owner_fk FOREIGN KEY (owner) REFERENCES users (id) ON UPDATE CASCADE ON DELETE CASCADE NOT VALID",
    ] {
        sqlx::query(sql).execute(store.pool()).await.unwrap();
    }
    store
}

fn repo(owner: &UserId) -> RepoRecord {
    RepoRecord {
        id: RepoId::new("r1"),
        owner: owner.clone(),
        name: "game".into(),
        visibility: Visibility::Private,
        settings: RepoSettings::default(),
        storage_cap: None,
        object_format: Default::default(),
        initial_policy: None,
        import_policy: None,
        created_at: Utc::now(),
        about: Default::default(),
        fork_of: None,
        restriction: None,
    }
}

async fn seed(store: &PgMetadataStore, alice: &UserId) {
    let now = Utc::now();
    store.create_user(alice, now).await.unwrap();
    store.create_repo(repo(alice)).await.unwrap();
    sqlx::query(
        "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES ('r1', 'a.bin', $1, $2, $3)",
    )
    .bind(alice.as_str())
    .bind(now)
    .bind(now + TimeDelta::hours(1))
    .execute(store.pool())
    .await
    .unwrap();
}

async fn owners(store: &PgMetadataStore) -> (String, String) {
    let r: String = sqlx::query_scalar("SELECT owner FROM repositories WHERE id = 'r1'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    let l: String = sqlx::query_scalar("SELECT owner FROM locks WHERE repo = 'r1'")
        .fetch_one(store.pool())
        .await
        .unwrap();
    (r, l)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_rename_moves_the_account_repositories_and_locks_together() {
    let store = keyed().await;
    let (alice, alicia) = (UserId::new("alice"), UserId::new("alicia"));
    seed(&store, &alice).await;

    let outcome = store
        .rename_account(&alice, &alicia, Utc::now(), &[])
        .await
        .unwrap();
    let RenameOutcome::Renamed { repositories, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(repositories, [RepoId::new("r1")]);
    assert_eq!(owners(&store).await, ("alicia".into(), "alicia".into()));
    assert!(
        store
            .find_repo_redirect(&alice, "game")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_failure_midway_leaves_nothing_renamed() {
    let store = keyed().await;
    let (alice, alicia) = (UserId::new("alice"), UserId::new("alicia"));
    seed(&store, &alice).await;
    // The last write of the rename fails, after the account and its owner rows moved.
    sqlx::query("ALTER TABLE account_renames ADD CONSTRAINT never CHECK (false) NOT VALID")
        .execute(store.pool())
        .await
        .unwrap();

    assert!(
        store
            .rename_account(&alice, &alicia, Utc::now(), &[])
            .await
            .is_err()
    );
    assert!(store.account(&alice).await.unwrap().is_some());
    assert!(store.account(&alicia).await.unwrap().is_none());
    assert_eq!(owners(&store).await, ("alice".into(), "alice".into()));
    assert!(
        store
            .find_repo_redirect(&alice, "game")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_owner_without_an_account_is_refused() {
    let store = keyed().await;
    assert!(
        store
            .create_repo(repo(&UserId::new("ghost")))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn purging_an_account_drops_its_locks_in_other_repositories() {
    let store = keyed().await;
    let (alice, bob) = (UserId::new("alice"), UserId::new("bob"));
    seed(&store, &alice).await;
    let now = Utc::now();
    store.create_user(&bob, now).await.unwrap();
    sqlx::query(
        "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES ('r1', 'b.bin', 'bob', $1, $2)",
    )
    .bind(now)
    .bind(now + TimeDelta::hours(1))
    .execute(store.pool())
    .await
    .unwrap();
    store.disable_account(&bob, now, None).await.unwrap();

    let purged = store
        .purge_account_with_events(&bob, now, now + TimeDelta::days(30), &[], None)
        .await
        .unwrap();
    assert!(matches!(purged, AccountPurge::Purged(_)));
    let left: Vec<String> = sqlx::query_scalar("SELECT owner FROM locks WHERE repo = 'r1'")
        .fetch_all(store.pool())
        .await
        .unwrap();
    assert_eq!(left, ["alice"]);
}
