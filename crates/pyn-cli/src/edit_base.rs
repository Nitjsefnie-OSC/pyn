//! The revision an exclusive copy's changes build on, against the revision the commit below them has. Recording an
//! edit of an older revision on top of a newer one would replace the newer one unseen, and the server cannot tell: it
//! only sees a commit on its head. So commit and push refuse it until one side is kept.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use pyn_gitwork::Pathspec;
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::local_store::LocalStore;
use crate::localfile;
use crate::staging::Index;
use crate::workspace::Workspace;

/// An exclusive path whose copy builds on revision `base` while the commit below has `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Behind {
    pub path: String,
    pub base: u64,
    pub head: u64,
}

/// One line per path, saying what it builds on and what `below` has.
pub fn lines(behind: &[Behind], below: &str) -> String {
    behind
        .iter()
        .map(|b| {
            format!(
                "\n  {}: your changes are on revision {}, {below} has revision {}",
                b.path, b.base, b.head
            )
        })
        .collect()
}

/// The paths of `bases` that are exclusive in the server commit `at` and have a newer revision there than their base.
fn behind_at(
    backend: &dyn Backend,
    at: &str,
    bases: &BTreeMap<String, u64>,
) -> Result<Vec<Behind>> {
    if bases.is_empty() {
        return Ok(Vec::new());
    }
    let (_, snap) = backend.snapshot(Some(at))?;
    Ok(snap
        .into_iter()
        .filter(|e| e.mode == api::Mode::Exclusive)
        .filter_map(|e| {
            let base = *bases.get(&e.path)?;
            (base < e.revision).then_some(Behind {
                path: e.path,
                base,
                head: e.revision,
            })
        })
        .collect())
}

/// The server commit that work on `heads` lands on: the server's tip of `branch` once they have it, else the newest
/// server commit on the first-parent line of the first head. `None` when that cannot be told.
pub fn server_commit_under(
    store: &LocalStore,
    branch: &str,
    heads: &[ObjectId],
) -> Result<Option<ObjectId>> {
    let Some(published) = store.published(branch)? else {
        return Ok(None);
    };
    if store.reach(heads.to_vec())?.contains(&published) {
        return Ok(Some(published));
    }
    Ok(
        match store.outgoing_to(heads.first().copied(), Some(published)) {
            Ok(Some(out)) => out.base,
            Ok(None) => heads.first().copied(),
            Err(_) => None,
        },
    )
}

fn refuse(behind: &[Behind], below: &str) -> Result<()> {
    if behind.is_empty() {
        return Ok(());
    }
    bail!(
        "an exclusive file has changes made on an older revision than {below} has, so nothing was committed{}\n\
         hint: take the lock and keep one side first: `pyn lock --keep-mine <path>` keeps your changes as the next \
         revision, `pyn lock --take-theirs <path>` takes the newer one and sets yours aside as `<path>.mine`",
        lines(behind, below)
    )
}

/// What a commit takes in: the staged changes (with `all`, the changed tracked files too), or the named paths.
pub enum Taking<'a> {
    Staged { all: bool },
    Paths(&'a BTreeSet<String>),
}

/// Refuses, before anything is staged or written, a local-store commit that takes in an exclusive copy edited on an
/// older revision than the local branch has.
pub fn refuse_commit(backend: &dyn Backend, ws: &Workspace, taking: Taking<'_>) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let branch = crate::branch::name(Some(ws));
    let Some(tip) = store.tip(&branch)? else {
        return Ok(());
    };
    let state = ws.load_state()?;
    let index = Index::load(ws)?;
    let tree = store.tree_of(Some(tip))?;
    let files = store
        .repo()
        .flatten_work(tree.as_ref(), &Pathspec::default())?;
    let on_tip = |path: &str, known: &crate::workspace::FileState| {
        !known.legacy
            && files
                .get(path.as_bytes())
                .is_some_and(|e| e.id.to_hex() == known.hash)
    };
    let mut suspects = BTreeMap::new();
    let (tracked, named) = match taking {
        Taking::Staged { all } => (all, None),
        Taking::Paths(paths) => (true, Some(paths)),
    };
    let taken = |path: &String| named.is_none_or(|n| n.contains(path));
    for (path, staged) in index.entries.iter().filter(|(p, _)| taken(p)) {
        let known = state.get(path);
        if known.is_some_and(|k| k.mode != "exclusive") {
            continue;
        }
        let Some(base) = staged.base_revision.or(known.map(|k| k.revision)) else {
            continue;
        };
        if known.is_some_and(|k| k.revision == base && on_tip(path, k)) {
            continue;
        }
        suspects.insert(path.clone(), base);
    }
    if tracked {
        for (path, known) in state.iter().filter(|(p, _)| taken(p)) {
            if known.mode == "exclusive"
                && !index.entries.contains_key(path)
                && !on_tip(path, known)
            {
                suspects.insert(path.clone(), known.revision);
            }
        }
    }
    if suspects.is_empty() {
        return Ok(());
    }
    let Some(at) = server_commit_under(&store, &branch, &[tip])? else {
        return Ok(());
    };
    let mut behind = behind_at(backend, &at.to_hex(), &suspects)?;
    let mut kept = Vec::new();
    for b in behind.drain(..) {
        let staged = index.entries.contains_key(&b.path);
        if staged || changed(ws, &b.path, state.get(&b.path))? {
            kept.push(b);
        }
    }
    refuse(&kept, "the local branch")
}

/// Whether the copy at `path` is missing or differs from the revision it was recorded at.
fn changed(
    ws: &Workspace,
    path: &str,
    known: Option<&crate::workspace::FileState>,
) -> Result<bool> {
    let Some(known) = known else {
        return Ok(false);
    };
    let abs = ws.abs(path);
    if !ws.has(path) {
        return Ok(true);
    }
    let (mode, bytes) = localfile::read(&abs)?;
    Ok(known.changed(mode, &bytes))
}

/// Refuses to conclude a merge whose staged paths, other than the conflicts the person resolved, take in an exclusive
/// copy edited on an older revision than the server commit `at` the merge lands on.
pub fn refuse_merge(
    backend: &dyn Backend,
    ws: &Workspace,
    at: &str,
    resolved: impl Fn(&str) -> bool,
) -> Result<()> {
    let state = ws.load_state()?;
    let bases: BTreeMap<String, u64> = Index::load(ws)?
        .entries
        .into_iter()
        .filter(|(p, _)| !resolved(p))
        .filter(|(p, _)| state.get(p).is_none_or(|k| k.mode == "exclusive"))
        .filter_map(|(p, s)| {
            let base = s.base_revision.or(state.get(&p).map(|k| k.revision))?;
            Some((p, base))
        })
        .collect();
    refuse(&behind_at(backend, at, &bases)?, "the branch")
}

/// The exclusive paths among `paths` of local commits on the server commit `at` whose copy the workspace still records
/// at an older revision than `at` has: an edit of that older revision committed on the newer one.
pub fn behind_in_commits<'a>(
    backend: &dyn Backend,
    ws: &Workspace,
    at: &ObjectId,
    paths: impl IntoIterator<Item = &'a String>,
) -> Result<Vec<Behind>> {
    let state = ws.load_state()?;
    let bases: BTreeMap<String, u64> = paths
        .into_iter()
        .filter_map(|p| {
            let known = state.get(p).filter(|k| k.mode == "exclusive")?;
            Some((p.clone(), known.revision))
        })
        .collect();
    behind_at(backend, &at.to_hex(), &bases)
}
