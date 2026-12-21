//! `git status` semantics: HEAD against the index (staged), the index against the work tree (unstaged) and the
//! files git does not know about (untracked), with ignore rules applied.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};

use pyn_git::{Index, IndexEntry, stat_word};
use pyn_object::{Algorithm, FileMode, Kind as ObjectKind, ObjectHasher, ObjectId};

use crate::error::{Error, Result, io_at};
use crate::ignore::{Ignore, Level, parse_rules};
use crate::pathspec::{DirMatch, Pathspec};
use crate::repo::{Head, Repo};
use crate::tree::Entry;
use crate::{SubmoduleIgnore, SubmoduleStatus, Submodules};

const GITLINK: u32 = 0o160000;
const SYMLINK: u32 = 0o120000;
const EXECUTABLE: u32 = 0o100755;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Added,
    Modified,
    Deleted,
    TypeChange,
    Untracked,
    Unmerged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: Vec<u8>,
    /// HEAD against the index.
    pub staged: Option<Kind>,
    /// The index against the work tree, or `Untracked` or `Unmerged`.
    pub unstaged: Option<Kind>,
    /// Which index stages an unmerged path has.
    pub conflict: Option<Conflict>,
    pub submodule: Option<SubmoduleStatus>,
}

/// The index stages present for an unmerged path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Conflict {
    pub base: bool,
    pub ours: bool,
    pub theirs: bool,
}

#[derive(Debug)]
pub struct Status {
    pub head: Head,
    pub entries: Vec<StatusEntry>,
}

/// The path as the file system sees it.
pub fn fs_path(root: &Path, path: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(path))
    }
    #[cfg(not(unix))]
    {
        let mut out = root.to_path_buf();
        out.extend(
            String::from_utf8_lossy(path)
                .split('/')
                .filter(|p| !p.is_empty()),
        );
        out
    }
}

/// Whether `dst` is `src` spelled in another case on a disk that ignores case: both exist and the first component where
/// they differ is one directory entry, not two.
pub fn same_entry(root: &Path, src: &[u8], dst: &[u8]) -> bool {
    let (Ok(a), Ok(b)) = (std::str::from_utf8(src), std::str::from_utf8(dst)) else {
        return false;
    };
    if a == b || pyn_object::fold_key(a) != pyn_object::fold_key(b) {
        return false;
    }
    if !(fs_path(root, src).symlink_metadata().is_ok()
        && fs_path(root, dst).symlink_metadata().is_ok())
    {
        return false;
    }
    let mut dir = Vec::new();
    for (x, y) in a.split('/').zip(b.split('/')) {
        if x != y {
            let Ok(entries) = std::fs::read_dir(fs_path(root, &dir)) else {
                return false;
            };
            let listed: Vec<_> = entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect();
            return !(listed.iter().any(|n| n == x) && listed.iter().any(|n| n == y));
        }
        dir = {
            let mut d = dir;
            if !d.is_empty() {
                d.push(b'/');
            }
            d.extend_from_slice(x.as_bytes());
            d
        };
    }
    false
}

fn is_missing(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

#[cfg(unix)]
fn is_executable(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &Metadata) -> bool {
    false
}

/// Whether a folder above `path` is a symbolic link; what is behind it is not part of the work tree.
pub fn beyond_link(root: &Path, path: &[u8]) -> bool {
    let folders = path.iter().enumerate().filter(|(_, b)| **b == b'/');
    folders
        .filter_map(|(at, _)| path.get(..at).filter(|folder| !folder.is_empty()))
        .any(|folder| {
            std::fs::symlink_metadata(fs_path(root, folder))
                .is_ok_and(|m| m.file_type().is_symlink())
        })
}

/// What is at `path` in the work tree, links not followed; not found when it is [`beyond_link`].
pub fn worktree_meta(root: &Path, path: &[u8]) -> std::io::Result<Metadata> {
    if beyond_link(root, path) {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    std::fs::symlink_metadata(fs_path(root, path))
}

/// [`beyond_link`] for the paths of an index, whose files mostly share the folder of the one before.
struct Folders<'a> {
    root: &'a Path,
    last: Option<(Vec<u8>, bool)>,
}

impl Folders<'_> {
    fn beyond_link(&mut self, path: &[u8]) -> bool {
        let Some(folder) = path
            .iter()
            .rposition(|b| *b == b'/')
            .and_then(|at| path.get(..at))
        else {
            return false;
        };
        if let Some((last, linked)) = &self.last
            && last == folder
        {
            return *linked;
        }
        let linked = beyond_link(self.root, path);
        self.last = Some((folder.to_vec(), linked));
        linked
    }
}

/// The git file mode of a work tree file as it stands, symlinks not followed; `None` for a folder or special file.
pub fn worktree_mode(meta: &Metadata) -> Option<FileMode> {
    if meta.file_type().is_symlink() {
        Some(FileMode::Symlink)
    } else if meta.is_file() {
        Some(if is_executable(meta) {
            FileMode::Executable
        } else {
            FileMode::Regular
        })
    } else {
        None
    }
}

/// The blob id of what git would store for the file at `path` (a symlink's target), without filters applied.
pub fn hash_worktree_file(algorithm: Algorithm, path: &Path) -> Result<(FileMode, ObjectId)> {
    let meta = std::fs::symlink_metadata(path).map_err(io_at(path))?;
    let mode = worktree_mode(&meta)
        .ok_or_else(|| Error::Invalid(format!("{} is not a file", path.display())))?;
    if mode == FileMode::Symlink {
        let target = read_link_bytes(path)?;
        return Ok((
            mode,
            pyn_object::hash_object(algorithm, ObjectKind::Blob, &target)?,
        ));
    }
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(io_at(path))?;
    let mut hasher = ObjectHasher::blob(algorithm, meta.len());
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(io_at(path))?;
        if n == 0 {
            break;
        }
        let read = buf
            .get(..n)
            .ok_or_else(|| io_at(path)(std::io::Error::other("a read overran its buffer")))?;
        hasher.update(read)?;
    }
    Ok((mode, hasher.finish()?))
}

impl Repo {
    /// Like [`hash_worktree_file`], but of the repository form of the file: line endings and `ident` converted as
    /// `add` would, and nothing warned about. `index_id` is the path's index blob, which auto conversion consults.
    pub fn hash_worktree_entry(
        &self,
        path: &[u8],
        file: &Path,
        index_id: Option<ObjectId>,
    ) -> Result<(FileMode, ObjectId)> {
        let meta = std::fs::symlink_metadata(file).map_err(io_at(file))?;
        if worktree_mode(&meta).is_none_or(|m| m == FileMode::Symlink)
            || self.conversion(path)?.is_identity()
        {
            return hash_worktree_file(self.algorithm(), file);
        }
        let mode = worktree_mode(&meta).unwrap_or(FileMode::Regular);
        let clean = self.read_clean(path, file, index_id, false)?;
        let id = pyn_object::hash_object(self.algorithm(), ObjectKind::Blob, &clean.data)?;
        Ok((mode, id))
    }

    /// The repository form of the regular file at `file`; with `check_roundtrip`, `core.safecrlf` is enforced and
    /// its warnings returned.
    pub fn read_clean(
        &self,
        path: &[u8],
        file: &Path,
        index_id: Option<ObjectId>,
        check_roundtrip: bool,
    ) -> Result<crate::Converted<'static>> {
        self.read_clean_with(path, file, index_id, check_roundtrip, false)
    }

    /// Like [`Self::read_clean`]; `renormalize` converts CRLF even where the index blob has carriage returns.
    pub fn read_clean_with(
        &self,
        path: &[u8],
        file: &Path,
        index_id: Option<ObjectId>,
        check_roundtrip: bool,
        renormalize: bool,
    ) -> Result<crate::Converted<'static>> {
        let bytes = std::fs::read(file).map_err(io_at(file))?;
        let conv = self.conversion(path)?;
        let blob = || index_id.and_then(|id| self.blob(&id).ok());
        let opts = crate::ToGit {
            check_roundtrip,
            renormalize,
            index_blob: &blob,
        };
        let out = conv.to_git(path, &bytes, &opts)?;
        Ok(crate::Converted {
            data: std::borrow::Cow::Owned(out.data.into_owned()),
            warnings: out.warnings,
        })
    }
}

fn read_link_bytes(path: &Path) -> Result<Vec<u8>> {
    let target = std::fs::read_link(path).map_err(io_at(path))?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(target.into_os_string().into_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(target.to_string_lossy().into_owned().into_bytes())
    }
}

/// Which stat fields beyond size and mtime must match: `core.checkStat` (`default`/`minimal`) and `core.trustCtime`.
#[derive(Clone, Copy)]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "read only where stat has these fields")
)]
struct StatCheck {
    owner_and_inode: bool,
    ctime: bool,
}

#[cfg(unix)]
fn stat_matches(meta: &Metadata, e: &IndexEntry, check: StatCheck) -> bool {
    use std::os::unix::fs::MetadataExt;
    // Whole seconds only: git is built without nanosecond stat comparison by default.
    stat_word(meta.len()) == e.size
        && stat_word(meta.mtime().cast_unsigned()) == e.mtime.seconds
        && (!check.ctime || stat_word(meta.ctime().cast_unsigned()) == e.ctime.seconds)
        && (!check.owner_and_inode
            || (stat_word(meta.ino()) == e.ino && meta.uid() == e.uid && meta.gid() == e.gid))
}

#[cfg(not(unix))]
fn stat_matches(_: &Metadata, _: &IndexEntry, _: StatCheck) -> bool {
    false
}

fn row(rows: &mut BTreeMap<Vec<u8>, StatusEntry>, path: Vec<u8>) -> &mut StatusEntry {
    rows.entry(path.clone()).or_insert_with(|| StatusEntry {
        path,
        staged: None,
        unstaged: None,
        conflict: None,
        submodule: None,
    })
}

fn leaf_mode(raw: u32) -> FileMode {
    match raw {
        GITLINK => FileMode::Gitlink,
        SYMLINK => FileMode::Symlink,
        m if m & 0o111 != 0 => FileMode::Executable,
        _ => FileMode::Regular,
    }
}

fn is_link(mode: FileMode) -> bool {
    mode == FileMode::Symlink
}

impl Repo {
    pub fn status(&self) -> Result<Status> {
        self.status_in(&Pathspec::default())
    }

    /// Like [`Self::status`], listing untracked paths only where `spec` selects them: a folder is one `dir/` entry
    /// when the pathspec takes it whole, and is opened up otherwise.
    pub fn status_in(&self, spec: &Pathspec) -> Result<Status> {
        let head = self.head()?;
        let index = self.read_index()?;
        let modules = self.submodules();
        let mut rows: BTreeMap<Vec<u8>, StatusEntry> = BTreeMap::new();
        let forced_all = *self
            .ignore_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Some(SubmoduleIgnore::All);
        let committed = match head.id() {
            Some(id) if forced_all => Some(self.commit(&id)?.tree),
            _ => None,
        };
        for (path, kind) in self.staged_changes(&head, &index)? {
            if forced_all {
                let staged = index
                    .entries
                    .iter()
                    .any(|e| e.path == path && e.mode == GITLINK);
                let recorded = match &committed {
                    Some(tree) => self
                        .entry_at(tree, &path)?
                        .is_some_and(|e| e.mode == pyn_object::FileMode::Gitlink),
                    None => false,
                };
                if staged || recorded {
                    continue;
                }
            }
            row(&mut rows, path).staged = Some(kind);
        }
        for (path, kind) in self.worktree_changes_with(&index, Some(&modules), (true, false))? {
            row(&mut rows, path).unstaged = Some(kind);
        }
        for e in index
            .entries
            .iter()
            .filter(|e| e.stage == 0 && e.mode == GITLINK)
        {
            if let Some(row) = rows.get_mut(&e.path)
                && row.unstaged == Some(Kind::Modified)
            {
                row.submodule = modules.status(&e.path, e.id, SubmoduleIgnore::None)?;
            }
        }
        for e in index.entries.iter().filter(|e| e.stage > 0) {
            let c = row(&mut rows, e.path.clone())
                .conflict
                .get_or_insert_with(Conflict::default);
            match e.stage {
                1 => c.base = true,
                2 => c.ours = true,
                _ => c.theirs = true,
            }
        }
        for path in self.untracked_in(&index, spec)? {
            row(&mut rows, path).unstaged = Some(Kind::Untracked);
        }
        Ok(Status {
            head,
            entries: rows.into_values().collect(),
        })
    }

    /// The index, empty when there is none yet.
    pub fn read_index(&self) -> Result<Index> {
        Ok(self.git().read_index()?.unwrap_or_else(|| Index::new(2)))
    }

    /// The index's resolved entries (stage 0) as tree leaves, without intent-to-add placeholders.
    pub fn index_leaves(&self, index: &Index) -> BTreeMap<Vec<u8>, Entry> {
        index
            .entries
            .iter()
            .filter(|e| e.stage == 0 && !e.intent_to_add)
            .map(|e| {
                (
                    e.path.clone(),
                    Entry {
                        mode: leaf_mode(e.mode),
                        id: e.id,
                    },
                )
            })
            .collect()
    }

    /// Paths whose index entry differs from HEAD's tree.
    pub fn staged_changes(&self, head: &Head, index: &Index) -> Result<BTreeMap<Vec<u8>, Kind>> {
        let tree = match head.id() {
            Some(id) => Some(self.commit(&id)?.tree),
            None => None,
        };
        let committed = self.flatten(tree.as_ref(), &Pathspec::default())?;
        let staged = self.index_leaves(index);
        let unmerged: HashSet<&[u8]> = index
            .entries
            .iter()
            .filter(|e| e.stage > 0)
            .map(|e| e.path.as_slice())
            .collect();
        let mut out = BTreeMap::new();
        for path in committed.keys().chain(staged.keys()) {
            if unmerged.contains(path.as_slice()) {
                continue;
            }
            let kind = match (committed.get(path), staged.get(path)) {
                (None, Some(_)) => Kind::Added,
                (Some(_), None) => Kind::Deleted,
                (Some(a), Some(b)) if a == b => continue,
                (Some(a), Some(b)) if is_link(a.mode) != is_link(b.mode) => Kind::TypeChange,
                (Some(_), Some(_)) => Kind::Modified,
                (None, None) => continue,
            };
            out.insert(path.clone(), kind);
        }
        Ok(out)
    }

    /// Paths whose work tree file differs from the index, plus unmerged paths.
    pub fn unstaged_changes(&self, index: &Index) -> Result<BTreeMap<Vec<u8>, Kind>> {
        self.unstaged_changes_with_submodules(index, &self.submodules())
    }

    /// Work tree changes using the current operation's submodule settings.
    pub fn unstaged_changes_with_submodules(
        &self,
        index: &Index,
        modules: &Submodules<'_>,
    ) -> Result<BTreeMap<Vec<u8>, Kind>> {
        self.worktree_changes(index, Some(modules))
    }

    /// Changes to stage, retaining index policy without submodule display ignores.
    pub fn unstaged_changes_for_staging(&self, index: &Index) -> Result<BTreeMap<Vec<u8>, Kind>> {
        self.worktree_changes(index, None)
    }

    /// Like [`Self::unstaged_changes`], but as `git ls-files -m` decides: a file whose size differs from the index
    /// entry's is modified without comparing its converted content, and one beyond a link is looked at.
    pub fn unstaged_changes_by_stat(&self, index: &Index) -> Result<BTreeMap<Vec<u8>, Kind>> {
        self.worktree_changes_with(index, Some(&self.submodules()), (true, true))
    }

    /// Like [`Self::unstaged_changes`], for a command that writes or removes files: as git does there, a file reached
    /// through a link is a local change to keep, not a deleted file. It is not read.
    pub fn unstaged_changes_to_keep(&self, index: &Index) -> Result<BTreeMap<Vec<u8>, Kind>> {
        let root = self.root()?;
        let mut changes = self.unstaged_changes(index)?;
        for (path, kind) in &mut changes {
            if *kind == Kind::Deleted
                && beyond_link(root, path)
                && std::fs::symlink_metadata(fs_path(root, path)).is_ok()
            {
                *kind = Kind::Modified;
            }
        }
        Ok(changes)
    }

    fn worktree_changes(
        &self,
        index: &Index,
        modules: Option<&Submodules<'_>>,
    ) -> Result<BTreeMap<Vec<u8>, Kind>> {
        self.worktree_changes_with(index, modules, (false, false))
    }

    fn worktree_changes_with(
        &self,
        index: &Index,
        modules: Option<&Submodules<'_>>,
        (size_decides, through_links): (bool, bool),
    ) -> Result<BTreeMap<Vec<u8>, Kind>> {
        let root = self.root()?;
        let file_mode = self.bool_setting("core.filemode", true);
        let index_time = std::fs::metadata(self.git().index_path())
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        let full = !self
            .config()
            .get("core.checkStat")
            .is_some_and(|v| v.eq_ignore_ascii_case("minimal"));
        let stat = StatCheck {
            owner_and_inode: full,
            ctime: full && self.bool_setting("core.trustCtime", true),
        };
        let mut out = BTreeMap::new();
        let mut folders = Folders { root, last: None };
        for e in &index.entries {
            if e.stage > 0 {
                out.insert(e.path.clone(), Kind::Unmerged);
            } else if let Some(kind) = self.check_entry(
                root,
                e,
                Scan {
                    file_mode,
                    index_time,
                    size_decides,
                    stat,
                    gone: !through_links && folders.beyond_link(&e.path),
                },
                modules,
            )? {
                out.insert(e.path.clone(), kind);
            }
        }
        Ok(out)
    }

    fn check_entry(
        &self,
        root: &Path,
        e: &IndexEntry,
        scan: Scan,
        modules: Option<&Submodules<'_>>,
    ) -> Result<Option<Kind>> {
        let Scan {
            file_mode,
            index_time,
            size_decides,
            stat,
            gone,
        } = scan;
        if e.assume_valid || e.skip_worktree {
            return Ok(None);
        }
        if e.mode == GITLINK
            && let Some(modules) = modules
            && modules.ignore(&e.path, SubmoduleIgnore::None)? == SubmoduleIgnore::All
        {
            return Ok(None);
        }
        if gone {
            return Ok(Some(Kind::Deleted));
        }
        let path = fs_path(root, &e.path);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if is_missing(&err) => return Ok(Some(Kind::Deleted)),
            Err(err) => return Err(io_at(&path)(err)),
        };
        if e.mode == GITLINK {
            return Ok(if meta.is_dir() {
                if let Some(modules) = modules {
                    modules
                        .status(&e.path, e.id, SubmoduleIgnore::None)?
                        .filter(SubmoduleStatus::changed)
                        .map(|_| Kind::Modified)
                } else if path.join(".git").exists() {
                    self.open_submodule(&path)?
                        .head_commit()?
                        .filter(|head| *head != e.id)
                        .map(|_| Kind::Modified)
                } else {
                    None
                }
            } else {
                Some(Kind::TypeChange)
            });
        }
        let Some(mode) = worktree_mode(&meta) else {
            return Ok(Some(Kind::Deleted));
        };
        if is_link(mode) != (e.mode == SYMLINK) {
            return Ok(Some(Kind::TypeChange));
        }
        if e.intent_to_add {
            return Ok(Some(Kind::Added));
        }
        let mode_differs =
            file_mode && !is_link(mode) && (mode == FileMode::Executable) != (e.mode == EXECUTABLE);
        let racy = index_time.is_none_or(|t| u64::from(e.mtime.seconds) >= t);
        if !mode_differs && !racy && stat_matches(&meta, e, stat) {
            return Ok(None);
        }
        if size_decides && !mode_differs && e.size != 0 && stat_word(meta.len()) != e.size {
            return Ok(Some(Kind::Modified));
        }
        let (_, id) = self.hash_worktree_entry(&e.path, &path, Some(e.id))?;
        Ok((id != e.id || mode_differs).then_some(Kind::Modified))
    }

    /// Files and folders in the work tree that the index does not track and no ignore rule hides. A folder with
    /// nothing tracked in it is reported once, as `dir/`.
    pub fn untracked(&self, index: &Index) -> Result<Vec<Vec<u8>>> {
        self.untracked_in(index, &Pathspec::default())
    }

    /// Like [`Self::untracked`], limited to what `spec` selects.
    pub fn untracked_in(&self, index: &Index, spec: &Pathspec) -> Result<Vec<Vec<u8>>> {
        let root = self.root()?;
        let ignore = self.ignore()?;
        let fold = self.bool_setting("core.ignorecase", false);
        let mut files: HashSet<Cow<[u8]>> = HashSet::new();
        let mut dirs: HashSet<Cow<[u8]>> = HashSet::new();
        let mut gitlinks: HashSet<Cow<[u8]>> = HashSet::new();
        for e in &index.entries {
            files.insert(name_key(&e.path, fold));
            if e.mode == GITLINK {
                gitlinks.insert(name_key(&e.path, fold));
            }
            for (i, _) in e.path.iter().enumerate().filter(|(_, b)| **b == b'/') {
                if let Some(dir) = e.path.get(..i) {
                    dirs.insert(name_key(dir, fold));
                }
            }
        }
        let walk = Walk {
            root,
            ignore: &ignore,
            files: &files,
            dirs: &dirs,
            gitlinks: &gitlinks,
            fold,
            spec,
        };
        let mut out = Vec::new();
        walk.folder(b"", &mut Vec::new(), &mut out)?;
        out.sort();
        Ok(out)
    }
}

#[derive(Clone, Copy)]
struct Scan {
    file_mode: bool,
    index_time: Option<u64>,
    size_decides: bool,
    stat: StatCheck,
    /// The entry is beyond a link.
    gone: bool,
}

struct Walk<'a> {
    root: &'a Path,
    ignore: &'a Ignore,
    files: &'a HashSet<Cow<'a, [u8]>>,
    dirs: &'a HashSet<Cow<'a, [u8]>>,
    gitlinks: &'a HashSet<Cow<'a, [u8]>>,
    /// The disk ignores case (`core.ignorecase`): names match the index regardless of it.
    fold: bool,
    spec: &'a Pathspec,
}

/// The name as the index is searched: folded where the disk ignores case.
fn name_key(path: &[u8], fold: bool) -> Cow<'_, [u8]> {
    match std::str::from_utf8(path) {
        Ok(text) if fold => Cow::Owned(pyn_object::fold_key(text).into_bytes()),
        _ => Cow::Borrowed(path),
    }
}

impl Walk<'_> {
    fn has(&self, set: &HashSet<Cow<'_, [u8]>>, path: &[u8]) -> bool {
        set.contains(&name_key(path, self.fold))
    }

    fn level(&self, dir: &[u8]) -> Result<Option<Level>> {
        let file = fs_path(self.root, dir).join(".gitignore");
        match std::fs::symlink_metadata(&file) {
            Ok(m) if m.is_file() => {
                let bytes = std::fs::read(&file).map_err(io_at(&file))?;
                let mut base = dir.to_vec();
                if !base.is_empty() {
                    base.push(b'/');
                }
                Ok(Some(Level::new(&base, parse_rules(&bytes))))
            }
            _ => Ok(None),
        }
    }

    fn entries(&self, dir: &[u8]) -> Result<Vec<(Vec<u8>, std::fs::FileType)>> {
        let path = fs_path(self.root, dir);
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(io_at(&path))? {
            let entry = entry.map_err(io_at(&path))?;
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
            let kind = entry.file_type().map_err(io_at(&path))?;
            out.push((name, kind));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn child(dir: &[u8], name: &[u8]) -> Vec<u8> {
        let mut p = dir.to_vec();
        if !p.is_empty() {
            p.push(b'/');
        }
        p.extend_from_slice(name);
        p
    }

    /// Reports untracked paths under a folder that holds tracked files.
    fn folder(&self, dir: &[u8], levels: &mut Vec<Level>, out: &mut Vec<Vec<u8>>) -> Result<()> {
        let pushed = self.level(dir)?.map(|l| levels.push(l)).is_some();
        for (name, kind) in self.entries(dir)? {
            if name == b".git" {
                continue;
            }
            let path = Self::child(dir, &name);
            if kind.is_dir() {
                if self.has(self.gitlinks, &path) || self.ignored(levels, &path, true) {
                    continue;
                }
                if self.has(self.dirs, &path) {
                    if self.spec.may_contain(&path) {
                        self.folder(&path, levels, out)?;
                    }
                    continue;
                }
                let nested = fs_path(self.root, &path).join(".git").exists();
                match self.spec.dir_match(&path) {
                    DirMatch::None => {}
                    DirMatch::Leading if !nested => self.folder(&path, levels, out)?,
                    DirMatch::Leading => {}
                    DirMatch::Whole if self.holds_untracked(&path, levels)? => {
                        let mut shown = path;
                        shown.push(b'/');
                        out.push(shown);
                    }
                    DirMatch::Whole => {}
                }
            } else if !self.has(self.files, &path)
                && self.spec.matches(&path)
                && !self.ignored(levels, &path, false)
            {
                out.push(path);
            }
        }
        if pushed {
            levels.pop();
        }
        Ok(())
    }

    /// Whether an untracked folder has anything in it that the pathspec selects and no rule ignores; a nested
    /// repository counts.
    fn holds_untracked(&self, dir: &[u8], levels: &mut Vec<Level>) -> Result<bool> {
        let pushed = self.level(dir)?.map(|l| levels.push(l)).is_some();
        let mut found = false;
        for (name, kind) in self.entries(dir)? {
            let path = Self::child(dir, &name);
            if name == b".git" {
                found = true;
            } else if kind.is_dir() {
                found = self.spec.dir_match(&path) != DirMatch::None
                    && !self.ignored(levels, &path, true)
                    && self.holds_untracked(&path, levels)?;
            } else {
                found = self.spec.matches(&path) && !self.ignored(levels, &path, false);
            }
            if found {
                break;
            }
        }
        if pushed {
            levels.pop();
        }
        Ok(found)
    }

    fn ignored(&self, levels: &[Level], path: &[u8], is_dir: bool) -> bool {
        self.ignore.is_ignored(levels, path, is_dir)
    }
}
