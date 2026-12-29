//! Schema migrations at start, tolerating those a newer release applied (decision #1821).

use pyn_core::{PynError, Result};
use sqlx::{PgConnection, PgPool};

use std::time::Duration;

use crate::db;

/// Checksums of migrations edited after a release applied them (version, old SHA-384 hex); the row is rewritten, any other change is refused.
const REPLACED: &[(i64, &str)] = &[
    (
        112,
        "615a9a07c221a4a3f1ecd2fa0f3b197937406dfa00b59e647fd250e4b32dc45083edf59a041cabd2a1eb9ebc065a34a6",
    ),
    (
        117,
        "78652fea0bd087863c672170f5e8ee8b6b828901b5fdff3ef2bb9642cc88ad800951bc258a1469c799511626db945c67",
    ),
];

/// The migrations of this build.
fn embedded() -> sqlx::migrate::Migrator {
    sqlx::migrate!("./migrations")
}

/// The first migration of this build the database does not record as applied; those of a newer release do not matter.
pub(crate) async fn first_pending(pool: &PgPool) -> Result<Option<i64>> {
    let tracked: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(pool)
        .await
        .map_err(db)?;
    let applied: Vec<i64> = if tracked {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success")
            .fetch_all(pool)
            .await
            .map_err(db)?
    } else {
        Vec::new()
    };
    let pending = embedded()
        .iter()
        .map(|m| m.version)
        .find(|v| !applied.contains(v));
    Ok(pending)
}

async fn accept_replaced(
    conn: &mut PgConnection,
    migrator: &sqlx::migrate::Migrator,
) -> Result<()> {
    let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
        .fetch_one(&mut *conn)
        .await
        .map_err(db)?;
    if exists.is_none() {
        return Ok(());
    }
    for (version, old) in REPLACED {
        let Some(current) = migrator.iter().find(|m| m.version == *version) else {
            continue;
        };
        sqlx::query(
            "UPDATE _sqlx_migrations SET checksum = $1 WHERE version = $2 AND checksum = decode($3, 'hex')",
        )
        .bind(current.checksum.as_ref())
        .bind(version)
        .bind(old)
        .execute(&mut *conn)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Takes the migration lock by polling, so a waiter holds no snapshot for `CREATE INDEX CONCURRENTLY` to wait on.
async fn lock(pool: &PgPool) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    let mut conn = pool.acquire().await.map_err(db)?;
    while !sqlx::query_scalar::<_, bool>(
        "SELECT pg_try_advisory_lock(hashtextextended('pyn-migrate:' || current_schema(), 0))",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(db)?
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(conn)
}

/// Drops any index a failed concurrent build left INVALID so its migration builds it again; safe because the migration lock is held.
async fn drop_invalid_indexes(conn: &mut PgConnection) -> Result<()> {
    let invalid: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         WHERE NOT i.indisvalid AND c.relnamespace = current_schema()::regnamespace",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    for name in invalid {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP INDEX CONCURRENTLY IF EXISTS \"{name}\""
        )))
        .execute(&mut *conn)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Sets the connection's lock and statement timeouts (the migrations wait for locks themselves) and returns the old ones.
async fn set_timeouts(
    conn: &mut PgConnection,
    lock: &str,
    statement: &str,
) -> Result<(String, String)> {
    sqlx::query_as(
        "SELECT current_setting('lock_timeout'), current_setting('statement_timeout'),
                set_config('lock_timeout', $1, false), set_config('statement_timeout', $2, false)",
    )
    .bind(lock)
    .bind(statement)
    .fetch_one(&mut *conn)
    .await
    .map(|(l, s, _, _): (String, String, String, String)| (l, s))
    .map_err(db)
}

/// Applies the pending migrations and returns the applied ones this build lacks. A known one's checksum must still match.
pub(crate) async fn run(pool: &PgPool) -> Result<Vec<(i64, String)>> {
    let mut migrator = embedded();
    migrator.set_ignore_missing(true).set_locking(false);
    let mut guard = lock(pool).await?;
    let unknown = async {
        accept_replaced(&mut guard, &migrator).await?;
        drop_invalid_indexes(&mut guard).await?;
        let (lock, statement) = set_timeouts(&mut guard, "0", "0").await?;
        let applied = migrator.run(&mut *guard).await;
        set_timeouts(&mut guard, &lock, &statement).await?;
        applied.map_err(|e| PynError::Storage(e.to_string()))?;
        let known: Vec<i64> = migrator.iter().map(|m| m.version).collect();
        let unknown: Vec<(i64, String)> = sqlx::query_as(
            "SELECT version, description FROM _sqlx_migrations WHERE version <> ALL($1) ORDER BY version",
        )
        .bind(known)
        .fetch_all(&mut *guard)
        .await
        .map_err(db)?;
        Ok::<_, PynError>(unknown)
    }
    .await;
    let _ = sqlx::query("SELECT pg_advisory_unlock_all()")
        .execute(&mut *guard)
        .await;
    let unknown = unknown?;
    if !unknown.is_empty() {
        let names: Vec<String> = unknown
            .iter()
            .map(|(version, description)| format!("{version} ({description})"))
            .collect();
        tracing::warn!(
            migrations = names.join(", "),
            "the database has migrations this server does not know, applied by a newer release; starting without them"
        );
    }
    Ok(unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PgMetadataStore;
    use std::time::Instant;

    async fn newer_database() -> PgMetadataStore {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let store = PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap();
        for stmt in [
            "CREATE TABLE from_a_newer_release (id bigint)",
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (999999, 'from a newer release', true, '\\x00', 0)",
        ] {
            sqlx::query(stmt).execute(store.pool()).await.unwrap();
        }
        store
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_database_migrated_by_a_newer_release_still_starts() {
        let store = newer_database().await;
        PgMetadataStore::from_pool(store.pool().clone())
            .await
            .unwrap();
        assert_eq!(
            run(store.pool()).await.unwrap(),
            [(999_999, "from a newer release".to_string())]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_changed_known_migration_is_still_refused() {
        let store = newer_database().await;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00' WHERE version = 1")
            .execute(store.pool())
            .await
            .unwrap();
        let error = run(store.pool()).await.unwrap_err().to_string();
        assert!(error.contains("migration 1 "), "{error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_replaced_checksum_of_migration_112_is_accepted() {
        let store = newer_database().await;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = decode($1, 'hex') WHERE version = 112")
            .bind(REPLACED[0].1)
            .execute(store.pool())
            .await
            .unwrap();
        run(store.pool()).await.unwrap();
    }

    async fn scratch_pools(count: usize, max: u32) -> (PgPool, String, Vec<PgPool>) {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        let schema = format!(
            "pyn_test_mig_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
            .execute(&admin)
            .await
            .unwrap();
        let mut pools = Vec::new();
        for _ in 0..count {
            let stmt = format!("SET search_path TO \"{schema}\"");
            pools.push(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(max)
                    .after_connect(move |conn, _| {
                        let stmt = stmt.clone();
                        Box::pin(async move {
                            sqlx::query(sqlx::AssertSqlSafe(stmt)).execute(conn).await?;
                            Ok(())
                        })
                    })
                    .connect(&url)
                    .await
                    .unwrap(),
            );
        }
        (admin, schema, pools)
    }

    async fn drop_scratch(admin: &PgPool, schema: &str) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA \"{schema}\" CASCADE"
        )))
        .execute(admin)
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn two_migrators_at_once_both_finish() {
        let (admin, schema, pools) = scratch_pools(2, 3).await;
        let (a, b) = tokio::time::timeout(Duration::from_secs(120), async {
            tokio::join!(run(&pools[0]), run(&pools[1]))
        })
        .await
        .expect("the migrators hang");
        a.unwrap();
        b.unwrap();
        drop_scratch(&admin, &schema).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn migrating_needs_only_one_connection() {
        let (admin, schema, pools) = scratch_pools(1, 1).await;
        tokio::time::timeout(Duration::from_secs(20), run(&pools[0]))
            .await
            .expect("migrating waits for a second connection")
            .unwrap();
        drop_scratch(&admin, &schema).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn an_invalid_index_is_rebuilt() {
        let store = newer_database().await;
        for stmt in [
            "DROP INDEX locks_owner_idx",
            "INSERT INTO locks (repo, path, owner, acquired_at, expires_at) VALUES
               ('r', 'a', 'o', now(), now()), ('r', 'b', 'o', now(), now())",
            "DELETE FROM _sqlx_migrations WHERE version = 123",
        ] {
            sqlx::query(stmt).execute(store.pool()).await.unwrap();
        }
        sqlx::query("CREATE UNIQUE INDEX CONCURRENTLY locks_owner_idx ON locks (owner)")
            .execute(store.pool())
            .await
            .unwrap_err();
        run(store.pool()).await.unwrap();
        let valid: bool = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index WHERE indexrelid = 'locks_owner_idx'::regclass",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(valid);
    }

    async fn rewind_to_125(pool: &PgPool) {
        let tables = [
            "locks",
            "revisions",
            "path_keys",
            "repo_commits",
            "commits",
            "commit_pointers",
            "branches",
            "trees",
            "repo_objects",
            "lfs_objects",
            "pull_requests",
        ];
        let mut stmts: Vec<String> = tables
            .iter()
            .map(|t| format!("ALTER TABLE {t} DROP CONSTRAINT IF EXISTS {t}_repo_fk"))
            .collect();
        stmts.extend([
            "ALTER TABLE memberships DROP CONSTRAINT IF EXISTS memberships_role_check".into(),
            "ALTER TABLE users DROP CONSTRAINT IF EXISTS users_kind_check, DROP CONSTRAINT IF EXISTS users_signup_check".into(),
            "ALTER TABLE repositories DROP CONSTRAINT IF EXISTS repositories_visibility_check, DROP CONSTRAINT IF EXISTS repositories_object_format_check".into(),
            "ALTER TABLE tokens DROP CONSTRAINT IF EXISTS tokens_repo_access_check".into(),
            "DROP INDEX IF EXISTS webhook_deliveries_event_idx, watch_notifications_event_idx, lfs_objects_object_idx, memberships_user_idx, pull_requests_author_idx, pull_events_actor_idx".into(),
            "ALTER TABLE commits DROP COLUMN pushed_by, DROP COLUMN policy_commit, ADD COLUMN policy_revision bigint".into(),
            "ALTER TABLE applied_policies DROP COLUMN commit_id, ADD COLUMN revision bigint NOT NULL".into(),
            "ALTER TABLE removed_policies DROP COLUMN commit_id, ADD COLUMN revision bigint NOT NULL".into(),
            "DROP TABLE IF EXISTS commit_lines, number_floor".into(),
            "DROP TABLE IF EXISTS item_milestones, milestones, issue_settings, item_labels, item_assignees, labels, issue_comments, issue_events, issues, repo_sequences".into(),
            "DROP FUNCTION IF EXISTS keep_issue_people_names() CASCADE".into(),
            "ALTER TABLE server_invitations DROP COLUMN org_account_id".into(),
            "ALTER TABLE tokens DROP COLUMN owner_account_id".into(),
            "ALTER TABLE commit_index DROP COLUMN log_time".into(),
            "DELETE FROM _sqlx_migrations WHERE 126 <= version".into(),
        ]);
        for stmt in stmts {
            sqlx::query(sqlx::AssertSqlSafe(stmt))
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn rewound() -> PgMetadataStore {
        let store = newer_database().await;
        rewind_to_125(store.pool()).await;
        store
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_issue_keys_do_not_deadlock_with_an_older_server_taking_two_tables() {
        for order in [["users", "repositories"], ["repositories", "users"]] {
            let store = newer_database().await;
            for stmt in [
                "DROP TABLE item_milestones, milestones, issue_settings, item_labels, item_assignees, labels, issue_comments, issue_events, issues, repo_sequences, number_floor",
                "DROP FUNCTION keep_issue_people_names() CASCADE",
                "DELETE FROM _sqlx_migrations WHERE 140 <= version",
            ] {
                sqlx::query(stmt).execute(store.pool()).await.unwrap();
            }
            let lock = |t: &str| format!("LOCK TABLE {t} IN ROW EXCLUSIVE MODE");
            let mut writer = store.pool().begin().await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(lock(order[0])))
                .execute(&mut *writer)
                .await
                .unwrap();
            let older = async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                sqlx::query(sqlx::AssertSqlSafe(lock(order[1])))
                    .execute(&mut *writer)
                    .await
                    .unwrap();
                writer.commit().await.unwrap();
            };
            tokio::time::timeout(Duration::from_secs(120), async {
                tokio::join!(older, async { run(store.pool()).await.unwrap() })
            })
            .await
            .expect("the migration hangs");
            let keys: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_constraint c JOIN pg_class t ON t.oid = c.conrelid
                  WHERE c.contype = 'f' AND t.relnamespace = current_schema()::regnamespace
                    AND t.relname IN ('repo_sequences', 'issues', 'issue_comments', 'issue_events', 'labels',
                        'item_labels', 'item_assignees')",
            )
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(keys, 17, "{order:?}");
        }
    }

    async fn migrated(pool: &PgPool) -> bool {
        sqlx::query_scalar(
            "SELECT to_regclass('memberships_user_idx') IS NOT NULL AND to_regclass('webhook_deliveries_event_idx') IS NOT NULL
                AND EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'pull_requests_repo_fk' AND convalidated)",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn migrating_beside_an_older_writer_neither_deadlocks_nor_fails() {
        let store = rewound().await;
        let mut writer = store.pool().begin().await.unwrap();
        // The release before this one writes memberships and pull requests, then webhook deliveries.
        for table in ["memberships", "pull_requests", "webhook_deliveries"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "LOCK TABLE {table} IN ROW EXCLUSIVE MODE"
            )))
            .execute(&mut *writer)
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        let release = async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            writer.commit().await.unwrap();
            Instant::now()
        };
        let (released, finished) = tokio::time::timeout(Duration::from_secs(120), async {
            let (released, migrated) = tokio::join!(release, async {
                run(store.pool()).await.unwrap();
                Instant::now()
            });
            (released, migrated)
        })
        .await
        .expect("the migration hangs");
        assert!(
            finished >= released,
            "the migration did not wait for the writer"
        );
        assert!(migrated(store.pool()).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_half_applied_file_is_finished_by_the_next_run() {
        let store = rewound().await;
        for stmt in [
            "CREATE INDEX memberships_user_idx ON memberships (user_id)",
            "ALTER TABLE memberships ADD CONSTRAINT memberships_role_check CHECK (role IN ('reader', 'writer', 'maintainer', 'admin')) NOT VALID",
        ] {
            sqlx::query(stmt).execute(store.pool()).await.unwrap();
        }
        run(store.pool()).await.unwrap();
        assert!(migrated(store.pool()).await);
    }
}
