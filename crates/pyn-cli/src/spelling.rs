//! Tracked names on a disk that ignores case, where a path in another case or normalization is the same file.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use pyn_object::fold_key;

use crate::incoming::Seen;
use crate::staging::Index;
use crate::workspace::{FileState, Workspace};

/// The tracked names by the file they are on this disk; empty where every name is a file of its own.
#[derive(Default)]
pub(crate) struct Names(BTreeMap<String, BTreeSet<String>>);

impl Names {
    pub(crate) fn of(
        ws: &Workspace,
        state: &BTreeMap<String, FileState>,
        index: &Index,
    ) -> Result<Self> {
        let mut names = Self::default();
        if !ws.case_insensitive()? {
            return Ok(names);
        }
        let deleted = |path: &&String| index.entries.get(*path).is_some_and(|e| e.deleted);
        let tracked = state.keys().chain(index.entries.keys());
        for path in tracked.filter(|path| !deleted(path)) {
            let group = names.0.entry(fold_key(path)).or_default();
            group.insert(path.clone());
        }
        Ok(names)
    }

    /// The other tracked name that the file at `path` goes by, if it is not the file of `path` itself.
    pub(crate) fn other(&self, ws: &Workspace, path: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let group = self.0.get(&fold_key(path))?;
        let mut others = group.iter().map(String::as_str).filter(|n| *n != path);
        if !group.contains(path) {
            return others.next();
        }
        let first = others.next()?;
        let stored = spelled(ws, path)?;
        std::iter::once(first).chain(others).find(|n| *n == stored)
    }

    /// What is at `path`: nothing when the file there is that of another tracked name.
    pub(crate) fn seen(&self, ws: &Workspace, path: &str) -> Result<Seen> {
        match self.other(ws, path) {
            Some(_) => Ok(Seen::NOTHING),
            None => Seen::at(ws, path),
        }
    }

    /// Whether a file is at `path` that is not the one of another tracked name.
    pub(crate) fn has(&self, ws: &Workspace, path: &str) -> bool {
        ws.has(path) && self.other(ws, path).is_none()
    }

    /// Gives the folders of `written` the case they have there where only `removed` files had them in another, so that
    /// what stays in them moves along. A folder that cannot be renamed, as one in use on Windows, keeps its name.
    pub(crate) fn respell_folders<'a>(
        &self,
        ws: &Workspace,
        removed: &BTreeSet<&str>,
        written: impl IntoIterator<Item = &'a str>,
    ) {
        if self.0.is_empty() || removed.is_empty() {
            return;
        }
        let left: BTreeSet<&str> = removed.iter().flat_map(|p| folders(p)).collect();
        let tracked = self.0.values().flatten().map(String::as_str);
        let kept: BTreeSet<&str> = tracked
            .filter(|p| !removed.contains(p))
            .flat_map(folders)
            .collect();
        let left: BTreeMap<String, &str> = left
            .into_iter()
            .filter(|folder| !kept.contains(folder))
            .map(|folder| (fold_key(folder), folder))
            .collect();
        let wanted: BTreeSet<&str> = written.into_iter().flat_map(folders).collect();
        for folder in wanted {
            if left.get(&fold_key(folder)).is_some_and(|f| *f != folder) && !kept.contains(folder) {
                let _ = respell(ws, folder);
            }
        }
    }
}

/// The folders above `path`, the outermost first.
fn folders(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

/// `path` as the disk spells it, if it is there.
pub(crate) fn spelled(ws: &Workspace, path: &str) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for part in path.split('/') {
        out.push(stored_name(&ws.abs(&out.join("/")), part)?);
    }
    Some(out.join("/"))
}

/// The entry of `dir` that `name` opens on a disk that ignores case.
fn stored_name(dir: &std::path::Path, name: &str) -> Option<String> {
    let key = fold_key(name);
    let entries = std::fs::read_dir(dir).ok()?;
    let names = entries.filter_map(|e| e.ok()?.file_name().into_string().ok());
    let found: Vec<String> = names.filter(|n| fold_key(n) == key).collect();
    match found.iter().any(|n| n == name) {
        true => Some(name.to_string()),
        false => found.into_iter().next(),
    }
}

fn respell(ws: &Workspace, folder: &str) -> Result<()> {
    let wanted = ws.dest(folder)?;
    let (Some(dir), Some(name)) = (wanted.parent(), folder.rsplit('/').next()) else {
        return Ok(());
    };
    let Some(stored) = stored_name(dir, name).filter(|s| s != name) else {
        return Ok(());
    };
    let from = dir.join(&stored);
    if ![&from, &wanted]
        .iter()
        .all(|d| std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()))
    {
        return Ok(());
    }
    std::fs::rename(&from, &wanted)?;
    if stored_name(dir, name).as_deref() == Some(name) {
        return Ok(());
    }
    // Some disks take the two names for one and do nothing.
    let aside = dir.join(format!(".pyn-case-{}", std::process::id()));
    std::fs::rename(&from, &aside)?;
    if let Err(e) = std::fs::rename(&aside, &wanted) {
        std::fs::rename(&aside, &from)?;
        return Err(e.into());
    }
    Ok(())
}
