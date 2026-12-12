//! The uncommitted changes a rebase, pull or merge puts aside with `--autostash`: a stash that is on no list, which the
//! file `.pyn/local_only/state/autostash` names until it is back in the working tree.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use pyn_object::ObjectId;

use crate::backend::Backend;
use crate::git_home::Exits;
use crate::local_merge::flat;
use crate::local_stash::{Choice, Stashes};
use crate::local_store::{Files, LocalStore, parse_id};
use crate::local_sync::Rejected;
use crate::staging::Index;
use crate::workspace::Workspace;
use crate::{branch, localfile, merging, platform};

/// The tracked paths that differ from the last commit.
#[derive(Default)]
struct Changes {
    unstaged: BTreeSet<String>,
    staged: BTreeSet<String>,
}

fn changes(ws: &Workspace) -> Result<Changes> {
    let index = Index::load(ws)?;
    let state = ws.load_state()?;
    let mut out = Changes::default();
    for path in state.keys().chain(index.entries.keys()) {
        let staged = index.entries.get(path);
        if staged.is_some_and(|s| s.deleted) {
            continue;
        }
        let file = ws.abs(path);
        let same = localfile::exists(&file) && {
            let (mode, bytes) = localfile::read(&file)?;
            match (staged, state.get(path)) {
                (Some(staged), _) => !staged.differs(mode, &bytes),
                (None, known) => known.is_some_and(|k| !k.changed(mode, &bytes)),
            }
        };
        if !same {
            out.unstaged.insert(path.clone());
        }
    }
    out.staged.extend(index.entries.into_keys());
    Ok(out)
}

/// The tracked files edited or deleted since they were staged or committed.
pub fn unstaged(ws: &Workspace) -> Result<BTreeSet<String>> {
    Ok(changes(ws)?.unstaged)
}

/// Why a rebase cannot start over the uncommitted changes, if there are any.
pub fn unclean(ws: &Workspace) -> Result<Option<String>> {
    let found = changes(ws)?;
    let list = |paths: &BTreeSet<String>| {
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        paths.join("\n\t")
    };
    let mut parts = Vec::new();
    if !found.unstaged.is_empty() {
        parts.push(format!("unstaged changes:\n\t{}", list(&found.unstaged)));
    }
    if !found.staged.is_empty() {
        parts.push(format!("staged changes:\n\t{}", list(&found.staged)));
    }
    Ok((!parts.is_empty()).then(|| {
        format!(
            "you have {}\ncommit or stash them, or pass --autostash to put them aside and back afterwards; nothing was changed",
            parts.join("\nand ")
        )
    }))
}

/// Whether to put changes aside: `--autostash` or `--no-autostash` when given, else the setting `key`.
pub fn wanted(store: &LocalStore, (on, off): (bool, bool), key: &str) -> Result<bool> {
    if on || off {
        return Ok(on);
    }
    let config = crate::git_home::effective_config(Some(store.config_file()))?;
    Ok(config.get_bool(key)?.unwrap_or(false))
}

fn file(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only").join("state").join("autostash")
}

/// Whether changes are aside and nothing is in progress that will put them back.
pub fn waiting(ws: &Workspace) -> bool {
    file(ws).exists() && !merging::in_progress(ws)
}

/// Set while this process has changes aside, whose command is running and not interrupted.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Whether an earlier command left changes aside, which the next one could bury.
pub fn interrupted(ws: &Workspace) -> bool {
    waiting(ws) && !RUNNING.load(Ordering::Relaxed)
}

const STILL_ASIDE: &str = "your uncommitted changes are still put aside";

pub const WAITING: &str = "a command was interrupted and your uncommitted changes are still put aside; \
     `pyn rebase --abort` puts them back, `pyn rebase --quit` keeps them in the stash";

/// Puts the uncommitted changes of tracked files aside as a stash, recorded on disk before any file is touched.
pub fn put_aside(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    if exists(ws) {
        bail!("{WAITING}");
    }
    let stashes = Stashes { backend, ws, store };
    if store.tip(&branch::name(Some(ws)))?.is_none() {
        return Ok(());
    }
    let Some(made) = stashes.make(None, Choice::default())? else {
        return Ok(());
    };
    remember(ws, &made.id)?;
    RUNNING.store(true, Ordering::Relaxed);
    if let Err(e) = stashes.take_out(&made) {
        if stashes.untouched(&made) {
            std::fs::remove_file(file(ws))?;
            return Err(e);
        }
        return settle(Err(e), put_back(backend, ws, store));
    }
    eprintln!("Created autostash: {} file(s) put aside.", made.count());
    Ok(())
}

/// The outcome of a command and of putting the changes back after it, with both errors when both failed.
pub fn settle(result: Result<()>, back: Result<()>) -> Result<()> {
    let (failed, back) = match (result, back) {
        (Err(failed), Err(back)) => (failed, back),
        (result, back) => return result.and(back),
    };
    if failed.to_string().contains(STILL_ASIDE) {
        return Err(failed);
    }
    let text = format!("{failed:#}\n{back:#}");
    Err(match failed.is::<Rejected>() {
        true => Rejected(text).into(),
        false => anyhow::anyhow!(text),
    })
}

fn remember(ws: &Workspace, id: &ObjectId) -> Result<()> {
    platform::write_whole(&file(ws), format!("{}\n", id.to_hex()).as_bytes())
        .context("recording the changes put aside; nothing was changed")
}

/// Records the files an older pyn put aside from `tip` as this one does.
pub fn adopt(ws: &Workspace, store: &LocalStore, tip: ObjectId, edited: &Files) -> Result<()> {
    remember(ws, &crate::local_stash::from_files(store, tip, edited)?)
}

/// Whether changes put aside are recorded, with a rebase in progress or without.
pub fn exists(ws: &Workspace) -> bool {
    file(ws).exists()
}

fn recorded(ws: &Workspace, store: &LocalStore) -> Result<Option<ObjectId>> {
    let id = match std::fs::read_to_string(file(ws)) {
        Ok(text) => parse_id(text.trim())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file(ws).display())),
    };
    // An older pyn recorded the files as a plain commit on the tip.
    Ok(Some(match store.repo().commit(&id)?.parents.as_slice() {
        [tip] => crate::local_stash::from_files(store, *tip, &flat(store, Some(id))?)?,
        _ => id,
    }))
}

/// Puts the changes back over the branch's tip, merged with what changed there. Where they do not apply they become an
/// ordinary entry on the list of stashes.
pub fn put_back(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    if !waiting(ws) {
        return Ok(());
    }
    apply(backend, ws, store).map_err(|e| {
        anyhow::anyhow!(
            "{e:#}\n{STILL_ASIDE}: `pyn rebase --abort` tries again to put them back, and `pyn rebase --quit` keeps \
             them in the stash"
        )
    })
}

fn apply(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    let Some(id) = recorded(ws, store)? else {
        return Ok(());
    };
    match (Stashes { backend, ws, store }).resume(&id) {
        Ok(()) => {
            std::fs::remove_file(file(ws))?;
            eprintln!("Applied autostash.");
            Ok(())
        }
        Err(why) if why.is::<Exits>() => {
            eprintln!("Applying autostash resulted in conflicts: {why:#}");
            keep(ws, store)
        }
        Err(why) => Err(why),
    }
}

/// Keeps the changes on the list of stashes instead of putting them back, as `pyn rebase --quit` does.
pub fn keep(ws: &Workspace, store: &LocalStore) -> Result<()> {
    if let Some(id) = recorded(ws, store)? {
        crate::local_stash::store_entry(store, &id, "autostash")?;
        std::fs::remove_file(file(ws))?;
        eprintln!(
            "Your uncommitted changes are safe in the stash: `pyn stash pop` puts them back, `pyn stash drop` drops them."
        );
    }
    Ok(())
}
