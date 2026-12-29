//! Numbers that are never given twice: per repository sequences, and the floor of revision numbers after a restore.

use pyn_core::{RepoId, Result};
use sqlx::{Postgres, Transaction};

use super::db;

const UPSERT_MARKER: &str = "INSERT INTO number_floor AS f (table_oid, database_oid, system_identifier, floor)
    SELECT to_regclass('number_floor')::oid, d.oid, c.system_identifier, EXTRACT(EPOCH FROM clock_timestamp())::bigint
    FROM pg_control_system() c, pg_database d WHERE d.datname = current_database()
    ON CONFLICT (singleton) DO UPDATE SET table_oid = excluded.table_oid, database_oid = excluded.database_oid,
        system_identifier = excluded.system_identifier, floor = GREATEST(f.floor, excluded.floor)";

/// The number new revisions are above, raised first when this database is a copy of the one that set it.
/// Call before any lock is taken: a raise holds the marker row until `tx` ends.
pub(crate) async fn revision_floor(tx: &mut Transaction<'_, Postgres>) -> Result<i64> {
    const CURRENT: &str =
        "SELECT floor FROM number_floor WHERE table_oid = to_regclass('number_floor')::oid
        AND database_oid = (SELECT oid FROM pg_database WHERE datname = current_database())
        AND system_identifier = (SELECT system_identifier FROM pg_control_system())";
    let current: Option<i64> = sqlx::query_scalar(CURRENT)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
    if let Some(floor) = current {
        return Ok(floor);
    }
    // Another transaction may have raised it since; then nothing changes here.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "{UPSERT_MARKER} WHERE f.table_oid <> excluded.table_oid OR f.database_oid <> excluded.database_oid
        OR f.system_identifier <> excluded.system_identifier"
    )))
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    sqlx::query_scalar(CURRENT)
        .fetch_one(&mut **tx)
        .await
        .map_err(db)
}

/// Raises the floor to now, for a restore the marker cannot show; returns it.
pub(crate) async fn raise_floor(pool: &sqlx::PgPool) -> Result<i64> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "{UPSERT_MARKER} RETURNING floor"
    )))
    .fetch_one(pool)
    .await
    .map_err(db)
}

/// Takes the next number of `kind`, holding that sequence until `tx` ends.
pub(crate) async fn next_number(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    kind: &str,
) -> Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO repo_sequences AS s (repo, kind, last) VALUES ($1, $2, 1)
         ON CONFLICT (repo, kind) DO UPDATE SET last = s.last + 1
         RETURNING last",
    )
    .bind(repo.as_str())
    .bind(kind)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PgMetadataStore;

    async fn floor(store: &PgMetadataStore) -> i64 {
        let mut tx = store.pool().begin().await.unwrap();
        let floor = revision_floor(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        floor
    }

    async fn run(store: &PgMetadataStore, stmt: &'static str) {
        sqlx::query(stmt).execute(store.pool()).await.unwrap();
    }

    async fn store() -> PgMetadataStore {
        let url = std::env::var("PYN_DATABASE_URL").expect("PYN_DATABASE_URL must be set");
        PgMetadataStore::connect_in_scratch_schema(&url)
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn the_floor_rises_only_in_a_copy_of_the_database() {
        let store = store().await;
        assert_eq!((floor(&store).await, floor(&store).await), (0, 0));

        // As loaded into another cluster.
        run(
            &store,
            "UPDATE number_floor SET system_identifier = system_identifier # 1",
        )
        .await;
        let (a, b) = tokio::join!(floor(&store), floor(&store));
        assert!(a > 1_000_000_000 && a == b, "{a} {b}");
        assert_eq!(floor(&store).await, a);

        // As loaded again, from a dump holding a floor ahead of this clock.
        for stmt in [
            "UPDATE number_floor SET floor = 9000000000",
            "CREATE TABLE copy (LIKE number_floor INCLUDING ALL)",
            "INSERT INTO copy SELECT * FROM number_floor",
            "DROP TABLE number_floor",
            "ALTER TABLE copy RENAME TO number_floor",
        ] {
            run(&store, stmt).await;
        }
        assert_eq!(floor(&store).await, 9_000_000_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_database_copied_within_the_cluster_raises_the_floor() {
        let store = store().await;
        assert_eq!(floor(&store).await, 0);
        // As made with CREATE DATABASE ... TEMPLATE: the tables keep their OIDs, the database has its own.
        run(&store, "UPDATE number_floor SET database_oid = 1").await;
        assert!(floor(&store).await > 1_000_000_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs PYN_DATABASE_URL"]
    async fn a_raise_asked_for_needs_no_sign_of_a_restore() {
        let store = store().await;
        let raised = store.raise_revision_floor().await.unwrap();
        assert!(raised > 1_000_000_000, "{raised}");
        assert_eq!(floor(&store).await, raised);
    }
}
