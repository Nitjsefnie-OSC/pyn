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
use crate::git_home::Exits;
use crate::incoming::Seen;
use crate::local_branches::{DETACHED, HEADS, same_branch};
use crate::local_store::{LocalStore, file_mode, parse_id};
use crate::local_sync::{Declined, Rejected};
use crate::snapshot::short;
use crate::staging::Index;
use crate::sync;
use crate::taken::{self, Fate, Taken};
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

pub(crate) fn subject(store: &LocalStore, id: &ObjectId) -> Result<String> {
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
    if remotes && !all && (delete || force_delete) && !names.is_empty() {
        for n in &names {
            if store.remote_tip(n)?.is_none() {
                return Err(Declined(format!("remote-tracking branch '{n}' not found")).into());
            }
        }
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
        let mut folds = ws.case_insensitive()?;
        // A name that is there but not under this spelling means the disk changed since it was probed.
        if !folds
            && store.exact_tip(&new)?.is_none()
            && store
                .repo()
                .refs()
                .resolve(&format!("{HEADS}{new}"))?
                .is_some()
        {
            folds = ws.probe_case_insensitive()?;
        }
        store.check_name(&new)?;
        let others = crate::work_trees::lock_for_rename(ws, &old)?;
        let tip = store.exact_tip(&old)?;
        let holder = store.holder(&new, folds)?.filter(|r| *r != old);
        let mut replaced = None;
        if force_rename && let Some(holder) = holder {
            if same_branch(&holder, &here, folds) {
                bail!("cannot force-rename over the branch this workspace is on");
            }
            crate::work_trees::refuse_if_used(ws, &holder, "cannot force update the branch")?;
            replaced = store.exact_tip(&holder)?;
        }
        let unused = || {
            others.still_all(ws, &old)?;
            match replaced {
                Some(_) => {
                    crate::work_trees::refuse_if_used(ws, &new, "cannot force update the branch")
                }
                None => Ok(()),
            }
        };
        let follow = |made: &str| {
            if same_branch(&old, &here, folds) {
                branch::record(ws, made)?;
            }
            match tip {
                Some(at) => others.follow(made, &at),
                None => Ok(()),
            }
        };
        let renamed = store.rename_branch((&old, &new), replaced, folds, (unused, follow));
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
        let here_listed = store.listed_as(here)?;
        for (name, tip) in store.heads()? {
            let ahead = match store.upstream(&name)? {
                Some(_) => Some(store.unpublished(&name)?.ahead),
                None => None,
            };
            let mark = if name == here_listed { '*' } else { ' ' };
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
    let palette = crate::branch_color::Palette::resolve();
    for (mark, shown, tip, ahead) in rows {
        let paint = |pad: usize| -> String {
            use crate::branch_color::Kind;
            let kind = if mark == '*' {
                Kind::Current
            } else if shown.starts_with("origin/") || shown.starts_with("remotes/origin/") {
                Kind::Remote
            } else {
                Kind::Local
            };
            match &palette {
                Some(p) => p.name(kind, &shown, pad),
                None => format!("{shown:<pad$}"),
            }
        };
        if !verbose {
            println!("{mark} {}", paint(0));
            continue;
        }
        let note = match ahead {
            Some(n) if n > 0 => format!(" (local, {n} not yet published)"),
            _ => String::new(),
        };
        println!(
            "{mark} {}  {}  {}{note}",
            paint(width),
            short(&tip.to_hex()),
            subject(store, &tip)?
        );
    }
    Ok(())
}

fn create(store: &LocalStore, ws: &Workspace, new: &str, start: Option<&str>) -> Result<()> {
    let (at, tracks) = start_point(store, ws, start)?;
    let here = branch::name(Some(ws));
    create_at(store, new, &at, start.unwrap_or(&here), tracks).map(drop)
}

/// Creates the branch `new` at `at`, following the server branch `tracks` if there is one, and returns its name.
fn create_at(
    store: &LocalStore,
    new: &str,
    at: &ObjectId,
    start: &str,
    tracks: Option<String>,
) -> Result<String> {
    let Some(up) = tracks else {
        return store.create_branch(new, at, start);
    };
    let new = store.create_following(new, at, start, &up)?;
    eprintln!("branch '{new}' set up to track 'origin/{up}'.");
    Ok(new)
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
    branch::each_declined(names, |n| {
        if same_branch(n, here, folds) {
            return Err(Declined(format!(
                    "cannot delete branch '{n}': this workspace is on it; switch to another branch first"
                ))
                .into());
        }
        let Some(tip) = store.exact_tip(n)? else {
            return Err(Declined(format!("branch '{n}' not found")).into());
        };
        let free = || {
            crate::work_trees::refuse_if_used(ws, n, "cannot delete branch")
                .map_err(|e| anyhow::Error::from(Declined(e.to_string())))
        };
        free()?;
        if !force && !merged(store, n, &tip, here)? {
            return Err(Declined(format!(
                "the branch '{n}' is not fully merged.\n\
                     hint: If you are sure you want to delete it, run `pyn branch -D {n}`"
            ))
            .into());
        }
        {
            // No work tree goes on the branch between the look and the removal.
            let _lock = store.rename_lock().ok();
            free()?;
            store.delete_branch(n, &tip)?;
        }
        println!("Deleted branch {n} (was {}).", short(&tip.to_hex()));
        Ok(())
    })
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
pub(crate) fn newest_known(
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
    let mut server: BTreeMap<String, Vec<api::SnapshotEntry>> = BTreeMap::new();
    let bases = match known.is_empty() {
        true => Vec::new(),
        false => newest_known(store, tip, &known)?,
    };
    let mut failed = false;
    for base in bases {
        let listed = backend.snapshot(Some(&base.to_hex()));
        failed |= listed.is_err();
        for e in listed.map(|(_, entries)| entries).unwrap_or_default() {
            server.entry(e.path.clone()).or_default().push(e);
        }
    }
    let tree = store.tree_of(Some(*tip))?;
    let files = store
        .repo()
        .flatten_work(tree.as_ref(), &Pathspec::default())?;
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
    let mut made_on = crate::edit_base::MadeOn::new(store);
    let mut out = Vec::new();
    for (path, entry) in files {
        let path = String::from_utf8_lossy(&path).into_owned();
        let content = entry.id.to_hex();
        // Of several lines of the server the one that has this content counts.
        let known = (server.get(&path).into_iter().flatten())
            .max_by_key(|e| (e.content == content, e.revision));
        let (revision, mode) = match (known, &policy) {
            (Some(s), _) if s.content == content => (s.revision, s.mode),
            (_, Some(p)) => (known.map_or(Some(0), |s| s.revision), p.mode_for(&path)),
            (Some(s), None) => (s.revision, s.mode),
            (None, None) => (Some(0), api::Mode::Shared),
        };
        let edited = known.is_none_or(|s| s.content != content);
        let revision = match edited && !store.standalone() {
            true => {
                let made = made_on.of(*tip, &path, &content)?;
                match mode {
                    api::Mode::Exclusive => made.or(revision),
                    // Where the policy at `tip` is older than the server's, a lock may have brought in the revision it was
                    // made on. A new file has none.
                    api::Mode::Shared => made.filter(|r| *r > 0).max(revision),
                }
            }
            false => revision,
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
    if !already && !matches!(found, Target::Remote(_)) {
        crate::work_trees::refuse_switch(ws, name)?;
    }
    let (Target::Local(tip) | Target::Remote(tip) | Target::Detached(tip)) = found;
    let here = store.tip(&branch::name(Some(ws)))?;
    let left = match branch::name(Some(ws)) == DETACHED {
        true => store.tip(DETACHED)?,
        false => None,
    };
    let snap = entries_at(backend, store, tip)?;
    let mut state = ws.load_state()?;
    let mut index = Index::load(ws)?;
    let fates = match force {
        true => BTreeMap::new(),
        false => fates(backend, ws, store, (&state, &index), (here, tip, &snap))?,
    };
    let (steps, conflicts) = branch::plan(ws, &state, &index, &snap, &fates)?;
    if !conflicts.is_empty() && !force {
        let mut message = String::from("local changes would be overwritten by the switch:\n");
        for (path, why) in &conflicts {
            message.push_str(&format!("\t{path} ({why})\n"));
        }
        message.push_str(
            "commit or stash them, put them back with `pyn checkout -- <path>`, or discard them with --force; nothing was changed",
        );
        message.push_str(&newer_hint((ws, store), here, &conflicts)?);
        return Err(Declined(message).into());
    }
    bring_content(backend, store, &steps)?;
    let mut listed = name.to_string();
    if let Target::Remote(_) = found {
        let start = format!("refs/remotes/origin/{name}");
        listed = store.create_following(name, tip, &start, name)?;
        eprintln!("branch '{listed}' set up to track 'origin/{name}'.");
    }
    let name = listed.as_str();
    let locks: Vec<api::Lock> = backend
        .pyn_server("switch")
        .and_then(|api| api.list_locks())
        .unwrap_or_default();
    let me = backend.whoami().unwrap_or_default();
    branch::carry_staged(&mut index, &steps);
    branch::respell_folders(ws, (&state, &index), &steps)?;
    let failed = branch::apply_all(ws, &mut state, steps, &mut |path, w| {
        place(backend, ws, (path, w), (&locks, &me))
    });
    // `HEAD` goes first: should it fail to, the old records show the files as changes to the branch that was left.
    let (why, lost) = settle(ws, store, (spec, name, already), found).with_context(|| {
        let detach = match found {
            Target::Detached(_) => "--detach ",
            _ => "",
        };
        format!(
            "the files are those of '{spec}' already, but HEAD is not on it, so they show as changes; \
             `pyn switch --force {detach}{spec}` ends the switch"
        )
    })?;
    ws.save_state(&state)?;
    index.save(ws)?;
    let detached = lost.is_some() || matches!(found, Target::Detached(_));
    // The workspace is on the branch now, and any next command brings the store's HEAD there (`follow_workspace`).
    let pointed = store.point_head(if detached { DETACHED } else { name }, &why);
    if let Err(e) = &pointed {
        eprintln!(
            "warning: the next command records this switch in the reflog: {}",
            crate::fatal_message(e)
        );
    }
    if let Some(old) = left {
        if !detached && pointed.is_ok() {
            let _ = store.clear_detached();
        }
        warn_left_behind(store, &old)?;
    }
    if detached {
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
    let problems: Vec<String> = lost.into_iter().chain(unwritten(&failed)).collect();
    match problems.is_empty() {
        true => Ok(()),
        false => Err(Exits(1, problems.join("\n")).into()),
    }
}

/// Puts the workspace on the branch or commit whose files it has now: on the bare commit when another work tree took,
/// moved or removed the branch meanwhile. Returns the reflog message, and why the workspace is not on the branch.
fn settle(
    ws: &Workspace,
    store: &LocalStore,
    (spec, name, already): (&str, &str, bool),
    found: &Target,
) -> Result<(String, Option<String>)> {
    let (Target::Local(tip) | Target::Remote(tip) | Target::Detached(tip)) = found;
    // Whoever renames or deletes a branch, or starts a tree on it, looks under this lock too.
    let _lock = store.rename_lock().ok();
    let lost = match found {
        Target::Detached(_) => None,
        _ if already => None,
        _ => lost_branch(ws, store, name, tip)?,
    };
    if lost.is_none() && !matches!(found, Target::Detached(_)) {
        let why = store.moving_to(spec)?;
        branch::set_current(ws, name)?;
        return Ok((why, None));
    }
    if let Some(taken) = store.holder(DETACHED, ws.case_insensitive()?)? {
        bail!("branch '{taken}' takes the name that a detached HEAD needs on this disk");
    }
    let why = match lost {
        Some(_) => store.moving_to(&tip.to_hex())?,
        None => store.moving_to(spec)?,
    };
    store.set_detached(tip, &why)?;
    branch::set_current(ws, DETACHED)?;
    Ok((why, lost))
}

/// Why the workspace cannot be on the branch `name` at `tip` any more, and how to get on a branch.
fn lost_branch(
    ws: &Workspace,
    store: &LocalStore,
    name: &str,
    tip: &ObjectId,
) -> Result<Option<String>> {
    const KEEP: &str = "`pyn switch -c <new-branch>` makes a branch here";
    let (what, hint) = if let Some(at) = crate::work_trees::holder(ws, name) {
        let what = format!("is in use by the work tree at '{}' now", at.display());
        (what, KEEP.to_string())
    } else {
        match store.exact_tip(name)? {
            Some(now) if now == *tip => return Ok(None),
            Some(now) => (
                format!("moved to {} meanwhile", short(&now.to_hex())),
                format!("`pyn switch {name}` goes to it, {KEEP}"),
            ),
            None => (
                "is gone: it was renamed or deleted meanwhile".to_string(),
                format!("{KEEP}, `pyn switch <branch>` goes to another (see `pyn branch`)"),
            ),
        }
    };
    Ok(Some(format!(
        "the branch '{name}' {what}, so HEAD is detached at the commit the files are from\nhint: {hint}"
    )))
}

/// The message for files that could not be written, if there are any.
pub(crate) fn unwritten(failed: &[(String, anyhow::Error)]) -> Option<String> {
    const SHOWN: usize = 20;
    if failed.is_empty() {
        return None;
    }
    let mut message = format!(
        "{} file(s) could not be written and show as changes; `pyn checkout -- <path>` puts them in place:",
        failed.len()
    );
    for (path, why) in failed.iter().take(SHOWN) {
        message.push_str(&format!("\n\t{path}: {why:#}"));
    }
    if failed.len() > SHOWN {
        message.push_str(&format!("\n\tand {} more", failed.len() - SHOWN));
    }
    Some(message)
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

/// What becomes, on the way from the commit `from` to `tip`, of the files whose record is not what `from` has: an
/// edited one stays where both have the same file, as in git, and an exclusive one that is newer than `from` also where
/// `tip` has an older version.
fn fates(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (state, index): (&BTreeMap<String, FileState>, &Index),
    (from, tip, snap): (Option<ObjectId>, &ObjectId, &[api::SnapshotEntry]),
) -> Result<BTreeMap<String, Fate>> {
    let mut out = BTreeMap::new();
    let Some(from) = from.filter(|_| !store.standalone()) else {
        return Ok(out);
    };
    let own = crate::local_merge::flat(store, Some(from))?;
    let there: BTreeMap<&str, &api::SnapshotEntry> =
        snap.iter().map(|e| (e.path.as_str(), e)).collect();
    let taken = Taken::find((backend, ws), store, state, (from, &own), &[*tip], false)?;
    for (path, known) in state {
        let entry = own.get(path.as_bytes());
        if known.legacy || taken::is_at(known, entry) {
            continue;
        }
        let want = there.get(path.as_str());
        let wanted = want.map(|e| e.content.as_str());
        let same = entry.map(|e| (e.id.to_hex(), e.mode))
            == want.map(|w| (w.content.clone(), file_mode(w.file_mode)));
        if let Some(fate) = taken.fate(path, wanted) {
            out.insert(path.clone(), fate);
        } else if wanted != Some(known.hash.as_str())
            && same
            && (index.entries.contains_key(path)
                || !Seen::at(ws, path)?.recorded(ws, path, Some(known))?)
        {
            out.insert(path.clone(), Fate::Carried);
        }
    }
    Ok(out)
}

/// The way out for files of a newer revision than the commit `at` that are in the way.
fn newer_hint(
    (ws, store): (&Workspace, &LocalStore),
    at: Option<ObjectId>,
    conflicts: &[(String, &'static str)],
) -> Result<String> {
    let newer: Vec<String> = (conflicts.iter())
        .filter(|(_, why)| *why == branch::TAKEN)
        .map(|(path, _)| path.clone())
        .collect();
    match at.filter(|_| !newer.is_empty()) {
        Some(at) => Ok(format!("\n{}", taken::put_back(ws, store, at, &newer)?)),
        None => Ok(String::new()),
    }
}

/// Brings the working tree and its records from the commit `from` to `tip`, keeping local changes the move does not
/// touch; refuses, changing nothing, when it would overwrite any.
pub(crate) fn bring_to(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    (from, tip): (Option<ObjectId>, &ObjectId),
) -> Result<()> {
    let snap = entries_at(backend, store, tip)?;
    let mut state = ws.load_state()?;
    let mut index = Index::load(ws)?;
    let fates = fates(backend, ws, store, (&state, &index), (from, tip, &snap))?;
    let (mut steps, conflicts) = branch::plan(ws, &state, &index, &snap, &fates)?;
    if !conflicts.is_empty() {
        let list: Vec<String> = conflicts
            .iter()
            .map(|(path, why)| format!("\t{path} ({why})"))
            .collect();
        return Err(Rejected(format!(
            "error: your local changes to the following files would be overwritten by merge:\n{}\n\
             commit or stash them, or put them back with `pyn checkout -- <path>`, before you merge; nothing was changed{}",
            list.join("\n"),
            newer_hint((ws, store), from, &conflicts)?
        ))
        .into());
    }
    // Content the server has no revision of yet still builds on the revision the copy was at.
    for (path, step) in &mut steps {
        if let (Step::Adopt(w) | Step::Fetch(w, _), Some(known)) = (step, state.get(path))
            && w.revision == Some(0)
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
    bring_content(backend, store, &steps)?;
    // As in git a failure leaves the records, so what was written shows as changes to the commit HEAD stays on.
    branch::respell_folders(ws, (&state, &index), &steps)?;
    for step in branch::removals_first(steps) {
        branch::apply_step(ws, &mut state, step, &mut |path, w| {
            place(backend, ws, (path, w), (&locks, &me))
        })?;
    }
    ws.save_state(&state)?;
    index.save(ws)
}

/// Brings the content that the store lacks from the server, so that nothing is changed when it cannot be had.
fn bring_content(
    backend: &dyn Backend,
    store: &LocalStore,
    steps: &BTreeMap<String, Step>,
) -> Result<()> {
    for step in steps.values() {
        if let Step::Fetch(w, _) = step
            && !store.repo().objects().has_entry(&parse_id(&w.content)?)
        {
            backend.blob(&w.content, None).with_context(|| {
                format!("reading the content of {}; no file was changed", w.path)
            })?;
        }
    }
    Ok(())
}

/// Writes the content of `w` from the local store as the file at `path`.
fn place(
    backend: &dyn Backend,
    ws: &Workspace,
    (path, w): (&str, &api::SnapshotEntry),
    (locks, me): (&[api::Lock], &str),
) -> Result<FileState> {
    let bytes = backend.blob(&w.content, None)?;
    let target = ws.dest_with_parents(path)?;
    set_read_only(&target, false)?;
    ws.write_file(path, &bytes)?;
    localfile::apply(&target, path, w.file_mode)?;
    let entry = branch::file_entry(w, locks);
    set_read_only(&target, sync::wants_read_only(ws, &entry, me))?;
    Ok(branch::state_of(w))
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
    let here = store.tip(&branch::name(Some(ws)))?;
    let fates = fates(backend, ws, store, (&state, &index), (here, &at, &snap))?;
    let (_, conflicts) = branch::plan(ws, &state, &index, &snap, &fates)?;
    if !conflicts.is_empty() && !force {
        return Err(Declined(format!(
            "local changes would be overwritten by the switch; commit or stash them, or discard them with --force; nothing was changed{}",
            newer_hint((ws, store), here, &conflicts)?
        ))
        .into());
    }
    let new = &create_at(store, new, &at, start.unwrap_or("HEAD"), tracks)?;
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
