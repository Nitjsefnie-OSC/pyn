//! Local commits for a workspace that has no store yet: `pyn migrate`, and the adoption before a command that records
//! or publishes (decisions #300, #2213).

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::backend::Backend;
use crate::staging::Index;
use crate::workspace::{FileState, Settings, Workspace};
use crate::{local_store, localfile, merging, sync, userconfig};

/// Whether the user turned local commits off, in the workspace or else for all of theirs: the only case in which a
/// commit publishes from a workspace.
pub fn opted_out(ws: &Workspace) -> bool {
    let setting = ws.settings().local_store.or_else(|| {
        let path = userconfig::path().ok()?;
        Settings::load(&path).ok()?.local_store
    });
    setting.as_deref() == Some("false")
}

/// Turns local commits on for a workspace that has no store and did not opt out, so that nothing publishes on its own.
pub fn adopt(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    if opted_out(ws) || local_store::LocalStore::open(ws).is_some() || merging::in_progress(ws) {
        return Ok(());
    }
    backend.pyn_server("commit")?.require_local_commits()?;
    crate::workspace_lock::take(ws)?;
    // A file the server has and this folder already holds unchanged, as `pyn init` leaves the policy, counts as held.
    let mut state = ws.load_state()?;
    let (_, server) = backend.snapshot(None)?;
    let mut behind = state
        .keys()
        .filter(|p| !server.iter().any(|e| &e.path == *p))
        .count();
    for e in &server {
        if let Some(known) = state.get(&e.path) {
            let same = sync::holds(known, e.mode, e.revision, Some(&e.content), e.file_mode);
            behind += usize::from(!same);
        } else if localfile::read(&ws.abs(&e.path))
            .is_ok_and(|(_, bytes)| crate::workspace::hash_of(&bytes) == e.content)
        {
            state.insert(
                e.path.clone(),
                FileState {
                    revision: e.revision,
                    hash: e.content.clone(),
                    legacy: false,
                    mode: sync::mode_name(e.mode).to_string(),
                    file_mode: e.file_mode,
                    base: None,
                    exclusive_hash: None,
                },
            );
        } else {
            behind += 1;
        }
    }
    if behind > 0 {
        bail!(
            "this workspace has no local commits yet and is not up to date with the server ({behind} path(s) \
             differ); run `pyn update`, then run the command again"
        );
    }
    ws.save_state(&state)?;
    enable(backend, ws)?;
    eprintln!(
        "note: this workspace now keeps local commits; `pyn push` publishes them (`pyn config set local_store false` \
         opts out)"
    );
    Ok(())
}

/// Sets `local_store` and builds the store, putting the setting back if that fails.
fn enable(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    let mut settings = ws.raw_settings();
    let before = settings.clone();
    settings.local_store = Some("true".into());
    settings.save(&ws.config_path())?;
    if let Err(e) = local_store::refresh(backend, ws) {
        before.save(&ws.config_path())?;
        return Err(e.context("keeping local commits failed; the workspace is unchanged"));
    }
    Ok(())
}

/// What would be lost or left inconsistent by switching on local commits, as one line per problem.
fn blockers(backend: &dyn Backend, ws: &Workspace) -> Result<Vec<String>> {
    let mut found = Vec::new();
    if merging::in_progress(ws) {
        found.push("a merge is in progress; conclude it or run `pyn merge --abort`".to_string());
    }
    let staged = Index::load(ws)?.entries.len();
    if staged > 0 {
        found.push(format!(
            "{staged} staged change(s); commit them or unstage them with `pyn restore --staged`"
        ));
    }
    let state = ws.load_state()?;
    let changed: Vec<&String> = state
        .iter()
        .filter(|(path, known)| match localfile::read(&ws.abs(path)) {
            Ok((mode, bytes)) => known.changed(mode, &bytes),
            Err(_) => true,
        })
        .map(|(path, _)| path)
        .collect();
    if let Some(first) = changed.first() {
        found.push(format!(
            "{} file(s) changed in the working tree (first: {first}); commit them or restore them",
            changed.len(),
        ));
    }
    let server: BTreeMap<String, pyn_proto::FileEntry> = sync::entries_at(backend, None)?
        .into_iter()
        .filter(sync::live)
        .map(|e| (e.path.clone(), e))
        .collect();
    let behind = server
        .iter()
        .filter(|(p, e)| {
            state.get(*p).is_none_or(|k| {
                !sync::holds(k, e.mode, e.revision, e.content.as_deref(), e.file_mode)
            })
        })
        .count()
        + state.keys().filter(|p| !server.contains_key(*p)).count();
    if behind > 0 {
        found.push(format!(
            "the workspace is not up to date with the server ({behind} path(s) differ); run `pyn update`"
        ));
    }
    Ok(found)
}

pub fn run(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    let api = backend.pyn_server("migrate")?;
    if ws.settings().local_store_on() && local_store::LocalStore::open(ws).is_some() {
        println!("This workspace already keeps local commits; nothing to migrate.");
        return Ok(());
    }
    api.require_local_commits()?;
    let problems = blockers(backend, ws)?;
    if !problems.is_empty() {
        bail!(
            "cannot migrate yet:\n  - {}\nnothing was changed",
            problems.join("\n  - ")
        );
    }
    enable(backend, ws)?;
    println!(
        "Migrated: `pyn commit` now records local commits and `pyn push` publishes them; `pyn fetch` and `pyn pull` bring server commits."
    );
    Ok(())
}
