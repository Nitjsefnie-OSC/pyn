//! Keeping a workspace and the server in step: cloning, reporting differences and fetching newer revisions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use pyn_proto as api;

use crate::backend::Backend;
use crate::client::Api;
use crate::git_home::Exits;
use crate::incoming::{Plan, Request, Seen};
use crate::lines::{Lines, version_at};
use crate::local_commit::{Change, Unpublished};
use crate::local_store::LocalStore;
use crate::local_store::parse_id;
use crate::local_switch;
use crate::local_sync::{Pinned, is_code};
use crate::localfile;
use crate::lock_view::LockView;
use crate::short_status::{self, Format, Row};
use crate::snapshot::short;
use crate::staging;
use crate::taken;
use crate::workspace::{BaseCommit, FileState, Settings, Workspace, set_read_only};
use crate::{diff, packed, rename, transfer, workspace};
use pyn_gitwork::Pathspec;
use pyn_object::{Kind, ObjectId, fold_key};

pub fn mode_name(mode: api::Mode) -> &'static str {
    match mode {
        api::Mode::Shared => "shared",
        api::Mode::Exclusive => "exclusive",
    }
}

/// Exclusive files stay read-only until their owner holds the lock, unless the repository turned that default off.
pub(crate) fn wants_read_only(ws: &Workspace, entry: &api::FileEntry, me: &str) -> bool {
    entry.mode == api::Mode::Exclusive
        && entry.lock.as_ref().is_none_or(|l| !l.held_by(me))
        && ws.exclusive_read_only()
}

/// Stores the effective read-only default the server reports, and applies it to the exclusive files held without a lock
/// when it differs from the one in force.
pub(crate) fn refresh_read_only(backend: &dyn Backend, ws: &Workspace) -> Result<()> {
    let Some(on) = backend.exclusive_read_only().ok().flatten() else {
        return Ok(());
    };
    let before = ws.exclusive_read_only();
    ws.remember_exclusive_read_only(on)?;
    if before == on {
        return Ok(());
    }
    let me = backend.whoami()?;
    for entry in backend.list_files()? {
        let target = ws.abs(&entry.path);
        if entry.mode == api::Mode::Exclusive && ws.has(&entry.path) {
            set_read_only(&target, wants_read_only(ws, &entry, &me))?;
        }
    }
    Ok(())
}

/// The recorded and listed revision numbers, when they decide: for an exclusive file, and where content cannot be
/// compared.
fn numbers(
    known: &FileState,
    (mode, revision, content): (api::Mode, Option<u64>, Option<&str>),
) -> Option<(u64, u64)> {
    let by_number = mode == api::Mode::Exclusive || known.legacy || content.is_none();
    known.revision.zip(revision).filter(|_| by_number)
}

/// Whether `known` records the listed version: an exclusive file by revision, any other by content and file mode.
pub(crate) fn holds(
    known: &FileState,
    mode: api::Mode,
    revision: Option<u64>,
    content: Option<&str>,
    file_mode: api::FileMode,
) -> bool {
    match numbers(known, (mode, revision, content)) {
        Some((mine, there)) => mine == there,
        None => content == Some(known.hash.as_str()) && file_mode == known.file_mode,
    }
}

/// Downloads `revision` beside the file of `entry` and puts it in place, unless the path no longer holds what was `seen`.
pub(crate) fn fetch(
    backend: &dyn Backend,
    ws: &Workspace,
    entry: &api::FileEntry,
    (revision, seen): (Option<u64>, &Seen),
    me: &str,
) -> Result<FileState> {
    let cache = ws.dir.join("local_only").join("cache");
    std::fs::create_dir_all(&cache)?;
    // The same name on every try, so that an interrupted download goes on where it stopped.
    let version = revision.map_or_else(
        || entry.content.clone().unwrap_or_default(),
        |r| r.to_string(),
    );
    let id = workspace::hash_of(format!("{version} {}", entry.path).as_bytes());
    let incoming = cache.join(format!("incoming-{id}"));
    let (_, hash) = match &entry.content {
        Some(content) if revision.is_none() => {
            backend.download_object(&entry.path, content, &incoming)?
        }
        _ => backend.download(&entry.path, revision, &incoming)?,
    };
    let put: Result<_> = (|| {
        let target = ws.dest_with_parents(&entry.path)?;
        seen.check(ws, &entry.path)?;
        set_read_only(&target, false)?;
        // `PYN_DIR` can be on another disk.
        if crate::platform::replace_file(&incoming, &target).is_err() {
            ws.write_file_from(&entry.path, &incoming)?;
        }
        Ok(target)
    })();
    let _ = std::fs::remove_file(&incoming);
    placed(ws, entry, &put?, (revision, hash), me)
}

/// Writes the downloaded file `staged` as the file of `entry`.
pub fn place_file(
    ws: &Workspace,
    entry: &api::FileEntry,
    staged: &Path,
    found: (Option<u64>, String),
    me: &str,
) -> Result<FileState> {
    let target = ws.dest_with_parents(&entry.path)?;
    set_read_only(&target, false)?;
    ws.write_file_from(&entry.path, staged)?;
    placed(ws, entry, &target, found, me)
}

/// Writes the content `id` of the local store as the file of `entry`.
pub fn place_blob(
    backend: &dyn Backend,
    ws: &Workspace,
    entry: &api::FileEntry,
    id: &str,
    me: &str,
) -> Result<()> {
    place_bytes(ws, entry, &backend.blob(id, None)?, me)
}

/// Writes `bytes` as the file of `entry`, leaving what the workspace records of it alone.
pub fn place_bytes(ws: &Workspace, entry: &api::FileEntry, bytes: &[u8], me: &str) -> Result<()> {
    let target = ws.dest_with_parents(&entry.path)?;
    set_read_only(&target, false)?;
    ws.write_file(&entry.path, bytes)?;
    placed(ws, entry, &target, (Some(0), String::new()), me).map(drop)
}

/// The state of a file just written to `target`, once its mode and read-only bit are applied.
fn placed(
    ws: &Workspace,
    entry: &api::FileEntry,
    target: &Path,
    (revision, hash): (Option<u64>, String),
    me: &str,
) -> Result<FileState> {
    localfile::apply(target, &entry.path, entry.file_mode)?;
    set_read_only(target, wants_read_only(ws, entry, me))?;
    Ok(FileState {
        revision,
        hash,
        legacy: false,
        mode: mode_name(entry.mode).to_string(),
        file_mode: entry.file_mode,
        base: None,
        exclusive_hash: None,
    })
}

/// Names `commit`, which has `entries`, as the base of each file whose recorded content it holds (decision #2646).
pub(crate) fn name_bases(
    state: &mut BTreeMap<String, FileState>,
    commit: &str,
    entries: &[api::SnapshotEntry],
) {
    for entry in entries {
        let holds = |k: &&mut FileState| {
            !k.legacy && k.hash == entry.content && k.file_mode == entry.file_mode
        };
        if let Some(known) = state.get_mut(&entry.path).filter(holds) {
            known.base = Some(BaseCommit {
                commit: commit.to_string(),
                hash: entry.content.clone(),
            });
        }
    }
}

/// [`name_bases`] from a listing of `commit` (the head if `None`), asked for only when a file that names its base
/// by commit lacks one. A failure leaves it to the write to find one.
pub(crate) fn learn_bases(
    backend: &dyn Backend,
    state: &mut BTreeMap<String, FileState>,
    commit: Option<&str>,
) {
    let lacks = |k: &FileState| k.based_on_commit() && k.base_commit().is_none();
    if !state.values().any(lacks) {
        return;
    }
    if let Ok((Some(commit), entries)) = backend.snapshot(commit) {
        name_bases(state, &commit, &entries);
    }
}

/// The server's files with the revision each had as of `commit` (the head if `None`); a path the commit does not
/// have, such as one created later, has no revision.
pub fn entries_at(backend: &dyn Backend, commit: Option<&str>) -> Result<Vec<api::FileEntry>> {
    overlay(backend, backend.list_files()?, commit)
}

/// `entries` as they are at `commit`.
fn overlay(
    backend: &dyn Backend,
    mut entries: Vec<api::FileEntry>,
    commit: Option<&str>,
) -> Result<Vec<api::FileEntry>> {
    let Some(commit) = commit else {
        return Ok(entries);
    };
    let (_, snap) = backend.snapshot(Some(commit))?;
    let snap: BTreeMap<&str, &api::SnapshotEntry> =
        snap.iter().map(|e| (e.path.as_str(), e)).collect();
    for entry in &mut entries {
        match snap.get(entry.path.as_str()) {
            Some(s) => {
                entry.revision = s.revision;
                entry.content = Some(s.content.clone());
                entry.mode = s.mode;
                entry.file_mode = s.file_mode;
            }
            None => {
                entry.revision = None;
                entry.content = None;
            }
        }
    }
    let listed: BTreeSet<String> = entries.iter().map(|e| e.path.clone()).collect();
    entries.extend(
        snap.values()
            .filter(|s| !listed.contains(&s.path))
            .map(|s| api::FileEntry {
                path: s.path.clone(),
                mode: s.mode,
                revision: s.revision,
                content: Some(s.content.clone()),
                file_mode: s.file_mode,
                lock: None,
            }),
    );
    Ok(entries)
}

/// Whether the listing has a file at the path, not just a lock on it; a shared file has content but no number.
pub(crate) fn live(entry: &api::FileEntry) -> bool {
    entry.content.is_some() || entry.revision.is_some()
}

fn live_paths(entries: &[api::FileEntry]) -> impl Iterator<Item = &str> {
    entries.iter().filter(|e| live(e)).map(|e| e.path.as_str())
}

/// Creates a workspace in `root` and downloads every file as of `commit` (the head if `None`).
pub fn clone_into(
    backend: &dyn Backend,
    root: &Path,
    server: &str,
    repo: &str,
    commit: Option<&str>,
    local_store: bool,
) -> Result<()> {
    if root.exists() && std::fs::read_dir(root)?.next().is_some() {
        bail!("{} already exists and is not empty", root.display());
    }
    if local_store {
        backend.pyn_server("clone")?.require_local_commits()?;
    }
    let packed = match backend.pyn_server("clone") {
        Ok(api) if local_store && packed::offered(api) => Some(api),
        _ => None,
    };
    let entries = match packed {
        Some(_) => None,
        None => Some(entries_at(backend, commit)?),
    };
    for entry in entries.iter().flatten() {
        pyn_gitwork::check_path(entry.path.as_bytes())?;
    }
    let created = !root.exists();
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let root = pyn_git::canonicalize(root)?;
    let made = fill_clone(
        backend,
        &root,
        (server, repo),
        (commit, local_store),
        (packed, entries),
    );
    if made.is_err() {
        // Like git, a failed clone leaves nothing behind: the folder was missing or empty.
        if created {
            let _ = std::fs::remove_dir_all(&root);
        } else if let Ok(children) = std::fs::read_dir(&root) {
            for child in children.flatten() {
                let _ = std::fs::remove_dir_all(child.path())
                    .or_else(|_| std::fs::remove_file(child.path()));
            }
        }
    }
    let count = made?;
    let at = commit.map_or(String::new(), |c| format!(" at {}", short(c)));
    println!(
        "cloned {count} files from {repo}{at} into {}",
        root.display()
    );
    Ok(())
}

/// The workspace of `clone_into`, with its files; the listing comes from the packed fetch when `packed` is set.
fn fill_clone(
    backend: &dyn Backend,
    root: &Path,
    (server, repo): (&str, &str),
    (commit, local_store): (Option<&str>, bool),
    (packed, entries): (Option<&Api>, Option<Vec<api::FileEntry>>),
) -> Result<usize> {
    let ws = Workspace::create(root)?;
    Settings {
        server: Some(server.to_string()),
        user: None,
        repo: Some(repo.to_string()),
        local_store: Some(local_store.to_string()),
        editor: None,
        email: None,
        upload_part_size: None,
        allow_plaintext: None,
    }
    .save(&ws.config_path())?;
    crate::approvals::approve_given(crate::approvals::Item::server(server));
    if let Ok(api) = backend.pyn_server("clone") {
        crate::branch::record(&ws, &crate::branch::server_default(api)?)?;
    }

    if let Some(on) = backend.exclusive_read_only().ok().flatten() {
        ws.remember_exclusive_read_only(on)?;
    }
    let me = backend.whoami()?;
    if let Some(entries) = &entries {
        ws.check_collisions(live_paths(entries))?;
    }
    let mut state = match packed {
        Some(api) => {
            let at = commit.map_or_else(|| crate::branch::name(Some(&ws)), str::to_string);
            clone_packed(backend, api, &ws, (at, commit), &me)?
        }
        None => {
            let mut state = BTreeMap::new();
            for entry in entries.unwrap_or_default() {
                if !live(&entry) {
                    continue;
                }
                state.insert(
                    entry.path.clone(),
                    fetch(backend, &ws, &entry, (entry.revision, &Seen::NOTHING), &me)?,
                );
            }
            state
        }
    };
    if !local_store {
        learn_bases(backend, &mut state, commit);
    }
    ws.save_state(&state)?;
    match packed {
        Some(_) => crate::local_store::refresh_fetched(&ws)?,
        None => crate::local_store::refresh(backend, &ws)?,
    }
    if let (Ok(api), Some(store)) = (backend.pyn_server("clone"), LocalStore::open(&ws)) {
        crate::push_tags::follow(api, &store)?;
    }
    Ok(state.len())
}

/// Clone with packed transfer: one pack brings every commit and tree, the small files at `at` (a branch or commit) and
/// the listing of its files into the store, and the larger files download in parallel.
fn clone_packed(
    backend: &dyn Backend,
    api: &Api,
    ws: &Workspace,
    (at, commit): (String, Option<&str>),
    me: &str,
) -> Result<BTreeMap<String, FileState>> {
    let branch = crate::branch::name(Some(ws));
    let store = LocalStore::open_or_create(ws, &branch)?;
    let fetched = store.fetch_packed(
        api,
        &api::PackedFetchRequest {
            branches: Vec::new(),
            haves: Vec::new(),
            blobs_at: Some(at),
            blobs_since: None,
            files: true,
        },
    )?;
    store.move_fetched(Some(api), fetched.heads, &branch)?;
    let Some(at) = fetched.blobs_at else {
        return Ok(BTreeMap::new());
    };
    let pinned = Pinned {
        commit: parse_id(&at)?,
        files: match fetched.files {
            Some(files) => files,
            None => entries_at(backend, commit)?,
        },
    };
    for entry in &pinned.files {
        pyn_gitwork::check_path(entry.path.as_bytes())?;
    }
    ws.check_collisions(live_paths(&pinned.files))?;
    let stored = Stored::at(&store, &pinned)?;
    let mut state = BTreeMap::new();
    let mut large = Vec::new();
    for entry in &pinned.files {
        if !live(entry) {
            continue;
        }
        let revision = entry.revision;
        match stored.place(ws, entry, (revision, &Seen::NOTHING), me)? {
            Some(file) => {
                state.insert(entry.path.clone(), file);
            }
            None => large.push((entry, revision)),
        }
    }
    let done = std::sync::Mutex::new(Vec::new());
    packed::in_parallel(&large, |(entry, revision)| {
        let target = ws.dest_with_parents(&entry.path)?;
        set_read_only(&target, false)?;
        let (_, hash) = match &entry.content {
            Some(content) if revision.is_none() => {
                transfer::download_object(api, &entry.path, content, &target)?
            }
            _ => transfer::download(api, &entry.path, *revision, &target)?,
        };
        let file = placed(ws, entry, &target, (*revision, hash), me)?;
        done.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((entry.path.clone(), file));
        Ok(())
    })?;
    state.extend(done.into_inner().unwrap_or_else(|e| e.into_inner()));
    Ok(state)
}

/// The files of a pinned commit whose blobs the local store holds.
pub(crate) struct Stored<'a> {
    store: &'a LocalStore,
    files: crate::local_store::Files,
}

impl<'a> Stored<'a> {
    pub(crate) fn at(store: &'a LocalStore, pinned: &Pinned) -> Result<Self> {
        let tree = store.tree_of(Some(pinned.commit))?;
        let files = store
            .repo()
            .flatten_work(tree.as_ref(), &Pathspec::default())?;
        Ok(Self { store, files })
    }

    /// The content id `path` has in the pinned commit.
    pub(crate) fn content(&self, path: &str) -> Option<String> {
        Some(self.files.get(path.as_bytes())?.id.to_hex())
    }

    /// Writes `entry` at `revision` from the store over what was `seen`; `None` when the store lacks its blob.
    pub(crate) fn place(
        &self,
        ws: &Workspace,
        entry: &api::FileEntry,
        (revision, seen): (Option<u64>, &Seen),
        me: &str,
    ) -> Result<Option<FileState>> {
        let found = match self.files.get(entry.path.as_bytes()) {
            Some(file) => self.store.repo().objects().read_local_opt(&file.id)?,
            None => None,
        };
        let Some(found) = found.filter(|f| f.kind == Kind::Blob) else {
            return Ok(None);
        };
        let target = ws.dest_with_parents(&entry.path)?;
        seen.check(ws, &entry.path)?;
        set_read_only(&target, false)?;
        ws.write_file(&entry.path, &found.data)?;
        let hash = workspace::hash_of(&found.data);
        placed(ws, entry, &target, (revision, hash), me).map(Some)
    }
}

/// "7h 59m", "2d 3h" or "<1m" until `expires_at`; "expired" once past.
fn time_left(expires_at: chrono::DateTime<chrono::Utc>) -> String {
    let mins = (expires_at - chrono::Utc::now()).num_minutes();
    match mins {
        m if m < 0 => "expired".into(),
        0 => "<1m".into(),
        m if m < 60 => format!("{m}m"),
        m if m < 24 * 60 => format!("{}h {}m", m / 60, m % 60),
        m => format!("{}d {}h", m / (24 * 60), m / 60 % 24),
    }
}

/// How `status` reports: the format, whether the short formats lead with the branch line, and what it is limited to.
pub struct StatusView<'a> {
    pub format: Format,
    pub branch: bool,
    /// What the paths on the command line select; an empty one selects everything.
    pub only: &'a pyn_gitwork::Pathspec,
    pub cwd: &'a Path,
    /// How staged removals and additions are paired into renames; none lists them apart.
    pub renames: Option<rename::Options>,
}

/// The renames (and copies) among the staged changes, as git finds them between the last commit and the index.
fn staged_moves(
    backend: &dyn Backend,
    ws: &Workspace,
    (state, index): (&BTreeMap<String, FileState>, &staging::Index),
    (only, opts): (&Pathspec, Option<&rename::Options>),
) -> Result<rename::Detected> {
    let adds = |(p, s): (&String, &staging::Entry)| !s.deleted && !state.contains_key(p);
    let Some(opts) = opts.filter(|_| index.entries.iter().any(adds)) else {
        return Ok(rename::Detected::default());
    };
    let wanted = |p: &String| index.entries.contains_key(p) && only.matches(p.as_bytes());
    let mut old = diff::tree_of_state(state);
    old.retain(|p, _| wanted(p));
    let mut new = diff::tree_of_staged(ws, index);
    new.retain(|p, _| wanted(p));
    rename::detect(backend, &old, &new, opts)
}

/// Makes one row of a renamed file's two, the old name's state and lock kept: it is still what a push needs.
fn join_moved_rows(rows: &mut Vec<Vec<String>>, moves: &rename::Detected) {
    let at = |rows: &[Vec<String>], path: &str| {
        let shown = crate::sanitize::text(path);
        rows.iter()
            .position(|r| r.last().is_some_and(|p| *p == shown))
    };
    for (new, moved) in &moves.moved {
        let Some(to) = at(rows, new) else { continue };
        let from = at(rows, &moved.src).filter(|_| !moved.copy);
        let old = from.and_then(|i| rows.get(i).cloned());
        let Some([mode, rev, staged, state, lock, path]) = rows.get_mut(to).map(Vec::as_mut_slice)
        else {
            continue;
        };
        *staged = if moved.copy { "copied" } else { "renamed" }.into();
        if let Some([old_mode, old_rev, _, old_state, old_lock, _]) = old.as_deref() {
            if old_mode == "exclusive" {
                mode.clone_from(old_mode);
            }
            rev.clone_from(old_rev);
            if lock == "-" {
                lock.clone_from(old_lock);
            }
            let mut notes: Vec<&str> = old_state.split(", ").collect();
            notes.extend(
                state
                    .split(", ")
                    .filter(|n| !old_state.split(", ").any(|o| o == *n)),
            );
            notes.retain(|n| *n != "clean");
            *state = match notes.is_empty() {
                true => "clean".into(),
                false => notes.join(", "),
            };
        }
        *path = format!("{} -> {path}", crate::sanitize::text(&moved.src));
        if let Some(i) = from {
            rows.remove(i);
        }
    }
}

/// The files on disk by the name pyn tracks them under, and the names they are spelled with that are not it: on a disk that ignores case a file kept after a case-only
/// rename (or a lock under the new case) is still spelled the old way, and is one file with the tracked name.
pub(crate) fn under_known_names(
    ws: &Workspace,
    scanned: Vec<String>,
    state: &BTreeMap<String, FileState>,
    index: &staging::Index,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let names: BTreeSet<String> = scanned.into_iter().collect();
    if !ws.case_insensitive()? {
        return Ok((names, BTreeSet::new()));
    }
    let live = |k: &String| {
        index
            .entries
            .get(k)
            .map_or(state.contains_key(k), |s| !s.deleted)
    };
    let known = |k: &String| state.contains_key(k) || index.entries.contains_key(k);
    let mut tracked: HashMap<String, Vec<&String>> = HashMap::new();
    for k in state.keys().chain(index.entries.keys()) {
        tracked.entry(fold_key(k)).or_default().push(k);
    }
    let (mut out, mut away) = (BTreeSet::new(), BTreeSet::new());
    for disk in &names {
        let gone = !live(disk) && known(disk) || !known(disk);
        let spelled = gone
            .then(|| {
                tracked.get(&fold_key(disk))?.iter().copied().find(|k| {
                    *k != disk
                        && live(k)
                        && !names.contains(*k)
                        && pyn_gitwork::same_entry(&ws.root, disk.as_bytes(), k.as_bytes())
                })
            })
            .flatten();
        if spelled.is_some() {
            away.insert(disk.clone());
        }
        out.insert(spelled.unwrap_or(disk).clone());
    }
    // A staged removal whose name the disk now spells in another case is not on disk under it.
    let mut on_disk: HashMap<String, Vec<&String>> = HashMap::new();
    for n in &names {
        on_disk.entry(fold_key(n)).or_default().push(n);
    }
    for gone in index
        .entries
        .iter()
        .filter(|(_, s)| s.deleted)
        .map(|(k, _)| k)
    {
        if !names.contains(gone)
            && on_disk.get(&fold_key(gone)).is_some_and(|spellings| {
                spellings
                    .iter()
                    .any(|n| pyn_gitwork::same_entry(&ws.root, n.as_bytes(), gone.as_bytes()))
            })
        {
            away.insert(gone.clone());
        }
    }
    Ok((out, away))
}

/// Lists what differs between the workspace and the server as a table; clean, unlocked files are left out.
pub fn status(
    backend: &dyn Backend,
    ws: &Workspace,
    commit: Option<&str>,
    view: StatusView<'_>,
) -> Result<()> {
    let (listed, gone) = match entries_at(backend, commit) {
        Ok(listed) => (listed, None),
        Err(e) => {
            let name = crate::branch::name(Some(ws));
            let upstream = LocalStore::open(ws).and_then(|s| s.upstream(&name).ok().flatten());
            let Some(upstream) = upstream.filter(|_| is_code(&e, "branch_not_found")) else {
                return Err(e);
            };
            // The default branch's modes and locks, as for a branch the server does not have.
            let files = backend.pyn_server("status")?.files_on(None)?;
            (overlay(backend, files, commit)?, Some(upstream))
        }
    };
    if gone.is_none() {
        refresh_read_only(backend, ws)?;
    }
    let mut entries: BTreeMap<String, api::FileEntry> =
        listed.into_iter().map(|e| (e.path.clone(), e)).collect();
    let listed_files = entries.values().filter(|e| live(e));
    let on_branch = crate::lockcheck::fold_keys(listed_files.clone().map(|e| e.path.as_str()));
    let mut colliding = pyn_object::fold_groups(listed_files.map(|e| e.path.as_str()));
    colliding.retain(|g| {
        let mut paths = g.names.iter().flatten();
        paths.any(|p| view.only.matches(p.as_bytes()))
    });
    let colliding: Vec<api::CollisionGroup> = colliding
        .into_iter()
        .map(|g| api::CollisionGroup {
            key: g.key,
            names: g.names,
        })
        .collect();
    let mut state = ws.load_state()?;
    if state
        .iter()
        .any(|(p, k)| k.revision == Some(0) && entries.get(p).is_some_and(live))
    {
        find_revisions(backend, ws, &mut state)?;
    }
    let resolve = crate::stale_edit::pending(ws)?;
    let index = staging::Index::load(ws)?;
    let (local, away) = under_known_names(ws, ws.scan()?, &state, &index)?;
    // JSON lists no renames, and finding them may download old content.
    let renames = view
        .renames
        .as_ref()
        .filter(|_| view.format != Format::Table || !crate::json_out::on());
    let moves = staged_moves(backend, ws, (&state, &index), (view.only, renames))?;
    let unmerged = crate::merging::unmerged(ws)?;
    let merged = crate::merging::merged_cleanly(ws);
    let merge_removed = crate::merging::removed_by_merge(ws);
    let me = backend.whoami()?;
    let alone = crate::standalone::is(ws);
    let unpublished = match LocalStore::open(ws) {
        // Every commit is local, so it says nothing about a file.
        Some(_) if alone => Unpublished::default(),
        Some(store) => store.unpublished(&crate::branch::name(Some(ws)))?,
        None => Unpublished::default(),
    };
    // A file the server no longer has still needs the lock when a local commit changes it.
    let off_branch = |p: &String| !on_branch.contains(&pyn_object::fold_key(p));
    let changed_off_branch = match LocalStore::open(ws) {
        Some(store) if unpublished.paths.keys().any(off_branch) => store.unpublished_changes(
            &crate::branch::name(Some(ws)),
            unpublished.paths.keys().filter(|p| off_branch(p)),
        )?,
        _ => Default::default(),
    };
    let adds = index
        .entries
        .iter()
        .any(|(p, s)| !s.deleted && !state.contains_key(p));
    // Another branch's files say nothing about this one's revisions.
    if gone.is_some() {
        entries.retain(|p, e| {
            !live(e)
                || state.contains_key(p)
                || local.contains(p)
                || index.entries.contains_key(p)
                || unpublished.paths.contains_key(p)
        });
        if commit.is_none() {
            entries.values_mut().for_each(|e| {
                e.revision = None;
                e.content = None;
            });
        }
    }
    let policy = match LocalStore::open(ws) {
        Some(_) if alone => ws.policy(),
        Some(store) if adds || !unpublished.paths.is_empty() => {
            store.policy_at_tip(&crate::branch::name(Some(ws)))?
        }
        _ => None,
    };
    let paths: BTreeSet<&String> = entries
        .keys()
        .chain(unpublished.paths.keys())
        .chain(state.keys())
        .chain(local.iter())
        .chain(index.entries.keys())
        .chain(unmerged.keys())
        .chain(merged.iter())
        .filter(|p| view.only.matches(p.as_bytes()))
        .collect();
    let status_store = LocalStore::open(ws);
    // No update reaches a branch that follows none, and the listing is another branch's.
    let follows_none = commit.is_none() && crate::branch::require_published(ws, "status").is_err();
    let mut apart = Apart {
        ws,
        store: status_store.as_ref(),
        lines: Lines::new(backend, ws, status_store.as_ref()),
        committed: None,
        published_in_tip: Default::default(),
        listed: (backend, commit),
        contents: None,
    };
    apart.ask(&state, &entries)?;
    let mut short_rows: Vec<Row> = Vec::new();

    let (mut staged, mut modified, mut behind, mut ahead, mut new, mut untracked) =
        (0, 0, 0, 0, 0, 0);
    let (mut mine, mut theirs) = (0, 0);
    let (mut needs_lock, mut blocked, mut needs_resolve) = (0, 0, 0);
    let mut exclusive = false;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut json_files: Vec<serde_json::Value> = Vec::new();
    for path in paths {
        let (known, entry) = (state.get(path), entries.get(path));
        let on_disk = ws.has(path) && !away.contains(path);
        let mut notes: Vec<String> = Vec::new();
        let mut states: Vec<&str> = Vec::new();
        let mut work = ' ';
        let staged_entry = index.entries.get(path);
        // As in git, a file left where its removal is staged is untracked.
        let left = on_disk
            && staged_entry.is_some_and(|s| s.deleted)
            && !unmerged.contains_key(path)
            && !ws.is_ignored(path)?;
        let stage = match staged_entry {
            None => "-",
            Some(s) if s.deleted => "deleted",
            Some(_) if known.is_some() => "modified",
            Some(_) => "added",
        };
        staged += usize::from(staged_entry.is_some());
        let dirty = |file_mode, bytes: &[u8]| match (staged_entry, known) {
            (Some(s), _) => s.differs(file_mode, bytes),
            (None, Some(k)) => k.changed(file_mode, bytes),
            (None, None) => true,
        };
        match (known, on_disk) {
            (Some(k), true) => {
                let (file_mode, bytes) = localfile::read(&ws.abs(path))?;
                if staged_entry.is_some_and(|s| s.deleted) && !unmerged.contains_key(path) {
                    if left {
                        states.push("untracked");
                        untracked += 1;
                    }
                } else if dirty(file_mode, &bytes) {
                    notes.push("modified".into());
                    states.push("modified");
                    work = 'M';
                    modified += 1;
                }
                let listed = entry.filter(|e| live(e));
                let theirs = listed.and_then(|e| e.revision);
                let lacks = match listed {
                    Some(e) if follows_none && e.mode == api::Mode::Shared => false,
                    Some(e) => match numbers(k, (e.mode, e.revision, e.content.as_deref())) {
                        Some((mine, rev)) if rev < mine => apart.lacks(path, k, rev)?,
                        Some((mine, rev)) => rev > mine,
                        // A newer version than the named commit's is `ahead`.
                        None if commit.is_some()
                            && theirs.is_some_and(|r| k.revision > Some(r)) =>
                        {
                            false
                        }
                        None => apart.differs(path, k, e, unpublished.paths.contains_key(path))?,
                    },
                    None => false,
                };
                // With no number only the history says which side of a named commit the copy is on.
                let newer = match (commit, listed) {
                    (Some(c), Some(e)) if lacks && e.revision.is_none() => {
                        match apart.base_of(path, k)? {
                            Some(base) => apart.lines.older(path, c, &base)?,
                            None => false,
                        }
                    }
                    _ => false,
                };
                let has = theirs.map_or_else(String::new, |r| format!(" has r{r}"));
                match (commit, theirs) {
                    (None, head) if lacks => {
                        notes.push(head.map_or_else(
                            || "behind".to_string(),
                            |r| format!("behind (head r{r})"),
                        ));
                        states.push("behind");
                        behind += 1;
                    }
                    (Some(c), _) if newer => {
                        notes.push(format!("ahead ({})", short(c)));
                        states.push("ahead");
                        ahead += 1;
                    }
                    (Some(c), _) if lacks => {
                        notes.push(format!("behind ({}{has})", short(c)));
                        states.push("behind");
                        behind += 1;
                    }
                    (Some(c), Some(rev)) if k.revision.is_some_and(|mine| rev < mine) => {
                        notes.push(format!("ahead ({}{has})", short(c)));
                        states.push("ahead");
                        ahead += 1;
                    }
                    (Some(c), None) if entry.is_some_and(|e| !live(e)) => {
                        notes.push(format!("ahead (not in {})", short(c)));
                        states.push("ahead");
                        ahead += 1;
                    }
                    _ => {}
                }
            }
            (Some(_), false) if staged_entry.is_some_and(|s| s.deleted) => {}
            (Some(_), false) => {
                notes.push("deleted locally".into());
                states.push("deleted_locally");
                work = 'D';
                modified += 1;
            }
            (None, true) if staged_entry.is_some() => {
                let (file_mode, bytes) = localfile::read(&ws.abs(path))?;
                if dirty(file_mode, &bytes) {
                    notes.push("modified".into());
                    states.push("modified");
                    work = 'M';
                    modified += 1;
                }
            }
            (None, true) if local.contains(path) => {
                let on_server = entry.is_some_and(live);
                states.push("untracked");
                notes.push(if on_server {
                    "untracked (on the server: run `pyn update`)".into()
                } else {
                    "untracked".into()
                });
                work = '?';
                untracked += 1;
            }
            (None, false) if unpublished.paths.get(path) == Some(&Change::Deleted) => {}
            (None, false) if merge_removed.contains(path) => notes.push("removed".into()),
            (None, false) if entry.is_some() => {
                if entry.is_some_and(live) {
                    notes.push("new".into());
                    states.push("new");
                    new += 1;
                } else if entry.is_some_and(|e| e.lock.is_some()) {
                    notes.push("locked, not checked in yet".into());
                    states.push("locked_unpublished");
                }
            }
            _ => {}
        }
        if !on_disk && known.is_none() && staged_entry.is_some_and(|s| !s.deleted) {
            work = 'D';
        }
        if let Some(change) = unpublished.paths.get(path) {
            notes.push(format!("{} in a local commit", change.word()));
            states.push("local_commit");
        }
        if let Some(why) = unmerged.get(path) {
            notes.push(format!("unmerged ({why})"));
            states.push("unmerged");
        } else if merged.contains(path) {
            notes.push("merged".into());
            states.push("merged");
        }
        let lock_json = entry.and_then(|e| e.lock.as_ref()).map(|l| {
            serde_json::json!({
                "owner": l.owner,
                "mine": l.held_by(&me),
                "acquired_at": l.acquired_at,
                "expires_at": l.expires_at,
            })
        });
        let lock = entry.and_then(|e| e.lock.as_ref()).map(|lock| {
            let by_me = lock.held_by(&me);
            if by_me {
                mine += 1
            } else {
                theirs += 1
            }
            format!(
                "{} \u{b7} {}",
                if by_me { "you".to_string() } else { lock.who() },
                lock.expires_at.map_or_else(|| "-".to_string(), time_left)
            )
        });
        let index_column = match stage {
            "added" => 'A',
            "modified" => 'M',
            "deleted" => 'D',
            _ if !on_disk && merge_removed.contains(path) => 'D',
            _ => ' ',
        };
        let (mut x, mut y) = match unmerged.get(path) {
            Some(why) if why == "both added" => ('A', 'A'),
            Some(_) => ('U', 'U'),
            None if work == '?' => ('?', '?'),
            None => (index_column, work),
        };
        // The old name of a rename is told on the line of the new one.
        if moves.consumed.contains(path) && x == 'D' {
            (x, y) = (' ', ' ');
        }
        let moved = moves.moved.get(path).filter(|_| x == 'A');
        if let Some(m) = moved {
            x = if m.copy { 'C' } else { 'R' };
        }
        if (x, y) != (' ', ' ') {
            short_rows.push(Row {
                x,
                y,
                path: path.clone().into_bytes(),
                from: moved.map(|m| m.src.clone().into_bytes()),
            });
        }
        if left {
            short_rows.push(Row::untracked(path.clone().into_bytes()));
        }
        if notes.is_empty() && lock.is_none() && staged_entry.is_none() {
            continue;
        }
        let local_only = stage == "added"
            || matches!(
                unpublished.paths.get(path),
                Some(Change::Added | Change::Modified)
            );
        let local_mode = match &policy {
            Some(p) if alone || (local_only && !entry.is_some_and(live)) => {
                Some(mode_name(p.mode_for(path)))
            }
            _ => None,
        };
        let mode = local_mode.unwrap_or_else(|| {
            entry.map_or_else(
                || known.map_or("-", |k| k.mode.as_str()),
                |e| mode_name(e.mode),
            )
        });
        let changed = states.iter().any(|s| {
            matches!(*s, "modified" | "deleted_locally" | "local_commit") || staged_entry.is_some()
        });
        exclusive |= mode == "exclusive";
        if mode == "exclusive" && changed && !alone {
            match entry.and_then(|e| e.lock.as_ref()) {
                Some(l) if l.held_by(&me) => {}
                Some(l) => {
                    blocked += 1;
                    notes.push(format!("push blocked: locked by {}", l.holder()));
                    states.push("blocked_by_lock");
                }
                None if crate::lockcheck::holds_spelling(entries.values(), &me, path) => {}
                // A new file is published without a lock.
                None if off_branch(path) && !changed_off_branch.contains(path.as_str()) => {}
                None => {
                    needs_lock += 1;
                    notes.push("needs lock to push".into());
                    states.push("needs_lock");
                }
            }
        }
        if let Some(m) = resolve.get(path).filter(|_| changed) {
            needs_resolve += 1;
            let base = match m.base {
                0 => "no server revision".to_string(),
                base => format!("r{base}"),
            };
            notes.push(format!(
                "needs resolve: edited on {base}, locked at r{}",
                m.head
            ));
            states.push("needs_resolve");
        }
        json_files.push(serde_json::json!({
            "path": path,
            "mode": mode,
            "revision": known.and_then(|k| k.revision).filter(|r| *r != 0),
            "base_commit": known
                .filter(|_| crate::json_out::on())
                .map(|k| apart.base_of(path, k))
                .transpose()?
                .flatten(),
            "staged": stage,
            "states": states,
            "lock": lock_json,
        }));
        rows.push(vec![
            mode.to_string(),
            known
                .and_then(|k| k.revision)
                .map_or("-".to_string(), |r| match r {
                    0 => "local".to_string(),
                    r => format!("r{r}"),
                }),
            stage.to_string(),
            if notes.is_empty() {
                "clean".to_string()
            } else {
                notes.join(", ")
            },
            lock.unwrap_or_else(|| "-".into()),
            crate::sanitize::text(path).into_owned(),
        ]);
        // After the removal's row, which is the one a rename takes.
        if left {
            rows.push(
                [
                    mode,
                    "-",
                    "-",
                    "untracked",
                    "-",
                    &crate::sanitize::text(path),
                ]
                .map(str::to_string)
                .to_vec(),
            );
        }
    }
    if view.format != Format::Table {
        let line = view.branch.then(|| {
            let name = crate::branch::name(Some(ws));
            let up = LocalStore::open(ws).map(|s| s.upstream(&name).ok().flatten());
            if let Some(up) = &gone {
                return format!("{name}...origin/{up} [gone]");
            }
            match (up, unpublished.ahead) {
                (None, _) | (Some(None), _) => name,
                (Some(Some(up)), 0) => format!("{name}...origin/{up}"),
                (Some(Some(up)), n) => format!("{name}...origin/{up} [ahead {n}]"),
            }
        });
        let prefix = ws.repo_prefix(view.cwd, ".")?;
        return short_status::print(
            &short_rows,
            line.as_deref(),
            view.format,
            prefix.as_bytes(),
            true,
        );
    }
    if crate::json_out::on() {
        let branch = (!crate::branch::is_detached(Some(ws))).then(|| crate::branch::name(Some(ws)));
        crate::json_out::print(serde_json::json!({
            "branch": branch,
            "head": crate::branch::head_commit(Some(ws)),
            "detached": crate::branch::is_detached(Some(ws)),
            "files": json_files,
            "collisions": colliding,
            "exclusive_read_only": !alone && ws.exclusive_read_only(),
            "counts": {
                "staged": staged, "modified": modified, "behind": behind, "ahead": ahead,
                "unmerged": unmerged.len(), "new": new, "untracked": untracked,
                "locked_by_you": mine, "locked_by_others": theirs,
                "needs_lock": needs_lock, "blocked_by_lock": blocked,
                "needs_resolve": needs_resolve,
            },
            "upstream_gone": gone.is_some(),
            "unpublished_commits": unpublished.ahead,
        }));
        return Ok(());
    }
    join_moved_rows(&mut rows, &moves);
    // A renamed file is one staged change.
    staged -= moves.consumed.len().min(staged);
    if let Some(up) = &gone {
        println!(
            "Your branch is based on 'origin/{up}', but the upstream is gone.\n  (use \"pyn branch --unset-upstream\" to fix this up)"
        );
    }
    if alone {
        if rows.is_empty() {
            println!("nothing to commit, working tree clean");
        } else {
            println!(
                "{}",
                crate::status_color::pyn_table(
                    &["MODE", "STAGED", "STATE", "PATH"],
                    &without_server(rows)
                )
            );
            let unmerged = match unmerged.len() {
                0 => String::new(),
                n => format!("{n} unmerged, "),
            };
            println!("{staged} staged, {modified} modified, {unmerged}{untracked} untracked");
        }
        if exclusive {
            println!("exclusive rules take effect once this repository is on a server");
        }
        crate::collisions::print(&colliding);
        return Ok(());
    }
    if rows.is_empty() {
        println!("everything is up to date");
        print_unpublished(&unpublished);
        crate::collisions::print(&colliding);
        return Ok(());
    }
    println!(
        "{}",
        crate::status_color::pyn_table(&["MODE", "REV", "STAGED", "STATE", "LOCK", "PATH"], &rows)
    );
    let ahead = if commit.is_some() {
        format!("{ahead} ahead, ")
    } else {
        String::new()
    };
    let unmerged = if unmerged.is_empty() {
        String::new()
    } else {
        format!("{} unmerged, ", unmerged.len())
    };
    println!(
        "{staged} staged, {modified} modified, {behind} behind, {ahead}{unmerged}{new} new, \
         {untracked} untracked, {mine} locked by you, {theirs} locked by others"
    );
    if needs_lock + blocked > 0 {
        println!(
            "{} exclusive file(s) changed without your lock ({blocked} held by others); `pyn push` refuses them: take the lock with `pyn lock <path>`",
            needs_lock + blocked
        );
    }
    if needs_resolve > 0 {
        println!(
            "{needs_resolve} exclusive file(s) edited on an older revision than your lock; commit and push refuse them until you keep one side: \
             `pyn lock --keep-mine <path>` or `pyn lock --take-theirs <path>`"
        );
    }
    print_unpublished(&unpublished);
    crate::collisions::print(&colliding);
    Ok(())
}

/// The content `path` has in the newest server commit that `tip` (the branch's last commit if none) builds on.
pub(crate) fn under_head(
    store: &LocalStore,
    branch: &str,
    tip: Option<ObjectId>,
    path: &str,
) -> Result<Option<String>> {
    let versions = versions_under_head(store, branch, tip, path)?;
    Ok(versions.into_iter().next().map(|(content, _)| content))
}

/// The content and file mode `path` has in each newest server commit that `tip` builds on; more than one after a merge.
pub(crate) fn versions_under_head(
    store: &LocalStore,
    branch: &str,
    tip: Option<ObjectId>,
    path: &str,
) -> Result<Vec<(String, api::FileMode)>> {
    let tip = match tip {
        Some(tip) => Some(tip),
        None => store.tip(branch)?,
    };
    let Some(tip) = tip else {
        return Ok(Vec::new());
    };
    let bases = crate::local_switch::newest_known(store, &tip, &store.on_server()?)?;
    Ok(bases
        .iter()
        .filter_map(|base| version_at(store, base, path))
        .collect())
}

/// Whether one of `under` is the listed version.
pub(crate) fn is_under(under: &[(String, api::FileMode)], theirs: &api::FileEntry) -> bool {
    under
        .iter()
        .any(|(c, m)| theirs.content.as_deref() == Some(c) && *m == theirs.file_mode)
}

/// Tells an exclusive file that is at a revision of another line than the server's branch from one that is ahead of it.
struct Apart<'a> {
    ws: &'a Workspace,
    store: Option<&'a LocalStore>,
    lines: Lines<'a>,
    /// The last commit and its files, read when first asked for.
    committed: Option<(Option<ObjectId>, crate::local_store::Files)>,
    /// Where the files compared with are listed.
    listed: (&'a dyn Backend, Option<&'a str>),
    /// Their revisions and content ids, asked for when a file may be ahead of them.
    contents: Option<BTreeMap<String, (Option<u64>, String)>>,
    published_in_tip: std::cell::Cell<Option<bool>>,
}

impl Apart<'_> {
    /// Whether a listed version is other content or mode, and not only under a local commit of it.
    fn differs(
        &self,
        path: &str,
        known: &FileState,
        theirs: &api::FileEntry,
        committed_here: bool,
    ) -> Result<bool> {
        let listed = theirs.content.as_deref();
        if holds(known, theirs.mode, None, listed, theirs.file_mode) {
            return Ok(false);
        }
        if committed_here && let Some(store) = self.store {
            let branch = crate::branch::name(Some(self.ws));
            let under = versions_under_head(store, &branch, None, path)?;
            if is_under(&under, theirs) {
                return Ok(false);
            }
            // A merge can bring newer server commits, which leaves this branch's published version further back.
            if let Some(published) = store.published(&branch)?
                && let Some(version) = version_at(store, &published, path)
                && is_under(std::slice::from_ref(&version), theirs)
            {
                return Ok(!self.in_tip(store, &branch, published)?);
            }
        }
        Ok(true)
    }

    /// Whether the branch's tip contains its published commit, walked once.
    fn in_tip(&self, store: &LocalStore, branch: &str, published: ObjectId) -> Result<bool> {
        if let Some(found) = self.published_in_tip.get() {
            return Ok(found);
        }
        let found = store.ancestors(store.tip(branch)?)?.contains(&published);
        self.published_in_tip.set(Some(found));
        Ok(found)
    }

    /// The commit whose version of `path` the copy builds on: the recorded one, else the last commit if it has it.
    fn base_of(&mut self, path: &str, known: &FileState) -> Result<Option<String>> {
        if let Some(commit) = known.base_commit() {
            return Ok(Some(commit));
        }
        let (tip, files) = self.committed()?;
        let has = files.get(path.as_bytes());
        Ok(tip
            .filter(|_| has.is_some_and(|e| e.id.to_hex() == known.hash))
            .map(|tip| tip.to_hex()))
    }

    /// The last commit and its files, read once.
    fn committed(&mut self) -> Result<(Option<ObjectId>, &crate::local_store::Files)> {
        if self.committed.is_none() {
            let read = match self.store {
                Some(store) => {
                    let tip = store.tip(&crate::branch::name(Some(self.ws)))?;
                    (tip, crate::local_merge::flat(store, tip)?)
                }
                None => Default::default(),
            };
            self.committed = Some(read);
        }
        let (tip, files) = self.committed.get_or_insert_with(Default::default);
        Ok((*tip, files))
    }

    /// Whether `known` does not build on `revision`, which has a lower number; the last commit's own version counts as
    /// doing so.
    fn lacks(&mut self, path: &str, known: &FileState, revision: u64) -> Result<bool> {
        let Some(mine) = known.revision else {
            return Ok(false);
        };
        if !self.unsure(path, known)? {
            return Ok(false);
        }
        if self.lines.of(path, mine)?.is_none() {
            return Ok(true);
        }
        let (backend, commit) = self.listed;
        let contents = self.contents.get_or_insert_with(|| {
            let listed = backend.snapshot(commit).map(|(_, all)| all);
            let all = listed.unwrap_or_default().into_iter();
            all.map(|e| (e.path, (e.revision, e.content))).collect()
        });
        let content = contents.get(path).filter(|(r, _)| *r == Some(revision));
        let there = (revision, content.map(|(_, c)| c.as_str()));
        Ok(!self.lines.includes(path, mine, there)?)
    }

    /// Finds out about all the files [`Self::lacks`] has to know of, at once.
    fn ask(
        &mut self,
        state: &BTreeMap<String, FileState>,
        entries: &BTreeMap<String, api::FileEntry>,
    ) -> Result<()> {
        let mut wanted = Vec::new();
        for (path, known) in state {
            let there = entries.get(path).and_then(|e| e.revision);
            if let Some((there, mine)) = there.zip(known.revision)
                && there < mine
                && self.unsure(path, known)?
            {
                wanted.push((path.clone(), mine));
            }
        }
        self.lines.find(&wanted, &[])
    }

    /// Whether the file is an exclusive one that is not at the last commit's version.
    fn unsure(&mut self, path: &str, known: &FileState) -> Result<bool> {
        if !taken::is_exclusive(known) || known.legacy {
            return Ok(false);
        }
        let (_, committed) = self.committed()?;
        Ok(!taken::is_at(known, committed.get(path.as_bytes())))
    }
}

/// Fills in the revisions of files that were brought here while the server could not be asked.
fn find_revisions(
    backend: &dyn Backend,
    ws: &Workspace,
    state: &mut BTreeMap<String, FileState>,
) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(());
    };
    let Some(tip) = store.tip(&crate::branch::name(Some(ws)))? else {
        return Ok(());
    };
    for entry in crate::local_switch::entries_at(backend, &store, &tip)? {
        if let Some(known) = state.get_mut(&entry.path)
            && known.revision == Some(0)
            && known.hash == entry.content
        {
            known.revision = entry.revision;
        }
    }
    Ok(())
}

/// The status rows without the columns only a server fills: the revision and the lock.
fn without_server(rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .filter(|(n, _)| !matches!(n, 1 | 4))
                .map(|(_, cell)| cell)
                .collect()
        })
        .collect()
}

fn print_unpublished(unpublished: &Unpublished) {
    if unpublished.ahead > 0 {
        println!(
            "{} local commit(s) not yet published to the server",
            unpublished.ahead
        );
    }
}

/// Fetches files that are new or behind, or with `commit` brings every file to that commit's revision, removing files
/// it does not have. Refuses over a local change to a shared file; a changed exclusive one is left alone and reported.
pub fn update(
    backend: &dyn Backend,
    ws: &Workspace,
    only: &[String],
    commit: Option<&str>,
) -> Result<()> {
    let want = Request {
        only,
        commit,
        ..Default::default()
    };
    update_to(backend, ws, want, |plan| {
        refuse_older(backend, ws, plan, commit)
    })?;
    // What it cannot find out now is asked for when it is needed.
    let _ = crate::lines::learn(backend, ws, None, commit);
    Ok(())
}

fn update_to(
    backend: &dyn Backend,
    ws: &Workspace,
    want: Request<'_>,
    check: impl FnOnce(&Plan) -> Result<()>,
) -> Result<()> {
    refresh_read_only(backend, ws)?;
    let plan = Plan::make(backend, ws, want)?;
    check(&plan)?;
    plan.refuse("the update", false)?;
    let done = plan.apply(backend, ws, None)?;
    crate::local_store::refresh(backend, ws)?;
    // As after a commit that reached the server before this workspace recorded it.
    crate::staging::Index::drop_committed(ws)?;
    done.print();
    Ok(())
}

/// [`update`] to the commit a pull has brought in; an exclusive file that is here at a newer revision stays.
pub fn update_pulled(backend: &dyn Backend, ws: &Workspace, commit: &str) -> Result<()> {
    let want = Request {
        commit: Some(commit),
        keep_newer: true,
        ..Default::default()
    };
    update_to(backend, ws, want, |_| Ok(()))
}

/// How many of the commits a refused update leaves out are named.
const NAMED: usize = 10;

/// The newest commits of `from`'s history that the store has: `from` itself, unless no branch reaches it, as after
/// its branch was deleted; then the server is asked for each commit's parents.
fn stored_ancestors(
    backend: &dyn Backend,
    store: &LocalStore,
    from: ObjectId,
) -> Result<Vec<ObjectId>> {
    let (mut at, mut seen, mut held) = (vec![from], HashSet::new(), Vec::new());
    while let Some(id) = at.pop() {
        if !seen.insert(id) {
            continue;
        }
        if store.has(&id)? {
            held.push(id);
            continue;
        }
        for parent in backend.commit(&id.to_hex())?.parents {
            at.push(parse_id(&parent)?);
        }
    }
    Ok(held)
}

/// Refuses to bring shared files from a commit that lacks a server commit `HEAD` builds on: that would undo its changes.
fn refuse_older(
    backend: &dyn Backend,
    ws: &Workspace,
    plan: &Plan,
    commit: Option<&str>,
) -> Result<()> {
    let Some(store) = LocalStore::open(ws).filter(|s| !s.standalone()) else {
        return Ok(());
    };
    let brings = plan.brings();
    let branch = crate::branch::name(Some(ws));
    let Some(head) = store.tip(&branch)?.filter(|_| !brings.is_empty()) else {
        return Ok(());
    };
    let (source, server) = match commit {
        Some(commit) => (parse_id(commit)?, Vec::new()),
        None => {
            let api = backend.pyn_server("update")?;
            let name = match crate::branch::server_branch(Some(ws)) {
                Some(name) => name,
                None => crate::branch::server_default(api)?,
            };
            let listed = api.list_branches()?.into_iter().find(|b| b.name == name);
            let Some(tip) = listed.and_then(|b| b.commit) else {
                return Ok(());
            };
            (parse_id(&tip)?, vec![name])
        }
    };
    // Only the objects: the refs and the files stay as they are.
    if !store.has(&source)? {
        store.read_history(backend, &server)?;
    }
    let held = stored_ancestors(backend, &store, source)?;
    let contains = |id: &ObjectId| -> Result<bool> {
        for from in &held {
            if store.reaches(*from, id)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if contains(&head)? {
        return Ok(());
    }
    let mut lacking = Vec::new();
    for base in local_switch::newest_known(&store, &head, &store.on_server()?)? {
        if !contains(&base)? {
            lacking.push(base);
        }
    }
    if lacking.is_empty() {
        return Ok(());
    }
    let modes: BTreeMap<String, api::Mode> = backend
        .list_files()?
        .into_iter()
        .map(|e| (e.path, e.mode))
        .collect();
    let policy = store.declared_policy_at_tip(&branch)?;
    let (state, at_source) = (
        ws.load_state()?,
        backend.snapshot(Some(&source.to_hex()))?.1,
    );
    // The mode now, not the one at the source commit, which only speaks for a path nothing else knows.
    let shared = |path: &&str| {
        let now = modes.get(*path).copied();
        let now = now.or_else(|| policy.as_ref().map(|p| p.mode_for(path)));
        match now.or_else(|| at_source.iter().find(|e| e.path == *path).map(|e| e.mode)) {
            Some(mode) => mode == api::Mode::Shared,
            None => state.get(*path).is_none_or(|k| k.mode != "exclusive"),
        }
    };
    let paths: Vec<&str> = brings.into_iter().filter(shared).collect();
    if paths.is_empty() {
        return Ok(());
    }
    let had = store.reach(held.clone())?;
    let (mut at, mut seen, mut left_out) = (lacking, HashSet::new(), Vec::new());
    let mut next = 0;
    while let Some(id) = at.get(next).copied() {
        next += 1;
        if had.contains(&id) || !seen.insert(id) {
            continue;
        }
        let commit = store.repo().commit(&id)?;
        let message = String::from_utf8_lossy(&commit.message);
        let subject = crate::commit_format::subject_and_body(&message).0;
        left_out.push(format!(
            "\t{} {}",
            short(&id.to_hex()),
            crate::sanitize::text(&subject)
        ));
        at.extend(commit.parents);
    }
    let more = left_out.len().saturating_sub(NAMED);
    left_out.truncate(NAMED);
    if more > 0 {
        left_out.push(format!("\tand {more} more"));
    }
    let (kept, gone): (Vec<&str>, Vec<&str>) = paths
        .iter()
        .partition(|p| at_source.iter().any(|e| e.path == **p));
    let source = source.to_hex();
    let source = short(&source);
    let typed = |paths: &[&str]| -> Result<String> {
        let typed: Result<Vec<String>> = paths.iter().map(|p| taken::typed(ws, p)).collect();
        Ok(typed?.join(" "))
    };
    let mut ways = Vec::new();
    if !kept.is_empty() {
        ways.push(format!("\n\tpyn checkout {source} -- {}", typed(&kept)?));
    }
    if !gone.is_empty() {
        ways.push(format!("\n\tpyn rm -- {}", typed(&gone)?));
    }
    let merge = match commit {
        None => "\nhint: to merge what that branch has instead, run `pyn pull`",
        Some(_) => "",
    };
    Err(Exits(
        1,
        format!(
            "{source} lacks commits that HEAD builds on, so these shared files were not brought from it and \
             nothing was changed:\n\t{}\n\
             the commits it lacks:\n{}\n\
             hint: to take its copy on purpose, copy local changes aside, run the following and commit; that undoes \
             those commits' changes:{}{merge}",
            paths.join("\n\t"),
            left_out.join("\n"),
            ways.concat()
        ),
    )
    .into())
}

/// Revision, content and file mode of a path in a server commit.
pub(crate) type Published = (Option<u64>, String, api::FileMode);

/// Each path's server revision as of the published commit, when the local branch has merged that commit in: a path
/// local commits changed builds on that revision, so it is not behind it.
pub(crate) fn merged_revisions(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    tip: Option<ObjectId>,
) -> Result<BTreeMap<String, Published>> {
    let tip = match tip {
        Some(tip) => Some(tip),
        None => store.tip(branch)?,
    };
    let (Some(tip), Some(published)) = (tip, store.published(branch)?) else {
        return Ok(BTreeMap::new());
    };
    if !store.ancestors(Some(tip))?.contains(&published) {
        return Ok(BTreeMap::new());
    }
    let (_, snap) = backend.snapshot(Some(&published.to_hex()))?;
    Ok(snap
        .into_iter()
        .map(|e| (e.path, (e.revision, e.content, e.file_mode)))
        .collect())
}

fn local_changes(known: &FileState, path: &Path) -> Result<bool> {
    let (file_mode, bytes) = localfile::read(path)?;
    Ok(known.changed(file_mode, &bytes))
}

/// Whether the tracked copy of `path` is on disk, not staged and unchanged since its recorded revision.
pub fn unmodified(ws: &Workspace, path: &str) -> Result<bool> {
    let Some(known) = ws.load_state()?.remove(path) else {
        return Ok(false);
    };
    let target = ws.dest(path)?;
    if !localfile::exists(&target) || staging::Index::load(ws)?.entries.contains_key(path) {
        return Ok(false);
    }
    Ok(!local_changes(&known, &target)?)
}

/// Writes `head` over an unmodified copy once `lock` on it is granted against that revision.
pub fn fast_forward(
    backend: &dyn Backend,
    ws: &Workspace,
    head: &api::Revision,
    lock: &api::Lock,
) -> Result<()> {
    let entry = api::FileEntry {
        path: head.path.clone(),
        mode: api::Mode::Exclusive,
        revision: head.id,
        content: Some(head.content.clone()),
        file_mode: head.file_mode,
        lock: Some(lock.clone()),
    };
    crate::workspace_lock::take_for_locked(ws)?;
    let mut state = ws.load_state()?;
    state.insert(
        head.path.clone(),
        fetch(
            backend,
            ws,
            &entry,
            (head.id, &Seen::at(ws, &head.path)?),
            lock.holder(),
        )?,
    );
    ws.save_state(&state)?;
    crate::local_store::refresh(backend, ws)
}

/// [`fast_forward`] for a copy that has no changes of its own; false, with the copy as it is, once it has some.
pub fn fast_forward_unmodified(
    backend: &dyn Backend,
    ws: &Workspace,
    head: &api::Revision,
    lock: &api::Lock,
) -> Result<bool> {
    crate::workspace_lock::take_for_locked(ws)?;
    if !unmodified(ws, &head.path)? || committed(ws, &head.path)? {
        return Ok(false);
    }
    // A large file takes a while, so it is brought beside the copy and the copy is looked at again.
    let cache = ws.dir.join("local_only").join("cache");
    std::fs::create_dir_all(&cache)?;
    let incoming = cache.join(format!("locked-{}", std::process::id()));
    let placed = (|| {
        let (_, hash) = backend.download(&head.path, head.id, &incoming)?;
        if !unmodified(ws, &head.path)? {
            return Ok(false);
        }
        let entry = api::FileEntry {
            path: head.path.clone(),
            mode: api::Mode::Exclusive,
            revision: head.id,
            content: Some(head.content.clone()),
            file_mode: head.file_mode,
            lock: Some(lock.clone()),
        };
        let target = ws.dest_with_parents(&head.path)?;
        set_read_only(&target, false)?;
        crate::platform::replace_file(&incoming, &target)
            .with_context(|| format!("writing {}", target.display()))?;
        let file = self::placed(ws, &entry, &target, (head.id, hash), lock.holder())?;
        let mut state = ws.load_state()?;
        state.insert(head.path.clone(), file);
        ws.save_state(&state)?;
        Ok(true)
    })();
    let _ = std::fs::remove_file(&incoming);
    if matches!(placed, Ok(true)) {
        crate::local_store::refresh(backend, ws)?;
    }
    placed
}

/// Whether an unpublished local commit changed `path`.
fn committed(ws: &Workspace, path: &str) -> Result<bool> {
    let Some(store) = LocalStore::open(ws) else {
        return Ok(false);
    };
    let unpublished = store.unpublished(&crate::branch::name(Some(ws)))?;
    Ok(unpublished.paths.contains_key(path))
}

pub fn after_lock(ws: &Workspace, path: &str) -> Result<()> {
    set_read_only(&ws.dest(path)?, false)
}

/// `pyn edit`: makes the read-only exclusive files at `paths` (files or folders) writable, with no server and no lock.
pub fn edit(ws: &Workspace, paths: &[String]) -> Result<()> {
    let state = ws.load_state()?;
    for path in paths {
        let under = format!("{}/", path.trim_end_matches('/'));
        let hits: Vec<&String> = state
            .keys()
            .filter(|p| *p == path || p.starts_with(&under) || path.is_empty())
            .collect();
        if hits.is_empty() {
            bail!("'{path}' is not a file pyn tracks in this workspace");
        }
        for hit in hits {
            let target = ws.dest(hit)?;
            if state.get(hit).is_none_or(|k| k.mode != "exclusive") {
                println!("{hit} is shared and already writable");
            } else if !localfile::exists(&target) {
                bail!("{hit} is not in the work tree; run `pyn update` first");
            } else if !std::fs::metadata(&target)?.permissions().readonly() {
                println!("{hit} is already writable");
            } else {
                set_read_only(&target, false)?;
                println!(
                    "{hit} is writable; it is still exclusive, so publishing needs the lock: `pyn lock {hit}`"
                );
            }
        }
    }
    Ok(())
}

pub fn after_unlock(ws: &Workspace, path: &str) -> Result<()> {
    if ws
        .load_state()?
        .get(path)
        .is_some_and(|k| k.mode == "exclusive")
    {
        ws.lock_down(&ws.dest(path)?)?;
    }
    Ok(())
}

/// Records the new revision, and makes an exclusive file read-only again now that its lock is gone.
pub fn after_commit(
    backend: &dyn Backend,
    ws: &Workspace,
    path: &str,
    revision: Option<u64>,
    hash: &str,
    file_mode: api::FileMode,
    commit: &str,
) -> Result<()> {
    after_commits(backend, ws, &[(path, revision, hash, file_mode)])?;
    let mut state = ws.load_state()?;
    if let Some(known) = state.get_mut(path) {
        known.base = Some(BaseCommit {
            commit: commit.to_string(),
            hash: hash.to_string(),
        });
    }
    ws.save_state(&state)
}

/// After a push: the pushed paths, and those whose mode the server now reports differently (a pushed policy change),
/// take the server's mode and lock, and the read-only bit follows them as after an update.
pub fn after_push(backend: &dyn Backend, ws: &Workspace, pushed: &BTreeSet<&str>) -> Result<()> {
    let me = backend.whoami()?;
    let mut state = ws.load_state()?;
    for entry in backend.list_files()? {
        let Some(known) = state.get_mut(&entry.path) else {
            continue;
        };
        let mode = mode_name(entry.mode);
        if known.mode == mode && !pushed.contains(entry.path.as_str()) {
            continue;
        }
        known.set_mode(mode);
        let target = ws.dest(&entry.path)?;
        if localfile::exists(&target) {
            set_read_only(&target, wants_read_only(ws, &entry, &me))?;
        }
    }
    ws.save_state(&state)
}

/// `after_push` for pushed paths that are all shared: they take that mode and stay writable, whatever the locks.
pub fn after_shared_push<'a>(ws: &Workspace, pushed: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut state = ws.load_state()?;
    for path in pushed {
        let Some(known) = state.get_mut(path) else {
            continue;
        };
        known.set_mode(mode_name(api::Mode::Shared));
        set_read_only(&ws.dest(path)?, false)?;
    }
    ws.save_state(&state)
}

/// `after_commit` for many paths, reading and writing the workspace state once.
pub fn after_commits(
    backend: &dyn Backend,
    ws: &Workspace,
    revisions: &[(&str, Option<u64>, &str, api::FileMode)],
) -> Result<()> {
    after_commits_listed(backend, ws, revisions, None)
}

/// `after_commits` with the server's mode of each listed path, when they were already read.
pub fn after_commits_listed(
    backend: &dyn Backend,
    ws: &Workspace,
    revisions: &[(&str, Option<u64>, &str, api::FileMode)],
    mut listed: Option<BTreeMap<String, api::Mode>>,
) -> Result<()> {
    let mut state = ws.load_state()?;
    for &(path, revision, hash, file_mode) in revisions {
        let mode = match state.get(path) {
            Some(k) => k.mode.clone(),
            None => {
                let listed = match &mut listed {
                    Some(listed) => listed,
                    None => listed.insert(
                        backend
                            .list_files()?
                            .into_iter()
                            .map(|e| (e.path, e.mode))
                            .collect(),
                    ),
                };
                listed
                    .get(path)
                    .map_or_else(|| "shared".to_string(), |m| mode_name(*m).to_string())
            }
        };
        if mode == "exclusive" {
            ws.lock_down(&ws.dest(path)?)?;
        }
        state.insert(
            path.to_string(),
            FileState {
                revision,
                hash: hash.to_string(),
                legacy: false,
                mode,
                file_mode,
                base: None,
                exclusive_hash: None,
            },
        );
    }
    ws.save_state(&state)
}
