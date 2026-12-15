//! An import takes the owner's storage lock for its last step only, so the owner's other repositories keep working.

use std::sync::Arc;
use std::time::{Duration, Instant};

use pyn_core::{Principal, UserId};
use pyn_postgres::PgMetadataStore;
use sqlx::PgPool;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_import_holds_the_storage_lock_only_at_the_end() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let schema = store.scratch_schema().unwrap().to_string();
    let (svc, objects) = pyn_core::contract::a_capped_import(store.clone(), store.clone()).await;

    let pool = PgPool::connect(&url).await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('pyn:storage:alice', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let push = tokio::spawn(async move {
        svc.push_commits_recorded(
            &Principal::unrestricted(UserId::new("alice")),
            "main",
            objects,
        )
        .await
    });
    // The push waits for the lock, and by then it has written its revisions and audit entries.
    let started = Instant::now();
    let waiting_with_rows = loop {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks w
                 JOIN pg_locks h ON h.pid = w.pid AND h.granted AND h.mode = 'RowExclusiveLock'
                 JOIN pg_class c ON c.oid = h.relation AND c.relname IN ('revisions', 'audit_events')
                 JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = $1
                 WHERE w.locktype = 'advisory' AND NOT w.granted
                 GROUP BY w.pid HAVING count(*) = 2)",
        )
        .bind(&schema)
        .fetch_one(&pool)
        .await
        .unwrap();
        if found || started.elapsed() > Duration::from_secs(20) {
            break found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    holder.rollback().await.unwrap();
    assert!(waiting_with_rows, "the lock was taken before the writes");
    push.await.unwrap().unwrap();
}
