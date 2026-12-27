//! What a history did with paths (decision #2666): the presence events name the commits to look at, and their trees
//! settle it.

use std::collections::{BTreeMap, HashMap, HashSet};

use pyn_core::enforce::{PathHistory, PathPast, changes_presence};
use pyn_core::{ObjectId, PynError, RepoId, RepoPath, Result, tree_index};
use pyn_object::{TreeEntry, parse_tree};
use sqlx::PgConnection;

use crate::{db, object_id};

/// `spellings` holds every path of the repository under each fold key asked about.
pub(crate) async fn read(
    conn: &mut PgConnection,
    repo: &RepoId,
    roots: &[ObjectId],
    spellings: BTreeMap<String, Vec<RepoPath>>,
) -> Result<PathHistory> {
    let mut out = PathHistory::default();
    let named: Vec<String> = roots.iter().map(ObjectId::to_hex).collect();
    // Indexed commits have indexed ancestors, so the roots answer for their history.
    let unindexed: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM UNNEST($2::text[]) AS t(r) WHERE NOT EXISTS
             (SELECT 1 FROM commit_index i WHERE i.repo = $1 AND i.commit_id = t.r AND i.root <> 0)",
    )
    .bind(repo.as_str())
    .bind(&named)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    for id in unindexed {
        out.unindexed.insert(object_id(&id, "commit id")?);
    }

    let never = never_written(conn, repo, &spellings).await?;
    let prefixes: HashSet<String> = spellings
        .values()
        .flatten()
        .filter(|p| !never.contains(p.as_str()))
        .flat_map(|p| tree_index::prefixes(p.as_str()))
        .collect();
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT path, seq FROM path_events WHERE repo = $1 AND path = ANY($2)")
            .bind(repo.as_str())
            .bind(prefixes.into_iter().collect::<Vec<_>>())
            .fetch_all(&mut *conn)
            .await
            .map_err(db)?;
    let oldest = rows.iter().map(|(_, seq)| *seq).min();
    let mut events: HashMap<String, Vec<i64>> = HashMap::new();
    for (path, seq) in rows {
        events.entry(path).or_default().push(seq);
    }
    for (key, at) in spellings {
        let past = PathPast {
            spellings: at,
            changes: Vec::new(),
        };
        out.paths.insert(key, past);
    }
    let Some(oldest) = oldest else {
        return Ok(out);
    };

    // A commit is numbered after its parents, so nothing below the oldest event matters.
    let rows: Vec<(String, Vec<String>, String, i64)> =
        sqlx::query_as("SELECT id, parents, tree, seq FROM commits WHERE repo = $1 AND seq >= $2")
            .bind(repo.as_str())
            .bind(oldest)
            .fetch_all(&mut *conn)
            .await
            .map_err(db)?;
    let mut commits = HashMap::with_capacity(rows.len());
    for (id, parents, tree, seq) in rows {
        let parents = parents
            .iter()
            .map(|p| object_id(p, "commit parent"))
            .collect::<Result<Vec<_>>>()?;
        commits.insert(
            object_id(&id, "commit id")?,
            (parents, object_id(&tree, "commit tree")?, seq),
        );
    }
    let mut walked: HashMap<i64, ObjectId> = HashMap::new();
    let mut stack = roots.to_vec();
    while let Some(id) = stack.pop() {
        if let Some((parents, _, seq)) = commits.get(&id)
            && !out.parents.contains_key(&id)
        {
            out.parents.insert(id, parents.clone());
            walked.insert(*seq, id);
            stack.extend(parents.iter().copied());
        }
    }

    // The commits each path has an event at, and the trees of them and of their parents.
    let mut candidates: BTreeMap<&String, HashSet<ObjectId>> = BTreeMap::new();
    for (key, past) in &out.paths {
        let found = past
            .spellings
            .iter()
            .flat_map(|p| tree_index::prefixes(p.as_str()))
            .filter_map(|p| events.get(&p))
            .flatten()
            .filter_map(|seq| walked.get(seq));
        candidates.insert(key, found.copied().collect());
    }
    let mut trees: HashMap<ObjectId, ObjectId> = HashMap::new();
    let mut pruned = HashSet::new();
    for id in candidates.values().flatten() {
        for at in std::iter::once(id).chain(out.parents.get(id).into_iter().flatten()) {
            match commits.get(at) {
                Some((_, tree, _)) => {
                    trees.insert(*at, *tree);
                }
                None => {
                    pruned.insert(at.to_hex());
                }
            }
        }
    }
    if !pruned.is_empty() {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, tree FROM commits WHERE repo = $1 AND id = ANY($2)")
                .bind(repo.as_str())
                .bind(pruned.into_iter().collect::<Vec<_>>())
                .fetch_all(&mut *conn)
                .await
                .map_err(db)?;
        for (id, tree) in rows {
            trees.insert(
                object_id(&id, "commit id")?,
                object_id(&tree, "commit tree")?,
            );
        }
    }
    let mut wanted = Vec::new();
    for (key, ids) in &candidates {
        let spellings = out.paths.get(*key).map(|p| p.spellings.as_slice());
        for id in ids {
            for at in std::iter::once(id).chain(out.parents.get(id).into_iter().flatten()) {
                let tree = trees.get(at);
                for path in spellings.unwrap_or_default() {
                    wanted.extend(tree.map(|t| (*t, path.as_str())));
                }
            }
        }
    }
    let files = files_among(conn, repo, wanted).await?;
    let changes: Vec<(String, Vec<ObjectId>)> = candidates
        .into_iter()
        .map(|(key, ids)| {
            let spellings = out.paths.get(key).map(|p| p.spellings.as_slice());
            let holds = |id: &ObjectId| {
                trees.get(id).is_some_and(|tree| {
                    let mut at = spellings.unwrap_or_default().iter();
                    at.any(|p| files.contains(&(*tree, p.as_str().to_string())))
                })
            };
            let changed = ids.into_iter().filter(|id| {
                let parents = out.parents.get(id).map_or(&[][..], Vec::as_slice);
                changes_presence(id, parents, holds)
            });
            (key.clone(), changed.collect())
        })
        .collect();
    for (key, found) in changes {
        if let Some(past) = out.paths.get_mut(&key) {
            past.changes = found;
        }
    }
    Ok(out)
}

/// Those of the paths that no commit has a version of; none while the version counts are behind the last commit.
async fn never_written(
    conn: &mut PgConnection,
    repo: &RepoId,
    spellings: &BTreeMap<String, Vec<RepoPath>>,
) -> Result<HashSet<String>> {
    let paths: Vec<&str> = spellings.values().flatten().map(RepoPath::as_str).collect();
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT t.path FROM UNNEST($2::text[]) AS t(path)
         WHERE EXISTS (SELECT 1 FROM derived_filled f WHERE f.repo = $1 AND f.kind = 'path_versions'
                       AND f.at >= COALESCE((SELECT last FROM repo_commits WHERE repo = $1), 0))
           AND NOT EXISTS (SELECT 1 FROM path_versions v WHERE v.repo = $1 AND v.path = t.path)",
    )
    .bind(repo.as_str())
    .bind(paths)
    .fetch_all(conn)
    .await
    .map_err(db)?;
    Ok(found.into_iter().collect())
}

/// Those of the `(root tree, path)` in `wanted` that name a file, with a query for each level of folders.
async fn files_among(
    conn: &mut PgConnection,
    repo: &RepoId,
    wanted: Vec<(ObjectId, &str)>,
) -> Result<HashSet<(ObjectId, String)>> {
    let mut found = HashSet::new();
    let mut trees: HashMap<ObjectId, Vec<TreeEntry>> = HashMap::new();
    // What is left to look up: the root and path asked about, the tree to look in and the names below it.
    let mut left: Vec<(ObjectId, &str, ObjectId, &str)> = wanted
        .into_iter()
        .map(|(root, path)| (root, path, root, path))
        .collect();
    while !left.is_empty() {
        let missing: HashSet<String> = left
            .iter()
            .filter(|(_, _, at, _)| !trees.contains_key(at))
            .map(|(_, _, at, _)| at.to_hex())
            .collect();
        if !missing.is_empty() {
            let rows: Vec<(String, Vec<u8>)> =
                sqlx::query_as("SELECT id, body FROM trees WHERE repo = $1 AND id = ANY($2)")
                    .bind(repo.as_str())
                    .bind(missing.into_iter().collect::<Vec<_>>())
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(db)?;
            for (id, body) in rows {
                let id = object_id(&id, "tree")?;
                let entries = parse_tree(id.algorithm(), &body)
                    .map_err(|e| PynError::Storage(format!("tree {id}: {e}")))?;
                trees.insert(id, entries);
            }
        }
        let mut below = Vec::new();
        for (root, path, at, names) in left {
            let entries = trees
                .get(&at)
                .ok_or_else(|| PynError::Storage(format!("tree {at} is missing")))?;
            let (name, rest) = match names.split_once('/') {
                Some((name, rest)) => (name, Some(rest)),
                None => (names, None),
            };
            let entry = entries
                .iter()
                .find(|e| e.name.as_slice() == name.as_bytes());
            match (entry, rest) {
                (Some(e), Some(rest)) if e.mode.is_tree() => below.push((root, path, e.id, rest)),
                (Some(e), None) if !e.mode.is_tree() => {
                    found.insert((root, path.to_string()));
                }
                _ => {}
            }
        }
        left = below;
    }
    Ok(found)
}
