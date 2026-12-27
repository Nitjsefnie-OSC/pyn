//! The revision each path points at in a commit: the nearest pointer along its first-parent chain. The commit index
//! names the commit that made a file the commit holds, so that only other paths are searched for along the chain.

use std::collections::{HashMap, HashSet};

use pyn_core::{ObjectId, PynError, RepoId, Result, tree_index};
use pyn_object::parse_tree;
use sqlx::PgConnection;

use crate::{CHAIN, db, object_id};

/// The revision number at `commit` of each path (of `only` when given) that has one.
pub(crate) async fn pointers(
    conn: &mut PgConnection,
    repo: &RepoId,
    commit: &ObjectId,
    only: Option<&[String]>,
) -> Result<Vec<(String, i64)>> {
    let Some(paths) = only else {
        return walk(conn, repo, commit, None).await;
    };
    let mut found = indexed(conn, repo, commit, paths).await?;
    let known: HashSet<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
    let rest: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| !known.contains(p))
        .collect();
    if rest.is_empty() {
        found.retain(|(_, revision)| *revision > 0);
        return Ok(found);
    }
    // A path without a revision anywhere has no pointer to search for.
    let versioned: Vec<String> = sqlx::query_scalar(
        "SELECT w.path FROM unnest($2::text[]) AS w(path)
         WHERE EXISTS (SELECT 1 FROM revisions r WHERE r.repo = $1 AND r.path = w.path)",
    )
    .bind(repo.as_str())
    .bind(rest)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    if !versioned.is_empty() {
        found.extend(walk(conn, repo, commit, Some(&versioned)).await?);
    }
    found.retain(|(_, revision)| *revision > 0);
    Ok(found)
}

async fn walk(
    conn: &mut PgConnection,
    repo: &RepoId,
    commit: &ObjectId,
    only: Option<&[String]>,
) -> Result<Vec<(String, i64)>> {
    let mut rows: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{CHAIN}
         SELECT DISTINCT ON (p.path) p.path, p.revision
         FROM chain JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = chain.id
         WHERE $3::text[] IS NULL OR p.path = ANY($3)
         ORDER BY p.path, chain.depth"
    )))
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .bind(only)
    .fetch_all(conn)
    .await
    .map_err(db)?;
    rows.retain(|(_, revision)| *revision > 0);
    Ok(rows)
}

/// A folder of the commit, its index record and the paths still to be found under it.
struct Folder<'a> {
    tree: String,
    record: i64,
    wanted: Vec<(&'a str, &'a str)>,
}

/// The pointers of those of `paths` that are files at `commit` whose last change made a revision, and 0 for those it
/// wrote without a number; none while the commit is not indexed.
async fn indexed(
    conn: &mut PgConnection,
    repo: &RepoId,
    commit: &ObjectId,
    paths: &[String],
) -> Result<Vec<(String, i64)>> {
    let root: Option<(String, i64)> = sqlx::query_as(
        "SELECT c.tree, i.root FROM commits c
         JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
         WHERE c.repo = $1 AND c.id = $2 AND i.root <> 0",
    )
    .bind(repo.as_str())
    .bind(commit.to_hex())
    .fetch_optional(&mut *conn)
    .await
    .map_err(db)?;
    let Some((tree, record)) = root else {
        return Ok(Vec::new());
    };
    let mut made: Vec<(&str, i64)> = Vec::new();
    let mut level = vec![Folder {
        tree,
        record,
        wanted: paths.iter().map(|p| (p.as_str(), p.as_str())).collect(),
    }];
    while !level.is_empty() {
        let trees: Vec<(String, Vec<u8>)> =
            sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(level.iter().map(|f| f.tree.clone()).collect::<Vec<_>>())
                .fetch_all(&mut *conn)
                .await
                .map_err(db)?;
        let records: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT id, body FROM tree_index WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(level.iter().map(|f| f.record).collect::<Vec<_>>())
                .fetch_all(&mut *conn)
                .await
                .map_err(db)?;
        let trees: HashMap<String, Vec<u8>> = trees.into_iter().collect();
        let records: HashMap<i64, Vec<u8>> = records.into_iter().collect();
        let mut below = Vec::new();
        for folder in level {
            let (Some(body), Some(record)) = (trees.get(&folder.tree), records.get(&folder.record))
            else {
                continue;
            };
            let id = object_id(&folder.tree, "tree")?;
            let entries = parse_tree(id.algorithm(), body)
                .map_err(|e| PynError::Storage(format!("tree {id}: {e}")))?;
            let slots = tree_index::decode(record, entries.len())?;
            let held: HashMap<&[u8], _> = entries
                .iter()
                .zip(&slots)
                .map(|(e, s)| (e.name.as_slice(), (e, s)))
                .collect();
            let mut folders: HashMap<&str, Folder> = HashMap::new();
            for (path, rest) in folder.wanted {
                let (name, rest) = match rest.split_once('/') {
                    Some((name, rest)) => (name, Some(rest)),
                    None => (rest, None),
                };
                let Some((entry, slot)) = held.get(name.as_bytes()) else {
                    continue;
                };
                match rest {
                    Some(rest) if entry.mode.is_tree() && slot.child != 0 => folders
                        .entry(name)
                        .or_insert_with(|| Folder {
                            tree: entry.id.to_hex(),
                            record: i64::try_from(slot.child).unwrap_or_default(),
                            wanted: Vec::new(),
                        })
                        .wanted
                        .push((path, rest)),
                    None if !entry.mode.is_tree() => {
                        made.push((path, i64::try_from(slot.current()).unwrap_or_default()));
                    }
                    _ => {}
                }
            }
            below.extend(folders.into_values());
        }
        level = below;
    }
    if made.is_empty() {
        return Ok(Vec::new());
    }
    let (paths, seqs): (Vec<&str>, Vec<i64>) = made.into_iter().unzip();
    // Only the path's newest revision: a later one may be what a commit since has pointed at, the file unchanged.
    sqlx::query_as(
        "SELECT w.path, n.id FROM unnest($2::text[], $3::bigint[]) AS w(path, seq)
         JOIN commits c ON c.repo = $1 AND c.seq = w.seq
         CROSS JOIN LATERAL (
             SELECT r.id, r.commit_id FROM revisions r WHERE r.repo = $1 AND r.path = w.path
             ORDER BY r.id DESC LIMIT 1
         ) n
         WHERE n.commit_id = c.id
         UNION ALL
         SELECT w.path, p.revision FROM unnest($2::text[], $3::bigint[]) AS w(path, seq)
         JOIN commits c ON c.repo = $1 AND c.seq = w.seq
         JOIN commit_pointers p ON p.repo = $1 AND p.commit_id = c.id AND p.path = w.path AND p.revision = 0",
    )
    .bind(repo.as_str())
    .bind(paths)
    .bind(seqs)
    .fetch_all(conn)
    .await
    .map_err(db)
}
