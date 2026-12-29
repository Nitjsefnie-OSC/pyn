//! `pyn worktree` in a pyn repository with the local store: linked work trees share the store, and each keeps its own
//! branch, `HEAD`, record of files, staging and merge state. The registry is `store/worktrees/<name>/` in the main
//! workspace, with git's files (`HEAD`, `commondir`, `gitdir`, `locked`); a linked folder's `.pyn/local_only/worktree`
//! points back to it.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use pyn_git::{Expect, Ref, RefStore};
use pyn_gitwork::DETACHED_REF;
use pyn_object::ObjectId;

use crate::backend::Backend;
use crate::branch;
use crate::git_home::worktrees::{
    Action, AddArgs, HeadState, KEEP_FIRST, Layout, ListArgs, Made, Tree, WorktreeArgs, absolute,
    admin_dirs, check_add_options, home_of as root_of_entry, linked_trees, list_expire, lock_tree,
    move_tree_in, not_empty, points_back, print_list, prune_in, read_trimmed, register, remove_in,
    repair_in, replaced_by, resolved, root_of, same_place, unlock_tree,
};
use crate::local_branches::{DETACHED, same_branch};
use crate::local_refs::Reason;
use crate::local_store::{Files, LocalStore};
use crate::local_switch::{bring_to, entries_at, resolve, subject};
use crate::staging::Index;
use crate::workspace::{DIR, LINK, LOCAL_ONLY, Workspace, hash_of};
use crate::workspace_lock::{OtherHeld, take_other};
use crate::{local_sync, localfile, merging};

const BRANCHES: &str = "refs/heads/";
const ALGORITHM: pyn_object::Algorithm = pyn_object::Algorithm::Sha256;

static POINTER: LazyLock<PathBuf> = LazyLock::new(|| Path::new(DIR).join(LOCAL_ONLY).join(LINK));
static OWN_STORE: LazyLock<PathBuf> =
    LazyLock::new(|| Path::new(DIR).join(LOCAL_ONLY).join("store"));

fn layout(store: &Path) -> Layout<'_> {
    Layout {
        common: store,
        pointer: &POINTER,
        own_store: &OWN_STORE,
    }
}

fn at(root: PathBuf) -> Workspace {
    Workspace {
        dir: root.join(DIR),
        root,
    }
}

/// The work tree that the registry folder `admin` stands for, if it is there and names `admin` too.
pub fn home_of(admin: &Path) -> Option<Workspace> {
    root_of_entry(&layout(admin), admin).map(at)
}

/// A work tree of the repository.
struct Place {
    ws: Workspace,
    /// The registry folder; `None` for the main workspace.
    admin: Option<PathBuf>,
    /// Whether the folder is there and is this work tree: it may be gone, moved by hand, or another tree by now.
    there: bool,
}

impl Place {
    /// The work tree that the registry folder `admin` is for.
    fn linked(store: &Path, admin: &Path) -> Option<Self> {
        let target = read_trimmed(&admin.join("gitdir")).filter(|t| !t.is_empty())?;
        let target = Path::new(&target);
        Some(Self {
            ws: at(root_of(&layout(store), target)),
            there: points_back(target, admin),
            admin: Some(admin.to_path_buf()),
        })
    }

    /// The branch the work tree is on; a tree that is not there has the one its `HEAD` in the registry names, as in git.
    fn branch(&self) -> Option<String> {
        match &self.admin {
            Some(admin) if !self.there => {
                let head = read_trimmed(&admin.join("HEAD"))?;
                let name = head.strip_prefix("ref: ")?.strip_prefix(BRANCHES)?;
                Some(name.to_string())
            }
            _ => branch::current(Some(&self.ws)),
        }
    }

    fn is(&self, ws: &Workspace) -> bool {
        match (&self.admin, ws.link()) {
            (Some(admin), Some(own)) => same_place(admin, &own),
            (None, None) => true,
            _ => false,
        }
    }
}

/// The main workspace and every linked work tree whose registry entry is readable, the main one first.
fn places(ws: &Workspace) -> Vec<Place> {
    let local = ws.shared_local();
    let Some(dir) = local.parent().map(Path::to_path_buf) else {
        return Vec::new();
    };
    let Some(root) = dir.parent().map(Path::to_path_buf) else {
        return Vec::new();
    };
    let mut all = vec![Place {
        ws: Workspace { root, dir },
        admin: None,
        there: true,
    }];
    let store = ws.store_path();
    for (_, admin) in admin_dirs(&store) {
        all.extend(Place::linked(&store, &admin));
    }
    all
}

fn others(ws: &Workspace) -> Vec<Place> {
    if !ws.store_path().join("worktrees").is_dir() {
        return Vec::new();
    }
    let all = places(ws).into_iter();
    all.filter(|place| !place.is(ws)).collect()
}

pub fn same_folder(a: &Path, b: &Path) -> bool {
    same_place(a, b)
}

/// The other work trees that have the branch `name` checked out; any number can be detached, so none hold that.
fn holders(ws: &Workspace, name: &str) -> Vec<Place> {
    if name == DETACHED {
        return Vec::new();
    }
    let others = others(ws);
    if others.is_empty() {
        return others;
    }
    let folds = ws.case_insensitive().unwrap_or(false);
    let on = |place: &Place| (place.branch()).is_some_and(|b| same_branch(&b, name, folds));
    others.into_iter().filter(on).collect()
}

/// The folder of another work tree that has `name` checked out, if one has.
pub fn holder(ws: &Workspace, name: &str) -> Option<PathBuf> {
    holders(ws, name)
        .into_iter()
        .next()
        .map(|other| other.ws.root)
}

/// [`holder`] for a work tree being added, whose registry folder is `admin`: another one still being added counts only
/// if it was registered first, so that of two `add`s of one branch at the same moment one goes on.
fn holder_before(ws: &Workspace, name: &str, admin: &Path) -> Option<PathBuf> {
    let ours = admin.file_name();
    let first = |place: &Place| match &place.admin {
        Some(other) if read_trimmed(&other.join("locked")).as_deref() == Some("initializing") => {
            other.file_name() < ours
        }
        _ => true,
    };
    let found = holders(ws, name).into_iter().find(first);
    found.map(|other| other.ws.root)
}

/// The other work trees on a branch that is being renamed, which run no command until this is dropped.
pub struct Followers {
    trees: Vec<(Place, Option<OtherHeld>)>,
}

/// Takes the locks of the other work trees on the branch `name`, as they are once the locks are had. Refuses to rename a
/// branch that one of them is rebasing, as git does.
pub fn lock_for_rename(ws: &Workspace, name: &str) -> Result<Followers> {
    let mut trees: Vec<(Place, Option<OtherHeld>)> = Vec::new();
    loop {
        // One that went to another branch while its lock was waited for stays there.
        let on = holders(ws, name);
        let same = |a: &Place, b: &Place| a.admin == b.admin;
        trees.retain(|(tree, _)| on.iter().any(|place| same(place, tree)));
        let fresh = on
            .into_iter()
            .find(|place| !trees.iter().any(|(tree, _)| same(place, tree)));
        let Some(place) = fresh else { break };
        let lock = match place.there {
            true => Some(take_other(&place.ws)?),
            false => None,
        };
        trees.push((place, lock));
    }
    for (tree, _) in trees.iter().filter(|(tree, _)| tree.there) {
        if merging::rebasing_at(&merging::state_path(&tree.ws)) {
            bail!(
                "cannot rename branch '{name}': it is being rebased at '{}'",
                tree.ws.root.display()
            );
        }
    }
    Ok(Followers { trees })
}

impl Followers {
    /// Refuses when a work tree that this does not hold went on the branch `name` meanwhile.
    pub fn still_all(&self, ws: &Workspace, name: &str) -> Result<()> {
        let held = |place: &Place| self.trees.iter().any(|(tree, _)| tree.admin == place.admin);
        match holders(ws, name).iter().find(|place| !held(place)) {
            Some(place) => bail!(
                "the work tree at '{}' went on the branch '{name}' meanwhile; run the command again",
                place.ws.root.display()
            ),
            None => Ok(()),
        }
    }

    /// Puts the work trees that are on the branch just renamed, or put back, on `to`: their `HEAD`, record of the
    /// branch and merge in progress. A tree already on `to` is left alone.
    pub fn follow(&self, to: &str, at: &ObjectId) -> Result<()> {
        for (place, _) in &self.trees {
            let Some(from) = place.branch().filter(|b| b != to) else {
                continue;
            };
            match &place.admin {
                // A folder moved by hand takes the name from here when it is used again.
                Some(admin) if !place.there => {
                    let refs = RefStore::new(admin.clone(), common_of(admin), ALGORITHM);
                    refs.set_symbolic("HEAD", &format!("{BRANCHES}{to}"))?;
                }
                _ => follow_rename(&place.ws, (&from, to), at)?,
            }
        }
        Ok(())
    }
}

fn common_of(admin: &Path) -> PathBuf {
    admin.join("..").join("..")
}

fn follow_rename(tree: &Workspace, (from, to): (&str, &str), at: &ObjectId) -> Result<()> {
    if let Some(store) = LocalStore::open(tree) {
        store.rename_head_of_tree(from, to, at)?;
    }
    merging::rename_branch(tree, from, to)?;
    branch::record(tree, to)
}

/// Refuses an action on a branch that another work tree has checked out, as git does; `what` starts the message.
pub fn refuse_if_used(ws: &Workspace, name: &str, what: &str) -> Result<()> {
    match holder(ws, name) {
        Some(at) => bail!("{what} '{name}' used by worktree at '{}'", at.display()),
        None => Ok(()),
    }
}

/// Refuses to check out a branch that another work tree has.
pub fn refuse_switch(ws: &Workspace, name: &str) -> Result<()> {
    match holder(ws, name) {
        Some(at) => bail!("'{name}' is already used by worktree at '{}'", at.display()),
        None => Ok(()),
    }
}

/// Whether the repository has linked work trees besides this one.
pub fn has_linked(ws: &Workspace) -> bool {
    !admin_dirs(&ws.store_path()).is_empty()
}

/// The workspace lock files of the other work trees, for whoever must know that none of them is running.
pub fn other_lock_files(ws: &Workspace) -> Vec<PathBuf> {
    let there = others(ws).into_iter().filter(|other| other.there);
    there
        .map(|other| other.ws.state_dir().join("workspace.lock"))
        .collect()
}

fn head_of(store: &Path, place: &Place) -> Result<HeadState> {
    let git_dir = place.admin.clone().unwrap_or_else(|| store.to_path_buf());
    let mut refs = RefStore::new(git_dir, store.to_path_buf(), ALGORITHM);
    refs.keep_own_detached_head();
    let name = place.branch().or_else(|| match refs.head().ok()? {
        Ref::Symbolic(target) => target.strip_prefix(BRANCHES).map(str::to_owned),
        Ref::Direct(_) => None,
    });
    let name = name.unwrap_or_else(|| branch::DEFAULT_BRANCH.to_string());
    if name == DETACHED {
        let id = refs
            .resolve(DETACHED_REF)?
            .unwrap_or_else(|| ObjectId::zero(ALGORITHM));
        return Ok(HeadState::Detached(id));
    }
    let full = format!("{BRANCHES}{name}");
    let id = refs.resolve(&full)?;
    Ok(HeadState::Branch(full, id))
}

fn trees(ws: &Workspace, expire: i64) -> Result<Vec<Tree>> {
    let store = ws.store_path();
    let all = places(ws);
    let Some(main) = all.first() else {
        bail!("the repository's main workspace cannot be found");
    };
    let mut out = vec![Tree {
        path: main.ws.root.clone(),
        name: None,
        git_dir: store.clone(),
        head: head_of(&store, main)?,
        locked: None,
        prunable: None,
        bare: false,
    }];
    out.extend(linked_trees(&layout(&store), expire, |admin| {
        let place = Place::linked(&store, admin).context("the work tree is gone")?;
        head_of(&store, &place)
    })?);
    Ok(out)
}

/// Takes the locks of the work tree at `root` and of those inside it, so that no command runs in them meanwhile. The
/// one this command runs in has its lock already.
fn hold(ws: &Workspace, root: &Path) -> Result<Vec<OtherHeld>> {
    let root = resolved(root);
    let mut held = Vec::new();
    for place in others(ws).iter().filter(|place| place.there) {
        if resolved(&place.ws.root).starts_with(&root) {
            held.push(take_other(&place.ws)?);
        }
    }
    Ok(held)
}

/// Refuses a place for a work tree inside pyn's own folder of any work tree of the repository.
fn refuse_own_folder(ws: &Workspace, path: &Path) -> Result<()> {
    let real = resolved(path);
    for place in places(ws) {
        if real.starts_with(resolved(&place.ws.dir)) {
            bail!(
                "'{}' is inside pyn's own folder {}; name another place",
                path.display(),
                place.ws.dir.display()
            );
        }
    }
    Ok(())
}

pub fn run(backend: &dyn Backend, ws: &Workspace, cwd: &Path, args: WorktreeArgs) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        bail!(
            "`pyn worktree` needs the local store, which this workspace does not keep; turn it on with `pyn migrate`"
        );
    };
    let common = ws.store_path();
    let layout = layout(&common);
    match args.action {
        Action::Add(a) => add(backend, ws, &store, cwd, a),
        Action::List(a) => list(ws, &store, &a),
        Action::Lock(a) => lock_tree(&trees(ws, i64::MAX)?, cwd, a),
        Action::Unlock(a) => unlock_tree(&trees(ws, i64::MAX)?, cwd, a),
        Action::Move(a) => {
            let inside = |root: &Path| -> Vec<Place> {
                let root = resolved(root);
                let all = places(ws).into_iter().filter(|p| p.there);
                all.filter(|p| p.admin.is_some() && resolved(&p.ws.root).starts_with(&root))
                    .collect()
            };
            let carried = std::cell::RefCell::new(Vec::new());
            let (from, to) = move_tree_in(&layout, &trees(ws, i64::MAX)?, cwd, a, |tree, dest| {
                refuse_own_folder(ws, dest)?;
                let held = hold(ws, &tree.path)?;
                *carried.borrow_mut() = inside(&tree.path);
                // Windows does not move a folder with an open file in it.
                Ok((!cfg!(windows)).then_some(held))
            })?;
            moved(&layout, &carried.borrow(), (&from, &to))
        }
        Action::Prune(a) => prune_in(&common, &a),
        Action::Remove(a) => remove_in(
            &layout,
            &trees(ws, i64::MAX)?,
            cwd,
            a,
            |tree| hold(ws, &tree.path),
            |tree| changed(ws, tree),
        ),
        Action::Repair(a) => repair_in(&layout, cwd, ws.link().map(|_| ws.root.as_path()), a),
    }
}

/// Ends the move of a work tree from `from` to `to`: the registry follows the trees that were inside it.
fn moved(layout: &Layout, carried: &[Place], (from, to): (&Path, &Path)) -> Result<()> {
    let from = resolved(from);
    for place in carried {
        let Ok(rest) = place.ws.root.strip_prefix(&from) else {
            continue;
        };
        let now = match rest.as_os_str().is_empty() {
            true => to.to_path_buf(),
            false => to.join(rest),
        };
        if let Some(admin) = place.admin.as_ref().filter(|_| now != to) {
            register(layout, admin, &now)?;
        }
        crate::workspace_lock::forget_holder(&at(now));
    }
    Ok(())
}

fn list(ws: &Workspace, store: &LocalStore, args: &ListArgs) -> Result<()> {
    let all = trees(ws, list_expire(args)?)?;
    let repo = store.repo();
    print_list(
        &all,
        args,
        ObjectId::zero(ALGORITHM),
        repo.abbreviation_len(None)?,
        &|id| Ok(repo.abbreviate(id)?),
    )
}

/// What to do about work in the tree that removing it would lose, if there is any: a merge or rebase under way, changes
/// put aside, staged, edited or deleted tracked files, files that no commit has, or another repository or work tree.
fn changed(ws: &Workspace, tree: &Tree) -> Result<Option<String>> {
    let w = at(tree.path.clone());
    let root = resolved(&tree.path);
    let inner = places(ws).into_iter().find(|place| {
        let there = resolved(&place.ws.root);
        place.there && there != root && there.starts_with(&root)
    });
    if let Some(inner) = inner {
        return Ok(Some(format!(
            "the work tree at '{}' is inside it: remove or move that one first",
            inner.ws.root.display()
        )));
    }
    if merging::in_progress(&w) {
        return Ok(Some(
            "a merge or rebase is under way there: end it or give it up first".into(),
        ));
    }
    if crate::autostash::exists(&w) {
        return Ok(Some(format!(
            "there {}",
            crate::autostash::WAITING.trim_end_matches('.')
        )));
    }
    if w.holds_git_repository()? {
        return Ok(Some(
            "a git repository is inside it: move that one away first".into(),
        ));
    }
    for link in crate::links::paths(&w) {
        let Ok(folder) = w.dest(&link) else { continue };
        let is_folder = std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir());
        if is_folder && std::fs::read_dir(&folder)?.next().is_some() {
            return Ok(Some(format!(
                "the submodule folder '{link}' is not empty: move what is in it away first"
            )));
        }
    }
    let state = w.load_state()?;
    let clean = Index::load(&w)?.entries.is_empty()
        && local_sync::dirty_paths(&w)?.is_empty()
        && state.keys().all(|path| w.has(path))
        && w.scan()?.iter().all(|path| state.contains_key(path));
    Ok((!clean).then(|| KEEP_FIRST.to_string()))
}

/// What the new work tree starts on.
enum Start {
    Branch {
        name: String,
        at: Option<ObjectId>,
        /// `Some(old)`: an existing branch to reset; `None`: a new one when `at` is set and the branch has no tip.
        reset: Option<ObjectId>,
    },
    Detached(ObjectId),
}

fn add(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    cwd: &Path,
    args: AddArgs,
) -> Result<()> {
    check_add_options(&args)?;
    let path = absolute(cwd, &args.path);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .with_context(|| format!("'{}' is not a usable path", args.path))?;
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("'{}' is a symbolic link; name a folder", path.display());
    }
    if path.exists() && (!path.is_dir() || std::fs::read_dir(&path)?.next().is_some()) {
        bail!(not_empty(&path));
    }
    refuse_own_folder(ws, &path)?;
    let common = ws.store_path();
    let layout = layout(&common);
    replaced_by(&layout, &path, args.force)?;
    let force = args.force > 0;
    let here = branch::name(Some(ws));
    let (start, note, label) = decide(ws, store, &args, &base, force, &here)?;
    if let Start::Branch { at: None, name, .. } = &start
        && !args.orphan
    {
        bail!("invalid reference: {name}");
    }
    if !args.quiet {
        eprintln!("Preparing worktree ({note})");
    }
    let files = match commit_of(&start) {
        Some(tip) => store.work_files(store.tree_of(Some(tip))?.as_ref())?,
        None => Files::new(),
    };
    let replaced = replaced_by(&layout, &path, args.force)?;
    let lock = (args.lock, args.reason.as_deref());
    let mut made = Made::registry(&layout, &path, replaced, lock)?;
    let built = populate(backend, store, &args, (&start, &label), (&mut made, &files));
    if let Err(e) = built {
        let names: Vec<Vec<u8>> = files.keys().cloned().collect();
        made.undo(names.into_iter(), |name, file| {
            let ours = files.get(name).map(|entry| entry.id.to_hex());
            localfile::read(file).is_ok_and(|(_, bytes)| Some(hash_of(&bytes)) == ours)
        });
        return Err(e);
    }
    made.finish();
    if !args.quiet
        && !args.no_checkout
        && !args.orphan
        && let Some(id) = commit_of(&start)
    {
        eprintln!(
            "HEAD is now at {} {}",
            store.repo().abbreviate(&id)?,
            subject(store, &id)?
        );
    }
    Ok(())
}

fn commit_of(start: &Start) -> Option<ObjectId> {
    match start {
        Start::Branch { at, .. } => *at,
        Start::Detached(id) => Some(*id),
    }
}

/// Settles which branch or commit the work tree is on, the note for `Preparing worktree` and what to call the start
/// point in the branch's log.
fn decide(
    ws: &Workspace,
    store: &LocalStore,
    args: &AddArgs,
    base: &str,
    force: bool,
    here: &str,
) -> Result<(Start, String, String)> {
    let spec = args.commit_ish.clone();
    let new_name = args.new_branch.as_ref().or(args.reset_branch.as_ref());
    if let Some(name) = new_name {
        store.check_name(name)?;
        let existing = store.exact_tip(name)?;
        let is_reset = args.reset_branch.is_some();
        if existing.is_some() && !is_reset {
            bail!("a branch named '{name}' already exists");
        }
        if let Some(elsewhere) =
            holder(ws, name).or_else(|| (here == name).then(|| ws.root.clone()))
            && is_reset
            && !force
        {
            bail!(used(name, &elsewhere));
        }
        let from = spec.clone().unwrap_or_else(|| "HEAD".into());
        let at = match args.orphan {
            true => None,
            false => Some(
                resolve(store, ws, &from)
                    .map_err(|_| anyhow::anyhow!("invalid reference: {from}"))?,
            ),
        };
        let note = match existing {
            Some(old) => format!(
                "resetting branch '{name}'; was at {}",
                store.repo().abbreviate(&old)?
            ),
            None => format!("new branch '{name}'"),
        };
        return Ok((
            Start::Branch {
                name: name.clone(),
                at,
                reset: existing,
            },
            note,
            from,
        ));
    }
    if args.orphan {
        store.check_name(base)?;
        if store.exact_tip(base)?.is_some() {
            bail!("a branch named '{base}' already exists");
        }
        if !store.unborn(here)? && !store.standalone() {
            bail!(
                "`--orphan` needs a repository with no server: a branch there is born with its first commit"
            );
        }
        let start = Start::Branch {
            name: base.to_string(),
            at: None,
            reset: None,
        };
        return Ok((start, format!("new branch '{base}'"), String::new()));
    }
    let named = spec
        .as_deref()
        .filter(|s| !args.detach && store.exact_tip(s).ok().flatten().is_some());
    if args.detach || (spec.is_some() && named.is_none()) {
        let from = spec.unwrap_or_else(|| "HEAD".into());
        let id =
            resolve(store, ws, &from).map_err(|_| anyhow::anyhow!("invalid reference: {from}"))?;
        let note = format!("detached HEAD {}", store.repo().abbreviate(&id)?);
        return Ok((Start::Detached(id), note, from));
    }
    let name = named.map_or_else(|| base.to_string(), str::to_string);
    match store.exact_tip(&name)? {
        Some(tip) => {
            if let Some(elsewhere) =
                holder(ws, &name).or_else(|| (here == name).then(|| ws.root.clone()))
                && !force
            {
                bail!(used(&name, &elsewhere));
            }
            Ok((
                Start::Branch {
                    name: name.clone(),
                    at: Some(tip),
                    reset: Some(tip),
                },
                format!("checking out '{name}'"),
                name,
            ))
        }
        None => {
            store.check_name(&name)?;
            let at = store
                .tip(here)?
                .ok_or_else(|| anyhow::anyhow!("invalid reference: HEAD"))?;
            Ok((
                Start::Branch {
                    name: name.clone(),
                    at: Some(at),
                    reset: None,
                },
                format!("new branch '{name}'"),
                "HEAD".into(),
            ))
        }
    }
}

fn tree_store(linked: &Workspace) -> Result<LocalStore> {
    LocalStore::open(linked).context("the new work tree cannot reach the repository's store")
}

/// Builds the work tree's own files and fills it, then makes or resets the branch, after which nothing can fail.
fn populate(
    backend: &dyn Backend,
    store: &LocalStore,
    args: &AddArgs,
    (start, label): (&Start, &str),
    (made, files): (&mut Made, &Files),
) -> Result<()> {
    let name = match start {
        Start::Branch { name, .. } => name.as_str(),
        Start::Detached(_) => DETACHED,
    };
    made.tree(&format!("ref: {BRANCHES}{name}\n"))?;
    let linked = home_of(made.admin()).context("the new work tree cannot be read back")?;
    // A rename or removal of the branch in another tree waits for this one from here on.
    let _held = take_other(&linked)?;
    // So that a switch in another tree, which looks under this lock too, sees this one or is seen.
    let looking = store.rename_lock().ok();
    branch::record(&linked, name)?;
    if let Start::Branch {
        at,
        reset: Some(old),
        ..
    } = start
    {
        if args.force == 0
            && let Some(elsewhere) = holder_before(&linked, name, made.admin())
        {
            bail!(used(name, &elsewhere));
        }
        if store.exact_tip(name)? != Some(*old) || at.is_none() {
            bail!("the branch '{name}' changed meanwhile; run the command again");
        }
    }
    drop(looking);
    if let Some(tip) = commit_of(start) {
        if args.no_checkout {
            let snap = entries_at(backend, store, &tip)?;
            let state = snap
                .iter()
                .map(|e| (e.path.clone(), branch::state_of(e)))
                .collect();
            linked.save_state(&state)?;
        } else {
            pyn_gitwork::check_paths(files.keys().map(Vec::as_slice))?;
            linked.check_collisions(files.keys())?;
            bring_to(backend, &linked, store, (None, &tip))?;
        }
        let own = tree_store(&linked)?;
        let attached = matches!(start, Start::Branch { .. });
        if !attached {
            own.put_quietly(DETACHED_REF, Expect::Any, &tip)?;
        }
        own.start_head_log(&tip, attached && !args.no_checkout)?;
    } else {
        linked.save_state(&std::collections::BTreeMap::new())?;
    }
    match start {
        Start::Branch {
            at: Some(at),
            reset: None,
            ..
        } => {
            store.create_branch(name, at, label)?;
        }
        Start::Branch {
            at: Some(at),
            reset: Some(old),
            ..
        } if old != at => {
            let reason = Reason::new(at, &format!("branch: Reset to {label}"));
            store.move_branch((name, "resetting"), Expect::Id(*old), at, reason)?;
        }
        _ => {}
    }
    crate::links::sync(&linked)
}

/// Why a branch that another work tree has is not taken, and how to take it all the same.
fn used(name: &str, elsewhere: &Path) -> String {
    format!(
        "'{name}' is already used by worktree at '{}'; name another branch, or use 'add -f' to have it in both",
        elsewhere.display()
    )
}
