//! A push of many commits costs a few statements per commit, whatever the commits hold (#1587, #1960).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pyn_core::MetadataStore;
use pyn_core::contract::{LargePush, large_push, push_known_commits, wide_push};
use pyn_postgres::PgMetadataStore;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// Counts the statements sqlx logs.
struct Statements(Arc<AtomicUsize>);

impl Subscriber for Statements {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.target() == "sqlx::query"
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

async fn store() -> Arc<PgMetadataStore> {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    Arc::new(
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap(),
    )
}

/// The statements one run of `large_push` makes, the setup of the store included.
async fn statements(
    store: Arc<PgMetadataStore>,
    commits: usize,
    files: usize,
) -> (usize, LargePush) {
    let seen = Arc::new(AtomicUsize::new(0));
    let _guard = tracing::subscriber::set_default(Statements(seen.clone()));
    let pushed = large_push(store, commits, files).await;
    (seen.load(Ordering::Relaxed), pushed)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_push_of_many_commits_costs_a_few_statements_each() {
    let (few, _) = statements(store().await, 10, 1).await;
    let (many, _) = statements(store().await, 60, 1).await;
    let (wide, _) = statements(store().await, 10, 400).await;
    assert!(few > 0, "no statements were counted");
    let folders = |n| async move {
        let seen = Arc::new(AtomicUsize::new(0));
        let _guard = tracing::subscriber::set_default(Statements(seen.clone()));
        wide_push(store().await, n).await;
        seen.load(Ordering::Relaxed)
    };
    let (some, lots) = (folders(5).await, folders(300).await);
    assert!(
        lots <= some + 8,
        "{lots} statements for 300 changed folders, {some} for 5"
    );
    let each = (many - few) / 50;
    assert!(each <= 16, "{each} statements for each added commit");
    assert!(
        wide <= few + 4,
        "{wide} statements for commits of 400 files, {few} for commits of one"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn the_counts_a_push_stores_are_those_of_its_snapshot() {
    let store = store().await;
    let pushed = large_push(store.clone(), 12, 5).await;
    let stored = store.head_counts(&pushed.repo, &pushed.tip).await.unwrap();
    assert_eq!((stored.files, stored.exclusive_files), pushed.files);
    assert_eq!(
        store.fill_path_versions().await.unwrap(),
        0,
        "a push keeps the version counts marked"
    );
    let unindexed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM commits c WHERE NOT EXISTS
         (SELECT 1 FROM commit_index i WHERE i.repo = c.repo AND i.commit_id = c.id)",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        unindexed, 0,
        "a pushed commit is indexed in its transaction"
    );

    sqlx::query("UPDATE commits SET file_count = NULL, exclusive_count = NULL, newest_at = NULL")
        .execute(store.pool())
        .await
        .unwrap();
    let counted = store.head_counts(&pushed.repo, &pushed.tip).await.unwrap();
    assert_eq!(counted, stored);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn commits_the_repository_already_holds_add_no_versions() {
    let store = store().await;
    let repo = push_known_commits(store.clone()).await;
    let counted: Vec<(String, i64)> = sqlx::query_as(
        "SELECT path, versions FROM path_versions WHERE repo = $1 ORDER BY path COLLATE \"C\"",
    )
    .bind(repo.as_str())
    .fetch_all(store.pool())
    .await
    .unwrap();
    let want: Vec<(String, i64)> = sqlx::query_as(
        "SELECT path, count(*) FROM revisions WHERE repo = $1 GROUP BY path ORDER BY path COLLATE \"C\"",
    )
    .bind(repo.as_str())
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert!(!want.is_empty());
    assert_eq!(counted, want);
}
