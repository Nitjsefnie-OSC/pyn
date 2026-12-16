//! Paths left unmerged by a stash apply: kept apart from the merge state, as git's index stages are without `MERGE_HEAD`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::git_home::Exits;
use crate::workspace::Workspace;

type Paths = BTreeMap<String, String>;

fn file(ws: &Workspace) -> PathBuf {
    ws.dir
        .join("local_only")
        .join("state")
        .join("unmerged.toml")
}

/// The paths still unmerged, with why.
pub(crate) fn recorded(ws: &Workspace) -> Result<Paths> {
    match std::fs::read_to_string(file(ws)) {
        Ok(text) => toml::from_str(&text)
            .with_context(|| format!("{} is damaged; delete it", file(ws).display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Paths::new()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn record(ws: &Workspace, add: Paths) -> Result<()> {
    let mut paths = recorded(ws)?;
    paths.extend(add);
    let path = file(ws);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::platform::write_whole(&path, toml::to_string_pretty(&paths)?.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// Takes paths off the record once they are staged or removed.
pub(crate) fn resolve<'a>(ws: &Workspace, done: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut paths = recorded(ws)?;
    let before = paths.len();
    for path in done {
        paths.remove(path);
    }
    if paths.len() == before {
        return Ok(());
    }
    clear(ws)?;
    record(ws, paths)
}

pub(crate) fn clear(ws: &Workspace) -> Result<()> {
    match std::fs::remove_file(file(ws)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Stops a command that needs a resolved index while a path is unmerged, as git's "needs merge" (exit 1).
pub(crate) fn refuse(ws: &Workspace) -> Result<()> {
    let pending = recorded(ws)?;
    if pending.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = pending
        .keys()
        .map(|p| format!("{p}: needs merge"))
        .collect();
    Err(Exits(1, lines.join("\n")).into())
}

/// Stops a commit while a path is unmerged, as git's fatal (exit 128).
pub(crate) fn refuse_commit(ws: &Workspace) -> Result<()> {
    let open = recorded(ws)?;
    if open.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = open.keys().map(|p| format!("\t{p}")).collect();
    Err(Exits(
        128,
        format!(
            "committing is not possible because you have unmerged files:\n{}\n\
             fix them, then mark each resolved with `pyn add <path>` or `pyn rm <path>`, and commit",
            list.join("\n")
        ),
    )
    .into())
}
