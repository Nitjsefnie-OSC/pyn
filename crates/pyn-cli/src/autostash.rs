//! The uncommitted changes a rebase puts aside with `--autostash`: a commit in the local store on top of the tip they
//! were made on, which the file `.pyn/local_only/state/autostash` names until they are back in the working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use pyn_gitwork::{Entry, Pathspec};
use pyn_object::{Commit, Kind, ObjectId, Signature};

use crate::backend::Backend;
use crate::local_commit::signature;
use crate::local_merge::{flat, materialize, write_trees};
use crate::local_store::{ALGORITHM, Files, LocalStore, file_mode, parse_id};
use crate::local_sync::{Judge, Rejected, Step, api_mode};
use crate::snapshot::short;
use crate::staging::{self, Index};
use crate::workspace::{Workspace, set_read_only};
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
            "you have {}\ncommit them, or pass --autostash to put them aside and back afterwards; nothing was changed",
            parts.join("\nand ")
        )
    }))
}

/// Whether to put changes aside: `--autostash` or `--no-autostash` when given, else the setting `rebase.autoStash`.
pub fn wanted(store: &LocalStore, on: bool, off: bool) -> Result<bool> {
    if on || off {
        return Ok(on);
    }
    let local = store.repo().git().git_dir().join("config");
    let config = crate::git_home::effective_config(Some(local))?;
    Ok(config.get_bool("rebase.autoStash")?.unwrap_or(false))
}

/// Set while this process has changes aside, whose rebase is running and not interrupted.
static RUNNING: AtomicBool = AtomicBool::new(false);

fn file(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only").join("state").join("autostash")
}

/// Whether changes are aside although no rebase is in progress.
pub fn waiting(ws: &Workspace) -> bool {
    file(ws).exists() && !merging::in_progress(ws)
}

/// Whether an earlier command left changes aside, which the next one could bury.
pub fn interrupted(ws: &Workspace) -> bool {
    waiting(ws) && !RUNNING.load(Ordering::Relaxed)
}

const STILL_ASIDE: &str = "your uncommitted changes are still put aside";

pub const WAITING: &str = "a rebase was interrupted and your uncommitted changes are still put aside; \
     `pyn rebase --abort` puts them back, `pyn rebase --quit` keeps them on a branch";

/// Puts the uncommitted changes of tracked files aside, recorded on disk before any file is touched.
pub fn put_aside(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    let Some(tip) = store.tip(&branch::name(Some(ws)))? else {
        return Ok(());
    };
    let found = changes(ws)?;
    let paths: BTreeSet<String> = found.unstaged.into_iter().chain(found.staged).collect();
    if paths.is_empty() {
        return Ok(());
    }
    let committed = flat(store, Some(tip))?;
    let mut edited = committed.clone();
    let index = Index::load(ws)?;
    for path in &paths {
        let abs = ws.abs(path);
        let staged = index.entries.get(path).filter(|s| !s.deleted);
        let (mode, bytes) = if localfile::exists(&abs) {
            localfile::read(&abs)?
        } else if let Some(staged) = staged.filter(|_| !committed.contains_key(path.as_bytes())) {
            // A new file that was staged and then deleted has its only copy there.
            let kept = staging::content_path(ws, &staged.hash);
            (staged.file_mode, std::fs::read(kept)?)
        } else {
            edited.remove(path.as_bytes());
            continue;
        };
        let entry = Entry {
            mode: file_mode(mode),
            id: store.repo().objects().write(Kind::Blob, &bytes)?,
        };
        edited.insert(path.clone().into_bytes(), entry);
    }
    let who = signature(backend, Some(ws)).unwrap_or_else(|_| nobody());
    record(ws, store, tip, &edited, who)?;
    RUNNING.store(true, Ordering::Relaxed);
    let cleared = materialize(
        store,
        backend,
        ws,
        (&edited, &committed),
        &BTreeMap::new(),
        (&paths, &BTreeSet::new()),
    )
    .and_then(|_| Index::default().save(ws));
    if let Err(e) = cleared {
        if untouched(ws, &paths, &edited) {
            std::fs::remove_file(file(ws))?;
            return Err(e);
        }
        return settle(Err(e), put_back(backend, ws, store));
    }
    eprintln!("Created autostash: {} file(s) put aside.", paths.len());
    Ok(())
}

/// Whether every one of `paths` still is on disk as `edited` has it.
fn untouched(ws: &Workspace, paths: &BTreeSet<String>, edited: &Files) -> bool {
    paths.iter().all(|path| {
        let known = edited.get(path.as_bytes()).copied();
        match localfile::exists(&ws.abs(path)) {
            true => replaceable(ws, path, [known, None, None]).unwrap_or(false),
            false => known.is_none(),
        }
    })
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

/// The author of changes put aside when the person is not known.
pub fn nobody() -> Signature {
    Signature {
        name: b"autostash".to_vec(),
        email: b"autostash@pyn.invalid".to_vec(),
        time: chrono::Utc::now().timestamp(),
        offset_minutes: 0,
    }
}

/// Writes the commit that holds `edited` on top of `tip` and the file that names it.
pub fn record(
    ws: &Workspace,
    store: &LocalStore,
    tip: ObjectId,
    edited: &Files,
    who: Signature,
) -> Result<()> {
    let commit = Commit {
        tree: write_trees(store, edited)?,
        parents: vec![tip],
        author: who.clone(),
        committer: who,
        extra_headers: Vec::new(),
        message: b"Changes put aside by a rebase\n".to_vec(),
    };
    let objects = store.repo().objects();
    let id = objects.write(Kind::Commit, &commit.encode(ALGORITHM)?)?;
    platform::write_whole(&file(ws), format!("{}\n", id.to_hex()).as_bytes())
        .context("recording the changes put aside; nothing was changed")
}

/// Whether changes put aside are recorded, with a rebase in progress or without.
pub fn exists(ws: &Workspace) -> bool {
    file(ws).exists()
}

fn recorded(ws: &Workspace) -> Result<Option<ObjectId>> {
    match std::fs::read_to_string(file(ws)) {
        Ok(text) => Ok(Some(parse_id(text.trim())?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", file(ws).display())),
    }
}

/// Puts the changes back over the branch's tip, merged with what the rebase changed. Where that conflicts the files
/// get markers and the changes stay on a branch as they were.
pub fn put_back(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    if !waiting(ws) {
        return Ok(());
    }
    apply(backend, ws, store).map_err(|e| {
        anyhow::anyhow!(
            "{e:#}\n{STILL_ASIDE}: `pyn rebase --abort` tries again to put them back, and `pyn rebase --quit` keeps \
             them on a branch"
        )
    })
}

fn apply(backend: &dyn Backend, ws: &Workspace, store: &LocalStore) -> Result<()> {
    let Some(id) = recorded(ws)? else {
        return Ok(());
    };
    let here = branch::name(Some(ws));
    let tip = store.tip(&here)?.context("the branch has no commit")?;
    let committed = flat(store, Some(tip))?;
    let mut judge = Judge::new(backend, store.published(&here)?.unwrap_or(tip));
    let base = store.repo().commit(&id)?.parents.first().copied();
    let (old, new) = (store.tree_of(base)?, store.tree_of(Some(id))?);

    let (mut to, mut working) = (committed.clone(), BTreeMap::new());
    let (mut added, mut deleted) = (Vec::new(), Vec::new());
    let (mut touched, mut conflicted, mut taken) = (BTreeSet::new(), Vec::new(), Vec::new());
    for c in store
        .repo()
        .diff_trees(old.as_ref(), new.as_ref(), &Pathspec::default())?
    {
        let path = String::from_utf8_lossy(&c.path).into_owned();
        let ours = committed.get(&c.path).copied();
        if !replaceable(ws, &path, [ours, c.old, c.new])? {
            taken.push(path);
            continue;
        }
        let step = store.join_path(
            backend,
            &mut judge,
            &c.path,
            (c.old, ours, c.new),
            true,
            ("HEAD", "autostash"),
        )?;
        let (entry, marked) = match step {
            Step::Take(entry) | Step::Kept(entry) => (entry, None),
            Step::Conflict(found) => {
                conflicted.push(path.clone());
                (c.new.or(ours), found.working)
            }
        };
        let Some(entry) = entry else {
            deleted.push(path);
            continue;
        };
        let bytes = match marked {
            Some(marked) => marked,
            None => store.blob(backend, &entry.id.to_hex())?,
        };
        if ours.is_some() {
            to.insert(c.path.clone(), entry);
            working.insert(c.path, bytes);
            touched.insert(path);
        } else {
            added.push((path, entry, bytes));
        }
    }
    if !taken.is_empty() {
        bail!(
            "these files were changed since the changes were put aside; commit them or move them away:\n\t{}",
            taken.join("\n\t")
        );
    }
    // A path the rebase put a file or a folder in the way of stays on the branch only.
    let gone: BTreeSet<&str> = deleted.iter().map(String::as_str).collect();
    added.retain(|(path, ..)| {
        let path = path.as_str();
        let free = ws.check_replacing([path], [path], &gone).is_ok();
        if !free {
            conflicted.push(path.to_string());
        }
        free
    });
    let kept = match conflicted.is_empty() {
        true => None,
        false => Some(keep_branch(store, &id)?),
    };
    materialize(
        store,
        backend,
        ws,
        (&committed, &to),
        &working,
        (&touched, &BTreeSet::new()),
    )?;
    for path in deleted {
        if let Ok(target) = ws.dest(&path)
            && localfile::exists(&target)
        {
            set_read_only(&target, false)?;
            std::fs::remove_file(&target)?;
        }
    }
    // A new file is staged again, as it was: nothing else says that it is tracked.
    for (path, entry, bytes) in added {
        let mode = api_mode(entry.mode)?;
        let target = ws.write_file(&path, &bytes)?;
        localfile::apply(&target, &path, mode)?;
        staging::stage_content(ws, &path, &bytes, mode)?;
    }
    std::fs::remove_file(file(ws))?;
    match kept {
        None => eprintln!("Applied autostash."),
        Some(name) => eprintln!(
            "Applying autostash resulted in conflicts: {}\n{}",
            conflicted.join(", "),
            how_to_get(&name)
        ),
    }
    Ok(())
}

/// Whether the file on disk is one of `known` or missing, so that writing over it loses nothing.
fn replaceable(ws: &Workspace, path: &str, known: [Option<Entry>; 3]) -> Result<bool> {
    let file = ws.abs(path);
    if !localfile::exists(&file) {
        return Ok(true);
    }
    let (mode, bytes) = localfile::read(&file)?;
    let id = pyn_object::hash_object(ALGORITHM, Kind::Blob, &bytes)?;
    Ok(known
        .into_iter()
        .flatten()
        .any(|e| e.id == id && !localfile::mode_differs(api_mode(e.mode).unwrap_or(mode), mode)))
}

/// Keeps the changes on a branch instead of putting them back, for `pyn rebase --quit`.
pub fn keep(ws: &Workspace, store: &LocalStore) -> Result<()> {
    if let Some(id) = recorded(ws)? {
        let name = keep_branch(store, &id)?;
        std::fs::remove_file(file(ws))?;
        eprintln!("{}", how_to_get(&name));
    }
    Ok(())
}

fn keep_branch(store: &LocalStore, id: &ObjectId) -> Result<String> {
    let name = format!("autostash-{}", short(&id.to_hex()));
    if store.tip(&name)?.is_none() {
        store.create_branch(&name, id, &id.to_hex())?;
    }
    Ok(name)
}

fn how_to_get(name: &str) -> String {
    format!(
        "Your uncommitted changes are safe on the branch '{name}': `pyn switch {name}` has the files as they were, \
         `pyn cherry-pick {name}` applies them as a commit and `pyn branch -D {name}` drops them."
    )
}
