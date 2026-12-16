//! `pyn worktree` on a git repository: linked work trees kept in git's layout (`.git/worktrees/<name>/` with `HEAD`,
//! `gitdir`, `commondir` and `locked`, and a `.git` file in the work tree), so git and pyn can share them.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use pyn_git::{Ref, RefStore};
use pyn_object::ObjectId;

use super::GitHome;
use super::plumbing::{emit_bytes, usage};
use super::reflog::limit;
use super::switch::subject;
use super::worktree::{Mode, move_tree};

const BRANCHES: &str = "refs/heads/";
/// What to do before a work tree with changes is removed.
pub(crate) const KEEP_FIRST: &str = "commit or stash what you want to keep first";
const GITDIR_MISSING: &str = "gitdir file points to non-existent location";

/// Manage multiple work trees attached to the same repository.
#[derive(Debug, Args)]
pub struct WorktreeArgs {
    #[command(subcommand)]
    pub(crate) action: Action,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Create a work tree at <path> for a branch or commit.
    Add(AddArgs),
    /// List the repository's work trees.
    List(ListArgs),
    /// Lock a work tree so it is not pruned, moved or removed.
    Lock(LockArgs),
    /// Unlock a work tree.
    Unlock(TreeArg),
    /// Move a work tree to a new location.
    Move(MoveArgs),
    /// Remove the administrative files of work trees whose folder is gone.
    Prune(PruneArgs),
    /// Remove a work tree.
    Remove(RemoveArgs),
    /// Fix the links between the repository and its work trees after either was moved by hand.
    Repair(RepairArgs),
}

impl WorktreeArgs {
    /// Whether the command changes the repository or a work tree.
    pub(crate) fn writes(&self) -> bool {
        !matches!(self.action, Action::List(_))
    }
}

#[derive(Debug, Args)]
pub(crate) struct AddArgs {
    /// Create the work tree even if the branch is checked out elsewhere or the path is registered but missing.
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub(crate) force: u8,
    /// Create a new branch at the commit.
    #[arg(short = 'b', value_name = "new-branch")]
    pub(crate) new_branch: Option<String>,
    /// Create the branch, or reset it when it exists.
    #[arg(short = 'B', value_name = "new-branch")]
    pub(crate) reset_branch: Option<String>,
    /// Detach HEAD at the commit.
    #[arg(short, long)]
    pub(crate) detach: bool,
    /// Do not populate the work tree.
    #[arg(long)]
    pub(crate) no_checkout: bool,
    /// Populate the work tree (the default).
    #[arg(long, overrides_with = "no_checkout")]
    pub(crate) checkout: bool,
    /// Lock the work tree after creating it.
    #[arg(long)]
    pub(crate) lock: bool,
    /// Why the work tree is locked (needs --lock).
    #[arg(long, requires = "lock")]
    pub(crate) reason: Option<String>,
    /// Make an unborn branch with an empty work tree.
    #[arg(long)]
    pub(crate) orphan: bool,
    /// Print nothing.
    #[arg(short, long)]
    pub(crate) quiet: bool,
    pub(crate) path: String,
    pub(crate) commit_ish: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    /// Machine-readable output.
    #[arg(long)]
    pub(crate) porcelain: bool,
    /// End each porcelain field with a NUL instead of a newline.
    #[arg(short = 'z')]
    pub(crate) nul: bool,
    /// Also show why a work tree is locked or prunable.
    #[arg(short, long)]
    pub(crate) verbose: bool,
    /// Treat a work tree whose folder went missing before this time as prunable.
    #[arg(long)]
    pub(crate) expire: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct LockArgs {
    /// Why the work tree is locked.
    #[arg(long)]
    pub(crate) reason: Option<String>,
    pub(crate) worktree: String,
}

#[derive(Debug, Args)]
pub(crate) struct TreeArg {
    pub(crate) worktree: String,
}

#[derive(Debug, Args)]
pub(crate) struct MoveArgs {
    /// Move a locked work tree when given twice.
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub(crate) force: u8,
    pub(crate) worktree: String,
    pub(crate) new_path: String,
}

#[derive(Debug, Args)]
pub(crate) struct PruneArgs {
    /// Show what would be removed.
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,
    /// Report each removal.
    #[arg(short, long)]
    pub(crate) verbose: bool,
    /// Only prune work trees whose folder went missing before this time.
    #[arg(long)]
    pub(crate) expire: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct RemoveArgs {
    /// Remove with local changes, and a locked work tree when given twice.
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub(crate) force: u8,
    pub(crate) worktree: String,
}

#[derive(Debug, Args)]
pub(crate) struct RepairArgs {
    pub(crate) paths: Vec<String>,
}

pub(crate) enum HeadState {
    Branch(String, Option<ObjectId>),
    Detached(ObjectId),
}

pub(crate) struct Tree {
    pub(crate) path: PathBuf,
    /// The admin folder under `worktrees/`; `None` for the main work tree.
    pub(crate) name: Option<String>,
    pub(crate) git_dir: PathBuf,
    pub(crate) head: HeadState,
    pub(crate) locked: Option<String>,
    pub(crate) prunable: Option<&'static str>,
    pub(crate) bare: bool,
}

/// Where a repository keeps its work trees: the shared folder (with `worktrees/` in it) and, relative to a work
/// tree's root, the file that names its admin folder.
pub(crate) struct Layout<'a> {
    pub(crate) common: &'a Path,
    pub(crate) pointer: &'a Path,
    /// What a folder that is a repository of its own has, relative to its root.
    pub(crate) own_store: &'a Path,
}

/// What the pointer file `pointer` (`gitdir: <path>`) says.
pub(crate) fn pointer_target(pointer: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(pointer).ok()?;
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    (!target.is_empty()).then(|| PathBuf::from(target))
}

/// The admin folder that a pointer file names; git may write it relative to the file.
pub(crate) fn named_by(pointer: &Path) -> Option<PathBuf> {
    Some(pointer.parent()?.join(pointer_target(pointer)?))
}

/// Whether two paths name one place, also when nothing is there any more.
pub(crate) fn same_place(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| pyn_git::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    a == b || canon(a) == canon(b)
}

/// Whether the pointer file `pointer` names the admin folder `admin`.
pub(crate) fn points_back(pointer: &Path, admin: &Path) -> bool {
    named_by(pointer).is_some_and(|named| same_place(&named, admin))
}

/// Puts `text` in the place of `file`, whole and without following a link that is there.
fn put(file: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let writing = || format!("writing {}", file.display());
    let (new, mut out) = crate::workspace::new_beside(file).with_context(writing)?;
    let done = out.write_all(text.as_bytes()).and_then(|()| {
        drop(out);
        crate::platform::replace_file(&new, file)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done.with_context(writing)
}

pub(super) fn worktree(git: &GitHome, cwd: &Path, args: WorktreeArgs) -> Result<()> {
    match args.action {
        Action::Add(a) => add(git, cwd, a),
        Action::List(a) => list(git, a),
        Action::Lock(a) => lock(git, cwd, a),
        Action::Unlock(a) => unlock(git, cwd, a),
        Action::Move(a) => move_tree_to(git, cwd, a),
        Action::Prune(a) => prune(git, a),
        Action::Remove(a) => remove(git, cwd, a),
        Action::Repair(a) => repair(git, cwd, a),
    }
}

/// `p` made absolute against `cwd` and lexically normalised, with the folders that exist resolved.
pub(crate) fn absolute(cwd: &Path, p: &str) -> PathBuf {
    let joined = cwd.join(p);
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    match out.file_name().map(ToOwned::to_owned) {
        Some(name) => match out.parent().map(pyn_git::canonicalize) {
            Some(Ok(parent)) => parent.join(name),
            _ => out,
        },
        None => out,
    }
}

/// `path` with the part of it that exists resolved, so that a link in it hides nothing.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|a| Some((pyn_git::canonicalize(a).ok()?, path.strip_prefix(a).ok()?)))
        .map_or_else(
            || path.to_path_buf(),
            |(there, rest)| match rest.as_os_str().is_empty() {
                true => there,
                false => there.join(rest),
            },
        )
}

fn common_dir(git: &GitHome) -> &Path {
    git.repo.git().common_dir()
}

fn refs_of(git: &GitHome, git_dir: &Path) -> RefStore {
    RefStore::new(
        git_dir.to_path_buf(),
        common_dir(git).to_path_buf(),
        git.algorithm(),
    )
}

fn head_of(git: &GitHome, git_dir: &Path) -> Result<HeadState> {
    let refs = refs_of(git, git_dir);
    Ok(match refs.head()? {
        Ref::Direct(id) => HeadState::Detached(id),
        Ref::Symbolic(target) => {
            let id = refs.resolve(&target)?;
            HeadState::Branch(target, id)
        }
    })
}

pub(crate) fn read_trimmed(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim_end().to_string())
}

fn is_bare(git: &GitHome) -> bool {
    git.config().get_bool("core.bare").ok().flatten() == Some(true)
}

fn main_tree(git: &GitHome) -> Result<Tree> {
    let common = common_dir(git);
    let bare = is_bare(git);
    let path = if bare {
        common.to_path_buf()
    } else {
        common.parent().unwrap_or(common).to_path_buf()
    };
    Ok(Tree {
        path,
        name: None,
        git_dir: common.to_path_buf(),
        head: head_of(git, common)?,
        locked: None,
        prunable: None,
        bare,
    })
}

/// Why the admin folder `dir` is stale, if it is: git's reasons, with a gitdir older than `expire` required.
pub(crate) fn stale(dir: &Path, expire: i64) -> Option<&'static str> {
    if dir.join("locked").exists() {
        return None;
    }
    let gitdir = dir.join("gitdir");
    let Some(target) = read_trimmed(&gitdir) else {
        return Some("gitdir file does not exist");
    };
    if target.is_empty() {
        return Some("invalid gitdir file");
    }
    if Path::new(&target).exists() {
        return None;
    }
    let modified = std::fs::metadata(&gitdir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    (modified <= expire).then_some(GITDIR_MISSING)
}

pub(crate) fn admin_dirs(common: &Path) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(common.join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    found.sort();
    found
}

/// The main work tree followed by the linked ones that have a readable `gitdir`.
fn trees(git: &GitHome, expire: i64) -> Result<Vec<Tree>> {
    let mut all = vec![main_tree(git)?];
    all.extend(linked_trees(&layout(git), expire, |dir| head_of(git, dir))?);
    Ok(all)
}

fn layout(git: &GitHome) -> Layout<'_> {
    Layout {
        common: common_dir(git),
        pointer: Path::new(".git"),
        own_store: Path::new(".git/HEAD"),
    }
}

/// The root of the work tree whose pointer file is `target`.
pub(crate) fn root_of(layout: &Layout, target: &Path) -> PathBuf {
    let mut root = target;
    for _ in layout.pointer.components() {
        root = root.parent().unwrap_or(root);
    }
    root.to_path_buf()
}

/// The linked work trees of a repository that have a readable `gitdir`, by admin folder name.
pub(crate) fn linked_trees(
    layout: &Layout,
    expire: i64,
    head: impl Fn(&Path) -> Result<HeadState>,
) -> Result<Vec<Tree>> {
    let mut all = Vec::new();
    for (name, dir) in admin_dirs(layout.common) {
        let Some(target) = read_trimmed(&dir.join("gitdir")).filter(|t| !t.is_empty()) else {
            continue;
        };
        let head = match head(&dir) {
            // Removed since the registry was listed.
            Err(_) if !dir.join("gitdir").exists() => continue,
            head => head?,
        };
        all.push(Tree {
            path: root_of(layout, Path::new(&target)),
            head,
            locked: read_trimmed(&dir.join("locked"))
                .or_else(|| dir.join("locked").exists().then(String::new)),
            prunable: stale(&dir, expire),
            git_dir: dir,
            name: Some(name),
            bare: false,
        });
    }
    Ok(all)
}

pub(crate) fn find<'a>(all: &'a [Tree], cwd: &Path, spec: &str) -> Result<&'a Tree> {
    let abs = absolute(cwd, spec);
    let canon = |p: &Path| pyn_git::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let want = canon(&abs);
    if let Some(t) = all.iter().find(|t| canon(&t.path) == want) {
        return Ok(t);
    }
    let suffixed: Vec<&Tree> = all
        .iter()
        .filter(|t| !spec.is_empty() && t.path.ends_with(spec))
        .collect();
    match suffixed.as_slice() {
        [one] => Ok(one),
        _ => bail!("'{spec}' is not a working tree"),
    }
}

/// What a `locked` file holds: the reason and a newline, or nothing.
/// What `locked` holds while `add` is still making the work tree, as in git.
pub(crate) const INITIALIZING: &str = "initializing\n";

pub(crate) fn reason_text(reason: Option<&str>) -> String {
    reason.map_or_else(String::new, |r| format!("{r}\n"))
}

pub(crate) fn lock_note(reason: &str) -> String {
    if reason.is_empty() {
        String::new()
    } else {
        format!(", reason: {reason}")
    }
}

fn list(git: &GitHome, args: ListArgs) -> Result<()> {
    let expire = list_expire(&args)?;
    let all = trees(git, expire)?;
    let min = git.repo.abbreviation_len(None)?;
    print_list(&all, &args, git.zero_id(), min, &|id| {
        Ok(git.repo.abbreviate(id)?)
    })
}

/// The time a missing work tree must have been gone since to be prunable, checking the flags that go with `-z`.
pub(crate) fn list_expire(args: &ListArgs) -> Result<i64> {
    if args.nul && !args.porcelain {
        bail!("the option '-z' requires '--porcelain'");
    }
    match &args.expire {
        Some(t) => limit(t),
        None => Ok(i64::MAX),
    }
}

/// Prints `all` as `list` does: `min` is the shortest abbreviation, `abbreviate` shortens an id.
pub(crate) fn print_list(
    all: &[Tree],
    args: &ListArgs,
    zero: ObjectId,
    min: usize,
    abbreviate: &dyn Fn(&ObjectId) -> Result<String>,
) -> Result<()> {
    let mut out = String::new();
    let end = if args.nul { '\0' } else { '\n' };
    if args.porcelain {
        for t in all {
            let _ = write!(out, "worktree {}{end}", t.path.display());
            if t.bare {
                let _ = write!(out, "bare{end}");
            } else {
                match &t.head {
                    HeadState::Branch(r, id) => {
                        let _ = write!(out, "HEAD {}{end}", id.unwrap_or(zero));
                        let _ = write!(out, "branch {r}{end}");
                    }
                    HeadState::Detached(id) => {
                        let _ = write!(out, "HEAD {id}{end}detached{end}");
                    }
                }
            }
            if let Some(reason) = &t.locked {
                if reason.is_empty() {
                    let _ = write!(out, "locked{end}");
                } else {
                    let _ = write!(out, "locked {reason}{end}");
                }
            }
            if let Some(reason) = t.prunable {
                let _ = write!(out, "prunable {reason}{end}");
            }
            out.push(end);
        }
        emit_bytes(out.as_bytes());
        return Ok(());
    }
    let width = all
        .iter()
        .map(|t| t.path.as_os_str().len())
        .max()
        .unwrap_or(0);
    for t in all {
        let _ = write!(out, "{:<width$}", t.path.display());
        if t.bare {
            out.push_str(" (bare)");
        } else {
            let (id, label) = match &t.head {
                HeadState::Branch(r, id) => (
                    id.unwrap_or(zero),
                    format!("[{}]", r.strip_prefix(BRANCHES).unwrap_or(r)),
                ),
                HeadState::Detached(id) => (*id, "(detached HEAD)".to_string()),
            };
            let short = if id == zero {
                "0".repeat(min)
            } else {
                abbreviate(&id)?
            };
            let _ = write!(out, " {short} {label}");
        }
        let mut notes = String::new();
        for (what, reason) in [("locked", t.locked.as_deref()), ("prunable", t.prunable)] {
            let Some(reason) = reason else { continue };
            if args.verbose && !reason.is_empty() {
                let _ = write!(notes, "\n\t{what}: {reason}");
            } else {
                let _ = write!(out, " {what}");
            }
        }
        out.push_str(&notes);
        out.push('\n');
    }
    emit_bytes(out.as_bytes());
    Ok(())
}

/// Exits with git's usage error for options that do not go together.
pub(crate) fn check_add_options(args: &AddArgs) -> Result<()> {
    let created = [&args.new_branch, &args.reset_branch]
        .iter()
        .filter(|b| b.is_some())
        .count();
    if created + usize::from(args.detach) > 1 {
        usage("options '-b', '-B', and '--detach' cannot be used together");
    }
    if args.orphan {
        if args.detach || args.reset_branch.is_some() {
            usage("options '--orphan' and '--detach' or '-B' cannot be used together");
        }
        if args.commit_ish.is_some() {
            bail!("options '--orphan' and '<commit-ish>' cannot be used together");
        }
    }
    Ok(())
}

/// Why no work tree can be made at `path`, where something is.
pub(crate) fn not_empty(path: &Path) -> String {
    format!(
        "'{}' already exists; name a new or empty folder, or move what is there away",
        path.display()
    )
}

/// The admin folders whose work tree was at `path` and is gone, which a new one there takes the place of. Refused, as
/// in git, without `-f`, and with one when such a tree is locked.
pub(crate) fn replaced_by(layout: &Layout, path: &Path, force: u8) -> Result<Vec<PathBuf>> {
    let mut gone = Vec::new();
    for (_, dir) in admin_dirs(layout.common) {
        let Some(target) = read_trimmed(&dir.join("gitdir")).filter(|t| !t.is_empty()) else {
            continue;
        };
        if !same_place(&root_of(layout, Path::new(&target)), path) {
            continue;
        }
        let locked = dir.join("locked").exists();
        if locked && force < 2 {
            bail!(
                "'{}' is a missing but locked worktree;\nuse 'add -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear",
                path.display()
            );
        }
        if force == 0 {
            bail!(
                "'{}' is a missing but already registered worktree;\nuse 'add -f' to override, or 'prune' or 'remove' to clear",
                path.display()
            );
        }
        gone.push(dir);
    }
    Ok(gone)
}

/// What `add` has made so far, so that a failure takes back that and nothing that somebody else made.
pub(crate) struct Made<'a> {
    layout: &'a Layout<'a>,
    path: &'a Path,
    admin: PathBuf,
    /// Admin folders this one takes the place of: where each was, and where it is kept until the end.
    replaced: Vec<(PathBuf, PathBuf)>,
    /// Folders made on the way to the work tree and to its pointer file, the outermost first.
    folders: Vec<PathBuf>,
    /// Whether the folder is ours to fill: the pointer file in it is the one made here.
    claimed: bool,
    keep_locked: bool,
    /// What `locked` holds once the work tree is made, when it stays locked.
    final_lock: String,
}

impl<'a> Made<'a> {
    /// Takes an admin folder named like the work tree's, with a number when the name is taken. It is locked until the
    /// end, as git's is, so that `prune` leaves it alone.
    pub(crate) fn registry(
        layout: &'a Layout<'a>,
        path: &'a Path,
        replaced: Vec<PathBuf>,
        (lock, reason): (bool, Option<&str>),
    ) -> Result<Self> {
        let mut made = Self {
            layout,
            path,
            admin: PathBuf::new(),
            replaced: Vec::new(),
            folders: Vec::new(),
            claimed: false,
            keep_locked: lock,
            final_lock: reason_text(reason),
        };
        for (n, old) in replaced.into_iter().enumerate() {
            let aside = layout
                .common
                .join(format!("worktree-replaced-{}-{n}", std::process::id()));
            if let Err(e) = std::fs::rename(&old, &aside) {
                let why = format!("replacing {}", old.display());
                made.undo(std::iter::empty(), |_, _| false);
                return Err(anyhow::Error::from(e).context(why));
            }
            made.replaced.push((old, aside));
        }
        let claimed = made
            .claim_admin()
            .and_then(|()| Ok(std::fs::write(made.admin.join("locked"), INITIALIZING)?));
        match claimed {
            Ok(()) => Ok(made),
            Err(e) => {
                made.undo(std::iter::empty(), |_, _| false);
                Err(e.context("registering the work tree"))
            }
        }
    }

    fn claim_admin(&mut self) -> Result<()> {
        let root = self.layout.common.join("worktrees");
        let base = self.path.file_name().unwrap_or_default().to_string_lossy();
        let mut name = base.to_string();
        let mut n = 0;
        let mut tries = 0;
        loop {
            std::fs::create_dir_all(&root)?;
            match std::fs::create_dir(root.join(&name)) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    n += 1;
                    name = format!("{base}{n}");
                }
                // `prune` and `remove` take the registry away when it is empty.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && tries < 100 => tries += 1,
                Err(e) => return Err(e.into()),
            }
        }
        self.admin = root.join(name);
        Ok(())
    }

    pub(crate) fn admin(&self) -> &Path {
        &self.admin
    }

    /// Writes the admin files for a work tree whose `HEAD` holds `head`, and makes the folder with its pointer file.
    pub(crate) fn tree(&mut self, head: &str) -> Result<()> {
        let pointer = self.path.join(self.layout.pointer);
        std::fs::write(self.admin.join("HEAD"), head)?;
        std::fs::write(self.admin.join("commondir"), "../..\n")?;
        register(self.layout, &self.admin, self.path)?;
        let missing: Vec<&Path> = (self.path.ancestors())
            .take_while(|a| std::fs::symlink_metadata(a).is_err())
            .collect();
        for dir in missing.into_iter().rev() {
            match std::fs::create_dir(dir) {
                Ok(()) => self.folders.push(dir.to_path_buf()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
            }
        }
        let taken = || not_empty(self.path);
        if std::fs::read_dir(self.path)?.next().is_some() {
            bail!(taken());
        }
        let mut inner = self.path.to_path_buf();
        for part in self.layout.pointer.parent().into_iter().flatten() {
            inner.push(part);
            // Another `add` that has the folder made this first.
            std::fs::create_dir(&inner).with_context(taken)?;
            self.folders.push(inner.clone());
        }
        let mut options = std::fs::OpenOptions::new();
        let mut out = options
            .write(true)
            .create_new(true)
            .open(&pointer)
            .with_context(taken)?;
        self.claimed = true;
        let text = format!("gitdir: {}\n", self.admin.display());
        Ok(std::io::Write::write_all(&mut out, text.as_bytes())?)
    }

    /// Ends an `add` that went well.
    pub(crate) fn finish(self) {
        let locked = self.admin.join("locked");
        let _ = match self.keep_locked {
            true => std::fs::write(locked, &self.final_lock),
            false => std::fs::remove_file(locked),
        };
        for (_, aside) in &self.replaced {
            let _ = std::fs::remove_dir_all(aside);
        }
    }

    /// Takes everything back. Of `files`, the paths the work tree was to hold, those that are `ours` go.
    pub(crate) fn undo(
        self,
        files: impl Iterator<Item = Vec<u8>>,
        ours: impl Fn(&[u8], &Path) -> bool,
    ) {
        if self.claimed {
            self.empty(files, ours);
            let pointer = self.path.join(self.layout.pointer);
            let _ = match pointer.parent() {
                // The folder of the pointer file was made here and holds nothing but the state of this work tree.
                Some(local) if local != self.path => std::fs::remove_dir_all(local),
                _ => std::fs::remove_file(&pointer),
            };
        }
        for dir in self.folders.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
        if !self.admin.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.admin);
        }
        for (old, aside) in &self.replaced {
            let _ = std::fs::create_dir_all(self.layout.common.join("worktrees"));
            let _ = std::fs::rename(aside, old);
        }
        let _ = std::fs::remove_dir(self.layout.common.join("worktrees"));
    }

    fn empty(&self, files: impl Iterator<Item = Vec<u8>>, ours: impl Fn(&[u8], &Path) -> bool) {
        let mut folders = std::collections::BTreeSet::new();
        for name in files {
            if pyn_gitwork::beyond_link(self.path, &name) {
                continue;
            }
            let file = pyn_gitwork::fs_path(self.path, &name);
            if ours(&name, &file) {
                let _ = crate::workspace::set_read_only(&file, false);
                let _ = std::fs::remove_file(&file);
            }
            let above = file.ancestors().skip(1);
            folders.extend(above.take_while(|a| *a != self.path).map(Path::to_path_buf));
        }
        // A folder sorts before what is in it.
        for dir in folders.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn add(git: &GitHome, cwd: &Path, args: AddArgs) -> Result<()> {
    check_add_options(&args)?;
    let path = absolute(cwd, &args.path);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .with_context(|| format!("'{}' is not a usable path", args.path))?;
    if path.exists() && (!path.is_dir() || std::fs::read_dir(&path)?.next().is_some()) {
        bail!(not_empty(&path));
    }
    let layout = layout(git);
    replaced_by(&layout, &path, args.force)?;
    let force = args.force > 0;
    let (new_name, is_reset) = match (&args.new_branch, &args.reset_branch) {
        (Some(n), _) => (Some(n.clone()), false),
        (_, Some(n)) => (Some(n.clone()), true),
        _ => (None, false),
    };

    // What HEAD of the new work tree is to be: a branch (existing or new) or a commit.
    let mut branch: Option<String> = None;
    let mut start: Option<ObjectId> = None;
    let note;
    let mut label = args.commit_ish.clone();
    if let Some(name) = &new_name {
        GitHome::check_branch_name(name)?;
        let existing = git.branch_commit(name)?;
        if existing.is_some() && !is_reset {
            bail!("a branch named '{name}' already exists");
        }
        if existing.is_none() {
            git.check_ref_room(&GitHome::branch_ref(name))?;
        }
        if let Some(elsewhere) = git.checked_out_path(name)?
            && is_reset
            && !force
        {
            bail!(
                "'{name}' is already used by worktree at '{}'",
                elsewhere.display()
            );
        }
        let spec = args.commit_ish.as_deref().unwrap_or("HEAD");
        start = if args.orphan {
            None
        } else {
            let id = git
                .repo
                .resolve(spec)
                .map_err(|_| anyhow::anyhow!("invalid reference: {spec}"))?;
            Some(id)
        };
        note = match existing {
            Some(old) => format!(
                "resetting branch '{name}'; was at {}",
                git.repo.abbreviate(&old)?
            ),
            None => format!("new branch '{name}'"),
        };
        branch = Some(name.clone());
    } else if args.orphan {
        let name = base.clone();
        GitHome::check_branch_name(&name)?;
        if git.branch_commit(&name)?.is_some() {
            bail!("a branch named '{name}' already exists");
        }
        note = format!("new branch '{name}'");
        branch = Some(name);
    } else if args.detach
        || args
            .commit_ish
            .as_deref()
            .is_some_and(|c| git.branch_commit(c).ok().flatten().is_none())
    {
        let spec = args.commit_ish.as_deref().unwrap_or("HEAD");
        let id = git
            .repo
            .resolve(spec)
            .map_err(|_| anyhow::anyhow!("invalid reference: {spec}"))?;
        start = Some(id);
        note = format!("detached HEAD {}", git.repo.abbreviate(&id)?);
    } else {
        let name = args.commit_ish.clone().unwrap_or_else(|| base.clone());
        match git.branch_commit(&name)? {
            Some(id) => {
                if !force && let Some(elsewhere) = git.checked_out_path(&name)? {
                    bail!(
                        "'{name}' is already used by worktree at '{}'",
                        elsewhere.display()
                    );
                }
                start = Some(id);
                note = format!("checking out '{name}'");
            }
            None => {
                GitHome::check_branch_name(&name)?;
                git.check_ref_room(&GitHome::branch_ref(&name))?;
                let id = git
                    .repo
                    .resolve("HEAD")
                    .map_err(|_| anyhow::anyhow!("invalid reference: HEAD"))?;
                start = Some(id);
                note = format!("new branch '{name}'");
                label = None;
            }
        }
        branch = Some(name);
    }

    let commit = start;
    let tree = match &commit {
        Some(id) => Some(git.repo.commit(id)?.tree),
        None => None,
    };
    if !args.quiet {
        eprintln!("Preparing worktree ({note})");
    }

    let head = match (&branch, &commit) {
        (Some(b), _) => format!("ref: {BRANCHES}{b}\n"),
        (None, Some(id)) => format!("{id}\n"),
        (None, None) => bail!("a detached work tree needs a commit"),
    };
    let files: Vec<Vec<u8>> = match &tree {
        Some(tree) if !args.no_checkout => {
            let all = git
                .repo
                .flatten(Some(tree), &pyn_gitwork::Pathspec::default())?;
            all.into_keys().collect()
        }
        _ => Vec::new(),
    };
    let replaced = replaced_by(&layout, &path, args.force)?;
    let lock = (args.lock, args.reason.as_deref());
    let mut made = Made::registry(&layout, &path, replaced, lock)?;
    let built = (|| -> Result<()> {
        made.tree(&head)?;
        if !args.no_checkout
            && let (Some(tree), false) = (&tree, args.orphan)
        {
            let linked = GitHome::open_at(&path)?;
            let opened = linked.open_index()?;
            if let Err(blocked) = move_tree(&linked, &opened, None, Some(tree), Mode::Force)? {
                blocked.print("checkout", "");
                bail!("could not populate the work tree");
            }
        }
        // The branch comes last, so that a failure before it leaves none.
        if let (Some(b), Some(id)) = (&branch, &commit) {
            let full = GitHome::branch_ref(b);
            let from = label.unwrap_or_else(|| "HEAD".into());
            let old = git.branch_commit(b)?;
            match (&old, is_reset) {
                (None, _) => git.create_ref(&full, id, &format!("branch: Created from {from}"))?,
                (Some(o), true) if o != id => {
                    git.reset_ref(&full, Some(o), id, &format!("branch: Reset to {from}"))?
                }
                _ => {}
            }
        }
        Ok(())
    })();
    if let Err(e) = built {
        made.undo(files.into_iter(), |_, _| true);
        return Err(e);
    }
    made.finish();
    if !args.quiet
        && !args.no_checkout
        && !args.orphan
        && let Some(id) = &commit
    {
        eprintln!(
            "HEAD is now at {} {}",
            git.repo.abbreviate(id)?,
            subject(git, id)?
        );
    }
    if let (false, false, Some(id)) = (args.no_checkout, args.orphan, &commit) {
        git.warn_if_hooks_off(&["post-checkout"]);
        if git.post_checkout_in(&path, id, true)? != 0 {
            std::process::exit(1);
        }
    }
    Ok(())
}

pub(crate) fn linked<'a>(all: &'a [Tree], cwd: &Path, spec: &str) -> Result<&'a Tree> {
    let t = find(all, cwd, spec)?;
    if t.name.is_none() {
        bail!("The main working tree cannot be locked or unlocked");
    }
    Ok(t)
}

fn lock(git: &GitHome, cwd: &Path, args: LockArgs) -> Result<()> {
    lock_tree(&trees(git, i64::MAX)?, cwd, args)
}

pub(crate) fn lock_tree(all: &[Tree], cwd: &Path, args: LockArgs) -> Result<()> {
    let t = linked(all, cwd, &args.worktree)?;
    if let Some(reason) = &t.locked {
        bail!("'{}' is already locked{}", args.worktree, lock_note(reason));
    }
    let file = t.git_dir.join("locked");
    let mut options = std::fs::OpenOptions::new();
    let mut out = match options.write(true).create_new(true).open(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("'{}' is already locked", args.worktree)
        }
        opened => opened.with_context(|| format!("writing {}", file.display()))?,
    };
    let text = reason_text(args.reason.as_deref());
    Ok(std::io::Write::write_all(&mut out, text.as_bytes())?)
}

fn unlock(git: &GitHome, cwd: &Path, args: TreeArg) -> Result<()> {
    unlock_tree(&trees(git, i64::MAX)?, cwd, args)
}

pub(crate) fn unlock_tree(all: &[Tree], cwd: &Path, args: TreeArg) -> Result<()> {
    let t = linked(all, cwd, &args.worktree)?;
    if t.locked.is_none() {
        bail!("'{}' is not locked", args.worktree);
    }
    std::fs::remove_file(t.git_dir.join("locked"))?;
    Ok(())
}

/// Refuses a locked work tree unless `force` is at least 2.
pub(crate) fn refuse_locked(t: &Tree, verb: &str, force: u8) -> Result<()> {
    let file = t.git_dir.join("locked");
    let locked = read_trimmed(&file).or_else(|| file.exists().then(String::new));
    if let Some(reason) = &locked
        && force < 2
    {
        let why = if reason.is_empty() {
            ";".to_string()
        } else {
            format!(", lock reason: {reason}")
        };
        bail!(
            "cannot {verb} a locked working tree{why}\nuse '{verb} -f -f' to override or unlock first"
        );
    }
    Ok(())
}

fn refuse_submodules(t: &Tree) -> Result<()> {
    if has_checked_out_submodule(&t.path) {
        bail!("working trees containing submodules cannot be moved or removed");
    }
    Ok(())
}

fn has_checked_out_submodule(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join(".gitmodules")) else {
        return false;
    };
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("path"))
        .filter_map(|l| l.trim_start().strip_prefix('='))
        .any(|p| root.join(p.trim()).join(".git").exists())
}

fn move_tree_to(git: &GitHome, cwd: &Path, args: MoveArgs) -> Result<()> {
    let all = trees(git, i64::MAX)?;
    move_tree_in(&layout(git), &all, cwd, args, |t, _| refuse_submodules(t)).map(drop)
}

/// Refuses a work tree whose folder is not the one its admin folder stands for, as git does, forced or not: it may hold
/// the files of somebody else.
fn validate(layout: &Layout, t: &Tree, verb: &str) -> Result<()> {
    let pointer = t.path.join(layout.pointer);
    if !pointer.exists() {
        bail!(
            "validation failed, cannot {verb} working tree: '{}' does not exist\nuse 'prune' if the work tree is gone, or \
             'repair <path>' if it was moved",
            pointer.display()
        );
    }
    if !points_back(&pointer, &t.git_dir) {
        bail!(
            "validation failed, cannot {verb} working tree: '{}' does not point back to '{}'\nanother work tree is there; \
             if this one was moved, run 'repair <path>' with its new place",
            t.path.display(),
            t.git_dir.display()
        );
    }
    Ok(())
}

/// Moves the folder of a linked work tree and points its admin folder at the new place. `hold` adds the rules of the
/// kind of repository for the tree and the new place, and what it returns is kept until the end. Returns both places.
pub(crate) fn move_tree_in<G>(
    layout: &Layout,
    all: &[Tree],
    cwd: &Path,
    args: MoveArgs,
    hold: impl Fn(&Tree, &Path) -> Result<G>,
) -> Result<(PathBuf, PathBuf)> {
    let t = find(all, cwd, &args.worktree)?;
    let Some(name) = &t.name else {
        bail!("'{}' is a main working tree", args.worktree);
    };
    let mut dest = absolute(cwd, &args.new_path);
    if dest.is_dir() {
        let base = t.path.file_name().unwrap_or_default();
        dest = dest.join(base);
    }
    if dest.exists() {
        bail!("'{}' already exists", dest.display());
    }
    refuse_locked(t, "move", args.force)?;
    validate(layout, t, "move")?;
    let _held = hold(t, &dest)?;
    // Both may have changed while the hold was waited for.
    refuse_locked(t, "move", args.force)?;
    validate(layout, t, "move")?;
    let admin = layout.common.join("worktrees").join(name);
    // Between the two steps the tree is nowhere, which `prune` must not take for gone.
    let guard = admin.join("locked");
    let mut options = std::fs::OpenOptions::new();
    let guarded = options.write(true).create_new(true).open(&guard).is_ok();
    let moved = std::fs::rename(&t.path, &dest)
        .with_context(|| {
            format!(
                "failed to move '{}' to '{}'",
                t.path.display(),
                dest.display()
            )
        })
        .and_then(|()| {
            register(layout, &admin, &dest).inspect_err(|_| {
                let _ = std::fs::rename(&dest, &t.path);
            })
        });
    if guarded {
        let _ = std::fs::remove_file(&guard);
    }
    moved.map(|()| (t.path.clone(), dest))
}

fn prune(git: &GitHome, args: PruneArgs) -> Result<()> {
    prune_in(common_dir(git), &args)
}

pub(crate) fn prune_in(common: &Path, args: &PruneArgs) -> Result<()> {
    let expire = match &args.expire {
        Some(t) => limit(t)?,
        None => i64::MAX,
    };
    for (name, dir) in admin_dirs(common) {
        let Some(reason) = stale(&dir, expire) else {
            continue;
        };
        if just_made(&dir) {
            continue;
        }
        if args.verbose || args.dry_run {
            eprintln!("Removing worktrees/{name}: {reason}");
        }
        if !args.dry_run {
            std::fs::remove_dir_all(&dir)?;
        }
    }
    for (name, dir) in replaced_leftovers(common) {
        if args.verbose || args.dry_run {
            eprintln!("Removing {name}: left by an `add` that was killed");
        }
        if !args.dry_run {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    if !args.dry_run {
        let _ = std::fs::remove_dir(common.join("worktrees"));
    }
    Ok(())
}

/// Admin folders that an `add` set aside (`worktree-replaced-<pid>-<n>`) and was killed before it dropped them.
fn replaced_leftovers(common: &Path) -> Vec<(String, PathBuf)> {
    let mut left = Vec::new();
    for entry in std::fs::read_dir(common).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let pid = name
            .strip_prefix("worktree-replaced-")
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok());
        if pid.is_some_and(|pid| !super::gc::process_alive(pid)) {
            left.push((name, entry.path()));
        }
    }
    left
}

/// Whether `dir` is what an `add` running now has made a moment ago, before the lock that keeps it from `prune`.
fn just_made(dir: &Path) -> bool {
    let empty = std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    let age = std::fs::metadata(dir).and_then(|m| m.modified());
    empty
        && age.is_ok_and(|at| {
            at.elapsed()
                .map_or(true, |age| age < std::time::Duration::from_secs(2))
        })
}

/// Drops the admin folders of work trees that have been gone since before `expire`, as `gc` does.
pub(super) fn prune_expired(git: &GitHome, expire: &str) -> Result<()> {
    prune(
        git,
        PruneArgs {
            dry_run: false,
            verbose: false,
            expire: Some(expire.to_string()),
        },
    )
}

fn remove(git: &GitHome, cwd: &Path, args: RemoveArgs) -> Result<()> {
    let all = trees(git, i64::MAX)?;
    let dirty = |t: &Tree| -> Result<Option<String>> {
        refuse_submodules(t)?;
        let there = GitHome::open_at(&t.path)?;
        let changed = !there.repo.status()?.entries.is_empty();
        Ok(changed.then(|| KEEP_FIRST.to_string()))
    };
    remove_in(&layout(git), &all, cwd, args, |_| Ok(()), dirty)
}

/// Removes a linked work tree and its admin folder. What `hold` returns is kept until the end. `changed` says what to
/// do about work that would be lost, if there is any; it is asked only without `-f`.
pub(crate) fn remove_in<G>(
    layout: &Layout,
    all: &[Tree],
    cwd: &Path,
    args: RemoveArgs,
    hold: impl Fn(&Tree) -> Result<G>,
    changed: impl Fn(&Tree) -> Result<Option<String>>,
) -> Result<()> {
    let t = find(all, cwd, &args.worktree)?;
    if t.name.is_none() {
        bail!("'{}' is a main working tree", args.worktree);
    }
    refuse_locked(t, "remove", args.force)?;
    let mut _held = None;
    // As in git a tree whose folder is gone is only dropped from the registry.
    if std::fs::symlink_metadata(&t.path).is_ok() {
        validate(layout, t, "remove")?;
        _held = Some(hold(t)?);
        refuse_locked(t, "remove", args.force)?;
        validate(layout, t, "remove")?;
        if args.force == 0
            && let Some(advice) = changed(t)?
        {
            bail!(
                "'{}' contains modified or untracked files, use --force to delete it\n{advice}; nothing was removed",
                args.worktree
            );
        }
        // Windows deletes no folder that a process stands in, this one included.
        if cfg!(windows) && layout.common.is_absolute() {
            let _ = std::env::set_current_dir(layout.common);
        }
        std::fs::remove_dir_all(&t.path)
            .with_context(|| format!("failed to delete '{}'", t.path.display()))?;
    }
    std::fs::remove_dir_all(&t.git_dir)?;
    let _ = std::fs::remove_dir(layout.common.join("worktrees"));
    Ok(())
}

fn repair(git: &GitHome, cwd: &Path, args: RepairArgs) -> Result<()> {
    let linked = git.repo.git().git_dir() != git.repo.git().common_dir();
    let here = git.repo.root().ok().filter(|_| linked);
    repair_in(&layout(git), cwd, here, args)
}

/// The root of the work tree that `admin` stands for, if it is there and names `admin` too.
pub(crate) fn home_of(layout: &Layout, admin: &Path) -> Option<PathBuf> {
    let target = read_trimmed(&admin.join("gitdir")).filter(|t| !t.is_empty())?;
    let target = admin.join(target);
    points_back(&target, admin).then(|| root_of(layout, &target))
}

/// Writes where the work tree of `admin` is.
pub(crate) fn register(layout: &Layout, admin: &Path, root: &Path) -> Result<()> {
    let pointer = root.join(layout.pointer);
    put(&admin.join("gitdir"), &format!("{}\n", pointer.display()))
}

/// Writes the pointer file and the admin `gitdir` of one work tree so that the two name each other.
fn relink(layout: &Layout, admin: &Path, wt: &Path) -> Result<()> {
    let pointer = wt.join(layout.pointer);
    let shown = layout.pointer.to_string_lossy().replace('\\', "/");
    let is_dir = pointer.parent().is_some_and(Path::is_dir);
    if !is_dir || wt.join(layout.own_store).exists() {
        bail!("{} is not a linked work tree", wt.display());
    }
    if pyn_gitwork::beyond_link(wt, shown.as_bytes()) {
        bail!(
            "{} is reached through a symbolic link, which is not written through",
            pointer.display()
        );
    }
    // The folder may be another tree by now, of this repository or of another one.
    if let Some(other) = named_by(&pointer).filter(|named| !same_place(named, admin))
        && home_of(layout, &other).is_some_and(|home| same_place(&home, wt))
    {
        bail!(
            "{} is the work tree of {}, not of {}",
            wt.display(),
            other.display(),
            admin.display()
        );
    }
    if let Some(home) = home_of(layout, admin).filter(|home| !same_place(home, wt)) {
        bail!(
            "{} is registered for the work tree at {}, which is still there",
            admin.display(),
            home.display()
        );
    }
    let gitdir = admin.join("gitdir");
    if read_trimmed(&gitdir).as_deref() != Some(&pointer.display().to_string()) {
        eprintln!("repair: gitdir incorrect: {}", gitdir.display());
        register(layout, admin, wt)?;
    }
    if !points_back(&pointer, admin) {
        eprintln!("repair: {shown} file incorrect: {}", pointer.display());
        put(&pointer, &format!("gitdir: {}\n", admin.display()))?;
    }
    Ok(())
}

/// Rewrites each work tree's pointer file and admin `gitdir` so the two name each other.
/// With no path, a command run in a linked work tree (`here` is its root) repairs that one too, as git's does.
pub(crate) fn repair_in(
    layout: &Layout,
    cwd: &Path,
    here: Option<&Path>,
    mut args: RepairArgs,
) -> Result<()> {
    if args.paths.is_empty()
        && let Some(here) = here
    {
        args.paths.push(here.display().to_string());
    }
    let admin_root = layout.common.join("worktrees");
    let mut failed = false;
    let mut fail = |why: String| {
        eprintln!("error: {why}");
        failed = true;
    };
    let mut seen = Vec::new();
    for spec in &args.paths {
        let wt = absolute(cwd, spec);
        let pointer = wt.join(layout.pointer);
        if !pointer.exists() {
            fail(format!("not a valid path: {}", wt.display()));
            continue;
        }
        // A repository that was moved left the old path in the file, whose last part still names the admin folder.
        let Some(admin) = named_by(&pointer)
            .and_then(|named| Some(admin_root.join(named.file_name()?)))
            .filter(|admin| admin.is_dir())
        else {
            fail(format!(
                "no worktree administrative folder for: {}",
                wt.display()
            ));
            continue;
        };
        if let Err(e) = relink(layout, &admin, &wt) {
            fail(format!("{e:#}"));
        }
        seen.push(admin);
    }
    for (_, dir) in admin_dirs(layout.common) {
        if seen.contains(&dir) {
            continue;
        }
        let Some(target) = read_trimmed(&dir.join("gitdir")).filter(|t| !t.is_empty()) else {
            fail(format!("{}: gitdir file does not exist", dir.display()));
            continue;
        };
        let root = root_of(layout, &dir.join(target));
        // As in git a tree that is not there is not an error: it cannot be repaired from here.
        if root.exists()
            && let Err(e) = relink(layout, &dir, &root)
        {
            fail(format!("{e:#}"));
        }
    }
    if failed {
        crate::workspace_lock::exit(1);
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn prune_drops_what_a_killed_add_set_aside_and_keeps_a_running_ones() {
        let dir = tempfile::tempdir().unwrap();
        let dead = dir.path().join("worktree-replaced-4000000000-0");
        let mine = dir
            .path()
            .join(format!("worktree-replaced-{}-0", std::process::id()));
        for folder in [&dead, &mine] {
            std::fs::create_dir(folder).unwrap();
        }
        let args = |dry_run| PruneArgs {
            dry_run,
            verbose: false,
            expire: None,
        };
        prune_in(dir.path(), &args(true)).unwrap();
        assert!(dead.exists());
        prune_in(dir.path(), &args(false)).unwrap();
        assert!(!dead.exists() && mine.exists());
    }
}
