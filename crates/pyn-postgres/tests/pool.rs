use std::time::{Duration, Instant};

use pyn_core::{MetadataStore, PynError, RepoId};
use pyn_postgres::{DatabaseTls, PgMetadataStore, PoolSettings};

/// The test database may be on another machine; these tests are about the pool, not certificate checks.
fn lenient() -> DatabaseTls {
    DatabaseTls {
        allow_unverified: true,
        ..DatabaseTls::default()
    }
}

fn url() -> String {
    std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_serving_pool_bounds_statements_and_refuses_when_no_connection_frees() {
    let store = PgMetadataStore::connect_with(
        &url(),
        false,
        PoolSettings {
            max_connections: 1,
            acquire_timeout: Duration::from_millis(300),
            statement_timeout: Some(Duration::from_millis(200)),
            background_connections: 0,
            tls: lenient(),
        },
    )
    .await
    .unwrap();

    let shown: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(shown, "200ms");
    let slow = sqlx::query("SELECT pg_sleep(3)")
        .execute(store.pool())
        .await;
    let code = match slow {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.to_string()),
        other => panic!("{other:?}"),
    };
    assert_eq!(code.as_deref(), Some("57014"), "query_canceled");

    let held = store.pool().acquire().await.unwrap();
    let started = Instant::now();
    let refused = store.get_repo(&RepoId::new("absent")).await;
    assert!(matches!(refused, Err(PynError::ServerBusy)), "{refused:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(held);
    assert!(
        store
            .get_repo(&RepoId::new("absent"))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_statement_past_its_timeout_is_busy_and_not_an_internal_error() {
    let settings = PoolSettings {
        statement_timeout: Some(Duration::from_millis(200)),
        tls: lenient(),
        ..PoolSettings::default()
    };
    let store = PgMetadataStore::connect_with(&url(), false, settings)
        .await
        .unwrap();
    // As a deletion holds the repository, which every write of it waits for.
    let other = sqlx::PgPool::connect(&url()).await.unwrap();
    let mut holder = other.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('repo-live:pool-timeout', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let late = store.delete_tag(&RepoId::new("pool-timeout"), "none").await;
    assert!(matches!(late, Err(PynError::ServerBusy)), "{late:?}");
    holder.rollback().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn no_statement_timeout_leaves_statements_unbounded() {
    let store = PgMetadataStore::connect_with(
        &url(),
        false,
        PoolSettings {
            statement_timeout: None,
            background_connections: 0,
            tls: lenient(),
            ..PoolSettings::default()
        },
    )
    .await
    .unwrap();
    let shown: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(shown, "0");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn background_work_has_connections_of_its_own() {
    let settings = PoolSettings {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(300),
        background_connections: 1,
        tls: lenient(),
        ..PoolSettings::default()
    };
    let store = PgMetadataStore::connect_with(&url(), false, settings)
        .await
        .unwrap();

    let held = store.pool().acquire().await.unwrap();
    pyn_core::workload::background(async {
        sqlx::query("SELECT 1").execute(store.pool()).await.unwrap();
        store.get_repo(&RepoId::new("absent")).await.unwrap();
    })
    .await;
    drop(held);

    let held = pyn_core::workload::background(async { store.pool().acquire().await })
        .await
        .unwrap();
    store.get_repo(&RepoId::new("absent")).await.unwrap();
    drop(held);
}
