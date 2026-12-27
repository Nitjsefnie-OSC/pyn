//! Per-commit counts of what the snapshot holds (migration 0036), kept as each commit is stored.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use pyn_core::{HeadCounts, ObjectId, PynError, RepoId, Result};
use pyn_object::{FileMode, parse_tree};
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::num::stored;
use crate::tree_index::Indexer;
use crate::{CHAIN, db, object_id, tree_lookup};

const TREES_PER_READ: usize = 100;

/// A commit's counts from its first parent's and the pointers it wrote; NULL when the parent is not counted.
/// Keep identical to the backfill in migrations/0036_commit_counts.sql.
const COUNT_COMMIT: &str = "
    WITH RECURSIVE self AS (
        SELECT parent FROM commits WHERE repo = $1 AND id = $2
    ), chain(id, parent, depth) AS (
        SELECT k.id, k.parent, 0 FROM commits k WHERE k.repo = $1 AND k.id = (SELECT parent FROM self)
        UNION ALL
        SELECT k.id, k.parent, chain.depth + 1 FROM chain JOIN commits k ON k.repo = $1 AND k.id = chain.parent
    ), mine AS (
        SELECT p.path, COALESCE(r.deleted, true) AS deleted, COALESCE(r.mode = 'exclusive', false) AS exclusive,
               COALESCE(r.created_at, c.created_at) AS created_at
        FROM commit_pointers p LEFT JOIN revisions r ON r.repo = p.repo AND r.path = p.path AND r.id = p.revision
        LEFT JOIN commits c ON c.repo = r.repo AND c.id = r.commit_id
        WHERE p.repo = $1 AND p.commit_id = $2
    ), prior AS (
        SELECT DISTINCT ON (p.path) p.path, COALESCE(r.deleted, true) AS deleted,
               COALESCE(r.mode = 'exclusive', false) AS exclusive
        FROM chain
        JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = chain.id
        LEFT JOIN revisions r ON r.repo = p.repo AND r.path = p.path AND r.id = p.revision
        WHERE p.path IN (SELECT path FROM mine)
        ORDER BY p.path, chain.depth
    ), delta AS (
        SELECT COALESCE(SUM((NOT m.deleted)::int - (b.path IS NOT NULL AND NOT b.deleted)::int), 0) AS f,
               COALESCE(SUM((NOT m.deleted AND m.exclusive)::int
                            - (b.path IS NOT NULL AND NOT b.deleted AND b.exclusive)::int), 0) AS x,
               MAX(m.created_at) AS t
        FROM mine m LEFT JOIN prior b ON b.path = m.path
    ), fresh AS (
        SELECT CASE WHEN s.parent IS NULL THEN 0 ELSE pc.file_count END + d.f AS f,
               CASE WHEN s.parent IS NULL THEN 0 ELSE pc.exclusive_count END + d.x AS x,
               GREATEST(pc.newest_at, d.t) AS t
        FROM self s CROSS JOIN delta d LEFT JOIN commits pc ON pc.repo = $1 AND pc.id = s.parent
    )
    UPDATE commits SET file_count = fresh.f, exclusive_count = fresh.x, newest_at = fresh.t
    FROM fresh WHERE commits.repo = $1 AND commits.id = $2";

/// Counts `commit` once its pointers are stored; its first parent must be counted already.
pub(crate) async fn count_commit(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<()> {
    sqlx::query(COUNT_COMMIT)
        .bind(repo.as_str())
        .bind(commit.to_hex())
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    count_tree(tx, repo, commit).await
}

/// Counts the files of a commit from its tree: a shared one may change with no pointer, which also leaves the newest
/// time to the commit's.
async fn count_tree(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<()> {
    let row: (String, Option<String>, Option<i64>, bool) = sqlx::query_as(
        "SELECT c.tree, p.tree, p.file_count,
                EXISTS (SELECT 1 FROM commit_pointers x WHERE x.repo = $1 AND x.commit_id = $2 AND x.revision > 0)
         FROM commits c LEFT JOIN commits p ON p.repo = c.repo AND p.id = c.parent
         WHERE c.repo = $1 AND c.id = $2",
    )
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .fetch_one(&mut **tx)
    .await
    .map_err(db)?;
    let (tree, parent, before, pointed) = row;
    let tree = object_id(&tree, "tree id")?;
    let parent = parent.map(|t| object_id(&t, "tree id")).transpose()?;
    if parent.is_some() && before.is_none() {
        return Ok(());
    }
    let delta = tree_lookup::file_delta(tx, repo, &mut Indexer::default(), parent, tree).await?;
    let files = delta.map(|d| before.unwrap_or(0) + d);
    let unnumbered = !pointed && parent != Some(tree);
    sqlx::query(
        "UPDATE commits SET file_count = $3,
             newest_at = CASE WHEN $4 THEN GREATEST(newest_at, created_at) ELSE newest_at END
         WHERE repo = $1 AND id = $2",
    )
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .bind(files)
    .bind(unnumbered)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// Counts every commit still without counts, oldest first. Rows whose parent is uncounted stay uncounted.
pub(crate) async fn backfill(pool: &PgPool) -> Result<u64> {
    let mut tx = pool.begin().await.map_err(db)?;
    let rows =
        sqlx::query("SELECT repo, id FROM commits WHERE file_count IS NULL ORDER BY repo, seq")
            .fetch_all(&mut *tx)
            .await
            .map_err(db)?;
    for row in &rows {
        let repo = RepoId::new(row.get::<String, _>("repo"));
        let commit = object_id(row.get("id"), "commit id")?;
        count_commit(&mut tx, &repo, &commit).await?;
    }
    tx.commit().await.map_err(db)?;
    Ok(rows.len() as u64)
}

/// How many files the tree `root` holds, folders entered and submodules left out.
async fn count_files(pool: &PgPool, repo: &RepoId, root: ObjectId) -> Result<u64> {
    let mut files = 0;
    // Each folder of one depth, with how many places hold it.
    let mut level = HashMap::from([(root, 1_u64)]);
    while !level.is_empty() {
        let mut below = HashMap::new();
        let ids: Vec<ObjectId> = level.keys().copied().collect();
        for chunk in ids.chunks(TREES_PER_READ) {
            let hex: Vec<String> = chunk.iter().map(ObjectId::to_hex).collect();
            let rows: Vec<(String, Vec<u8>)> =
                sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
                    .bind(repo.as_str())
                    .bind(hex)
                    .fetch_all(pool)
                    .await
                    .map_err(db)?;
            for (id, body) in rows {
                let id = object_id(&id, "tree id")?;
                let entries = parse_tree(id.algorithm(), &body)
                    .map_err(|e| PynError::HistoryCorrupt(format!("tree {id}: {e}")))?;
                let held = level.get(&id).copied().unwrap_or(0);
                for entry in entries {
                    match entry.mode {
                        FileMode::Tree => *below.entry(entry.id).or_insert(0) += held,
                        FileMode::Gitlink => {}
                        _ => files += held,
                    }
                }
            }
        }
        level = below;
    }
    Ok(files)
}

/// The counts of `commit`: the stored ones, else the files of its tree and what its pointers say about them.
pub(crate) async fn head_counts(
    pool: &PgPool,
    repo: &RepoId,
    commit: &ObjectId,
) -> Result<HeadCounts> {
    let row = sqlx::query(
        "SELECT tree, file_count, exclusive_count, newest_at FROM commits WHERE repo = $1 AND id = $2",
    )
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .fetch_optional(pool)
    .await
    .map_err(db)?
    .ok_or_else(|| PynError::CommitNotFound(commit.to_hex()))?;
    if let Some(files) = row.get::<Option<i64>, _>("file_count") {
        return Ok(HeadCounts {
            files: stored(files, "file_count")?,
            exclusive_files: stored(
                row.get::<Option<i64>, _>("exclusive_count").unwrap_or(0),
                "exclusive_count",
            )?,
            updated_at: row.get("newest_at"),
        });
    }
    let tree = object_id(row.get("tree"), "tree id")?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{CHAIN}, ptr AS (
             SELECT p.path, p.revision, chain.depth
             FROM chain JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = chain.id
         ), latest AS (
             SELECT DISTINCT ON (path COLLATE \"C\") path, revision FROM ptr ORDER BY path COLLATE \"C\", depth
         )
         SELECT (SELECT count(*) FROM latest l JOIN revisions r ON r.repo = $1 AND r.path = l.path AND r.id = l.revision
                 WHERE NOT r.deleted AND r.mode = 'exclusive') AS exclusive,
                (SELECT max(COALESCE(r.created_at, c.created_at)) FROM ptr JOIN revisions r
                 ON r.repo = $1 AND r.path = ptr.path AND r.id = ptr.revision
                 LEFT JOIN commits c ON c.repo = r.repo AND c.id = r.commit_id) AS newest,
                -- A commit with no numbered pointer that changed the tree, as `count_tree` takes it.
                (SELECT max(c.created_at) FROM chain
                 JOIN commits c ON c.repo = $1 AND c.id = chain.id
                 LEFT JOIN commits p ON p.repo = c.repo AND p.id = c.parent
                 WHERE c.tree IS DISTINCT FROM p.tree AND NOT EXISTS (SELECT 1 FROM commit_pointers x
                       WHERE x.repo = $1 AND x.commit_id = c.id AND x.revision > 0)) AS unnumbered"
    )))
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .fetch_one(pool)
    .await
    .map_err(db)?;
    Ok(HeadCounts {
        files: count_files(pool, repo, tree).await?,
        exclusive_files: stored(row.get::<i64, _>("exclusive"), "exclusive")?,
        updated_at: row
            .get::<Option<DateTime<Utc>>, _>("newest")
            .max(row.get("unnumbered")),
    })
}
