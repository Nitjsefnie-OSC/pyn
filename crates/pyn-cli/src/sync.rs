//! Keeping a workspace and the server in step: cloning, reporting differences and fetching newer revisions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use pyn_proto as api;

use crate::backend::Backend;
use crate::client::Api;
use crate::local_commit::{Change, Unpublished};
use crate::local_store::LocalStore;
use crate::local_store::parse_id;
use crate::local_sync::{Pinned, is_code};
use crate::localfile;
use crate::lock_view::LockView;
use crate::short_status::{self, Format, Row};
use crate::snapshot::short;
use crate::staging;
use crate::workspace::{FileState, Settings, Workspace, set_read_only};
use crate::{packed, transfer, workspace};
use pyn_gitwork::Pathspec;
use pyn_object::Kind;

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

pub fn fetch(
    backend: &dyn Backend,
    ws: &Workspace,
    entry: &api::FileEntry,
    revision: u64,
    me: &str,
) -> Result<FileState> {
    let target = ws.dest_with_parents(&entry.path)?;
    set_read_only(&target, false)?;
    let (_, hash) = backend.download(&entry.path, Some(revision), &target)?;
    placed(ws, entry, &target, (revision, hash), me)
}

/// Writes the downloaded file `staged` as the file of `entry`.
pub fn place_file(
    ws: &Workspace,
    entry: &api::FileEntry,
    staged: &Path,
    found: (u64, String),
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
    placed(ws, entry, &target, (0, String::new()), me).map(drop)
}

/// The state of a file just written to `target`, once its mode and read-only bit are applied.
fn placed(
    ws: &Workspace,
    entry: &api::FileEntry,
    target: &Path,
    (revision, hash): (u64, String),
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
    })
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
                entry.revision = Some(s.revision);
                entry.mode = s.mode;
                entry.file_mode = s.file_mode;
            }
            None => entry.revision = None,
        }
    }
    let listed: BTreeSet<String> = entries.iter().map(|e| e.path.clone()).collect();
    entries.extend(
        snap.values()
            .filter(|s| !listed.contains(&s.path))
            .map(|s| api::FileEntry {
                path: s.path.clone(),
                mode: s.mode,
                revision: Some(s.revision),
                file_mode: s.file_mode,
                lock: None,
            }),
    );
    Ok(entries)
}

fn live_paths(entries: &[api::FileEntry]) -> impl Iterator<Item = &str> {
    entries
        .iter()
        .filter(|e| e.revision.is_some())
        .map(|e| e.path.as_str())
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
    let state = match packed {
        Some(api) => {
            let at = commit.map_or_else(|| crate::branch::name(Some(&ws)), str::to_string);
            clone_packed(backend, api, &ws, (at, commit), &me)?
        }
        None => {
            let mut state = BTreeMap::new();
            for entry in entries.unwrap_or_default() {
                let Some(revision) = entry.revision else {
                    continue;
                };
                state.insert(
                    entry.path.clone(),
                    fetch(backend, &ws, &entry, revision, &me)?,
                );
            }
            state
        }
    };
    ws.save_state(&state)?;
    match packed {
        Some(_) => crate::local_store::refresh_fetched(&ws)?,
        None => crate::local_store::refresh(backend, &ws)?,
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
    store.move_fetched(fetched.heads, &branch)?;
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
        let Some(revision) = entry.revision else {
            continue;
        };
        match stored.place(ws, entry, revision, me)? {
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
        let (_, hash) = transfer::download(api, &entry.path, Some(*revision), &target)?;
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
struct Stored<'a> {
    store: &'a LocalStore,
    files: crate::local_store::Files,
}

impl<'a> Stored<'a> {
    fn at(store: &'a LocalStore, pinned: &Pinned) -> Result<Self> {
        let tree = store.tree_of(Some(pinned.commit))?;
        let files = store
            .repo()
            .flatten_work(tree.as_ref(), &Pathspec::default())?;
        Ok(Self { store, files })
    }

    /// Writes `entry` at `revision` from the store; `None` when the store lacks its blob.
    fn place(
        &self,
        ws: &Workspace,
        entry: &api::FileEntry,
        revision: u64,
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
    let live = entries.values().filter(|e| e.revision.is_some());
    let on_branch = crate::lockcheck::fold_keys(live.clone().map(|e| e.path.as_str()));
    let mut colliding = pyn_object::fold_groups(live.map(|e| e.path.as_str()));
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
        .any(|(p, k)| k.revision == 0 && entries.get(p).is_some_and(|e| e.revision.is_some()))
    {
        find_revisions(backend, ws, &mut state)?;
    }
    let resolve = crate::stale_edit::pending(ws)?;
    let index = staging::Index::load(ws)?;
    let local: BTreeSet<String> = ws.scan()?.into_iter().collect();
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
            e.revision.is_none()
                || state.contains_key(p)
                || local.contains(p)
                || index.entries.contains_key(p)
                || unpublished.paths.contains_key(p)
        });
        if commit.is_none() {
            entries.values_mut().for_each(|e| e.revision = None);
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
        let on_disk = ws.has(path);
        let mut notes: Vec<String> = Vec::new();
        let mut states: Vec<&str> = Vec::new();
        let mut work = ' ';
        let staged_entry = index.entries.get(path);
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
                if dirty(file_mode, &bytes) {
                    notes.push("modified".into());
                    states.push("modified");
                    work = 'M';
                    modified += 1;
                }
                let theirs = entry.and_then(|e| e.revision);
                match (commit, theirs) {
                    (None, Some(head)) if head > k.revision => {
                        notes.push(format!("behind (head r{head})"));
                        states.push("behind");
                        behind += 1;
                    }
                    (Some(c), Some(rev)) if rev > k.revision => {
                        notes.push(format!("behind ({} has r{rev})", short(c)));
                        states.push("behind");
                        behind += 1;
                    }
                    (Some(c), Some(rev)) if rev < k.revision => {
                        notes.push(format!("ahead ({} has r{rev})", short(c)));
                        states.push("ahead");
                        ahead += 1;
                    }
                    (Some(c), None) if entry.is_some() => {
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
                let on_server = entry.is_some_and(|e| e.revision.is_some());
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
                if entry.is_some_and(|e| e.revision.is_some()) {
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
        let (x, y) = match unmerged.get(path) {
            Some(why) if why == "both added" => ('A', 'A'),
            Some(_) => ('U', 'U'),
            None if work == '?' => ('?', '?'),
            None => (index_column, work),
        };
        if (x, y) != (' ', ' ') {
            short_rows.push(Row {
                x,
                y,
                path: path.clone().into_bytes(),
                from: None,
            });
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
            Some(p) if alone || (local_only && entry.is_none_or(|e| e.revision.is_none())) => {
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
            notes.push(format!(
                "needs resolve: edited on r{}, locked at r{}",
                m.base, m.head
            ));
            states.push("needs_resolve");
        }
        json_files.push(serde_json::json!({
            "path": path,
            "mode": mode,
            "revision": known.map(|k| k.revision).filter(|r| *r != 0),
            "staged": stage,
            "states": states,
            "lock": lock_json,
        }));
        rows.push(vec![
            mode.to_string(),
            known.map_or("-".to_string(), |k| match k.revision {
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
            && known.revision == 0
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
/// it does not have. Anything with local changes is left alone and reported.
pub fn update(
    backend: &dyn Backend,
    ws: &Workspace,
    only: &[String],
    commit: Option<&str>,
) -> Result<()> {
    update_pinned(backend, ws, only, commit, None)
}

/// Checks every selected path before the first change, counting the unchanged files this update removes.
fn check_incoming(
    ws: &Workspace,
    state: &BTreeMap<String, FileState>,
    entries: &[api::FileEntry],
    only: &[String],
    kept: impl Fn(&str) -> bool,
) -> Result<()> {
    let selected = |p: &str| only.is_empty() || only.iter().any(|o| o == p);
    let chosen = || entries.iter().filter(|e| selected(&e.path));
    let live = || {
        chosen()
            .filter(|e| e.revision.is_some())
            .map(|e| e.path.as_str())
    };
    let staying: BTreeSet<&str> = live().collect();
    let mut removed = BTreeSet::new();
    for (path, known) in state {
        if !selected(path) || staying.contains(path.as_str()) || kept(path) {
            continue;
        }
        let target = ws.abs(path);
        if !ws.has(path) || !local_changes(known, &target)? {
            removed.insert(path.as_str());
        }
    }
    ws.check_replacing(chosen().map(|e| e.path.as_str()), live(), &removed)
}

/// `update`; with `pinned` (the server head a fetch just brought, for `commit` `None`) the files come from its
/// listing and the blobs from the store where it holds them.
pub(crate) fn update_pinned(
    backend: &dyn Backend,
    ws: &Workspace,
    only: &[String],
    commit: Option<&str>,
    pinned: Option<&Pinned>,
) -> Result<()> {
    refresh_read_only(backend, ws)?;
    let me = backend.whoami()?;
    let mut state = ws.load_state()?;
    let index = staging::Index::load(ws)?;
    let (mut updated, mut removed, mut skipped) = (0, 0, Vec::new());
    let pinned = pinned.filter(|_| commit.is_none());
    let mut entries = match pinned {
        Some(p) => p.files.clone(),
        None => entries_at(backend, commit)?,
    };
    // Files that leave the commit go first, so a folder can take a file's place or a file a folder's.
    entries.sort_by_key(|e| e.revision.is_some());
    let opened = pinned.and_then(|_| LocalStore::open(ws));
    let stored = match (&opened, pinned) {
        (Some(store), Some(p)) => Some(Stored::at(store, p)?),
        _ => None,
    };
    let held = match LocalStore::open(ws) {
        Some(store) => store.unpublished(&crate::branch::name(Some(ws)))?.paths,
        None => BTreeMap::new(),
    };
    check_incoming(ws, &state, &entries, only, |p| {
        held.contains_key(p) || index.entries.contains_key(p)
    })?;
    // What the workspace tracks afterwards: the selected live files, those left alone and uncommitted work.
    let selected = |p: &String| only.is_empty() || only.contains(p);
    ws.check_collisions(
        live_paths(&entries)
            .filter(|p| only.is_empty() || only.iter().any(|o| o == p))
            .chain(
                state
                    .keys()
                    .filter(|p| {
                        !selected(p) || held.contains_key(*p) || index.entries.contains_key(*p)
                    })
                    .map(String::as_str),
            ),
    )?;
    let merged_in = merged_revisions(backend, ws, &held)?;
    if commit.is_none() {
        let listed: BTreeSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        let gone: Vec<String> = state
            .keys()
            .filter(|p| !listed.contains(p.as_str()))
            .filter(|p| only.is_empty() || only.contains(p))
            .cloned()
            .collect();
        ws.check_paths(&gone)?;
        for path in gone {
            if index.entries.contains_key(&path) || held.contains_key(&path) {
                continue;
            }
            let target = ws.dest(&path)?;
            let Some(known) = state.get(&path) else {
                continue;
            };
            if localfile::exists(&target) && local_changes(known, &target)? {
                skipped.push(format!(
                    "{path}: local changes; it was deleted on the server"
                ));
                continue;
            }
            set_read_only(&target, false)?;
            let _ = std::fs::remove_file(&target);
            state.remove(&path);
            removed += 1;
        }
    }
    for entry in entries {
        if !only.is_empty() && !only.contains(&entry.path) {
            continue;
        }
        if held.contains_key(&entry.path) {
            let merged = merged_in.get(&entry.path).copied().unwrap_or(0);
            if let (Some(head), Some(known)) = (entry.revision, state.get_mut(&entry.path))
                && known.revision.max(merged) >= head
            {
                known.revision = known.revision.max(head);
                continue;
            }
            skipped.push(format!(
                "{}: committed locally and not yet published",
                entry.path
            ));
            continue;
        }
        if index.entries.contains_key(&entry.path) {
            skipped.push(format!(
                "{}: staged; commit it or `pyn restore --staged` it first",
                entry.path
            ));
            continue;
        }
        let Some(head) = entry.revision else {
            if let (Some(c), Some(known)) = (commit, state.get(&entry.path)) {
                let target = ws.dest(&entry.path)?;
                if localfile::exists(&target) && local_changes(known, &target)? {
                    skipped.push(format!(
                        "{}: local changes; not in {}",
                        entry.path,
                        short(c)
                    ));
                } else {
                    set_read_only(&target, false)?;
                    let _ = std::fs::remove_file(&target);
                    state.remove(&entry.path);
                    removed += 1;
                }
            }
            continue;
        };
        let target = ws.dest(&entry.path)?;
        let on_disk = localfile::exists(&target);
        match state.get(&entry.path) {
            Some(k) if k.revision == head => {
                set_read_only(&target, wants_read_only(ws, &entry, &me))?;
                if let Some(k) = state.get_mut(&entry.path) {
                    k.mode = mode_name(entry.mode).to_string();
                }
                continue;
            }
            Some(k) if on_disk && local_changes(k, &target)? => {
                skipped.push(format!(
                    "{}: local changes; r{head} is available",
                    entry.path
                ));
                continue;
            }
            None if on_disk => {
                skipped.push(format!(
                    "{}: a file is already there that pyn does not track",
                    entry.path
                ));
                continue;
            }
            _ => {}
        }
        let from_store = match &stored {
            Some(stored) => stored.place(ws, &entry, head, &me)?,
            None => None,
        };
        let file = match from_store {
            Some(file) => file,
            None => fetch(backend, ws, &entry, head, &me)?,
        };
        state.insert(entry.path.clone(), file);
        updated += 1;
    }
    ws.save_state(&state)?;
    match pinned {
        Some(_) => crate::local_store::refresh_fetched(ws)?,
        None => crate::local_store::refresh(backend, ws)?,
    }
    if removed > 0 {
        println!("updated {updated} file(s), removed {removed}");
    } else {
        println!("updated {updated} file(s)");
    }
    for line in skipped {
        println!("skipped {line}");
    }
    Ok(())
}

/// Each path's server revision as of the published commit, when the local branch has merged that commit in: a path
/// local commits changed builds on that revision, so it is not behind it.
fn merged_revisions(
    backend: &dyn Backend,
    ws: &Workspace,
    held: &BTreeMap<String, Change>,
) -> Result<BTreeMap<String, u64>> {
    let Some(store) = LocalStore::open(ws).filter(|_| !held.is_empty()) else {
        return Ok(BTreeMap::new());
    };
    let branch = crate::branch::name(Some(ws));
    let (Some(tip), Some(published)) = (store.tip(&branch)?, store.published(&branch)?) else {
        return Ok(BTreeMap::new());
    };
    if !store.ancestors(Some(tip))?.contains(&published) {
        return Ok(BTreeMap::new());
    }
    let (_, snap) = backend.snapshot(Some(&published.to_hex()))?;
    Ok(snap.into_iter().map(|e| (e.path, e.revision)).collect())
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
        revision: Some(head.id),
        file_mode: head.file_mode,
        lock: Some(lock.clone()),
    };
    crate::workspace_lock::take_for_locked(ws)?;
    let mut state = ws.load_state()?;
    state.insert(
        head.path.clone(),
        fetch(backend, ws, &entry, head.id, lock.holder())?,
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
        let (_, hash) = backend.download(&head.path, Some(head.id), &incoming)?;
        if !unmodified(ws, &head.path)? {
            return Ok(false);
        }
        let entry = api::FileEntry {
            path: head.path.clone(),
            mode: api::Mode::Exclusive,
            revision: Some(head.id),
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
    revision: u64,
    hash: &str,
    file_mode: api::FileMode,
) -> Result<()> {
    after_commits(backend, ws, &[(path, revision, hash, file_mode)])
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
        known.mode = mode.to_string();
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
        known.mode = mode_name(api::Mode::Shared).to_string();
        set_read_only(&ws.dest(path)?, false)?;
    }
    ws.save_state(&state)
}

/// `after_commit` for many paths, reading and writing the workspace state once.
pub fn after_commits(
    backend: &dyn Backend,
    ws: &Workspace,
    revisions: &[(&str, u64, &str, api::FileMode)],
) -> Result<()> {
    after_commits_listed(backend, ws, revisions, None)
}

/// `after_commits` with the server's mode of each listed path, when they were already read.
pub fn after_commits_listed(
    backend: &dyn Backend,
    ws: &Workspace,
    revisions: &[(&str, u64, &str, api::FileMode)],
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
            },
        );
    }
    ws.save_state(&state)
}
