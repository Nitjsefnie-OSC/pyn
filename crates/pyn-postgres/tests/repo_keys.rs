//! Repository-scoped rows key to their repository, and enum-like columns refuse values no release writes (#2492).

use chrono::Utc;
use pyn_core::{AccessStore, MetadataStore, RepoId, RepoRecord, RepoSettings, UserId, Visibility};
use pyn_postgres::{PgMetadataStore, REPO_KEYED};

async fn keyed() -> PgMetadataStore {
    let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
    let store = PgMetadataStore::connect_in_scratch_schema(&url)
        .await
        .unwrap();
    for table in REPO_KEYED {
        let sql = format!(
            "ALTER TABLE {table} ADD CONSTRAINT {table}_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(store.pool())
            .await
            .unwrap();
    }
    store
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn a_row_of_a_missing_repository_is_refused() {
    let store = keyed().await;
    let lock = "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES ('r1', 'a.bin', 'alice', now(), now() + interval '1 hour')";
    assert!(sqlx::query(lock).execute(store.pool()).await.is_err());

    let alice = UserId::new("alice");
    store.create_user(&alice, Utc::now()).await.unwrap();
    store
        .create_repo(RepoRecord {
            id: RepoId::new("r1"),
            owner: alice,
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
        })
        .await
        .unwrap();
    sqlx::query(lock).execute(store.pool()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn enum_like_columns_refuse_unknown_values() {
    let store = keyed().await;
    for sql in [
        "INSERT INTO users (id, kind, created_at) VALUES ('x', 'robot', now())",
        "INSERT INTO users (id, signup, created_at) VALUES ('y', 'maybe', now())",
        "INSERT INTO repositories (id, owner, name, visibility, lease_hours, created_at) VALUES ('r', 'x', 'n', 'secret', 8, now())",
        "INSERT INTO memberships (repo, user_id, role) VALUES ('r', 'x', 'boss')",
    ] {
        assert!(
            sqlx::query(sql).execute(store.pool()).await.is_err(),
            "{sql}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PYN_DATABASE_URL"]
async fn backfills_skip_revisions_of_a_missing_repository() {
    let store = keyed().await;
    for sql in [
        "ALTER TABLE revisions DROP CONSTRAINT revisions_repo_fk",
        "ALTER TABLE commits DROP CONSTRAINT commits_repo_fk",
        "INSERT INTO revisions (repo, path, id, content, author, message, created_at, size, hash_version, commit_no)
         VALUES ('gone', 'a', 1, repeat('1', 64), 'u', 'm', now(), 5, 1, 1)",
        "INSERT INTO revisions (repo, path, id, content, author, message, created_at, size, hash_version, commit_no, commit_id)
         VALUES ('gone', 'b', 2, repeat('2', 64), 'u', 'm', now(), 5, 1, 2, repeat('c', 64))",
        "INSERT INTO commits (repo, seq, id, tree, author_name, author_email, author_offset, committer_name, committer_email, committer_offset, created_at, message, raw, authored_at)
         VALUES ('gone', 1, repeat('c', 64), repeat('d', 64), 'u', 'u@x', 0, 'u', 'u@x', 0, now(), 'm', '\\x00', now())",
        "ALTER TABLE revisions ADD CONSTRAINT revisions_repo_fk FOREIGN KEY (repo) REFERENCES repositories (id) ON DELETE CASCADE NOT VALID",
    ] {
        sqlx::query(sql).execute(store.pool()).await.unwrap();
    }
    PgMetadataStore::from_pool(store.pool().clone())
        .await
        .unwrap();
    store.backfill_object_record().await.unwrap();
    store.migrate_branches().await.unwrap();
    store.migrate_history().await.unwrap();
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM repo_objects) + (SELECT count(*) FROM path_keys) + (SELECT count(*) FROM branches)
              + (SELECT count(*) FROM commit_pointers) + (SELECT count(*) FROM trees)",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(rows, 0);
}
