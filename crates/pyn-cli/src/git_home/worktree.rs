//! Moving the index and the work tree from one tree to another, as `git checkout`, `switch` and fast-forward
//! merges do (git's two-way merge): local changes that the move would overwrite stop it before anything is touched.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use pyn_git::{Index, IndexEntry};
use pyn_gitwork::{Entry, Kind, Pathspec, fs_path};
use pyn_object::{FileMode, ObjectId};

use super::sparse::{self, Patterns};
use super::stage::{
    Entries, Ignores, OpenIndex, entries_of, index_of, put_entry, raw_mode, remove_entry,
    stat_fields,
};
use super::{GitHome, convert, path_string};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// Local changes are carried along, and a move that would lose any stops.
    Safe,
    /// As `Safe`, and an ignored file in the way of a write stops the move too.
    KeepIgnored,
    /// The work tree and index become the target, local changes included.
    Force,
}

/// What stopped a move; nothing has been changed.
#[derive(Default)]
pub(super) struct Blocked {
    pub unmerged: Vec<Vec<u8>>,
    pub local: Vec<Vec<u8>>,
    pub untracked: Vec<Vec<u8>>,
    /// Folders that hold untracked files a write would lose.
    pub directories: Vec<Vec<u8>>,
}

impl Blocked {
    fn is_empty(&self) -> bool {
        self.unmerged.is_empty()
            && self.local.is_empty()
            && self.untracked.is_empty()
            && self.directories.is_empty()
    }

    /// Prints git's messages for `verb` (`checkout`, `merge`...) and ends the command with `status`.
    pub(super) fn report(&self, verb: &str, advice: &str, status: i32) -> ! {
        self.print(verb, advice);
        eprintln!("Aborting");
        std::process::exit(status);
    }

    /// Records an untracked file in the way, or a folder holding untracked files, once.
    pub(super) fn add_way(&mut self, root: &Path, way: Vec<u8>) {
        let dir = lexists(&fs_path(root, &way)).is_some_and(|m| m.is_dir());
        let list = if dir {
            &mut self.directories
        } else {
            &mut self.untracked
        };
        if !list.contains(&way) {
            list.push(way);
        }
    }

    pub(super) fn print(&self, verb: &str, advice: &str) {
        let list = |paths: &[Vec<u8>]| {
            for p in paths {
                eprintln!("\t{}", path_string(p));
            }
        };
        if !self.unmerged.is_empty() {
            eprintln!("error: you need to resolve your current index first");
            for p in &self.unmerged {
                eprintln!("{}: needs merge", path_string(p));
            }
        }
        if !self.local.is_empty() {
            eprintln!(
                "error: Your local changes to the following files would be overwritten by {verb}:"
            );
            list(&self.local);
            eprintln!("Please commit your changes or stash them before you {advice}.");
        }
        if !self.directories.is_empty() {
            eprintln!(
                "error: Updating the following directories would lose untracked files in them:"
            );
            list(&self.directories);
            eprintln!();
        }
        if !self.untracked.is_empty() {
            eprintln!(
                "error: The following untracked working tree files would be overwritten by {verb}:"
            );
            list(&self.untracked);
            eprintln!("Please move or remove them before you {advice}.");
        }
    }
}

enum Act {
    Remove,
    Write(Entry),
}

pub(super) type Moved = std::result::Result<Index, Blocked>;

/// Refuses the whole set when any path is not safe to write, remove or rename in the work tree.
pub(super) fn check_writes<P: AsRef<[u8]>>(
    git: &GitHome,
    paths: impl IntoIterator<Item = P>,
) -> Result<()> {
    let root = git.repo.root().ok();
    let linked = git.ws.linked_local_only();
    for p in paths {
        let p = p.as_ref();
        pyn_gitwork::check_path(p).map_err(Unsafe)?;
        if let (Some(root), Some(real)) = (root, &linked)
            && crate::workspace::Workspace::within(real, &fs_path(root, p))
        {
            return Err(Unsafe(pyn_gitwork::UnsafePath {
                path: String::from_utf8_lossy(p).into_owned(),
                reason: pyn_gitwork::Reason::Reserved,
            })
            .into());
        }
    }
    Ok(())
}

/// Refuses a tree holding two paths that would be one file here: `core.ignorecase`, else whether the git directory
/// answers to another case.
pub(super) fn check_collisions<'a>(
    git: &GitHome,
    paths: impl IntoIterator<Item = &'a Vec<u8>>,
) -> Result<()> {
    let ignores_case = match git.config().get_bool("core.ignorecase").ok().flatten() {
        Some(set) => set,
        None => git.repo.git().git_dir().join("hEaD").exists(),
    };
    pyn_gitwork::check_collisions(paths.into_iter().map(Vec::as_slice), ignores_case)
        .map_err(|e| anyhow::anyhow!("{e}; nothing was changed"))
}

/// A path the work tree must not receive; nothing has been written.
#[derive(Debug)]
pub(super) struct Unsafe(pub pyn_gitwork::UnsafePath);

impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; nothing was changed", self.0)
    }
}

impl std::error::Error for Unsafe {}

fn lexists(path: &Path) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(path).ok()
}

/// Every file and link below `dir` (relative paths from the root), without following links.
pub(super) fn files_under(root: &Path, dir: &[u8], out: &mut Vec<Vec<u8>>) -> Result<()> {
    for entry in std::fs::read_dir(fs_path(root, dir))? {
        let entry = entry?;
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            entry.file_name().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let name = entry
            .file_name()
            .to_string_lossy()
            .into_owned()
            .into_bytes();
        let mut path = dir.to_vec();
        path.push(b'/');
        path.extend_from_slice(&name);
        if entry.file_type()?.is_dir() {
            files_under(root, &path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn ancestors(path: &[u8]) -> Vec<&[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .filter_map(|(i, _)| path.get(..i))
        .collect()
}

/// The untracked file or folder that writing `path` would lose, as git names it: a file in the way is reported, not the
/// path below it.
pub(super) fn blocking_path(
    git: &GitHome,
    ignores: &Ignores,
    path: &[u8],
    removed: &HashSet<&[u8]>,
) -> Result<Option<Vec<u8>>> {
    let root = git.repo.root()?;
    for a in ancestors(path) {
        match lexists(&fs_path(root, a)) {
            Some(m) if !m.is_dir() && !removed.contains(a) => return Ok(Some(a.to_vec())),
            _ => {}
        }
    }
    let Some(meta) = lexists(&fs_path(root, path)) else {
        return Ok(None);
    };
    // A removed path spelled in another case is this file on a disk that ignores case.
    if removed
        .iter()
        .any(|r| pyn_gitwork::same_entry(root, r, path))
    {
        return Ok(None);
    }
    if meta.is_dir() {
        let mut below = Vec::new();
        files_under(root, path, &mut below)?;
        let lost = below.iter().any(|p| !removed.contains(p.as_slice()));
        return Ok(lost.then(|| path.to_vec()));
    }
    Ok((!ignores.hides(git, path, false)?).then(|| path.to_vec()))
}

pub(super) fn in_the_way(
    git: &GitHome,
    ignores: &Ignores,
    path: &[u8],
    removed: &HashSet<&[u8]>,
) -> Result<bool> {
    Ok(blocking_path(git, ignores, path, removed)?.is_some())
}

/// Whether `inner` is `outer` or below it.
pub(super) fn within(outer: &[u8], inner: &[u8]) -> bool {
    inner == outer || (inner.starts_with(outer) && inner.get(outer.len()) == Some(&b'/'))
}

/// Computes what moving from `old` to `new` does, and refuses before any change when it would lose local work.
fn plan(
    git: &GitHome,
    opened: &OpenIndex,
    old: &BTreeMap<Vec<u8>, Entry>,
    new: &BTreeMap<Vec<u8>, Entry>,
    mode: Mode,
    sparse: Option<&Patterns>,
) -> Result<std::result::Result<BTreeMap<Vec<u8>, Act>, Blocked>> {
    let repo = &git.repo;
    let mut blocked = Blocked::default();
    let entries = entries_of(&opened.index);
    let unmerged: BTreeSet<&Vec<u8>> = entries
        .keys()
        .filter(|(_, s)| *s > 0)
        .map(|(p, _)| p)
        .collect();
    if mode != Mode::Force {
        blocked.unmerged = unmerged.iter().map(|p| (*p).clone()).collect();
        if !blocked.unmerged.is_empty() {
            return Ok(Err(blocked));
        }
    }
    let leaves = repo.index_leaves(&opened.index);
    let dirty = repo.unstaged_changes_to_keep(&opened.index)?;
    let is_gitlink = |p: &Vec<u8>| leaves.get(p).is_some_and(|e| e.mode == FileMode::Gitlink);
    // A submodule at another commit than the index records is not a local change to a checkout.
    let clean = |p: &Vec<u8>| match dirty.get(p) {
        Some(Kind::Modified) => is_gitlink(p),
        Some(Kind::TypeChange) => false,
        _ => true,
    };
    let mut acts: BTreeMap<Vec<u8>, Act> = BTreeMap::new();
    let mut absent_checks: Vec<Vec<u8>> = Vec::new();
    let paths: BTreeSet<&Vec<u8>> = old.keys().chain(new.keys()).chain(leaves.keys()).collect();
    for path in paths {
        let (h, m, i) = (old.get(path), new.get(path), leaves.get(path));
        if i.is_some_and(|e| is_held(path, e)) {
            continue;
        }
        if mode == Mode::Force {
            match m {
                Some(m) => {
                    if i != Some(m)
                        || !clean(path)
                        || dirty.contains_key(path)
                        || unmerged.contains(path)
                    {
                        acts.insert(path.clone(), Act::Write(*m));
                    }
                }
                None if i.is_some() || unmerged.contains(path) => {
                    acts.insert(path.clone(), Act::Remove);
                }
                None => {}
            }
            continue;
        }
        match (i, h, m) {
            (Some(_), None, None) | (None, _, None) => {}
            (Some(i), None, Some(m)) => {
                if i != m {
                    blocked.local.push(path.clone());
                }
            }
            (Some(i), Some(h), Some(m)) => {
                if h == m || i == m {
                    continue;
                }
                if i == h {
                    if clean(path) {
                        acts.insert(path.clone(), Act::Write(*m));
                    } else {
                        blocked.local.push(path.clone());
                    }
                } else {
                    blocked.local.push(path.clone());
                }
            }
            (Some(i), Some(h), None) => {
                if i != h || !clean(path) {
                    blocked.local.push(path.clone());
                } else {
                    acts.insert(path.clone(), Act::Remove);
                }
            }
            (None, Some(h), Some(m)) => {
                if h != m {
                    blocked.local.push(path.clone());
                }
            }
            (None, None, Some(m)) => {
                acts.insert(path.clone(), Act::Write(*m));
                if sparse.is_none_or(|p| p.includes(path)) {
                    absent_checks.push(path.clone());
                }
            }
        }
    }
    let removed: HashSet<&[u8]> = acts
        .iter()
        .filter(|(_, a)| matches!(a, Act::Remove))
        .map(|(p, _)| p.as_slice())
        .collect();
    let ignores = Ignores {
        ignore: repo.ignore()?,
    };
    let root = repo.root()?;
    let submodule_there = |path: &Vec<u8>, entry: Option<&Entry>| {
        entry.is_some_and(|e| e.mode == FileMode::Gitlink)
            && fs_path(root, path).join(".git").exists()
    };
    for path in &absent_checks {
        if submodule_there(path, new.get(path)) {
            continue;
        }
        let way = match blocking_path(git, &ignores, path, &removed)? {
            None if mode == Mode::KeepIgnored && lexists(&fs_path(root, path)).is_some() => {
                Some(path.clone())
            }
            way => way,
        };
        if let Some(way) = way {
            blocked.add_way(repo.root()?, way);
        }
    }
    for (path, act) in &acts {
        if let Act::Write(entry) = act
            && !absent_checks.contains(path)
            && !submodule_there(path, Some(entry))
        {
            let root = repo.root()?;
            if lexists(&fs_path(root, path)).is_some_and(|m| m.is_dir()) {
                let mut below = Vec::new();
                files_under(root, path, &mut below)?;
                if below.iter().any(|p| !removed.contains(p.as_slice())) {
                    blocked.add_way(root, path.clone());
                }
            }
        }
    }
    let local = blocked.local.clone();
    for list in [&mut blocked.untracked, &mut blocked.directories] {
        list.sort();
        list.retain(|u| !local.iter().any(|l| within(l, u) || within(u, l)));
    }
    if blocked.is_empty() {
        Ok(Ok(acts))
    } else {
        Ok(Err(blocked))
    }
}

#[cfg(unix)]
fn create_file(path: &Path, bytes: &[u8], executable: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if executable { 0o777 } else { 0o666 })
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn create_file(path: &Path, bytes: &[u8], _executable: bool) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

#[cfg(unix)]
fn create_link(target: &[u8], path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path)
}

#[cfg(not(unix))]
fn create_link(target: &[u8], path: &Path) -> std::io::Result<()> {
    std::fs::write(path, target)
}

/// Takes `path` out of the way: a file or link is removed, an empty folder too.
fn clear(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

fn prune_empty_parents(root: &Path, path: &[u8], keep: Option<&Path>) {
    for a in ancestors(path).into_iter().rev() {
        let dir = fs_path(root, a);
        if keep == Some(dir.as_path()) || std::fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

/// Drops the cached attributes when `path` is an attributes file, which a write or removal changes.
fn touches_attributes(git: &GitHome, path: &[u8]) {
    if path.ends_with(b".gitattributes") {
        git.repo.reset_attributes();
    }
}

/// Orders paths so that `.gitattributes` files come first, since the files after them are converted by their rules.
pub(super) fn attributes_first<'a, T>(
    items: impl Iterator<Item = (&'a Vec<u8>, T)>,
) -> Vec<(&'a Vec<u8>, T)> {
    let mut items: Vec<_> = items.collect();
    items.sort_by_key(|(p, _)| !p.ends_with(b".gitattributes"));
    items
}

/// Writes `bytes` as the file, link or (for a submodule) folder at `path`, replacing what is there; regular files
/// are converted to their work tree form.
pub(super) fn write_bytes(
    git: &GitHome,
    path: &[u8],
    mode: FileMode,
    bytes: &[u8],
) -> Result<std::fs::Metadata> {
    let meta = write_converted(git, path, mode, bytes)?;
    // An attributes file is converted by its own rules, which only exist once it is written.
    if path.ends_with(b".gitattributes") && matches!(mode, FileMode::Regular | FileMode::Executable)
    {
        let algorithm = git.repo.algorithm();
        let before = std::fs::read(fs_path(git.repo.root()?, path))?;
        let after = git
            .repo
            .conversion(path)?
            .to_worktree(algorithm, path, bytes)?;
        if before != *after {
            return write_converted(git, path, mode, bytes);
        }
    }
    Ok(meta)
}

fn write_converted(
    git: &GitHome,
    path: &[u8],
    mode: FileMode,
    bytes: &[u8],
) -> Result<std::fs::Metadata> {
    check_writes(git, [path])?;
    let root = git.repo.root()?;
    let file = fs_path(root, path);
    let converted;
    let bytes = if matches!(mode, FileMode::Regular | FileMode::Executable) {
        converted = git
            .repo
            .conversion(path)?
            .to_worktree(git.repo.algorithm(), path, bytes)?;
        &*converted
    } else {
        bytes
    };
    touches_attributes(git, path);
    for a in ancestors(path) {
        let dir = fs_path(root, a);
        match lexists(&dir) {
            Some(m) if m.is_dir() => {}
            Some(_) => {
                std::fs::remove_file(&dir)
                    .with_context(|| format!("replacing {}", dir.display()))?;
                std::fs::create_dir(&dir)?;
            }
            None => {
                std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?
            }
        }
    }
    if mode == FileMode::Gitlink && lexists(&file).is_some_and(|m| m.is_dir()) {
        return Ok(std::fs::symlink_metadata(&file)?);
    }
    clear(&file).with_context(|| format!("replacing {}", file.display()))?;
    match mode {
        FileMode::Gitlink => std::fs::create_dir_all(&file)?,
        FileMode::Symlink if git.repo.bool_setting("core.symlinks", true) => {
            create_link(bytes, &file).with_context(|| format!("writing {}", file.display()))?
        }
        _ => create_file(&file, bytes, mode == FileMode::Executable)
            .with_context(|| format!("writing {}", file.display()))?,
    }
    Ok(std::fs::symlink_metadata(&file)?)
}

/// Writes one tree entry into the work tree and returns its index entry with the file's stat data.
pub(super) fn write_entry(git: &GitHome, path: &[u8], entry: &Entry) -> Result<IndexEntry> {
    if is_held(path, entry) {
        let mut hidden = IndexEntry::new(path, raw_mode(entry.mode), entry.id);
        hidden.skip_worktree = true;
        return Ok(hidden);
    }
    let bytes = match entry.mode {
        FileMode::Gitlink => Vec::new(),
        _ => git.repo.blob(&entry.id)?,
    };
    let meta = write_bytes(git, path, entry.mode, &bytes)?;
    let mut written = IndexEntry::new(path, raw_mode(entry.mode), entry.id);
    if entry.mode != FileMode::Gitlink {
        stat_fields(&mut written, &meta);
    }
    Ok(written)
}

/// Removes a tracked path from the work tree and any folder it leaves empty.
pub(super) fn remove_entry_file(git: &GitHome, path: &[u8]) -> Result<()> {
    remove_entry_file_keeping(git, path, None)
}

/// Like [`remove_entry_file`], but leaves the folder `keep` (the current one) in place even when it ends up empty.
pub(super) fn remove_entry_file_keeping(
    git: &GitHome,
    path: &[u8],
    keep: Option<&Path>,
) -> Result<()> {
    if pyn_gitwork::is_local_state(path) {
        return Ok(());
    }
    check_writes(git, [path])?;
    touches_attributes(git, path);
    let root = git.repo.root()?;
    let file = fs_path(root, path);
    if ancestors(path)
        .into_iter()
        .any(|a| lexists(&fs_path(root, a)).is_some_and(|m| !m.is_dir()))
    {
        return Ok(());
    }
    match lexists(&file) {
        Some(m) if m.is_dir() => {
            let _ = std::fs::remove_dir(&file);
        }
        Some(_) => {
            std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?
        }
        None => {}
    }
    prune_empty_parents(root, path, keep);
    Ok(())
}

/// Whether the work tree never gets this entry: local state or a link named `.pyn`.
pub(super) fn is_held(path: &[u8], entry: &Entry) -> bool {
    pyn_gitwork::skip_entry(path, entry.mode)
}

fn without_held(files: &BTreeMap<Vec<u8>, Entry>) -> BTreeMap<Vec<u8>, Entry> {
    let mut work = files.clone();
    work.retain(|p, e| !is_held(p, e));
    work
}

/// Keeps the index in step with a move for the entries the work tree never gets: each is recorded as left out of the
/// work tree, so that a commit keeps it and status does not call it deleted; one the move drops leaves the index.
fn keep_held(
    entries: &mut Entries,
    old: &BTreeMap<Vec<u8>, Entry>,
    new: &BTreeMap<Vec<u8>, Entry>,
) {
    for (path, _) in old.iter().filter(|(p, e)| is_held(p, e)) {
        if !new.get(path).is_some_and(|n| is_held(path, n)) {
            remove_entry(entries, path);
        }
    }
    for (path, e) in new.iter().filter(|(p, e)| is_held(p, e)) {
        let same = entries
            .get(&(path.clone(), 0))
            .is_some_and(|x| x.id == e.id && x.mode == raw_mode(e.mode));
        if !same {
            let mut hidden = IndexEntry::new(path.clone(), raw_mode(e.mode), e.id);
            hidden.skip_worktree = true;
            put_entry(entries, hidden);
        }
    }
}

/// Moves the index and work tree from the tree `old` to the tree `new` and writes the index. Returns what
/// stopped the move, with nothing changed, or the new index.
pub(super) fn move_tree(
    git: &GitHome,
    opened: &OpenIndex,
    old: Option<&ObjectId>,
    new: Option<&ObjectId>,
    mode: Mode,
) -> Result<Moved> {
    let sparse = sparse::load(git)?;
    let spec = Pathspec::default();
    let (old, new) = (git.repo.flatten(old, &spec)?, git.repo.flatten(new, &spec)?);
    let (old_work, new_work) = (without_held(&old), without_held(&new));
    check_writes(git, new_work.keys())?;
    check_collisions(git, new_work.keys())?;
    let acts = match plan(git, opened, &old_work, &new_work, mode, sparse.as_ref())? {
        Ok(acts) => acts,
        Err(blocked) => return Ok(Err(blocked)),
    };
    check_writes(git, acts.keys())?;
    let wanted: Vec<ObjectId> = acts
        .values()
        .filter_map(|a| match a {
            Act::Write(e) if e.mode != FileMode::Gitlink => Some(e.id),
            _ => None,
        })
        .collect();
    git.repo.objects().prefetch(&wanted)?;
    convert::refuse_unsupported(
        git,
        acts.iter().filter_map(|(p, a)| match a {
            Act::Write(e) => Some((p.as_slice(), e.mode)),
            Act::Remove => None,
        }),
    )?;
    let mut entries: Entries = entries_of(&opened.index);
    if mode == Mode::Force {
        entries.retain(|(p, _), _| new.contains_key(p));
    }
    keep_held(&mut entries, &old, &new);
    let absent = |entries: &Entries, path: &[u8]| {
        entries
            .get(&(path.to_vec(), 0))
            .is_some_and(|e| e.skip_worktree)
    };
    for (path, act) in &acts {
        if let Act::Remove = act {
            if !absent(&entries, path) {
                remove_entry_file(git, path)?;
            }
            remove_entry(&mut entries, path);
        }
    }
    for (path, act) in attributes_first(acts.iter()) {
        if let Act::Write(entry) = act {
            let known = entries.get(&(path.clone(), 0));
            let unmerged = (1..=3u8).any(|s| entries.contains_key(&(path.clone(), s)));
            let leave_out = known.map_or_else(
                || !unmerged && sparse.as_ref().is_some_and(|p| !p.includes(path)),
                |e| e.skip_worktree,
            );
            if leave_out && entry.mode != FileMode::Gitlink {
                let mut hidden = IndexEntry::new(path.clone(), raw_mode(entry.mode), entry.id);
                hidden.skip_worktree = true;
                put_entry(&mut entries, hidden);
                continue;
            }
            let written = write_entry(git, path, entry)?;
            put_entry(&mut entries, written);
        }
    }
    let index = index_of(opened.index.version, entries);
    git.save_index(opened, &index)?;
    Ok(Ok(index))
}
