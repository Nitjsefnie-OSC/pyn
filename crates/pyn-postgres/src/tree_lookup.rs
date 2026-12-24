//! What stored trees hold, read on a write's own connection.

use std::collections::HashMap;

use pyn_core::{ObjectId, PynError, RepoId, RepoPath, Result};
use pyn_object::{FileMode, TreeEntry};
use sqlx::PgConnection;

use crate::tree_index::Indexer;

/// The files the tree of `commit` holds at those of `paths` that are files there.
pub(crate) async fn files_in(
    conn: &mut PgConnection,
    repo: &RepoId,
    known: &mut Indexer,
    commit: &ObjectId,
    paths: impl IntoIterator<Item = &RepoPath>,
) -> Result<HashMap<RepoPath, (ObjectId, FileMode)>> {
    let root = known.tree_of(conn, repo, commit).await?;
    let mut out = HashMap::new();
    // The folders of one depth, each with the paths still to be found in it.
    let mut level: HashMap<ObjectId, Vec<(&RepoPath, &str)>> = HashMap::new();
    for path in paths {
        level.entry(root).or_default().push((path, path.as_str()));
    }
    while !level.is_empty() {
        let ids: Vec<ObjectId> = level.keys().copied().collect();
        let trees = known.folders(conn, repo, &ids).await?;
        if let Some(id) = ids.iter().find(|id| !trees.contains_key(id)) {
            return Err(PynError::HistoryCorrupt(format!("tree {id} is missing")));
        }
        let mut below: HashMap<ObjectId, Vec<(&RepoPath, &str)>> = HashMap::new();
        for (id, wanted) in level {
            let held: HashMap<&[u8], &TreeEntry> = trees
                .get(&id)
                .into_iter()
                .flat_map(|t| t.iter())
                .map(|e| (e.name.as_slice(), e))
                .collect();
            for (path, rest) in wanted {
                let (name, rest) = match rest.split_once('/') {
                    Some((name, rest)) => (name, Some(rest)),
                    None => (rest, None),
                };
                match (held.get(name.as_bytes()), rest) {
                    (Some(e), Some(rest)) if e.mode.is_tree() => {
                        below.entry(e.id).or_default().push((path, rest));
                    }
                    (Some(e), None) if !e.mode.is_tree() => {
                        out.insert(path.clone(), (e.id, e.mode));
                    }
                    _ => {}
                }
            }
        }
        level = below;
    }
    Ok(out)
}

/// How many more files the tree `new` holds than `old`, submodules left out; only differing folders are read.
/// `None` where one of those is not stored, which leaves the commit uncounted.
pub(crate) async fn file_delta(
    conn: &mut PgConnection,
    repo: &RepoId,
    known: &mut Indexer,
    old: Option<ObjectId>,
    new: ObjectId,
) -> Result<Option<i64>> {
    let mut delta = 0;
    let mut level = vec![(old, Some(new))];
    level.retain(|(a, b)| a != b);
    while !level.is_empty() {
        let ids: Vec<ObjectId> = level.iter().flat_map(|(a, b)| [*a, *b]).flatten().collect();
        let trees = known.folders(conn, repo, &ids).await?;
        if ids.iter().any(|id| !trees.contains_key(id)) {
            return Ok(None);
        }
        let mut below = Vec::new();
        for (a, b) in level {
            // By name, the folder and whether there is a file, on each side.
            let mut names: HashMap<&[u8], [(Option<ObjectId>, i64); 2]> = HashMap::new();
            for (side, id) in [a, b].into_iter().enumerate() {
                let entries: &[TreeEntry] = id
                    .and_then(|id| trees.get(&id))
                    .map_or(&[], |t| t.as_slice());
                for e in entries {
                    let Some(slot) = names.entry(&e.name).or_default().get_mut(side) else {
                        continue;
                    };
                    match e.mode {
                        FileMode::Tree => slot.0 = Some(e.id),
                        FileMode::Gitlink => {}
                        _ => slot.1 = 1,
                    }
                }
            }
            for [(dir_a, file_a), (dir_b, file_b)] in names.into_values() {
                delta += file_b - file_a;
                if dir_a != dir_b {
                    below.push((dir_a, dir_b));
                }
            }
        }
        level = below;
    }
    Ok(Some(delta))
}
