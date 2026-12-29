//! The number sequence of a repository: `#N` names one thing in it.

use pyn_core::{RepoId, Result};
use sqlx::{Postgres, Transaction};

use super::db;

/// Takes the next number, holding the sequence until `tx` ends. Pull numbers count too: the previous release, which
/// may share the database, numbers from them alone.
pub(crate) async fn next_number(tx: &mut Transaction<'_, Postgres>, repo: &RepoId) -> Result<i64> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 696))")
        .bind(repo.as_str())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    sqlx::query_scalar(
        "INSERT INTO repo_numbers AS n (repo, last)
         SELECT $1, COALESCE(MAX(number), 0) + 1 FROM pull_requests WHERE repo = $1
         ON CONFLICT (repo) DO UPDATE SET last = GREATEST(n.last + 1, EXCLUDED.last)
         RETURNING last",
    )
    .bind(repo.as_str())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}
