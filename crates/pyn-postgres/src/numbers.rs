//! Per repository number sequences, one for each kind of thing: a number is never given twice.

use pyn_core::{RepoId, Result};
use sqlx::{Postgres, Transaction};

use super::db;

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
