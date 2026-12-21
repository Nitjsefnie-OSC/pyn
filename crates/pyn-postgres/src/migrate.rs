//! Schema migrations at start, tolerating those a newer release applied (decision #1821).

use pyn_core::{PynError, Result};
use sqlx::PgPool;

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

async fn accept_replaced(pool: &PgPool, migrator: &sqlx::migrate::Migrator) -> Result<()> {
    let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
        .fetch_one(pool)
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
        .execute(pool)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// Applies the pending migrations and returns the applied ones this build lacks. A known one's checksum must still match.
pub(crate) async fn run(pool: &PgPool) -> Result<Vec<(i64, String)>> {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    accept_replaced(pool, &migrator).await?;
    migrator
        .run(pool)
        .await
        .map_err(|e| PynError::Storage(e.to_string()))?;
    let known: Vec<i64> = migrator.iter().map(|m| m.version).collect();
    let unknown: Vec<(i64, String)> = sqlx::query_as(
        "SELECT version, description FROM _sqlx_migrations WHERE version <> ALL($1) ORDER BY version",
    )
    .bind(known)
    .fetch_all(pool)
    .await
    .map_err(db)?;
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
}
