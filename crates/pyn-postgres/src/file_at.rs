//! A file as one commit holds it, read from trees and the commit index.

use std::collections::HashMap;

use pyn_core::{
    FileVersion, ObjectId, PynError, RepoId, RepoPath, Result, RevisionId, UserId, tree_index,
};
use pyn_object::{FileMode, parse_tree};
use sqlx::PgPool;

use crate::{db, mode_from, object_id, stored};

struct At {
    id: ObjectId,
    tree: ObjectId,
    parents: Vec<ObjectId>,
    seq: i64,
    /// The commit's root index record; 0 while it has none.
    root: i64,
}

type Entry = Option<(FileMode, ObjectId)>;

const COMMITS: &str =
    "SELECT c.id, c.tree, c.parents, c.seq, COALESCE(i.root, 0) AS root FROM commits c
     LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id";

type Row = (String, String, Vec<String>, i64, i64);

fn at_from((id, tree, parents, seq, root): Row) -> Result<At> {
    Ok(At {
        id: object_id(&id, "commit id")?,
        tree: object_id(&tree, "commit tree")?,
        parents: parents
            .iter()
            .map(|p| object_id(p, "commit parent"))
            .collect::<Result<_>>()?,
        seq,
        root,
    })
}

async fn commit(pool: &PgPool, repo: &RepoId, id: &ObjectId) -> Result<Option<At>> {
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{COMMITS} WHERE c.repo = $1 AND c.id = $2"
    )))
    .bind(repo.as_str())
    .bind(id.to_hex())
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    row.map(at_from).transpose()
}

/// The file at `path` under `tree`; `None` for no entry or a folder.
async fn entry(pool: &PgPool, repo: &RepoId, tree: ObjectId, path: &str) -> Result<Entry> {
    let mut at = (FileMode::Tree, tree);
    for name in path.split('/') {
        if !at.0.is_tree() {
            return Ok(None);
        }
        let body: Vec<u8> =
            sqlx::query_scalar("SELECT body FROM trees WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(at.1.to_hex())
                .fetch_optional(pool)
                .await
                .map_err(db)?
                .ok_or_else(|| PynError::Storage(format!("tree {} is missing", at.1)))?;
        let found = parse_tree(at.1.algorithm(), &body)
            .map_err(|e| PynError::Storage(format!("tree {}: {e}", at.1)))?
            .into_iter()
            .find(|e| e.name == name.as_bytes());
        let Some(found) = found else {
            return Ok(None);
        };
        at = (found.mode, found.id);
    }
    Ok(at.0.is_file().then_some(at))
}

/// The commit that last changed the file `held` at `at`, or gave it its current exclusive revision: the index's
/// answer, or first parents holding an equal entry until one is indexed.
async fn last_change(
    pool: &PgPool,
    repo: &RepoId,
    mut at: At,
    path: &str,
    held: Entry,
) -> Result<ObjectId> {
    loop {
        if let Some(id) = from_index(pool, repo, &at, path).await? {
            return Ok(id);
        }
        let restamped: Option<String> = sqlx::query_scalar(
            "SELECT r.commit_id FROM commit_pointers p
             JOIN revisions r ON r.repo = p.repo AND r.path = p.path AND r.id = p.revision
             WHERE p.repo = $1 AND p.commit_id = $2 AND p.path = $3
               AND r.mode = 'exclusive' AND NOT r.deleted",
        )
        .bind(repo.as_str())
        .bind(at.id.to_hex())
        .bind(path)
        .fetch_optional(pool)
        .await
        .map_err(db)?;
        if let Some(id) = restamped {
            return object_id(&id, "commit id");
        }
        let mut same = None;
        for parent in &at.parents {
            if let Some(p) = commit(pool, repo, parent).await?
                && entry(pool, repo, p.tree, path).await? == held
            {
                same = Some(p);
                break;
            }
        }
        match same {
            Some(p) => at = p,
            None => return Ok(at.id),
        }
    }
}

/// The index's answer for `path` at `at`; `None` while `at` is unindexed.
async fn from_index(pool: &PgPool, repo: &RepoId, at: &At, path: &str) -> Result<Option<ObjectId>> {
    if at.root == 0 {
        return Ok(None);
    }
    let node = (at.tree.to_hex(), at.root);
    let slot = crate::tree_index::read_down(pool, repo, vec![node.clone()], path)
        .await?
        .and_then(|mut found| found.remove(&node).flatten());
    let Some((slot, _)) = slot else {
        return Ok(None);
    };
    let id: String = sqlx::query_scalar("SELECT id FROM commits WHERE repo = $1 AND seq = $2")
        .bind(repo.as_str())
        .bind(i64::try_from(slot.current()).unwrap_or_default())
        .fetch_one(pool)
        .await
        .map_err(db)?;
    object_id(&id, "commit id").map(Some)
}

pub(crate) async fn indexed_last_change(
    pool: &PgPool,
    repo: &RepoId,
    id: &ObjectId,
    path: &RepoPath,
) -> Result<Option<ObjectId>> {
    match commit(pool, repo, id).await? {
        Some(at) => from_index(pool, repo, &at, path.as_str()).await,
        None => Ok(None),
    }
}

/// The index's last change of each entry of `dir` at `id`: a few reads per level, empty while `id` is unindexed.
pub(crate) async fn last_changes(
    pool: &PgPool,
    repo: &RepoId,
    id: &ObjectId,
    dir: Option<&RepoPath>,
) -> Result<HashMap<(String, bool), ObjectId>> {
    let none = HashMap::new();
    let Some(at) = commit(pool, repo, id).await? else {
        return Ok(none);
    };
    if at.root == 0 {
        return Ok(none);
    }
    let mut node = (at.tree.to_hex(), at.root);
    if let Some(dir) = dir {
        let found = crate::tree_index::read_down(pool, repo, vec![node.clone()], dir.as_str())
            .await?
            .and_then(|mut found| found.remove(&node).flatten());
        let Some((slot, (tree, mode))) = found else {
            return Ok(none);
        };
        if !mode.is_tree() {
            return Ok(none);
        }
        node = (tree, i64::try_from(slot.child).unwrap_or_default());
    }
    let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT t.body, i.body FROM trees t, tree_index i
         WHERE t.repo = $1 AND t.id = $2 AND i.repo = $1 AND i.id = $3",
    )
    .bind(repo.as_str())
    .bind(&node.0)
    .bind(node.1)
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let Some((tree, record)) = row else {
        return Ok(none);
    };
    let tree = parse_tree(at.tree.algorithm(), &tree)
        .map_err(|e| PynError::Storage(format!("tree {}: {e}", node.0)))?;
    let slots = tree_index::decode(&record, tree.len())?;
    let seqs: Vec<i64> = slots
        .iter()
        .map(|s| i64::try_from(s.last).unwrap_or_default())
        .collect();
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT seq, id FROM commits WHERE repo = $1 AND seq = ANY($2)")
            .bind(repo.as_str())
            .bind(&seqs)
            .fetch_all(pool)
            .await
            .map_err(db)?;
    let ids: HashMap<i64, String> = rows.into_iter().collect();
    let mut found = HashMap::new();
    for (entry, seq) in tree.into_iter().zip(seqs) {
        if let (Ok(name), Some(id)) = (String::from_utf8(entry.name), ids.get(&seq)) {
            found.insert((name, entry.mode.is_tree()), object_id(id, "commit id")?);
        }
    }
    Ok(found)
}

struct Removal {
    at: At,
    was: (FileMode, ObjectId),
}

/// The commit that removed `path` from the history of `at`, with the file it removed; a merge that took the removal
/// from another parent did not make it. Finding which candidates are ancestors walks back to the oldest of them.
async fn removal(
    pool: &PgPool,
    repo: &RepoId,
    at: &At,
    path: &str,
) -> Result<Option<(ObjectId, (FileMode, ObjectId))>> {
    // The presence events name the commits to look at, once `at` is indexed.
    let rows: Vec<Row> = if at.root != 0 {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{COMMITS} WHERE c.repo = $1 AND c.seq IN
                 (SELECT seq FROM path_events WHERE repo = $1 AND path = ANY($2) AND seq <= $3)"
        )))
        .bind(repo.as_str())
        .bind(tree_index::prefixes(path))
        .bind(at.seq)
        .fetch_all(pool)
        .await
        .map_err(db)?
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{COMMITS} WHERE c.repo = $1 AND c.seq <= $2"
        )))
        .bind(repo.as_str())
        .bind(at.seq)
        .fetch_all(pool)
        .await
        .map_err(db)?
    };
    let mut removals = Vec::new();
    for row in rows {
        let c = at_from(row)?;
        let Some(first) = c.parents.first() else {
            continue;
        };
        if entry(pool, repo, c.tree, path).await?.is_some() {
            continue;
        }
        let Some(first) = commit(pool, repo, first).await? else {
            continue;
        };
        if let Some(was) = entry(pool, repo, first.tree, path).await? {
            removals.push(Removal { at: c, was });
        }
    }
    let Some(mut found) = newest_reachable(pool, repo, &at.id, &removals).await? else {
        return Ok(None);
    };
    'older: loop {
        for parent in found.at.parents.iter().skip(1) {
            let Some(p) = commit(pool, repo, parent).await? else {
                continue;
            };
            if entry(pool, repo, p.tree, path).await?.is_none()
                && let Some(older) = newest_reachable(pool, repo, parent, &removals).await?
            {
                found = older;
                continue 'older;
            }
        }
        return Ok(Some((found.at.id, found.was)));
    }
}

/// The highest-numbered of `removals` that is `tip` or one of its ancestors.
async fn newest_reachable<'a>(
    pool: &PgPool,
    repo: &RepoId,
    tip: &ObjectId,
    removals: &'a [Removal],
) -> Result<Option<&'a Removal>> {
    let Some(floor) = removals.iter().map(|r| r.at.seq).min() else {
        return Ok(None);
    };
    // A commit is numbered after its parents, so nothing below the oldest candidate leads to one.
    let found: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE anc(id) AS (
             SELECT $2::text
             UNION
             SELECT p FROM anc JOIN commits c ON c.repo = $1 AND c.id = anc.id AND c.seq > $3
             CROSS JOIN LATERAL unnest(c.parents) AS p
         )
         SELECT c.id FROM anc JOIN commits c ON c.repo = $1 AND c.id = anc.id
         WHERE c.id = ANY($4) ORDER BY c.seq DESC LIMIT 1",
    )
    .bind(repo.as_str())
    .bind(tip.to_hex())
    .bind(floor)
    .bind(
        removals
            .iter()
            .map(|r| r.at.id.to_hex())
            .collect::<Vec<_>>(),
    )
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    let found = found.map(|id| object_id(&id, "commit id")).transpose()?;
    Ok(removals.iter().find(|r| Some(r.at.id) == found))
}

pub(crate) async fn read(
    pool: &PgPool,
    repo: &RepoId,
    id: &ObjectId,
    path: &RepoPath,
) -> Result<Option<FileVersion>> {
    let Some(at) = commit(pool, repo, id).await? else {
        return Ok(None);
    };
    let held = entry(pool, repo, at.tree, path.as_str()).await?;
    let Some(file) = held else {
        return Ok(None);
    };
    let maker = last_change(pool, repo, at, path.as_str(), held).await?;
    version(pool, repo, maker, path, file).await.map(Some)
}

pub(crate) async fn removal_of(
    pool: &PgPool,
    repo: &RepoId,
    id: &ObjectId,
    path: &RepoPath,
) -> Result<Option<FileVersion>> {
    let Some(at) = commit(pool, repo, id).await? else {
        return Ok(None);
    };
    if entry(pool, repo, at.tree, path.as_str()).await?.is_some() {
        return Ok(None);
    }
    match removal(pool, repo, &at, path.as_str()).await? {
        Some((maker, was)) => version(pool, repo, maker, path, was).await.map(Some),
        None => Ok(None),
    }
}

async fn version(
    pool: &PgPool,
    repo: &RepoId,
    maker: ObjectId,
    path: &RepoPath,
    (file_mode, content): (FileMode, ObjectId),
) -> Result<FileVersion> {
    let revision: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, mode FROM revisions WHERE repo = $1 AND commit_id = $2 AND path = $3
         ORDER BY id DESC LIMIT 1",
    )
    .bind(repo.as_str())
    .bind(maker.to_hex())
    .bind(path.as_str())
    .fetch_optional(pool)
    .await
    .map_err(db)?;
    // A revision's author is the pushing user, never the git author.
    let pushed_by: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(pushed_by,
                    (SELECT author FROM revisions WHERE repo = $1 AND commit_id = $2 LIMIT 1))
         FROM commits WHERE repo = $1 AND id = $2",
    )
    .bind(repo.as_str())
    .bind(maker.to_hex())
    .fetch_one(pool)
    .await
    .map_err(db)?;
    let (number, mode) = match revision {
        Some((number, mode)) => (
            Some(RevisionId(stored(number, "revision id")?)),
            mode.as_deref().map(mode_from).transpose()?,
        ),
        None => (None, None),
    };
    Ok(FileVersion {
        number,
        path: path.clone(),
        content,
        file_mode,
        commit: maker,
        mode,
        pushed_by: pushed_by.map(UserId::new),
    })
}
