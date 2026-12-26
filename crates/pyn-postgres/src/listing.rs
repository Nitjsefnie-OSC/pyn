//! The commits history listings walk, and the recorded authors of their histories (migration 0134).

use std::collections::HashMap;

use pyn_core::{HistoryCommit, ObjectId, RepoId, Result, UserId};
use sqlx::{PgPool, Row};

use crate::num::{row_limit, stored};
use crate::{db, object_id};

pub(crate) async fn commits(
    pool: &PgPool,
    repo: &RepoId,
    ids: &[ObjectId],
    numbers: &[u64],
    window: usize,
) -> Result<Vec<HistoryCommit>> {
    // An earlier release left some pushers out: take the revisions' author, the pull request's merger, or a merge's
    // author when its name and address are one account's. The author alone is free text a client chooses.
    let rows = sqlx::query(
        "WITH named(seq) AS (
             SELECT seq FROM commits WHERE repo = $1 AND id = ANY($2)
             UNION SELECT seq FROM commits WHERE repo = $1 AND seq = ANY($3)
         ),
         wanted(seq) AS (
             SELECT seq FROM named
             UNION (SELECT seq FROM commits WHERE repo = $1 AND seq < (SELECT min(seq) FROM named)
                    ORDER BY seq DESC LIMIT $4)
         ),
         -- A fast-forwarded head is not a commit the merger made.
         mergers(id, account) AS (
             SELECT merge_commit, min(merged_by) FROM pull_requests
             WHERE repo = $1 AND state = 'merged' AND merge_commit IS DISTINCT FROM frozen_head
               AND EXISTS (SELECT 1 FROM commits WHERE repo = $1 AND pushed_by IS NULL
                           AND seq = ANY(ARRAY(SELECT seq FROM wanted)))
             GROUP BY merge_commit
         )
         SELECT c.seq, c.id, c.parents, c.tree, c.created_at, c.changeset,
                COALESCE(c.pushed_by, (SELECT r.author FROM revisions r
                                       WHERE r.repo = c.repo AND r.commit_id = c.id LIMIT 1),
                         m.account,
                         (SELECT u.id FROM users u
                          WHERE cardinality(c.parents) > 1 AND u.id = c.author_name AND u.kind <> 'org'
                            AND (c.author_email = u.id || '@pyn.invalid'
                                 OR starts_with(c.author_email, u.account_id || '+' || u.id || '@users.noreply.')
                                 OR (c.author_email = u.email AND u.email_verified_at IS NOT NULL)
                                 OR EXISTS (SELECT 1 FROM account_emails e
                                            WHERE e.user_id = u.id AND e.address = c.author_email
                                              AND e.verified_at IS NOT NULL)))) AS pushed_by,
                CASE WHEN position('pyn-restored-from'::bytea IN c.raw) > 0 THEN c.raw END AS raw,
                EXISTS (SELECT 1 FROM revisions r
                        WHERE r.repo = c.repo AND r.commit_id = c.id
                          AND r.mode IS DISTINCT FROM 'shared') AS numbered,
                EXISTS (SELECT 1 FROM commit_index i
                        WHERE i.repo = c.repo AND i.commit_id = c.id AND i.root <> 0) AS indexed
         FROM commits c LEFT JOIN mergers m ON m.id = c.id
         WHERE c.repo = $1 AND c.seq = ANY(ARRAY(SELECT seq FROM wanted))",
    )
    .bind(repo.as_str())
    .bind(ids.iter().map(ObjectId::to_hex).collect::<Vec<_>>())
    .bind(
        numbers
            .iter()
            .filter_map(|n| i64::try_from(*n).ok())
            .collect::<Vec<_>>(),
    )
    .bind(row_limit(window))
    .fetch_all(pool)
    .await
    .map_err(db)?;
    rows.iter()
        .map(|r| {
            Ok(HistoryCommit {
                number: stored(r.get::<i64, _>("seq"), "commit number")?,
                id: object_id(&r.get::<String, _>("id"), "commit id")?,
                parents: r
                    .get::<Vec<String>, _>("parents")
                    .iter()
                    .map(|p| object_id(p, "commit parent"))
                    .collect::<Result<_>>()?,
                tree: object_id(&r.get::<String, _>("tree"), "commit tree")?,
                pushed_by: r.get::<Option<String>, _>("pushed_by").map(UserId::new),
                created_at: r.get("created_at"),
                changeset: r.get("changeset"),
                raw: r.get("raw"),
                numbered: r.get("numbered"),
                indexed: r.get("indexed"),
            })
        })
        .collect()
}

pub(crate) async fn first_parent(
    pool: &PgPool,
    repo: &RepoId,
    from: &ObjectId,
    numbers: &[u64],
) -> Result<Option<ObjectId>> {
    let numbers: Vec<i64> = numbers
        .iter()
        .filter_map(|n| i64::try_from(*n).ok())
        .collect();
    let found: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE chain(id, seq, parent) AS (
             SELECT id, seq, parents[1] FROM commits WHERE repo = $1 AND id = $2
             UNION ALL
             SELECT c.id, c.seq, c.parents[1] FROM chain JOIN commits c ON c.repo = $1 AND c.id = chain.parent
             WHERE chain.seq > $4 AND chain.seq <> ALL($3)
         )
         SELECT id FROM chain WHERE seq = ANY($3) LIMIT 1",
    )
    .bind(repo.as_str())
    .bind(from.to_hex())
    .bind(&numbers)
    .bind(numbers.iter().min().copied().unwrap_or(i64::MAX))
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    found.map(|id| object_id(&id, "commit id")).transpose()
}

pub(crate) async fn author_records(
    pool: &PgPool,
    repo: &RepoId,
    commits: &[ObjectId],
) -> Result<HashMap<ObjectId, Vec<String>>> {
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT commit_id, authors FROM history_authors WHERE repo = $1 AND commit_id = ANY($2)",
    )
    .bind(repo.as_str())
    .bind(commits.iter().map(ObjectId::to_hex).collect::<Vec<_>>())
    .fetch_all(pool)
    .await
    .map_err(db)?;
    rows.into_iter()
        .map(|(id, authors)| Ok((object_id(&id, "commit id")?, authors)))
        .collect()
}

pub(crate) async fn forget_author_record(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repo: &RepoId,
    branch: &str,
) -> Result<()> {
    sqlx::query("DELETE FROM history_authors WHERE repo = $1 AND branch = $2")
        .bind(repo.as_str())
        .bind(branch)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    Ok(())
}

pub(crate) async fn put_author_record(
    pool: &PgPool,
    repo: &RepoId,
    branch: &str,
    commit: &ObjectId,
    authors: &[String],
) -> Result<()> {
    let mut tx = pool.begin().await.map_err(db)?;
    if !crate::try_hold_repo(&mut tx, repo).await? {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO history_authors (repo, branch, commit_id, authors) VALUES ($1, $2, $3, $4)
         ON CONFLICT (repo, branch) DO UPDATE SET commit_id = excluded.commit_id, authors = excluded.authors
         WHERE history_authors.commit_id <> excluded.commit_id",
    )
    .bind(repo.as_str())
    .bind(branch)
    .bind(commit.to_hex())
    .bind(authors)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    tx.commit().await.map_err(db)
}
