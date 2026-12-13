//! An exclusive copy edited on an older revision than the head its lock was taken at. The lock keeps others from
//! publishing; commits and pushes of the path are refused until the person keeps one side.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::staging::Index;
use crate::workspace::Workspace;

/// The revision the local edit builds on and the head the lock was taken at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub base: u64,
    pub head: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Mine,
    Theirs,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    files: BTreeMap<String, Pending>,
}

fn file_path(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only/state/needs_resolve.toml")
}

fn load_all(ws: &Workspace) -> Result<BTreeMap<String, Pending>> {
    match std::fs::read_to_string(file_path(ws)) {
        Ok(text) => Ok(toml::from_str::<File>(&text)
            .with_context(|| {
                let file = file_path(ws);
                let file = file.display();
                format!("{file} is damaged; delete it and run `pyn lock` again on the exclusive files you edited")
            })?
            .files),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn save_all(ws: &Workspace, files: BTreeMap<String, Pending>) -> Result<()> {
    let path = file_path(ws);
    if files.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(path.parent().context("state folder")?)?;
    crate::platform::write_whole(&path, toml::to_string_pretty(&File { files })?.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// The marked paths whose copy is still recorded at the revision the edit builds on; an update or resolve that moved
/// the copy on drops the mark.
pub fn pending(ws: &Workspace) -> Result<BTreeMap<String, Pending>> {
    let state = ws.load_state()?;
    Ok(load_all(ws)?
        .into_iter()
        .filter(|(p, m)| state.get(p).is_some_and(|k| k.revision == m.base))
        .collect())
}

pub fn mark(ws: &Workspace, path: &str, pending: Pending) -> Result<()> {
    crate::workspace_lock::take_for_locked(ws)?;
    let mut all = self::pending(ws)?;
    all.insert(path.to_string(), pending);
    save_all(ws, all)
}

fn clear(ws: &Workspace, path: &str) -> Result<()> {
    let mut all = pending(ws)?;
    all.remove(path);
    save_all(ws, all)
}

/// What a marked path still needs, for the hints that name it.
pub fn how_to_resolve(path: &str) -> String {
    format!("`pyn lock --keep-mine {path}` or `pyn lock --take-theirs {path}`")
}

/// Refuses to commit a marked path, naming each one and the commands that resolve it.
pub fn refuse_commit<'a>(ws: &Workspace, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
    match lines(ws, paths)? {
        None => Ok(()),
        Some(lines) => bail!(
            "an exclusive file was edited on an older revision and needs one side kept before it is committed{lines}"
        ),
    }
}

/// One line per marked path among `paths`, saying what it builds on and how to resolve it; `None` when none is marked.
pub fn lines<'a>(
    ws: &Workspace,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<Option<String>> {
    let all = pending(ws)?;
    let lines: String = paths
        .into_iter()
        .filter_map(|p| all.get(p).map(|m| (p, m)))
        .map(|(p, m)| {
            format!(
                "\n  {p}: your changes are on revision {}, the server is at revision {}; run {}",
                m.base,
                m.head,
                how_to_resolve(p)
            )
        })
        .collect();
    Ok((!lines.is_empty()).then_some(lines))
}

/// Keep mine: the local copy becomes an edit of `head`, ready to commit as the next revision.
pub fn keep_mine(backend: &dyn Backend, ws: &Workspace, head: &api::Revision) -> Result<()> {
    crate::workspace_lock::take_for_locked(ws)?;
    let mut state = ws.load_state()?;
    let known = state
        .get_mut(&head.path)
        .with_context(|| format!("{} is not tracked in this workspace", head.path))?;
    known.revision = head.id;
    known.hash = head.content.clone();
    known.legacy = false;
    known.file_mode = head.file_mode;
    ws.save_state(&state)?;
    let mut index = Index::load(ws)?;
    if let Some(staged) = index.entries.get_mut(&head.path) {
        staged.base_revision = Some(head.id);
        index.save(ws)?;
    }
    clear(ws, &head.path)?;
    crate::local_store::refresh(backend, ws)
}

/// Where take theirs sets the local copy aside: `<path>.mine`, or `.pyn/local_only/<name>.mine` for a tracked file of
/// `.pyn/`, where any other name is reserved.
pub fn aside_name(path: &str) -> String {
    match path.strip_prefix(".pyn/") {
        Some(name) => format!(".pyn/local_only/{name}.mine"),
        None => format!("{path}.mine"),
    }
}

fn mine_path(ws: &Workspace, path: &str) -> Result<(String, PathBuf)> {
    let aside = aside_name(path);
    let at = match path.strip_prefix(".pyn/") {
        Some(name) => {
            let dir = ws.dir.join("local_only");
            std::fs::create_dir_all(&dir)?;
            dir.join(format!("{name}.mine"))
        }
        None => ws.dest(&aside)?,
    };
    Ok((aside, at))
}

/// Take theirs: moves the local copy aside (see [`aside_name`]), unstages the path and writes `head` in its place.
pub fn take_theirs(
    backend: &dyn Backend,
    ws: &Workspace,
    head: &api::Revision,
    lock: &api::Lock,
) -> Result<String> {
    crate::workspace_lock::take_for_locked(ws)?;
    let (aside, aside_at) = mine_path(ws, &head.path)?;
    if crate::localfile::exists(&aside_at) {
        bail!(
            "{aside} already exists; move it away, then run `pyn lock --take-theirs {}`",
            head.path
        );
    }
    let target = ws.dest(&head.path)?;
    if crate::localfile::exists(&target) {
        std::fs::rename(&target, &aside_at)
            .with_context(|| format!("moving {} to {aside}", head.path))?;
    }
    Index::forget(ws, std::slice::from_ref(&head.path))?;
    crate::sync::fast_forward(backend, ws, head, lock)?;
    clear(ws, &head.path)?;
    Ok(aside)
}

/// Asks which side to keep; `None` leaves the choice for later.
pub fn ask(
    path: &str,
    pending: Pending,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Option<Side>> {
    writeln!(
        out,
        "{path}: your changes are on revision {}, the server is at revision {}.\n  \
         m  keep mine as the next revision\n  \
         t  take theirs (revision {}) and keep mine as {}\n  \
         l  decide later (commit and push refuse the file until then)",
        pending.base,
        pending.head,
        pending.head,
        aside_name(path)
    )?;
    loop {
        write!(out, "keep which side? [m/t/l] ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "m" | "mine" => return Ok(Some(Side::Mine)),
            "t" | "theirs" => return Ok(Some(Side::Theirs)),
            "l" | "later" | "" => return Ok(None),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(text: &str) -> Option<Side> {
        let p = Pending { base: 1, head: 2 };
        ask("a.umap", p, &mut text.as_bytes(), &mut Vec::new()).unwrap()
    }

    #[test]
    fn the_prompt_reads_a_side_or_leaves_it_for_later() {
        assert_eq!(answer("m\n"), Some(Side::Mine));
        assert_eq!(answer("Theirs\n"), Some(Side::Theirs));
        assert_eq!(answer("x\nt\n"), Some(Side::Theirs));
        assert_eq!(answer("\n"), None);
        assert_eq!(answer("l\n"), None);
        assert_eq!(answer(""), None);
    }

    #[test]
    fn a_file_of_the_pyn_folder_is_set_aside_under_local_only() {
        assert_eq!(aside_name("Content/a.umap"), "Content/a.umap.mine");
        assert_eq!(aside_name(".pyn/pyn.toml"), ".pyn/local_only/pyn.toml.mine");
        assert_eq!(aside_name(".pyn/ignore"), ".pyn/local_only/ignore.mine");
    }

    #[test]
    fn a_mark_lasts_only_while_the_copy_is_at_the_revision_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let state = |revision| crate::workspace::FileState {
            revision,
            hash: String::new(),
            legacy: false,
            mode: "exclusive".into(),
            file_mode: api::FileMode::Regular,
        };
        ws.save_state(&BTreeMap::from([("a.umap".to_string(), state(1))]))
            .unwrap();
        mark(&ws, "a.umap", Pending { base: 1, head: 2 }).unwrap();
        assert!(lines(&ws, ["b.umap"]).unwrap().is_none());
        let err = refuse_commit(&ws, ["a.umap", "b.umap"])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("a.umap: your changes are on revision 1") && !err.contains("b.umap"),
            "{err}"
        );
        ws.save_state(&BTreeMap::from([("a.umap".to_string(), state(2))]))
            .unwrap();
        assert!(pending(&ws).unwrap().is_empty());
        clear(&ws, "a.umap").unwrap();
        assert!(!file_path(&ws).exists());
    }
}
