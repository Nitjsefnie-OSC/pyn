//! `branch`, `switch` and `checkout <branch>` in a workspace with the local store: branches are the store's own refs, as
//! in git, and a switch needs the server only for files whose blobs the store lacks.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use pyn_gitwork::Pathspec;
use pyn_object::ObjectId;
use pyn_proto as api;

use crate::backend::Backend;
use crate::branch::{self, BranchArgs, Step};
use crate::client::Api;
use crate::local_branches::{DETACHED, same_branch};
use crate::local_store::LocalStore;
use crate::local_sync::Rejected;
use crate::snapshot::short;
use crate::staging::Index;
use crate::sync::{self, mode_name};
use crate::workspace::{FileState, Workspace, set_read_only};
use crate::{local_sync, local_tags, localfile, merging};

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Local,
    Remote,
    All,
}

/// The commit a start point names: a branch, `origin/<branch>`, a tag, a hash, `HEAD` and steps back from them.
pub(crate) fn resolve(store: &LocalStore, ws: &Workspace, spec: &str) -> Result<ObjectId> {
    local_tags::resolve_target(store, &branch::name(Some(ws)), spec)
        .map_err(|_| anyhow::anyhow!("not a valid object name: '{spec}'"))
}

fn subject(store: &LocalStore, id: &ObjectId) -> Result<String> {
    let message = String::from_utf8_lossy(&store.repo().commit(id)?.message).into_owned();
    Ok(crate::commit_format::subject_and_body(&message).0)
}

pub(crate) fn branch_command(store: &LocalStore, ws: &Workspace, args: BranchArgs) -> Result<()> {
    let BranchArgs {
        names,
        delete,
        force_delete,
        rename,
        list,
        verbose,
        show_current,
        all,
        remotes,
        force_rename,
        copy,
        force_copy,
        force,
        set_upstream_to,
        unset_upstream,
        quiet: _,
        track: _,
    } = args;
    if copy || force_copy || force {
        crate::usage_error("`pyn branch` -c, -C and -f need a git repository");
    }
    if (all || remotes)
        && (delete
            || force_delete
            || rename
            || show_current
            || !names.is_empty()
            || set_upstream_to.is_some())
    {
        bail!("`pyn branch -a` and `-r` only list");
    }
    let here = branch::name(Some(ws));
    let names: Vec<String> = match delete || force_delete || rename || force_rename {
        true => names.into_iter().map(|n| before(store, n)).collect(),
        false => names,
    };
    if show_current {
        if here != DETACHED {
            println!("{here}");
        }
        return Ok(());
    }
    if set_upstream_to.is_some() || unset_upstream {
        return upstream(store, &here, &names, set_upstream_to.as_deref());
    }
    let rename = rename || force_rename;
    let modes = [delete || force_delete, rename, list].map(usize::from);
    if modes.iter().sum::<usize>() > 1 {
        bail!("choose one of --delete, --move and --list");
    }
    if delete || force_delete {
        if names.is_empty() {
            bail!("name the branches to delete");
        }
        return delete_branches(store, ws, &here, &names, force_delete);
    }
    if rename {
        let (old, new) = match names.as_slice() {
            [new] => (here.clone(), new.clone()),
            [old, new] => (old.clone(), new.clone()),
            _ => bail!("`pyn branch -m` takes `[<old>] <new>`"),
        };
        if old == DETACHED {
            bail!("cannot rename the detached HEAD; create a branch with `pyn switch -c <name>`");
        }
        if old == here && store.unborn(&here)? {
            return store.point_unborn(ws, &new);
        }
        let folds = ws.case_insensitive()?;
        store.check_name(&new)?;
        let holder = store.holder(&new, folds)?.filter(|r| *r != old);
        let mut replaced = None;
        if force_rename && let Some(holder) = holder {
            if same_branch(&holder, &here, folds) {
                bail!("cannot force-rename over the branch this workspace is on");
            }
            replaced = store.exact_tip(&holder)?;
        }
        let renamed = store.rename_branch((&old, &new), replaced, folds, |made| {
            if !same_branch(&old, &here, folds) {
                return Ok(());
            }
            branch::record(ws, made)
        });
        if let Some(lost) = replaced {
            store.note_unreached(&lost);
        }
        return renamed;
    }
    match names.as_slice() {
        [] => list_branches(store, &here, verbose > 0, scope(all, remotes)),
        _ if list => bail!("`pyn branch --list` takes no branch names"),
        [new] => create(store, ws, new, None),
        [new, start] => create(store, ws, new, Some(start)),
        _ => crate::usage_error("`pyn branch` takes `<name> [<start>]`"),
    }
}

fn scope(all: bool, remotes: bool) -> Scope {
    match (all, remotes) {
        (true, _) => Scope::All,
        (_, true) => Scope::Remote,
        _ => Scope::Local,
    }
}

fn list_branches(store: &LocalStore, here: &str, verbose: bool, scope: Scope) -> Result<()> {
    let mut rows: Vec<(char, String, ObjectId, Option<usize>)> = Vec::new();
    if scope != Scope::Remote {
        if let Some(tip) = store.tip(DETACHED)?.filter(|_| here == DETACHED) {
            rows.push((
                '*',
                format!("(HEAD detached at {})", short(&tip.to_hex())),
                tip,
                None,
            ));
        }
        for (name, tip) in store.heads()? {
            let ahead = match store.upstream(&name)? {
                Some(_) => Some(store.unpublished(&name)?.ahead),
                None => None,
            };
            let mark = if name == here { '*' } else { ' ' };
            rows.push((mark, name, tip, ahead));
        }
    }
    if scope != Scope::Local {
        let prefix = if scope == Scope::All {
            "remotes/origin"
        } else {
            "origin"
        };
        for (name, tip) in store.remote_heads()? {
            rows.push((' ', format!("{prefix}/{name}"), tip, None));
        }
    }
    let width = rows
        .iter()
        .map(|(_, n, _, _)| n.chars().count())
        .max()
        .unwrap_or(0);
    for (mark, shown, tip, ahead) in rows {
        if !verbose {
            println!("{mark} {shown}");
            continue;
        }
        let note = match ahead {
            Some(n) if n > 0 => format!(" (local, {n} not yet published)"),
            _ => String::new(),
        };
        println!(
            "{mark} {shown:<width$}  {}  {}{note}",
            short(&tip.to_hex()),
            subject(store, &tip)?
        );
    }
    Ok(())
}

fn create(store: &LocalStore, ws: &Workspace, new: &str, start: Option<&str>) -> Result<()> {
    let (at, tracks) = start_point(store, ws, start)?;
    let here = branch::name(Some(ws));
    let new = &store.create_branch(new, &at, start.unwrap_or(&here))?;
    if let Some(up) = tracks {
        store.set_upstream(new, Some(&up))?;
        eprintln!("branch '{new}' set up to track 'origin/{up}'.");
    }
    Ok(())
}

/// Where a new branch starts, and the remote branch it then follows when the start is a remote-tracking one.
fn start_point(
    store: &LocalStore,
    ws: &Workspace,
    start: Option<&str>,
) -> Result<(ObjectId, Option<String>)> {
    let here = branch::name(Some(ws));
    let Some(spec) = start else {
        let Some(tip) = store.tip(&here)? else {
            bail!("not a valid object name: '{here}'");
        };
        return Ok((tip, None));
    };
    let tracks = spec
        .strip_prefix("origin/")
        .filter(|n| {
            matches!(store.remote_tip(n), Ok(Some(_))) && store.tip(spec).ok().flatten().is_none()
        })
        .map(str::to_owned);
    Ok((resolve(store, ws, spec)?, tracks))
}

fn delete_branches(
    store: &LocalStore,
    ws: &Workspace,
    here: &str,
    names: &[String],
    force: bool,
) -> Result<()> {
    let folds = ws.case_insensitive()?;
    for n in names {
        if same_branch(n, here, folds) {
            bail!(
                "cannot delete branch '{n}': this workspace is on it; switch to another branch first"
            );
        }
        let Some(tip) = store.exact_tip(n)? else {
            bail!("branch '{n}' not found");
        };
        if !force && !merged(store, n, &tip, here)? {
            bail!(
                "the branch '{n}' is not fully merged.\n\
                 hint: If you are sure you want to delete it, run `pyn branch -D {n}`"
            );
        }
        store.delete_branch(n)?;
        println!("Deleted branch {n} (was {}).", short(&tip.to_hex()));
    }
    Ok(())
}

/// Whether `tip` is part of the upstream's history or of the branch the workspace is on, as git checks.
fn merged(store: &LocalStore, name: &str, tip: &ObjectId, here: &str) -> Result<bool> {
    for base in [store.published(name)?, store.tip(here)?]
        .into_iter()
        .flatten()
    {
        if store.ancestors(Some(base))?.contains(tip) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn upstream(store: &LocalStore, here: &str, names: &[String], to: Option<&str>) -> Result<()> {
    let name = match names {
        [] => here,
        [one] => one.as_str(),
        _ => bail!("too many arguments to set new upstream"),
    };
    if store.tip(name)?.is_none() {
        bail!("branch '{name}' does not exist");
    }
    match to {
        Some(up) => {
            let remote = up.strip_prefix("origin/").unwrap_or(up);
            if store.remote_tip(remote)?.is_none() {
                bail!("the requested upstream branch '{up}' does not exist");
            }
            store.set_upstream(name, Some(remote))?;
            println!("branch '{name}' set up to track 'origin/{remote}'.");
        }
        None => {
            if store.upstream(name)?.is_none() {
                bail!("branch '{name}' has no upstream information");
            }
            store.set_upstream(name, None)?;
        }
    }
    Ok(())
}

/// How a switch names its target.
pub(crate) enum Target {
    /// An existing local branch.
    Local(ObjectId),
    /// A remote-tracking branch that a new local branch will follow.
    Remote(ObjectId),
    /// A commit to leave HEAD on, with no branch.
    Detached(ObjectId),
}

/// The branch or commit that `@{-<n>}` says the workspace was on before; any other `name` as it is.
pub(crate) fn before(store: &LocalStore, name: String) -> String {
    let steps = name.strip_prefix("@{-").and_then(|n| n.strip_suffix('}'));
    let steps = steps.and_then(|n| n.parse().ok()).filter(|n| *n > 0);
    steps
        .and_then(|n| store.repo().previous_checkout(n).ok().flatten())
        .unwrap_or(name)
}

/// The local branch `name`, else the one remote-tracking branch of that name (fetched first if the store lacks it).
pub(crate) fn find_target(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    store: &LocalStore,
    name: &str,
) -> Result<Option<(String, Target)>> {
    if name == DETACHED {
        return Ok(None);
    }
    // A name no branch can have, such as `HEAD~1`, is a commit.
    if pyn_git::check_ref_name(&format!("refs/heads/{name}")).is_err() {
        return Ok(None);
    }
    let listed = match store.exact_tip(name)? {
        Some(_) => Some(name.to_string()),
        None => store.holder(name, ws.case_insensitive()?)?,
    };
    if let Some(listed) = listed {
        let tip = store.exact_tip(&listed)?;
        return Ok(tip.map(|tip| (listed, Target::Local(tip))));
    }
    if store.remote_matches(name)?.is_empty() && branch::find(api, name).ok().flatten().is_some() {
        let current = branch::name(Some(ws));
        store.fetch(backend, &[name.to_string()], &current)?;
    }
    let tip = store.remote_tip(name)?;
    Ok(tip.map(|tip| (name.to_string(), Target::Remote(tip))))
}

/// The newest commits in `known` that `tip` builds on: one, unless it joins lines of the server that are apart.
fn newest_known(
    store: &LocalStore,
    tip: &ObjectId,
    known: &HashSet<ObjectId>,
) -> Result<Vec<ObjectId>> {
    let (mut found, mut seen) = (Vec::new(), HashSet::new());
    let mut queue = vec![*tip];
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        match known.contains(&id) {
            true => found.push(id),
            false => queue.extend(store.repo().commit(&id)?.parents),
        }
    }
    if found.len() > 1 {
        let mut older = HashSet::new();
        for id in &found {
            older.extend(store.reach(store.repo().commit(id)?.parents)?);
        }
        found.retain(|id| !older.contains(id));
    }
    Ok(found)
}

/// The files of `tip` as snapshot entries: revisions and modes come from the server for what it knows. Unpublished
/// content has the revision it builds on, `0` for a file the server lacks, and the mode the policy file at `tip` gives it.
pub(crate) fn entries_at(
    backend: &dyn Backend,
    store: &LocalStore,
    tip: &ObjectId,
) -> Result<Vec<api::SnapshotEntry>> {
    entries_checked(backend, store, tip).map(|(entries, _)| entries)
}

/// As [`entries_at`], and whether a request to the server failed, which leaves its revisions out.
pub(crate) fn entries_checked(
    backend: &dyn Backend,
    store: &LocalStore,
    tip: &ObjectId,
) -> Result<(Vec<api::SnapshotEntry>, bool)> {
    // With no server there is nobody to ask, also when the store holds commits of one.
    let known = match store.standalone() {
        true => HashSet::new(),
        false => store.on_server()?,
    };
    let mut server: BTreeMap<String, api::SnapshotEntry> = BTreeMap::new();
    let bases = match known.is_empty() {
        true => Vec::new(),
        false => newest_known(store, tip, &known)?,
    };
    let mut failed = false;
    for base in bases {
        let listed = backend.snapshot(Some(&base.to_hex()));
        failed |= listed.is_err();
        for e in listed.map(|(_, entries)| entries).unwrap_or_default() {
            match server.get_mut(&e.path) {
                Some(other) if other.revision >= e.revision => {}
                Some(other) => *other = e,
                None => {
                    server.insert(e.path.clone(), e);
                }
            }
        }
    }
    let tree = store.tree_of(Some(*tip))?;
    let files = store.repo().flatten(tree.as_ref(), &Pathspec::default())?;
    crate::standalone::require_content(store, &files)?;
    let policy = match files.get(crate::policy::POLICY_PATH.as_bytes()) {
        // Exclusive rules are a server's to enforce.
        _ if store.standalone() => None,
        Some(e) => store
            .repo()
            .blob(&e.id)
            .ok()
            .and_then(|b| crate::policy::Policy::parse(&String::from_utf8_lossy(&b))),
        None => Some(crate::policy::Policy::none()),
    };
    let mut out = Vec::new();
    for (path, entry) in files {
        let path = String::from_utf8_lossy(&path).into_owned();
        let content = entry.id.to_hex();
        let known = server.get(&path);
        let (revision, mode) = match (known, &policy) {
            (Some(s), _) if s.content == content => (s.revision, s.mode),
            (_, Some(p)) => (known.map_or(0, |s| s.revision), p.mode_for(&path)),
            (Some(s), None) => (s.revision, s.mode),
            (None, None) => (0, api::Mode::Shared),
        };
        out.push(api::SnapshotEntry {
            path,
            mode,
            revision,
            content,
            file_mode: local_sync::api_mode(entry.mode)?,
        });
    }
    Ok((out, failed))
}

pub(crate) fn go(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    target: (&str, &Target),
    (force, created): (bool, bool),
) -> Result<()> {
    let (spec, found) = target;
    let name = match found {
        Target::Detached(_) => DETACHED,
        _ => spec,
    };
    merging::refuse_during_merge(ws, "switch")?;
    if matches!(found, Target::Detached(_))
        && let Some(taken) = store.holder(DETACHED, ws.case_insensitive()?)?
    {
        bail!(
            "branch '{taken}' takes the name that a detached HEAD needs on this disk; rename it with \
             `pyn branch -m {taken} <new-name>` first; nothing was changed"
        );
    }
    let already = branch::name(Some(ws)) == name && matches!(found, Target::Local(_));
    let (Target::Local(tip) | Target::Remote(tip) | Target::Detached(tip)) = found;
    let left = match branch::name(Some(ws)) == DETACHED {
        true => store.tip(DETACHED)?,
        false => None,
    };
    let snap = entries_at(backend, store, tip)?;
    let mut state = ws.load_state()?;
    let mut index = Index::load(ws)?;
    let (steps, conflicts) = branch::plan(ws, &state, &index, &snap)?;
    if !conflicts.is_empty() && !force {
        let mut message = String::from("local changes would be overwritten by the switch:\n");
        for (path, why) in &conflicts {
            message.push_str(&format!("\t{path} ({why})\n"));
        }
        message.push_str(
            "commit or stash them, put them back with `pyn checkout -- <path>`, or discard them with --force; nothing was changed",
        );
        bail!(message);
    }
    let mut listed = name.to_string();
    if let Target::Remote(_) = found {
        listed = store.create_branch(name, tip, &format!("refs/remotes/origin/{name}"))?;
        store.set_upstream(&listed, Some(name))?;
        eprintln!("branch '{listed}' set up to track 'origin/{name}'.");
    }
    let name = listed.as_str();
    let locks: Vec<api::Lock> = backend
        .pyn_server("switch")
        .and_then(|api| api.list_locks())
        .unwrap_or_default();
    let me = backend.whoami().unwrap_or_default();
    branch::carry_staged(&mut index, &steps);
    let applied = apply(backend, ws, &mut state, steps, &locks, &me);
    ws.save_state(&state)?;
    applied?;
    index.save(ws)?;
    let why = store.moving_to(spec)?;
    let detached = match found {
        Target::Detached(_) => store.set_detached(tip, &why),
        _ => Ok(()),
    };
    detached
        .and_then(|()| branch::set_current(ws, name))
        .with_context(|| {
            format!("the files are those of '{spec}' already, but HEAD is not on it; run the command again")
        })?;
    // The workspace is on the branch now, and any next command brings the store's HEAD there (`follow_workspace`).
    let pointed = store.point_head(name, &why);
    if let Err(e) = &pointed {
        eprintln!(
            "warning: the next command records this switch in the reflog: {}",
            crate::fatal_message(e)
        );
    }
    if let Some(old) = left {
        if !matches!(found, Target::Detached(_)) && pointed.is_ok() {
            let _ = store.clear_detached();
        }
        warn_left_behind(store, &old)?;
    }
    if let Target::Detached(_) = found {
        eprintln!(
            "HEAD is now at {} {}\nYou are in 'detached HEAD' state; commits made here belong to no branch. \
             Keep them with `pyn switch -c <new-branch>`.",
            short(&tip.to_hex()),
            subject(store, tip)?
        );
    } else if already {
        eprintln!("Already on '{name}'");
    } else if created || matches!(found, Target::Remote(_)) {
        eprintln!("Switched to a new branch '{name}'");
    } else {
        eprintln!("Switched to branch '{name}'");
    }
    Ok(())
}

/// Says so when nothing leads to the commits of the detached HEAD that was left.
fn warn_left_behind(store: &LocalStore, old: &ObjectId) -> Result<()> {
    let behind = store.unreached(old)?;
    if behind > 0 {
        eprintln!(
            "Warning: you are leaving {behind} commit(s) behind, not connected to any of your branches.\n\
             To keep them, create a branch: pyn branch <new-branch> {}",
            short(&old.to_hex())
        );
    }
    Ok(())
}

/// Brings the working tree and its records to the commit `tip`, keeping local changes the move does not touch; refuses,
/// changing nothing, when it would overwrite any.
pub(crate) fn bring_to(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    tip: &ObjectId,
) -> Result<()> {
    let snap = entries_at(backend, store, tip)?;
    let mut state = ws.load_state()?;
    let mut index = Index::load(ws)?;
    let (mut steps, conflicts) = branch::plan(ws, &state, &index, &snap)?;
    if !conflicts.is_empty() {
        let list: Vec<String> = conflicts
            .iter()
            .map(|(path, why)| format!("\t{path} ({why})"))
            .collect();
        return Err(Rejected(format!(
            "error: your local changes to the following files would be overwritten by merge:\n{}\n\
             commit or stash them, or put them back with `pyn checkout -- <path>`, before you merge; nothing was changed",
            list.join("\n")
        ))
        .into());
    }
    // Content the server has no revision of yet still builds on the revision the copy was at.
    for (path, step) in &mut steps {
        if let (Step::Adopt(w) | Step::Fetch(w), Some(known)) = (step, state.get(path))
            && w.revision == 0
        {
            w.revision = known.revision;
        }
    }
    let locks: Vec<api::Lock> = backend
        .pyn_server("merge")
        .and_then(|api| api.list_locks())
        .unwrap_or_default();
    let me = backend.whoami().unwrap_or_default();
    branch::carry_staged(&mut index, &steps);
    let applied = apply(backend, ws, &mut state, steps, &locks, &me);
    ws.save_state(&state)?;
    applied?;
    index.save(ws)
}

fn apply(
    backend: &dyn Backend,
    ws: &Workspace,
    state: &mut BTreeMap<String, FileState>,
    steps: BTreeMap<String, Step>,
    locks: &[api::Lock],
    me: &str,
) -> Result<()> {
    for (path, step) in branch::removals_first(steps) {
        match step {
            Step::Adopt(w) => {
                state.insert(path, branch::state_of(&w));
            }
            Step::Remove => {
                let target = ws.dest(&path)?;
                set_read_only(&target, false)?;
                let _ = std::fs::remove_file(&target);
                branch::remove_empty_parents(ws, &path);
                state.remove(&path);
            }
            Step::Fetch(w) => {
                let bytes = backend.blob(&w.content, None)?;
                let target = ws.dest_with_parents(&path)?;
                set_read_only(&target, false)?;
                ws.write_file(&path, &bytes)?;
                localfile::apply(&target, &path, w.file_mode)?;
                let entry = branch::file_entry(&w, locks);
                set_read_only(&target, sync::wants_read_only(ws, &entry, me))?;
                state.insert(
                    path,
                    FileState {
                        revision: w.revision,
                        hash: w.content.clone(),
                        legacy: false,
                        mode: mode_name(w.mode).to_string(),
                        file_mode: w.file_mode,
                    },
                );
            }
        }
    }
    Ok(())
}

/// `pyn switch --detach` and `pyn checkout <commit>`: HEAD moves to the commit `spec` names, on no branch.
pub(crate) fn detach(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    spec: &str,
    force: bool,
) -> Result<()> {
    let tip = resolve(store, ws, spec)?;
    go(
        backend,
        ws,
        store,
        (spec, &Target::Detached(tip)),
        (force, false),
    )
}

/// `pyn switch` and `pyn checkout <branch>`: `create` makes the branch first, at `start`.
pub(crate) fn create_and_go(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (new, start): (&str, Option<&str>),
    force: bool,
) -> Result<()> {
    merging::refuse_during_merge(ws, "switch")?;
    if start.is_none() && store.unborn(&branch::name(Some(ws)))? {
        store.point_unborn(ws, new)?;
        eprintln!("Switched to a new branch '{new}'");
        return Ok(());
    }
    let (at, tracks) = start_point(store, ws, start)?;
    if store.tip(new)?.is_some() {
        bail!("a branch named '{new}' already exists");
    }
    pyn_git::check_ref_name(&format!("refs/heads/{new}"))
        .map_err(|_| anyhow::anyhow!("'{new}' is not a valid branch name"))?;
    let snap = entries_at(backend, store, &at)?;
    let state = ws.load_state()?;
    let index = Index::load(ws)?;
    let (_, conflicts) = branch::plan(ws, &state, &index, &snap)?;
    if !conflicts.is_empty() && !force {
        bail!(
            "local changes would be overwritten by the switch; commit or stash them, or discard them with --force; nothing was changed"
        );
    }
    let new = &store.create_branch(new, &at, start.unwrap_or("HEAD"))?;
    if let Some(up) = tracks {
        store.set_upstream(new, Some(&up))?;
        eprintln!("branch '{new}' set up to track 'origin/{up}'.");
    }
    let tip = store
        .tip(new)?
        .with_context(|| format!("branch '{new}' has no commit"))?;
    go(
        backend,
        ws,
        store,
        (new, &Target::Local(tip)),
        (force, true),
    )?;
    Ok(())
}
