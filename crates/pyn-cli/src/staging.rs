//! The staging index of a pyn server workspace: `add`, `restore --staged` and `commit` of the staged changes.
//!
//! The index is `.pyn/local_only/state/index.toml` and the staged content is kept beside it in
//! `.pyn/local_only/staged/<blob id>`, so edits made after `add` stay unstaged. Nothing here is sent to the server
//! until `commit`, which sends the whole staged set as one changeset. A staged deletion has no content.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use pyn_gitwork::{MagicSet, Pathspec, PathspecOptions};
use pyn_proto as api;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::edit_base::Taking;
use crate::git_home::GitCommitArgs;
use crate::local_commit::{self, Made, Staged};
use crate::local_store::LocalStore;
use crate::lock_view::LockView;
use crate::policy::{POLICY_PATH, Policy};
use crate::quiet::say;
use crate::restore_notes;
use crate::workspace::{FileState, Workspace, hash_of, set_read_only};
use crate::{branch, localfile, sync};

const INDEX_VERSION: u32 = 1;

/// A staged file: its content (by blob id), its mode, and the revision the workspace was at when it was staged.
/// A deletion has an empty `hash` and the mode and revision of the file removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub hash: String,
    pub file_mode: api::FileMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<u64>,
    /// The commit of `base_revision`'s content, for a shared path whose state recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
}

impl Entry {
    /// Whether the file on disk, with this mode and content, differs from what is staged.
    pub fn differs(&self, file_mode: api::FileMode, bytes: &[u8]) -> bool {
        self.deleted
            || self.hash != hash_of(bytes)
            || localfile::mode_differs(self.file_mode, file_mode)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct IndexFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Default)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
}

fn index_path(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only/state/index.toml")
}

/// What to do about an index that cannot be read; the content it stages is only in files named by their hash.
fn advice(ws: &Workspace) -> String {
    format!(
        "{} is damaged; delete it and stage your changes again with `pyn add`; the files in the working tree are as you left them",
        index_path(ws).display()
    )
}

fn staged_dir(ws: &Workspace) -> PathBuf {
    ws.dir.join("local_only/staged")
}

/// Where the staged content with this blob id is kept.
pub fn content_path(ws: &Workspace, hash: &str) -> PathBuf {
    staged_dir(ws).join(hash)
}

/// Uploads the staged content of `files`, each a path and what is staged there.
pub(crate) fn upload_staged(
    backend: &dyn Backend,
    ws: &Workspace,
    files: &[(&String, &Entry)],
) -> Result<()> {
    let files: Vec<_> = files
        .iter()
        .map(|(path, staged)| {
            let content = content_path(ws, &staged.hash);
            (staged.hash.clone(), path.as_str(), content)
        })
        .collect();
    localfile::upload_all(backend, &files)
}

impl Index {
    pub fn load(ws: &Workspace) -> Result<Self> {
        match std::fs::read_to_string(index_path(ws)) {
            Ok(text) => {
                if text.trim().is_empty() {
                    bail!("{}", advice(ws));
                }
                let file: IndexFile = toml::from_str(&text).with_context(|| advice(ws))?;
                if file.version > INDEX_VERSION {
                    bail!(
                        "the staging index is version {}, newer than this pyn understands",
                        file.version
                    );
                }
                Ok(Self {
                    entries: file.entries,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Writes the index (or removes its file when nothing is staged) and drops staged content nothing refers to.
    pub fn save(&self, ws: &Workspace) -> Result<()> {
        let path = index_path(ws);
        if self.entries.is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let text = toml::to_string_pretty(&IndexFile {
                version: INDEX_VERSION,
                entries: self.entries.clone(),
            })?;
            crate::platform::write_whole(&path, text.as_bytes())
                .with_context(|| format!("writing {}", path.display()))?;
        }
        self.prune(ws)
    }

    /// Forgets the staged entries that the files last committed here have already.
    pub fn drop_committed(ws: &Workspace) -> Result<()> {
        let (mut index, state) = (Self::load(ws)?, ws.load_state()?);
        let before = index.entries.len();
        index.entries.retain(|path, staged| match state.get(path) {
            Some(k) => staged.deleted || k.hash != staged.hash || k.file_mode != staged.file_mode,
            None => !staged.deleted,
        });
        if index.entries.len() != before {
            index.save(ws)?;
        }
        Ok(())
    }

    /// Removes what a killed command left of the staging area; only under the workspace's lock.
    pub fn sweep(ws: &Workspace) {
        if let Ok(index) = Self::load(ws) {
            let _ = index.prune(ws);
        }
    }

    fn prune(&self, ws: &Workspace) -> Result<()> {
        let keep: BTreeSet<&str> = self.entries.values().map(|e| e.hash.as_str()).collect();
        let at = staged_dir(ws);
        // Files behind a link are not ours to remove.
        if crate::platform::refuse_linked_state(&at).is_err() {
            return Ok(());
        }
        let Ok(dir) = std::fs::read_dir(at) else {
            return Ok(());
        };
        for file in dir.flatten() {
            if !keep.contains(file.file_name().to_string_lossy().as_ref()) {
                let _ = std::fs::remove_file(file.path());
            }
        }
        Ok(())
    }

    /// Stages `entry` at `path`. As in git, it takes the place of a file where its folders are and of files below it.
    pub(crate) fn put(&mut self, state: &BTreeMap<String, FileState>, path: String, entry: Entry) {
        self.make_room(state, &path);
        self.entries.insert(path, entry);
    }

    /// Takes the staged change of `path` back, so that the index has there what the last commit has.
    pub(crate) fn unstage(&mut self, state: &BTreeMap<String, FileState>, path: &str) {
        self.entries.remove(path);
        if state.contains_key(path) {
            self.make_room(state, path);
        }
    }

    fn make_room(&mut self, state: &BTreeMap<String, FileState>, path: &str) {
        let mut displaced = nested(state, path);
        displaced.extend(nested(&self.entries, path));
        for other in displaced {
            match state.get(&other) {
                Some(known) => self.entries.insert(
                    other,
                    Entry {
                        hash: String::new(),
                        file_mode: known.file_mode,
                        base_revision: known.revision,
                        base_commit: known.write_base(),
                        deleted: true,
                    },
                ),
                None => self.entries.remove(&other),
            };
        }
    }

    /// Forgets the staged entries for `paths`, as after a commit of exactly those paths.
    pub fn forget(ws: &Workspace, paths: &[String]) -> Result<()> {
        let mut index = Self::load(ws)?;
        let before = index.entries.len();
        index.entries.retain(|p, _| !paths.contains(p));
        if index.entries.len() != before {
            index.save(ws)?;
        }
        Ok(())
    }
}

/// The paths of `map` that cannot be files beside a file at `path`: a folder of it, or anything below it.
fn nested<V>(map: &BTreeMap<String, V>, path: &str) -> BTreeSet<String> {
    let below = format!("{path}/");
    let above = path.match_indices('/').filter_map(|(at, _)| path.get(..at));
    above
        .filter(|folder| map.contains_key(*folder))
        .map(str::to_string)
        .chain(
            map.range(below.clone()..)
                .map(|(p, _)| p.clone())
                .take_while(|p| p.starts_with(&below)),
        )
        .collect()
}

pub(crate) fn store(ws: &Workspace, hash: &str, bytes: &[u8]) -> Result<()> {
    let dir = staged_dir(ws);
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(hash);
    if !target.exists() {
        crate::platform::write_whole(&target, bytes)
            .with_context(|| format!("writing {}", target.display()))?;
    }
    Ok(())
}

/// The pathspecs named on the command line; none means everything.
struct Specs {
    spec: Pathspec,
}

impl Specs {
    fn resolve(ws: &Workspace, cwd: &Path, args: &[String]) -> Result<Self> {
        let refused = MagicSet {
            attr: true,
            ..MagicSet::default()
        };
        let options = (PathspecOptions::default(), refused, None);
        let spec = crate::pathspec::parse(ws, cwd, args, options, false, crate::usage_error)?;
        Ok(Self { spec })
    }

    fn matches(&self, path: &str) -> bool {
        self.spec.matches(path.as_bytes())
    }

    /// Fails for a name that matches nothing known or staged and is not a file on disk, as `git add` does.
    fn require_seen<'a>(
        &self,
        ws: &Workspace,
        seen: impl Iterator<Item = &'a str> + Clone,
    ) -> Result<()> {
        let spec = &self.spec;
        for n in 0..spec.len() {
            let text = spec.item_path(n);
            if spec.item_is_exclude(n)
                || text.is_empty()
                || seen
                    .clone()
                    .any(|p| spec.item_match(n, p.as_bytes()).is_some())
            {
                continue;
            }
            let named = String::from_utf8_lossy(text);
            if let Some(tree) = ws.other_tree_at(&named) {
                bail!(
                    "pathspec '{}' is in {}, another work tree",
                    String::from_utf8_lossy(spec.original(n)),
                    tree.display()
                );
            }
            if let Some(link) = crate::links::holding(&crate::links::paths(ws), &named) {
                bail!("Pathspec '{named}' is in submodule '{link}'");
            }
            let on_disk = std::fs::symlink_metadata(ws.abs(&named)).is_ok();
            if spec.item_is_pattern(n) || !on_disk {
                bail!(
                    "pathspec '{}' did not match any files",
                    String::from_utf8_lossy(spec.original(n))
                );
            }
        }
        Ok(())
    }
}

pub struct AddArgs {
    pub paths: Vec<String>,
    pub update: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub force: bool,
    /// Stage only files the last commit does not have.
    pub new_only: bool,
}

enum Op {
    Put {
        file_mode: api::FileMode,
        bytes: Vec<u8>,
    },
    /// The file is gone from disk: stage its removal.
    Delete { file_mode: api::FileMode },
    /// The file is back to what the last commit has, so nothing is staged for it.
    Unstage,
}

struct Plan {
    ops: BTreeMap<String, Op>,
    ignored: Vec<String>,
}

fn plan(ws: &Workspace, index: &Index, specs: &Specs, args: &AddArgs) -> Result<Plan> {
    for n in (0..specs.spec.len()).filter(|n| !specs.spec.item_is_exclude(*n)) {
        if ws.beyond_link(&String::from_utf8_lossy(specs.spec.item_path(n))) {
            let typed = String::from_utf8_lossy(specs.spec.original(n));
            bail!("pathspec '{typed}' is beyond a symbolic link");
        }
    }
    let state = ws.load_state()?;
    let held: BTreeSet<String> = crate::unmerged::recorded(ws)?.into_keys().collect();
    let mut conflicted = crate::merging::conflicted(ws);
    conflicted.extend(held.iter().cloned());
    let mut ops = BTreeMap::new();
    let mut ignored = Vec::new();
    let scanned = match !args.update || ws.case_insensitive()? {
        true => ws.scan_with(!args.force)?,
        false => Vec::new(),
    };
    let (scanned, away) = crate::sync::under_known_names(ws, scanned, &state, index)?;
    for (path, known) in &state {
        if args.new_only || !specs.matches(path) || away.contains(path) {
            continue;
        }
        let file = ws.abs(path);
        if args.update && ws.has(path) && index.entries.get(path).is_some_and(|s| s.deleted) {
            continue;
        }
        if !ws.has(path) {
            if conflicted.contains(path) && !held.contains(path) && !crate::merging::is_local(ws) {
                eprintln!(
                    "warning: {path} was deleted; a merge conflict cannot be resolved by deleting the file, so it is not staged"
                );
            } else if !index.entries.get(path).is_some_and(|s| s.deleted) {
                ops.insert(
                    path.clone(),
                    Op::Delete {
                        file_mode: known.file_mode,
                    },
                );
            }
            continue;
        }
        let (file_mode, bytes) = localfile::read(&file)?;
        if !known.changed(file_mode, &bytes) && (!conflicted.contains(path) || held.contains(path))
        {
            if index.entries.contains_key(path) || held.contains(path) {
                ops.insert(path.clone(), Op::Unstage);
            }
            continue;
        }
        let staged_same = index
            .entries
            .get(path)
            .is_some_and(|s| !s.differs(file_mode, &bytes));
        if !staged_same {
            ops.insert(path.clone(), Op::Put { file_mode, bytes });
        }
    }
    // A new file that was staged and is gone again leaves the index, as in git.
    for (path, staged) in &index.entries {
        let gone = !staged.deleted && !state.contains_key(path) && !ws.has(path);
        if gone && specs.matches(path) && !conflicted.contains(path) {
            ops.insert(path.clone(), Op::Unstage);
        }
    }
    if args.update {
        return Ok(Plan { ops, ignored });
    }
    let mut candidates = scanned;
    for n in 0..specs.spec.len() {
        let text = specs.spec.item_path(n);
        if specs.spec.item_is_exclude(n) || specs.spec.item_literal(n).len() != text.len() {
            continue;
        }
        let prefix = &String::from_utf8_lossy(text.strip_suffix(b"/").unwrap_or(text)).into_owned();
        if !prefix.is_empty()
            && std::fs::symlink_metadata(ws.abs(prefix)).is_ok()
            && !state.contains_key(prefix)
            && !args.force
            && ws.is_ignored(prefix)?
        {
            ignored.push(prefix.clone());
        }
    }
    let mut picks = specs.spec.tracker();
    candidates
        .retain(|p| !state.contains_key(p) && !ignored.contains(p) && picks.picks(p.as_bytes()));
    for path in candidates {
        pyn_gitwork::check_path(path.as_bytes())?;
        let (file_mode, bytes) = localfile::read(&ws.abs(&path))?;
        let staged_same = index
            .entries
            .get(&path)
            .is_some_and(|s| !s.differs(file_mode, &bytes));
        if !staged_same {
            ops.insert(path, Op::Put { file_mode, bytes });
        }
    }
    Ok(Plan { ops, ignored })
}

/// Fails, staging nothing, when a path to stage is exclusive and the signed-in user does not hold its lock.
pub(crate) fn require_locks(backend: &dyn Backend, paths: &[&String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let me = backend.whoami()?;
    let files: BTreeMap<String, api::FileEntry> = backend
        .list_files()?
        .into_iter()
        .map(|e| (e.path.clone(), e))
        .collect();
    let refused: Vec<String> = paths
        .iter()
        .filter_map(|p| {
            let entry = files.get(*p)?;
            let held = entry.lock.as_ref().is_some_and(|l| l.held_by(&me));
            (entry.mode == api::Mode::Exclusive && !held).then(|| {
                let by = entry
                    .lock
                    .as_ref()
                    .map_or(String::new(), |l| format!(" (locked by {})", l.holder()));
                format!(
                    "{p} is exclusive and you do not hold its lock{by}; run `pyn lock {p}` first"
                )
            })
        })
        .collect();
    if !refused.is_empty() {
        bail!("{}", refused.join("\n"));
    }
    Ok(())
}

/// `pyn add`: stages the changed files under the paths; true when some named path was refused (exit status 1).
/// An exclusive path needs no lock to be staged: the lock is checked when publishing.
pub fn add(backend: &dyn Backend, ws: &Workspace, cwd: &Path, args: &AddArgs) -> Result<bool> {
    stage(backend, ws, cwd, args, Locks::Note)
}

/// What staging does about an exclusive path without the lock.
enum Locks {
    /// Say that publishing needs the lock.
    Note,
    /// Say nothing: the commit that follows says it.
    Silent,
    /// Refuse: the commit that follows goes straight to the server.
    Require,
}

fn stage(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    args: &AddArgs,
    locks: Locks,
) -> Result<bool> {
    let mut index = Index::load(ws)?;
    let specs = Specs::resolve(ws, cwd, &args.paths)?;
    let state = ws.load_state()?;
    let plan = plan(ws, &index, &specs, args)?;
    specs.require_seen(
        ws,
        state
            .keys()
            .map(String::as_str)
            .chain(index.entries.keys().map(String::as_str))
            .chain(plan.ops.keys().map(String::as_str)),
    )?;
    let conflicted = crate::merging::conflicted(ws);
    let puts: Vec<&String> = plan
        .ops
        .iter()
        .filter(|(p, op)| {
            matches!(op, Op::Put { .. } | Op::Delete { .. }) && !conflicted.contains(*p)
        })
        .map(|(p, _)| p)
        .collect();
    match locks {
        Locks::Require => require_locks(backend, &puts)?,
        Locks::Note if !args.dry_run => {
            crate::lockcheck::note_offline(backend, &puts);
        }
        _ => {}
    }
    let resolved: Vec<String> = plan.ops.keys().cloned().collect();
    apply(ws, &mut index, &state, plan.ops, args)?;
    if !args.dry_run {
        index.save(ws)?;
        crate::unmerged::resolve(ws, resolved.iter())?;
    }
    if plan.ignored.is_empty() {
        return Ok(false);
    }
    eprintln!("The following paths are ignored by .pyn/ignore:");
    for path in &plan.ignored {
        eprintln!("{path}");
    }
    eprintln!("hint: Use -f if you really want to add them.");
    Ok(true)
}

/// Takes the planned operations into `index`, keeping the content they stage; the index is not saved.
fn apply(
    ws: &Workspace,
    index: &mut Index,
    state: &BTreeMap<String, FileState>,
    ops: BTreeMap<String, Op>,
    args: &AddArgs,
) -> Result<()> {
    let mut conflicted = crate::merging::conflicted(ws);
    conflicted.extend(crate::unmerged::recorded(ws)?.into_keys());
    for (path, op) in ops {
        match op {
            Op::Put { file_mode, bytes } => {
                if args.dry_run || args.verbose {
                    println!("add '{path}'");
                }
                if args.dry_run {
                    continue;
                }
                crate::local_store::refuse_linked_pyn_file(
                    path.as_bytes(),
                    file_mode == api::FileMode::Symlink,
                )?;
                if conflicted.contains(&path) && crate::merging::has_markers(&ws.abs(&path)) {
                    eprintln!("warning: {path} still has conflict markers");
                }
                let hash = hash_of(&bytes);
                store(ws, &hash, &bytes)?;
                index.put(
                    state,
                    path.clone(),
                    Entry {
                        hash,
                        file_mode,
                        base_revision: state.get(&path).and_then(|k| k.revision),
                        base_commit: state.get(&path).and_then(FileState::write_base),
                        deleted: false,
                    },
                );
            }
            Op::Delete { file_mode } => {
                if args.dry_run || args.verbose {
                    println!("remove '{path}'");
                }
                if args.dry_run {
                    continue;
                }
                index.entries.insert(
                    path.clone(),
                    Entry {
                        hash: String::new(),
                        file_mode,
                        base_revision: state.get(&path).and_then(|k| k.revision),
                        base_commit: state.get(&path).and_then(FileState::write_base),
                        deleted: true,
                    },
                );
            }
            Op::Unstage => {
                if args.dry_run || args.verbose {
                    println!("unstage '{path}'");
                }
                if !args.dry_run {
                    index.unstage(state, &path);
                }
            }
        }
    }
    Ok(())
}

/// The `#` lines git shows under the message: the branch and the staged changes.
fn staged_comment(branch: &str, index: &Index, known: &BTreeMap<String, FileState>) -> String {
    let mut out = format!("#\n# On branch {branch}\n# Changes to be committed:\n");
    for (path, staged) in &index.entries {
        let what = if staged.deleted {
            "deleted:   "
        } else if known.contains_key(path) {
            "modified:  "
        } else {
            "new file:  "
        };
        out.push_str(&format!("#\t{what} {path}\n"));
    }
    out.push_str("#\n");
    out
}

/// `pyn restore --staged` and `pyn reset <path>`: takes the paths out of the staged changes; the files on disk are left
/// as they are. With `strict`, a pathspec that matches nothing is refused.
pub fn unstage(ws: &Workspace, cwd: &Path, paths: &[String], strict: bool) -> Result<()> {
    let mut index = Index::load(ws)?;
    let specs = Specs::resolve(ws, cwd, paths)?;
    let state = ws.load_state()?;
    let unmerged = crate::unmerged::recorded(ws)?;
    let known: BTreeSet<&str> = state
        .keys()
        .chain(index.entries.keys())
        .chain(unmerged.keys())
        .map(String::as_str)
        .collect();
    if strict
        && let Some(arg) = specs
            .spec
            .first_unmatched(known.iter().map(|p| p.as_bytes()))
    {
        bail!(
            "pathspec '{}' did not match any file(s) known to pyn",
            String::from_utf8_lossy(arg)
        );
    }
    let picked: Vec<String> = (index.entries.keys())
        .filter(|p| specs.matches(p))
        .cloned()
        .collect();
    index.entries.retain(|p, _| !specs.matches(p));
    for path in &picked {
        index.unstage(&state, path);
    }
    index.save(ws)?;
    // As in git, a path a stash left unmerged is resolved to the last commit.
    crate::unmerged::resolve(ws, unmerged.keys().filter(|p| specs.matches(p)))
}

/// Stages `bytes` as the content of `path`, leaving the working tree alone; the committed content unstages it.
pub fn stage_content(
    ws: &Workspace,
    path: &str,
    bytes: &[u8],
    file_mode: api::FileMode,
) -> Result<()> {
    crate::local_store::refuse_linked_pyn_file(
        path.as_bytes(),
        file_mode == api::FileMode::Symlink,
    )?;
    let mut index = Index::load(ws)?;
    let mut state = ws.load_state()?;
    let hash = hash_of(bytes);
    if state
        .get(path)
        .is_some_and(|k| k.hash == hash && !localfile::mode_differs(k.file_mode, file_mode))
    {
        index.unstage(&state, path);
    } else {
        let known = state.remove(path);
        store(ws, &hash, bytes)?;
        index.put(
            &state,
            path.to_string(),
            Entry {
                hash,
                file_mode,
                base_revision: known.as_ref().and_then(|k| k.revision),
                base_commit: known.as_ref().and_then(FileState::write_base),
                deleted: false,
            },
        );
    }
    index.save(ws)
}

/// What a commit takes (`index`) and what stays staged after it (`rest`).
struct Selection {
    index: Index,
    rest: Index,
}

/// What `pyn commit` was asked to take: named paths as they are on disk, or the staged changes after staging the
/// changed tracked files (`all`) and the untracked ones.
pub struct Take<'a> {
    pub cwd: &'a Path,
    pub paths: &'a [String],
    pub all: bool,
    pub untracked: bool,
}

fn select(backend: &dyn Backend, ws: &Workspace, take: &Take<'_>) -> Result<Selection> {
    if !take.paths.is_empty() {
        return select_paths(backend, ws, take.cwd, take.paths);
    }
    let mut paths: Vec<String> = Index::load(ws)?.entries.into_keys().collect();
    if take.all {
        for path in crate::stale_edit::pending(ws)?.into_keys() {
            if !sync::unmodified(ws, &path)? {
                paths.push(path);
            }
        }
    }
    crate::stale_edit::refuse_commit(ws, paths.iter().map(String::as_str))?;
    stage_for_commit(backend, ws, (take.all, take.untracked))?;
    Ok(Selection {
        index: Index::load(ws)?,
        rest: Index::default(),
    })
}

/// The named paths as they are on disk, as `git commit <path>` takes them; other staged changes stay staged. Nothing
/// is saved, so a refused commit leaves the index as it was.
fn select_paths(
    backend: &dyn Backend,
    ws: &Workspace,
    cwd: &Path,
    paths: &[String],
) -> Result<Selection> {
    let mut index = Index::load(ws)?;
    let state = ws.load_state()?;
    let specs = Specs::resolve(ws, cwd, paths)?;
    let known: BTreeSet<&String> = state.keys().chain(index.entries.keys()).collect();
    if let Some(arg) = specs
        .spec
        .first_unmatched(known.iter().map(|p| p.as_bytes()))
    {
        bail!(
            "pathspec '{}' did not match any file(s) known to pyn; `pyn add` a new file first",
            String::from_utf8_lossy(arg)
        );
    }
    let named: BTreeSet<String> = known
        .into_iter()
        .filter(|p| specs.matches(p))
        .cloned()
        .collect();
    crate::stale_edit::refuse_commit(ws, named.iter().map(String::as_str))?;
    crate::edit_base::refuse_commit(backend, ws, Taking::Paths(&named))?;
    let args = AddArgs {
        paths: Vec::new(),
        update: true,
        dry_run: false,
        verbose: false,
        force: false,
        new_only: false,
    };
    let mut ops = plan(ws, &index, &specs, &args)?.ops;
    // A staged new file has no tracked state for the plan to compare it with.
    for path in named.iter().filter(|p| !state.contains_key(*p)) {
        let file = ws.abs(path);
        if ws.has(path) {
            let (file_mode, bytes) = localfile::read(&file)?;
            ops.insert(path.clone(), Op::Put { file_mode, bytes });
        } else {
            ops.insert(path.clone(), Op::Unstage);
        }
    }
    apply(ws, &mut index, &state, ops, &args)?;
    let added: BTreeMap<String, ()> = (index.entries.iter())
        .filter(|(p, e)| named.contains(*p) && !e.deleted)
        .map(|(p, _)| (p.clone(), ()))
        .collect();
    let (taken, rest) = index
        .entries
        .into_iter()
        .partition(|(p, e)| named.contains(p) || (e.deleted && !nested(&added, p).is_empty()));
    Ok(Selection {
        index: Index { entries: taken },
        rest: Index { entries: rest },
    })
}

/// `pyn commit` of the staged changes or of named paths. Without a message the editor opens on what it takes.
pub fn commit(
    backend: &dyn Backend,
    ws: &Workspace,
    message: Option<&str>,
    take: Take<'_>,
    flags: &GitCommitArgs,
) -> Result<()> {
    if let Some(store) = LocalStore::open(ws).filter(LocalStore::standalone) {
        // Known before anything is staged or an editor opens.
        let who = local_commit::signature(backend, Some(ws))?;
        local_commit::author_given(&store, &who, flags)?;
    }
    crate::edit_base::ensure_readable(ws)?;
    let selection = select(backend, ws, &take)?;
    let index = &selection.index;
    crate::edit_base::refuse_untracked(backend, ws, index)?;
    crate::unmerged::refuse_commit(ws)?;
    if index.entries.is_empty() && flags.allow_empty() && LocalStore::open(ws).is_none() {
        bail!(
            "`pyn commit --allow-empty` needs the local store: without it a commit is published as a change to \
             files; use a workspace cloned with `--local-store`"
        );
    }
    if index.entries.is_empty() && !flags.allow_empty() {
        if take.paths.is_empty() {
            eprintln!("nothing to commit; stage changes with `pyn add`, or use `pyn commit -a`");
        } else {
            eprintln!("nothing to commit; the named paths have no changes");
        }
        crate::workspace_lock::exit(1);
    }
    let edited;
    let message = match message {
        Some(m) => m,
        None => {
            let known = ws.load_state()?;
            let Some(text) = crate::local_rebase::edit_commit_message(
                ws,
                "",
                &staged_comment(&branch::name(Some(ws)), index, &known),
            )?
            else {
                eprintln!("Aborting commit due to empty commit message.");
                crate::workspace_lock::exit(1);
            };
            edited = text;
            &edited
        }
    };
    if let Some(store) = LocalStore::open(ws) {
        return commit_local(backend, ws, &store, selection, message, flags);
    }
    commit_to_server(backend, ws, index, message, flags)
}

/// Stages the changed tracked files (`all`) and the untracked ones before a commit, once no exclusive copy among them
/// or the staged ones builds on an older revision than the local branch has.
fn stage_for_commit(
    backend: &dyn Backend,
    ws: &Workspace,
    (all, untracked): (bool, bool),
) -> Result<()> {
    crate::edit_base::refuse_commit(backend, ws, Taking::Staged { all })?;
    if all || untracked {
        let args = AddArgs {
            paths: if untracked {
                vec![".".into()]
            } else {
                Vec::new()
            },
            update: !untracked,
            dry_run: false,
            verbose: false,
            force: false,
            new_only: untracked && !all,
        };
        stage(
            backend,
            ws,
            ws.root.as_path(),
            &args,
            if LocalStore::open(ws).is_none() {
                Locks::Require
            } else {
                Locks::Silent
            },
        )?;
    }
    Ok(())
}

/// The base commits a write names (decision #2646). A path whose state recorded none, such as one written by an
/// older pyn, takes the head while that still holds what the copy was built on.
pub struct Bases<'a> {
    backend: &'a dyn Backend,
    head: Option<(Option<String>, Vec<api::SnapshotEntry>)>,
}

impl<'a> Bases<'a> {
    pub fn new(backend: &'a dyn Backend) -> Self {
        Self {
            backend,
            head: None,
        }
    }

    pub fn of(&mut self, path: &str, known: Option<&FileState>) -> Result<Option<String>> {
        let Some(known) = known.filter(|k| k.based_on_commit()) else {
            return Ok(None);
        };
        if let Some(commit) = known.write_base() {
            return Ok(Some(commit));
        }
        let (commit, entries) = match &mut self.head {
            Some(head) => head,
            head => head.insert(self.backend.snapshot(None)?),
        };
        let holds = entries.iter().any(|e| {
            e.path == path
                && (known.mode != "shared" || e.mode == api::Mode::Shared)
                && e.content == known.hash
                && e.file_mode == known.file_mode
        });
        Ok(commit.clone().filter(|_| holds))
    }
}

/// A commit of the staged changes straight to the server, for a workspace without the local store.
fn commit_to_server(
    backend: &dyn Backend,
    ws: &Workspace,
    index: &Index,
    message: &str,
    flags: &GitCommitArgs,
) -> Result<()> {
    // The last guard of decision #2213: only a workspace that opted out publishes on commit.
    if !crate::migrate::opted_out(ws) {
        bail!(
            "this workspace has no local commits yet, so nothing was committed; run `pyn update`, then run the \
             command again"
        );
    }
    if let Some(flag) = flags.author_flag() {
        bail!(
            "`pyn commit {flag}` needs the local store: without it the server records the commit and \
             attributes it to you; use a workspace cloned with `--local-store`"
        );
    }
    let mut entries = Vec::new();
    let mut deletions = Vec::new();
    let mut written = Vec::new();
    let mut removed = Vec::new();
    let state = ws.load_state()?;
    let mut bases = Bases::new(backend);
    for (path, staged) in &index.entries {
        let base_commit = match &staged.base_commit {
            Some(commit) => Some(commit.clone()),
            None => {
                // The state speaks for the staged change only while it is at the revision staged from.
                let same = |k: &&FileState| k.revision == staged.base_revision;
                bases.of(path, state.get(path).filter(same))?
            }
        };
        if staged.deleted {
            deletions.push(api::ChangesetDeletion {
                base_commit,
                path: path.clone(),
                base_revision: staged.base_revision,
            });
            removed.push(path);
            continue;
        }
        entries.push(api::ChangesetEntry {
            base_commit,
            path: path.clone(),
            content: staged.hash.clone(),
            file_mode: Some(staged.file_mode),
            base_revision: staged.base_revision,
        });
        written.push((path, staged));
    }
    upload_staged(backend, ws, &written)?;
    let request = api::ChangesetRequest {
        entries,
        deletions,
        message: message.to_string(),
        branch: None,
    };
    let response = backend.commit_changeset(&request).map_err(|e| {
        // A commit that was killed once the server had it released the locks this one asks for.
        if crate::local_sync::is_code(&e, "lock_required") && server_has(backend, index) {
            return e.context("the server already has these changes; run `pyn update`");
        }
        // A path the branch deleted is not new (decision #2666).
        // The server's message begins with the path.
        let refused = e.downcast_ref::<crate::client::ApiError>();
        let added = index.entries.iter().find(|(path, staged)| {
            let message = refused.map_or("", |r| r.message.as_str());
            let rest = message.strip_prefix(path.as_str());
            staged.base_revision.is_none() && rest.is_some_and(|r| r.starts_with(" is exclusive"))
        });
        if let Some((path, _)) = added.filter(|_| crate::local_sync::is_code(&e, "lock_required")) {
            return e.context(format!("run `pyn lock {path}`, then commit again"));
        }
        crate::behind_hint(e, true)
    })?;
    let (made, gone) = response.revisions.split_at(written.len());
    for (rev, (path, staged)) in made.iter().zip(&written) {
        sync::after_commit(
            backend,
            ws,
            path,
            rev.id,
            &staged.hash,
            staged.file_mode,
            &rev.commit,
        )?;
        say!("{}", crate::now_at(rev));
    }
    let mut state = ws.load_state()?;
    for (rev, path) in gone.iter().zip(&removed) {
        state.remove(path.as_str());
        match rev.id {
            Some(id) => say!("{} was deleted at revision {id}", rev.path),
            None => say!("{} was deleted", rev.path),
        }
    }
    if !removed.is_empty() {
        ws.save_state(&state)?;
    }
    Index::default().save(ws)
}

/// Whether the server's head has everything that is staged.
fn server_has(backend: &dyn Backend, index: &Index) -> bool {
    let Ok((_, snap)) = backend.snapshot(None) else {
        return false;
    };
    let there: BTreeMap<&str, &api::SnapshotEntry> =
        snap.iter().map(|e| (e.path.as_str(), e)).collect();
    index
        .entries
        .iter()
        .all(|(path, staged)| match there.get(path.as_str()) {
            Some(e) => {
                !staged.deleted && e.content == staged.hash && e.file_mode == staged.file_mode
            }
            None => staged.deleted,
        })
}

/// `pyn commit --amend` with `local_store` on: replaces the unpublished tip with a commit of its changes and the staged
/// ones, keeping its parents and author; the message is the one given, the tip's (`--no-edit`) or the edited tip's.
pub fn amend(
    backend: &dyn Backend,
    ws: &Workspace,
    message: Option<&str>,
    take: Take<'_>,
    flags: &GitCommitArgs,
) -> Result<()> {
    let Some(store) = LocalStore::open(ws) else {
        bail!(
            "`pyn commit --amend` needs the local store: without it every commit is published at once, and \
             published commits are immutable"
        );
    };
    let branch = branch::name(Some(ws));
    let Some(tip) = store.tip(&branch)? else {
        bail!("there is no commit to amend on branch '{branch}'");
    };
    if !store.standalone() && store.unpublished(&branch)?.ahead == 0 {
        bail!(
            "the tip of '{branch}' ({}) is published, and published commits are immutable; make a new commit instead",
            crate::snapshot::short(&tip.to_hex())
        );
    }
    let old = store.repo().commit(&tip)?;
    if store.standalone() {
        local_commit::signature(backend, Some(ws))?;
        flags.server_author(&old.author)?;
    }
    crate::edit_base::ensure_readable(ws)?;
    // A tip that a killed commit of an earlier release left unrecorded gets its records before this one takes them over.
    crate::edit_base::record_missed(ws, &store, &tip)?;
    let selection = select(backend, ws, &take)?;
    let index = &selection.index;
    crate::edit_base::refuse_untracked(backend, ws, index)?;
    crate::unmerged::refuse_commit(ws)?;
    let old_message = String::from_utf8_lossy(&old.message)
        .trim_end_matches('\n')
        .to_string();
    let edited;
    let message = match message {
        Some(m) => m,
        None if flags.no_edit() => &old_message,
        None => {
            let known = ws.load_state()?;
            let Some(text) = crate::local_rebase::edit_commit_message(
                ws,
                &format!("{old_message}\n"),
                &staged_comment(&branch, index, &known),
            )?
            else {
                eprintln!("Aborting commit due to empty commit message.");
                crate::workspace_lock::exit(1);
            };
            edited = text;
            &edited
        }
    };
    let paths: Vec<&String> = index.entries.keys().collect();
    let listed = crate::lockcheck::note_offline(backend, &paths);
    let changes = staged_changes(ws, index)?;
    let who = local_commit::signature(backend, Some(ws))?;
    let author = flags.server_author(&old.author)?;
    refuse_shared_policy(backend, &store, &branch, &changes)?;
    let restored = restore_notes::headers(ws, &changes)?;
    let record = |made: &_| crate::edit_base::record_commit(ws, &store, made, Some(tip), index);
    let Some(made) = store.amend_tip(
        &branch,
        tip,
        &changes,
        message,
        (&author, &who),
        (restored, flags.allow_empty(), record),
    )?
    else {
        eprintln!(
            "the amended commit would change no file; drop it with `pyn reset --soft HEAD~1` instead"
        );
        crate::workspace_lock::exit(1);
    };
    restore_notes::forget(ws, &changes)?;
    let locks = (selection, listed);
    after_local_commit(backend, (ws, &store), locks, &branch, message, &made)?;
    Ok(())
}

/// `pyn commit` with `local_store` on: records the selected changes in the local store and publishes nothing.
fn commit_local(
    backend: &dyn Backend,
    ws: &Workspace,
    store: &LocalStore,
    selection: Selection,
    message: &str,
    flags: &GitCommitArgs,
) -> Result<()> {
    let index = &selection.index;
    let paths: Vec<&String> = index.entries.keys().collect();
    let listed = crate::lockcheck::note_offline(backend, &paths);
    let changes = staged_changes(ws, index)?;
    let branch = branch::name(Some(ws));
    if store.tip(&branch)?.is_none() && backend.head_commit()?.is_some() {
        bail!(
            "the local store has no history of branch '{branch}' yet; run `pyn update` to bring it up to date"
        );
    }
    let who = local_commit::signature(backend, Some(ws))?;
    let author = local_commit::author_given(store, &who, flags)?;
    if let Some(tip) = store.tip(&branch)? {
        crate::edit_base::record_missed(ws, store, &tip)?;
    }
    refuse_shared_policy(backend, store, &branch, &changes)?;
    let restored = restore_notes::headers(ws, &changes)?;
    let record = |made: &_| crate::edit_base::record_commit(ws, store, made, None, index);
    let Some(made) = store.commit_staged(
        &branch,
        &changes,
        message,
        &author,
        &who,
        (restored, flags.allow_empty(), record),
    )?
    else {
        // What is staged is in HEAD already, as after a commit that was killed before it recorded this.
        restore_notes::forget(ws, &changes)?;
        record_committed(backend, ws, &selection, listed)?;
        selection.rest.save(ws)?;
        eprintln!("nothing to commit; the changes match the local branch");
        crate::workspace_lock::exit(1);
    };
    restore_notes::forget(ws, &changes)?;
    let locks = (selection, listed);
    after_local_commit(backend, (ws, store), locks, &branch, message, &made)
}

/// Refuses on the default branch a policy that shares itself, which the server would refuse at push. A server that
/// cannot be asked leaves it to the push.
fn refuse_shared_policy(
    backend: &dyn Backend,
    store: &LocalStore,
    branch: &str,
    changes: &[Staged],
) -> Result<()> {
    let refusal = changes
        .iter()
        .filter(|s| s.path == POLICY_PATH)
        .find_map(|s| {
            let (_, bytes) = s.content.as_ref()?;
            Policy::accepted(bytes).ok()?.sharing_refusal()
        });
    let Some(why) = refusal.filter(|_| !store.standalone()) else {
        return Ok(());
    };
    let default = backend
        .pyn_server("commit")
        .and_then(branch::server_default);
    if default.is_ok_and(|d| d == branch) {
        bail!("{why}. Nothing was committed");
    }
    Ok(())
}

/// The content of each staged change, as the local store takes it.
fn staged_changes(ws: &Workspace, index: &Index) -> Result<Vec<Staged>> {
    let mut changes = Vec::new();
    for (path, staged) in &index.entries {
        let content = if staged.deleted {
            None
        } else {
            let bytes = std::fs::read(content_path(ws, &staged.hash))
                .with_context(|| format!("reading the staged content of {path}"))?;
            Some((staged.file_mode, bytes))
        };
        changes.push(Staged {
            path: path.clone(),
            content,
        });
    }
    Ok(changes)
}

/// Records the committed files in the workspace state, keeps what was not taken staged and prints the summary;
/// `listed` is the server's listing read before the commit, when there is one.
fn after_local_commit(
    backend: &dyn Backend,
    (ws, store): (&Workspace, &LocalStore),
    (selection, listed): (Selection, Option<crate::lockcheck::Locks>),
    branch: &str,
    message: &str,
    made: &Made,
) -> Result<()> {
    let held: Vec<String> = (listed.iter())
        .flat_map(|locks| {
            let paths = selection.index.entries.keys();
            paths.filter_map(move |p| locks.gap(p, None, false))
        })
        .filter(|gap| gap.holder.is_some())
        .map(|gap| gap.path)
        .collect();
    record_committed(backend, ws, &selection, listed)?;
    selection.rest.save(ws)?;
    crate::unmerged::clear(ws)?;
    let first = crate::commit_format::subject_and_body(message).0;
    let root = if made.root { " (root-commit)" } else { "" };
    say!(
        "[{branch}{root} {}] {first}",
        crate::snapshot::short(&made.id.to_hex())
    );
    say!("{} file(s) changed", made.changed);
    // Going back over a merge would drop what it merged.
    if !held.is_empty() && store.repo().commit(&made.id)?.parents.len() == 1 {
        let held = held.iter().map(String::as_str);
        eprintln!(
            "hint: `pyn push` refuses this commit while someone else holds that lock.\nhint: {}",
            crate::lockcheck::take_out(ws, held, "this commit", ("", "HEAD~1"))?
        );
    }
    Ok(())
}

/// Records the files of a commit in the workspace state and sets their read-only bits.
fn record_committed(
    backend: &dyn Backend,
    ws: &Workspace,
    Selection { index, .. }: &Selection,
    listed: Option<crate::lockcheck::Locks>,
) -> Result<()> {
    let mut state = ws.load_state()?;
    for (path, staged) in &index.entries {
        if staged.deleted {
            state.remove(path.as_str());
        }
    }
    ws.save_state(&state)?;
    let committed: Vec<_> = index
        .entries
        .iter()
        .filter(|(_, s)| !s.deleted)
        .map(|(path, staged)| {
            let revision = state.get(path).map_or(Some(0), |k| k.revision);
            (
                path.as_str(),
                revision,
                staged.hash.as_str(),
                staged.file_mode,
            )
        })
        .collect();
    let modes = listed
        .as_ref()
        .map(|l| l.files.iter().map(|(p, e)| (p.clone(), e.mode)).collect());
    sync::after_commits_listed(backend, ws, &committed, modes)?;
    // A shared file stays writable whatever its lock; only an exclusive one needs the server's view of its lock.
    let mut exclusive = false;
    let state = ws.load_state()?;
    for &(path, ..) in &committed {
        match state.get(path) {
            Some(k) if k.mode == "exclusive" => exclusive = true,
            _ => set_read_only(&ws.dest(path)?, false)?,
        }
    }
    if exclusive {
        let locks = match listed {
            Some(locks) => locks,
            None => crate::lockcheck::Locks::fetch(backend)?,
        };
        for entry in locks.files.values() {
            let staged = index.entries.get(&entry.path).is_some_and(|s| !s.deleted);
            if staged && !sync::wants_read_only(ws, entry, &locks.me) {
                set_read_only(&ws.dest(&entry.path)?, false)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staged_entry_differs_when_content_or_mode_does() {
        let entry = Entry {
            hash: hash_of(b"one"),
            file_mode: api::FileMode::Regular,
            base_revision: Some(1),
            base_commit: None,
            deleted: false,
        };
        assert!(!entry.differs(api::FileMode::Regular, b"one"));
        assert!(entry.differs(api::FileMode::Regular, b"two"));
        assert_eq!(entry.differs(api::FileMode::Executable, b"one"), cfg!(unix));
    }

    #[cfg(unix)]
    #[test]
    fn the_sweeps_leave_what_is_behind_a_link_alone() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let ws = Workspace::create(dir.path()).unwrap();
        let kept = [
            elsewhere.path().join("kept"),
            elsewhere.path().join("a.1.new"),
        ];
        for file in &kept {
            std::fs::write(file, "mine").unwrap();
        }
        for link in [staged_dir(&ws), ws.state_dir()] {
            let _ = std::fs::remove_dir_all(&link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        }
        Index::sweep(&ws);
        crate::new_files::sweep(&ws.state_dir());
        assert!(kept.iter().all(|f| f.exists()), "{kept:?}");
    }
}
