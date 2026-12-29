//! Submodule entries of a pyn server workspace (pyn#2926): their folders are made empty, as git's without
//! `--recurse-submodules`, and nothing in them is a file of the workspace.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::diff;
use crate::local_store::{LocalStore, parse_id};
use crate::packed;
use crate::route::route;
use crate::workspace::Workspace;

#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// The tree the paths were read from, so an unchanged one is not walked again.
    tree: Option<String>,
    paths: BTreeSet<String>,
}

fn file(ws: &Workspace) -> std::path::PathBuf {
    ws.state_path().with_file_name("links.toml")
}

fn load(ws: &Workspace) -> Record {
    std::fs::read_to_string(file(ws))
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// The paths of the workspace's submodules.
pub(crate) fn paths(ws: &Workspace) -> BTreeSet<String> {
    load(ws).paths
}

/// The submodule that holds `path`, if one does.
pub(crate) fn holding<'a>(links: &'a BTreeSet<String>, path: &str) -> Option<&'a str> {
    path.match_indices('/')
        .filter_map(|(at, _)| path.get(..at))
        .find_map(|folder| links.get(folder))
        .map(String::as_str)
}

fn add(tree: &mut diff::Tree, path: &str, id: Option<String>) {
    if let Some(id) = id {
        tree.insert(path.to_string(), diff::Blob::gitlink(id, false));
    }
}

/// The submodules of `commit` as the local store has them; `None` without a store that holds it.
fn stored(store: Option<&LocalStore>, commit: &str) -> Result<Option<diff::Tree>> {
    let Some(store) = store else {
        return Ok(None);
    };
    let id = parse_id(commit)?;
    if !store.has(&id)? {
        return Ok(None);
    }
    let mut tree = diff::Tree::new();
    for (path, id) in store.links(store.tree_of(Some(id))?)? {
        add(&mut tree, &path, Some(pyn_object::link_hex(&id)));
    }
    Ok(Some(tree))
}

/// Puts the submodules of `commit` into its tree of files.
pub(crate) fn add_to(
    store: Option<&LocalStore>,
    commit: &str,
    tree: &mut diff::Tree,
) -> Result<()> {
    tree.extend(stored(store, commit)?.unwrap_or_default());
    Ok(())
}

/// Puts the submodules into the trees before and after `commit` (against its `parent`th parent) and returns those it
/// changed. Without them in the store, the server says what the commit changed against its first parent.
pub(crate) fn add_to_commit(
    backend: &dyn Backend,
    store: Option<&LocalStore>,
    commit: &api::Commit,
    parent: usize,
    (old, new): (&mut diff::Tree, &mut diff::Tree),
) -> Result<Vec<String>> {
    let before = match commit.parents.get(parent) {
        Some(p) => stored(store, p)?,
        None => Some(diff::Tree::new()),
    };
    if let (Some(before), Some(after)) = (before, stored(store, &commit.id)?) {
        let hash = |t: &diff::Tree, p: &String| t.get(p).map(|b| b.hash.clone());
        let changed = before
            .keys()
            .chain(after.keys())
            .filter(|p| hash(&before, p) != hash(&after, p))
            .cloned()
            .collect::<BTreeSet<_>>();
        old.extend(before);
        new.extend(after);
        return Ok(changed.into_iter().collect());
    }
    if parent > 0 || !kept_by(backend) {
        return Ok(Vec::new());
    }
    let api = backend.pyn_server("show")?;
    let path = api.repo_route(route("/commits/{}/diff", &[&commit.id]))?;
    let found: api::CommitDiff = api.send(api.get(&path))?.json()?;
    Ok(found
        .submodules
        .into_iter()
        .map(|change| {
            add(old, &change.path, change.old);
            add(new, &change.path, change.new);
            change.path
        })
        .collect())
}

fn kept_by(backend: &dyn Backend) -> bool {
    backend
        .pyn_server("show")
        .ok()
        .and_then(packed::capabilities)
        .is_some_and(|c| c.submodules)
}

/// Makes the folders of `paths` and removes the empty ones of those that are gone.
fn place(ws: &Workspace, old: &BTreeSet<String>, paths: &BTreeSet<String>) -> Result<()> {
    for path in old.difference(paths) {
        let Ok(folder) = ws.dest(path) else { continue };
        let is_folder = std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir());
        if is_folder && std::fs::remove_dir(&folder).is_err() {
            eprintln!("warning: unable to rmdir '{path}': Directory not empty");
        }
    }
    for path in paths {
        // Whatever is there already stays; the name below it only makes the folders down to the submodule's own.
        if std::fs::symlink_metadata(ws.abs(path)).is_err() {
            ws.dest_with_parents(&format!("{path}/_"))?;
        }
    }
    Ok(())
}

fn save(ws: &Workspace, record: &Record) -> Result<()> {
    let path = file(ws);
    if record.paths.is_empty() && record.tree.is_none() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string(record)?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// Records `paths` for a workspace that has no local store yet.
pub(crate) fn record(ws: &Workspace, paths: &BTreeSet<String>) -> Result<()> {
    let old = load(ws).paths;
    place(ws, &old, paths)?;
    save(
        ws,
        &Record {
            tree: None,
            paths: paths.clone(),
        },
    )
}

/// Brings the folders and the record up to the commit the local store has checked out.
pub(crate) fn sync(ws: &Workspace) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let Some(tip) = store.tip(&crate::branch::name(Some(ws)))? else {
        return Ok(());
    };
    let tree = store.tree_of(Some(tip))?;
    let known = load(ws);
    let id = tree.map(|t| t.to_hex());
    if known.tree == id {
        return Ok(());
    }
    let paths: BTreeSet<String> = store.links(tree)?.into_keys().collect();
    place(ws, &known.paths, &paths)?;
    save(ws, &Record { tree: id, paths })
}
