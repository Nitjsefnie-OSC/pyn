//! An import takes the owner's storage lock for its last step only, so the owner's other repositories keep working.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use pyn_core::{
    AuditScope, ChangesetItem, FileMode, MetadataStore, Mode, NewRevision, ObjectId, Person,
    Principal, RepoId, RepoPath, StorageCap, UserId,
};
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
    let (svc, objects) =
        pyn_core::contract::a_capped_import(store.clone(), store.clone(), "import_end").await;

    let pool = PgPool::connect(&url).await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("pyn:storage:alice-import_end")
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

/// A capped commit during an import waits for the repository's commit row, never holding the storage lock meanwhile.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_capped_commit_during_an_import_does_not_deadlock_with_it() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let schema = store.scratch_schema().unwrap().to_string();
    let (svc, objects) =
        pyn_core::contract::a_capped_import(store.clone(), store.clone(), "import_deadlock").await;
    let alice = Principal::unrestricted(UserId::new("alice"));
    let game = RepoId::new("import_deadlock");

    // Holding the repository's audit log stops the import after its writes and before the storage lock.
    let pool = PgPool::connect(&url).await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(AuditScope::Repo(game.clone()).key())
        .execute(&mut *holder)
        .await
        .unwrap();
    let import =
        tokio::spawn(async move { svc.push_commits_recorded(&alice, "main", objects).await });
    waiting(&pool, &schema, 1).await;
    let edit = {
        let store = store.clone();
        tokio::spawn(async move {
            let item = ChangesetItem {
                revision: NewRevision {
                    path: RepoPath::new("web/edit.txt").unwrap(),
                    content: ObjectId::from_hex(pyn_object::Algorithm::Sha256, &"ab".repeat(32))
                        .unwrap(),
                    file_mode: FileMode::Regular,
                    author: UserId::new("alice"),
                    person: Person::for_user(&UserId::new("alice"), None),
                    message: "m".into(),
                    created_at: Utc::now(),
                    restored_from: None,
                    mode: Mode::Shared,
                    deleted: false,
                    size: 3,
                    changeset: None,
                    from_client: false,
                    pieces: Vec::new(),
                },
                expected_head: None.into(),
                lock_holder: None,
            };
            let cap = StorageCap {
                owner: UserId::new("alice-import_deadlock"),
                group: None,
                max_bytes: Some(1 << 40),
                repo_max_bytes: None,
                repository: "alice-import_deadlock/import_deadlock".into(),
            };
            store
                .commit_changeset_on(&game, "main", vec![item], Utc::now(), Some(cap))
                .await
        })
    };
    waiting(&pool, &schema, 2).await;
    holder.rollback().await.unwrap();
    import.await.unwrap().unwrap();
    edit.await.unwrap().unwrap();
}

/// An upload to the repository does not wait for a push that is still writing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn an_upload_does_not_wait_for_a_push_that_is_writing() {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    );
    let schema = store.scratch_schema().unwrap().to_string();
    let (svc, import, push) =
        pyn_core::contract::an_import_and_a_push(store.clone(), store.clone(), "import_upload")
            .await;
    let alice = Principal::unrestricted(UserId::new("alice"));
    svc.push_commits_recorded(&alice, "main", import)
        .await
        .unwrap();

    // Holding the repository's audit log stops the push after its revisions and commits are written.
    let pool = PgPool::connect(&url).await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(AuditScope::Repo(RepoId::new("import_upload")).key())
        .execute(&mut *holder)
        .await
        .unwrap();
    let pushing = {
        let svc = svc.clone();
        tokio::spawn(async move { svc.push_commits_recorded(&alice, "main", push).await })
    };
    waiting(&pool, &schema, 1).await;
    let upload = svc.upload_blob(b"meanwhile".to_vec());
    let uploaded = tokio::time::timeout(Duration::from_secs(15), upload).await;
    holder.rollback().await.unwrap();
    uploaded.expect("the upload waited for the push").unwrap();
    pushing.await.unwrap().unwrap();
}

/// Waits until `n` transactions on the tables of `schema` wait for a lock.
async fn waiting(pool: &PgPool, schema: &str, n: i64) {
    let started = Instant::now();
    loop {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT w.pid) FROM pg_locks w
             JOIN pg_locks h ON h.pid = w.pid AND h.granted
             JOIN pg_class c ON c.oid = h.relation
             JOIN pg_namespace s ON s.oid = c.relnamespace AND s.nspname = $1
             WHERE NOT w.granted",
        )
        .bind(schema)
        .fetch_one(pool)
        .await
        .unwrap();
        if found >= n {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{found} of {n} transactions wait"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
